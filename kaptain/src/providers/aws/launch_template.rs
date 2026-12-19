// Copyright 2026 The Kaptain Authors.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Resolve a NodeInstance into reusable AL2023 launch templates and real EC2 offerings.

mod al2023;

use std::collections::BTreeMap;

use aws_config::SdkConfig;
use aws_sdk_ec2::error::SdkError;
use aws_sdk_ec2::types::FleetLaunchTemplateOverridesRequest as Override;
use aws_sdk_eks::operation::describe_cluster::DescribeClusterError;
use kaptain_api::v1alpha1::aws_node_template::{
    AMIFamily, AWSNodeTemplateStatus, BlockDeviceMapping, Subnet,
};
use kaptain_api::v1alpha1::node_pool::RequirementOperator;
use kaptain_api::v1alpha1::{AWSNodeTemplate, NodeInstance};
use kube::{Resource, ResourceExt};
use serde::Serialize;
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::OnceCell;

use self::LaunchTemplateError::Invalid;
use self::al2023::Cluster;
use super::disk::{DiskError, Disks};
use super::instance_type::InstanceTypeCatalog;
use super::{AWSProvider, OWNER_TAG, sdk_error_message};
use crate::conditions::{READY, STATUS_TRUE, condition_status};
use crate::labels::{LABEL_CAPACITY_TYPE, LABEL_INSTANCE_TYPE, LABEL_ZONE};
use crate::providers::instance_type::{CapacityType, InstanceType, Offering, RESOURCE_PODS};
use crate::scheduling::requirements::satisfies;
use crate::scheduling::resources::{Requests, ResourceError};

const CLUSTER_TAG: &str = "kaptain.sh/cluster";

#[derive(Debug, Error)]
pub(super) enum LaunchTemplateError {
    #[error("{0}")]
    Invalid(&'static str),
    #[error(transparent)]
    Disk(#[from] DiskError),
    #[error(transparent)]
    Resource(#[from] ResourceError),
    #[error("DescribeCluster failed: {}", sdk_error_message(.0.as_ref()))]
    DescribeCluster(#[source] Box<SdkError<DescribeClusterError>>),
}

type Key = [u8; 32];

pub(super) struct LaunchTemplates {
    eks: aws_sdk_eks::Client,
    name: Option<String>,
    cluster: OnceCell<Cluster>,
}

#[derive(Serialize)]
struct LaunchData {
    image_id: String,
    profile: String,
    security_groups: Vec<String>,
    disks: Vec<BlockDeviceMapping>,
    user_data: String,
    tags: BTreeMap<String, String>,
}

struct Plan {
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "used during EC2 launch template creation")
    )]
    data: LaunchData,
    overrides: Vec<Override>,
}

impl AWSProvider {
    pub(crate) fn with_cluster_name(mut self, name: Option<String>) -> Self {
        self.launch_templates.name = name;
        self.launch_templates.cluster.take();
        self
    }
}

impl LaunchTemplates {
    pub(super) fn new(config: &SdkConfig) -> Self {
        Self {
            eks: aws_sdk_eks::Client::new(config),
            name: None,
            cluster: OnceCell::new(),
        }
    }
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "used during EC2 launch template creation")
)]
fn ready_status<'a>(
    instance: &NodeInstance,
    template: &'a AWSNodeTemplate,
) -> Result<&'a AWSNodeTemplateStatus, LaunchTemplateError> {
    let reference = &instance.spec.template_ref;
    if reference.kind != AWSNodeTemplate::kind(&()) || reference.name != template.name_any() {
        return Err(Invalid("AWSNodeTemplate does not match spec.templateRef"));
    }
    if !matches!(template.spec.ami_family, AMIFamily::AL2023) {
        return Err(Invalid("only AL2023 launch templates are supported"));
    }
    template
        .status
        .as_ref()
        .filter(|status| {
            template.metadata.deletion_timestamp.is_none()
                && condition_status(&status.conditions, READY, template.metadata.generation)
                    == STATUS_TRUE
        })
        .ok_or(Invalid(
            "AWSNodeTemplate is not ready for its current generation",
        ))
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "used during EC2 launch template creation")
)]
fn plans(
    catalog: &InstanceTypeCatalog,
    instance: &NodeInstance,
    template: &AWSNodeTemplate,
    status: &AWSNodeTemplateStatus,
    cluster: &Cluster,
    capacity: CapacityType,
) -> Result<BTreeMap<Key, Plan>, LaunchTemplateError> {
    let names = instance
        .spec
        .requirements
        .iter()
        .find(|r| r.key == LABEL_INSTANCE_TYPE && matches!(r.operator, RequirementOperator::In))
        .ok_or(Invalid("NodeInstance has no instance type allowlist"))?;
    let requests = Requests::from_list(&instance.spec.requests)?;
    let profile = status
        .instance_profile
        .as_ref()
        .filter(|name| !name.is_empty())
        .ok_or(Invalid("missing instance profile"))?;
    let mut security_groups: Vec<_> = status
        .security_groups
        .iter()
        .map(|sg| sg.id.clone())
        .collect();
    security_groups.sort_unstable();
    security_groups.dedup();
    if security_groups.first().is_none_or(String::is_empty) {
        return Err(Invalid("missing security group ID"));
    }
    let mut tags = template.spec.tags.clone();
    tags.insert(CLUSTER_TAG.into(), cluster.name.clone());
    tags.insert(
        OWNER_TAG.into(),
        template
            .uid()
            .ok_or(Invalid("missing AWSNodeTemplate UID"))?,
    );
    let disks = Disks::parse(&template.spec)?;
    let subnets = select_subnets(&status.subnets);
    let mut plans = BTreeMap::new();
    for candidate in catalog.launch_candidates(template, &disks, &names.values) {
        let machine = &candidate.machine;
        if !requests.fits_free(&machine.allocatable) {
            continue;
        }
        let overrides = overrides(instance, machine, capacity, &subnets);
        if overrides.is_empty() {
            continue;
        }
        let data = LaunchData {
            image_id: candidate.image_id.into(),
            profile: profile.clone(),
            security_groups: security_groups.clone(),
            disks: candidate.disks.mappings(&template.spec)?,
            user_data: cluster.user_data(
                instance,
                capacity,
                machine.allocatable[RESOURCE_PODS],
                template.spec.user_data.as_deref(),
            )?,
            tags: tags.clone(),
        };
        // The serialized data contains only ordered maps and normalized device/SG lists.
        let key: Key =
            Sha256::digest(serde_json::to_vec(&data).expect("serializable launch data")).into();
        plans
            .entry(key)
            .or_insert_with(|| Plan {
                data,
                overrides: Vec::new(),
            })
            .overrides
            .extend(overrides);
    }
    if plans.is_empty() {
        return Err(Invalid("no EC2 offerings satisfy the NodeInstance"));
    }
    Ok(plans)
}

