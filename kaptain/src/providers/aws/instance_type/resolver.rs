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

//! Turn one regional snapshot into candidates for a resolved template.

use std::collections::BTreeSet;
use std::sync::{Arc, Weak};

use kaptain_api::v1alpha1::AWSNodeTemplate;
use kaptain_api::v1alpha1::aws_node_template::AMIFamily;

use super::{InstanceSpec, InstanceTypeCatalog, InstanceTypes, labels, pricing};
use crate::providers::aws::disk::{DiskError, DiskInputs, DiskSizes, Disks};
use crate::providers::instance_type::InstanceType;

pub(crate) struct ResolvedTemplate {
    version: Option<String>,
    specs: Weak<InstanceTypes>,
    prices: Weak<pricing::SpotPrices>,
    pub(crate) types: Arc<[InstanceType]>,
}

pub(in crate::providers::aws) struct LaunchCandidate<'a> {
    pub(in crate::providers::aws) machine: InstanceType,
    pub(in crate::providers::aws) image_id: &'a str,
    pub(in crate::providers::aws) disks: DiskSizes,
}

impl InstanceTypeCatalog {
    /// Reuse a template only while its spec, resolved status and both catalog snapshots match.
    pub(crate) fn resolve(
        &self,
        template: &AWSNodeTemplate,
        cached: Option<ResolvedTemplate>,
    ) -> Result<ResolvedTemplate, DiskError> {
        let version = &template.metadata.resource_version;
        // Weak references let an old regional snapshot be freed between batches.
        let specs = Arc::downgrade(&self.types);
        let prices = Arc::downgrade(&self.spot);
        if let Some(entry) = cached
            && version.is_some()
            && entry.version == *version
            && entry.specs.ptr_eq(&specs)
            && entry.prices.ptr_eq(&prices)
        {
            return Ok(entry);
        }
        let disks = Disks::parse(&template.spec)?;
        let entry = ResolvedTemplate {
            version: version.clone(),
            specs,
            prices,
            types: self
                .candidates(template, &disks, self.types.iter())
                .into_iter()
                .map(|candidate| candidate.machine)
                .collect(),
        };
        let types = &entry.types;
        tracing::debug!(
            template = template.metadata.name.as_deref().unwrap_or_default(),
            instance_types = types.len(),
            offerings = types.iter().map(|t| t.offerings.len()).sum::<usize>(),
            priced = types
                .iter()
                .flat_map(|t| &t.offerings)
                .filter(|o| o.price.is_some())
                .count(),
            "Resolved provisioning candidates"
        );
        Ok(entry)
    }

    /// Only re-resolve types on the NodeInstance allowlist, retaining launch inputs.
    pub(in crate::providers::aws) fn launch_candidates<'t>(
        &self,
        template: &'t AWSNodeTemplate,
        disks: &Disks,
        names: &[String],
    ) -> Vec<LaunchCandidate<'t>> {
        let types = names
            .iter()
            .filter_map(|name| self.types.get_key_value(name));
        self.candidates(template, disks, types)
    }

    fn candidates<'a, 't>(
        &self,
        template: &'t AWSNodeTemplate,
        disks: &Disks,
        types: impl Iterator<Item = (&'a String, &'a InstanceSpec)>,
    ) -> Vec<LaunchCandidate<'t>> {
        let Some(status) = &template.status else {
            return Vec::new();
        };
        let zones: BTreeSet<_> = status.subnets.iter().map(|s| s.zone.as_str()).collect();
        if zones.is_empty() || status.amis.is_empty() {
            return Vec::new();
        }
        let template_name = template.metadata.name.as_deref().unwrap_or_default();

        let mut candidates = Vec::new();
        let mut invalid_disks = 0;
        for (name, spec) in types {
            // AL2023 does not support first-generation Graviton.
            if matches!(template.spec.ami_family, AMIFamily::AL2023) && name.starts_with("a1.") {
                continue;
            }
            let inputs = DiskInputs {
                vcpus: spec.vcpus,
                memory_mib: spec.memory_mib,
            };
            let Ok(sizes) = disks.resolve(inputs) else {
                invalid_disks += 1;
                continue;
            };
            for arch in &spec.architectures {
                let labels = spec.labels(name, &self.region, arch);
                let Some(ami) = status
                    .amis
                    .iter()
                    .filter(|ami| {
                        ami.requirements
                            .iter()
                            .all(|req| labels::matches(&labels, req))
                    })
                    .min_by_key(|ami| &ami.id)
                else {
                    continue;
                };
                let offerings = spec.offerings(name, &zones, &self.spot);
                if offerings.is_empty() {
                    continue;
                }
                let Some((capacity, allocatable)) = spec.resources(
                    &template.spec,
                    arch,
                    sizes.kubelet_gib,
                    self.vm_memory_overhead_bps,
                ) else {
                    continue;
                };
                tracing::trace!(
                    template = template_name,
                    name,
                    ?labels,
                    ?capacity,
                    ?allocatable,
                    ?offerings,
                    "Resolved template instance type"
                );
                let machine = InstanceType {
                    name: name.clone(),
                    labels,
                    capacity,
                    allocatable,
                    offerings,
                };
                candidates.push(LaunchCandidate {
                    machine,
                    image_id: &ami.id,
                    disks: sizes.clone(),
                });
            }
        }
        if invalid_disks > 0 {
            tracing::warn!(
                template = template_name,
                invalid_disks,
                "Skipped instance types with invalid EBS volume sizes"
            );
        }
        candidates
    }
}
