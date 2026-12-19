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
mod ec2;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use aws_config::SdkConfig;
use aws_sdk_ec2::error::SdkError;
use aws_sdk_ec2::operation::create_launch_template::CreateLaunchTemplateError;
use aws_sdk_ec2::operation::describe_images::DescribeImagesError;
use aws_sdk_ec2::types::{
    FleetLaunchTemplateConfigRequest as TemplateConfig,
    FleetLaunchTemplateOverridesRequest as Override,
    FleetLaunchTemplateSpecificationRequest as TemplateVersion,
};
use aws_sdk_eks::operation::describe_cluster::DescribeClusterError;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use kaptain_api::v1alpha1::aws_node_template::{
    AMIFamily, AWSNodeTemplateStatus, BlockDeviceMapping, Subnet,
};
use kaptain_api::v1alpha1::node_pool::RequirementOperator;
use kaptain_api::v1alpha1::{AWSNodeTemplate, NodeInstance};
use kube::{Resource, ResourceExt};
use serde::Serialize;
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::{Mutex, OnceCell};

use self::LaunchTemplateError::Invalid;
use self::al2023::Cluster;
use self::ec2::ImageRoot;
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
    #[error("DescribeImages failed: {}", sdk_error_message(.0.as_ref()))]
    DescribeImages(#[source] Box<SdkError<DescribeImagesError>>),
    #[error("CreateLaunchTemplate failed: {}", sdk_error_message(.0.as_ref()))]
    Create(#[source] Box<SdkError<CreateLaunchTemplateError>>),
}

type Key = [u8; 32];

pub(super) struct LaunchTemplates {
    eks: aws_sdk_eks::Client,
    name: Option<String>,
    cluster: OnceCell<Cluster>,
    roots: Mutex<HashMap<String, Arc<OnceCell<ImageRoot>>>>,
    entries: Mutex<HashMap<Key, Arc<Entry>>>,
}

struct Entry {
    token: String,
    template: OnceCell<TemplateVersion>,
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

// Only the AWS Fleet caller needs these operations. Keep them off the public API.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "consumed by the upcoming Fleet integration")
)]
impl AWSProvider {
    /// Prepare templates for one purchase option. This never launches an instance.
    pub(super) async fn ensure_launch_templates(
        &self,
        instance: &NodeInstance,
        template: &AWSNodeTemplate,
        capacity: CapacityType,
    ) -> Result<Vec<TemplateConfig>, LaunchTemplateError> {
        let status = ready_status(instance, template)?;
        let catalog = self
            .instance_types()
            .await
            .ok_or(Invalid("EC2 instance types not ready"))?;
        let templates = &self.launch_templates;
        let cluster = templates
            .cluster
            .get_or_try_init(|| templates.describe_cluster())
            .await?;
        let plans = plans(&catalog, instance, template, status, cluster, capacity)?;
        let mut groups = Vec::with_capacity(plans.len());
        for (key, plan) in plans {
            let root = self.image_root(&plan.data.image_id).await?;
            if !root.supports(&plan.data.disks) {
                tracing::debug!(
                    image_id = plan.data.image_id,
                    ?root,
                    "Skipping incompatible AL2023 root volume"
                );
                continue;
            }
            let version = templates
                .get_or_create(key, async |token| {
                    self.create_template(token, plan.data).await
                })
                .await?;
            groups.push(
                TemplateConfig::builder()
                    .launch_template_specification(version)
                    .set_overrides(Some(plan.overrides))
                    .build(),
            );
        }
        if groups.is_empty() {
            return Err(Invalid(
                "no launch template has a compatible AL2023 AMI root volume",
            ));
        }
        Ok(groups)
    }

    /// Called when EC2 reports a previously cached template is missing.
    pub(super) async fn invalidate_launch_template(&self, id: &str) {
        self.launch_templates
            .entries
            .lock()
            .await
            .retain(|_, entry| {
                entry
                    .template
                    .get()
                    .is_none_or(|v| v.launch_template_id() != Some(id))
            });
    }
}

impl LaunchTemplates {
    pub(super) fn new(config: &SdkConfig) -> Self {
        Self {
            eks: aws_sdk_eks::Client::new(config),
            name: None,
            cluster: OnceCell::new(),
            roots: Mutex::default(),
            entries: Mutex::default(),
        }
    }

    // Hold the map lock only for lookup. Each key serializes its own creates and
    // keeps its token across errors, including a lost CreateLaunchTemplate reply.
    async fn get_or_create(
        &self,
        key: Key,
        create: impl AsyncFnOnce(&str) -> Result<TemplateVersion, LaunchTemplateError>,
    ) -> Result<TemplateVersion, LaunchTemplateError> {
        use std::collections::hash_map::Entry::{Occupied, Vacant};
        let entry = match self.entries.lock().await.entry(key) {
            Occupied(slot) => slot.get().clone(),
            Vacant(slot) => {
                let mut random = [0; 16];
                getrandom::fill(&mut random)
                    .map_err(|_| Invalid("failed to generate EC2 client token"))?;
                slot.insert(Arc::new(Entry {
                    token: URL_SAFE_NO_PAD.encode(random),
                    template: OnceCell::new(),
                }))
                .clone()
            }
        };
        entry
            .template
            .get_or_try_init(|| create(&entry.token))
            .await
            .cloned()
    }
}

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