// Status has no free IP counts. Pick the lowest subnet ID in each zone.
fn select_subnets(subnets: &[Subnet]) -> BTreeMap<&str, &str> {
    let mut selected = BTreeMap::new();
    for subnet in subnets.iter().filter(|s| !s.id.is_empty()) {
        let id = selected
            .entry(subnet.zone.as_str())
            .or_insert(subnet.id.as_str());
        *id = (*id).min(subnet.id.as_str());
    }
    selected
}

fn overrides(
    instance: &NodeInstance,
    machine: &InstanceType,
    capacity: CapacityType,
    subnets: &BTreeMap<&str, &str>,
) -> Vec<Override> {
    machine
        .offerings
        .iter()
        .filter(|offer| offer.capacity_type == capacity && matches_plan(instance, machine, offer))
        .filter_map(|offer| {
            let subnet = subnets.get(offer.zone.as_str())?;
            Some(
                Override::builder()
                    .instance_type(machine.name.as_str().into())
                    .availability_zone(&offer.zone)
                    .subnet_id(*subnet)
                    .build(),
            )
        })
        .collect()
}

fn matches_plan(instance: &NodeInstance, machine: &InstanceType, offer: &Offering) -> bool {
    let actual = |key: &str| match key {
        LABEL_ZONE => Some(offer.zone.as_str()),
        LABEL_CAPACITY_TYPE => Some(offer.capacity_type.as_str()),
        _ => machine.labels.get(key).map(String::as_str),
    };
    let labels = instance.labels();
    labels
        .iter()
        .all(|(key, value)| actual(key).is_none_or(|v| v == value))
        && instance.spec.requirements.iter().all(|r| {
            satisfies(
                r,
                actual(&r.key).or_else(|| labels.get(&r.key).map(String::as_str)),
            )
        })
}

#[cfg(test)]
mod tests;
