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

use std::cell::Cell;

use aws_sdk_ec2::types::{BlockDeviceMapping as ImageDevice, EbsBlockDevice, Image};
use aws_sdk_eks::types::{Certificate, Cluster as EKSCluster, KubernetesNetworkConfigResponse};
use base64::engine::general_purpose::STANDARD;
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use serde_json::json;

use super::super::disk::AL2023_KUBELET_DEVICE;
use super::super::instance_type::tests::{launch_catalog, provider};
use super::*;

fn cluster() -> Cluster {
    let eks = EKSCluster::builder()
        .name("demo")
        .endpoint("https://example.invalid")
        .certificate_authority(Certificate::builder().data("Q0E=").build())
        .kubernetes_network_config(
            KubernetesNetworkConfigResponse::builder()
                .service_ipv4_cidr("10.100.0.0/16")
                .build(),
        )
        .build();
    Cluster::from_eks(&eks).unwrap()
}

fn instance() -> NodeInstance {
    serde_json::from_value(json!({
        "metadata": {"name": "private-ni", "labels": {
            "example.com/team": "platform", "kaptain.sh/nodepool": "workers",
            "kubernetes.io/arch": "amd64"
        }},
        "spec": {
            "templateRef": {"kind":"AWSNodeTemplate","name":"aws-default"},
            "requirements": [
                {"key":LABEL_INSTANCE_TYPE,"operator":"In","values":["c5.large","m5.large","m5.xlarge"]},
                {"key":LABEL_ZONE,"operator":"In","values":["us-east-1a"]},
                {"key":LABEL_CAPACITY_TYPE,"operator":"In","values":["on-demand"]}
            ],
            "taints": [{"key":"dedicated","value":"ci","effect":"NoSchedule"}],
            "startupTaints": [{"key":"init","effect":"NoExecute"}]
        }
    })).unwrap()
}

fn template() -> AWSNodeTemplate {
    let mut t: AWSNodeTemplate = serde_saphyr::from_str(sample!("awsnodetemplate.yaml")).unwrap();
    t.metadata.uid = Some("owner".into());
    t.metadata.generation = Some(4);
    t.spec.kubelet = None;
    t.status = Some(serde_json::from_value(json!({
        "instanceProfile": "profile",
        "amis": [{"id": "ami-test", "requirements": []}],
        "securityGroups": [{"id":"sg-b","name":"b"},{"id":"sg-a","name":"a"}],
        "subnets": [{"id":"subnet-b","zone":"us-east-1b"},{"id":"subnet-a","zone":"us-east-1a"}],
        "conditions": [{"type":"Ready","status":"True","observedGeneration":4,
            "lastTransitionTime":"2026-01-01T00:00:00Z","reason":"Ready","message":""}]
    })).unwrap());
    t
}

#[test]
fn groups_by_rendered_disks_and_max_pods_and_keeps_only_allowed_offerings() {
    let catalog = launch_catalog();
    let mut t = template();
    let mut ni = instance();
    let build = |ni: &NodeInstance, t: &AWSNodeTemplate, capacity| {
        plans(&catalog, ni, t, ready_status(ni, t)?, &cluster(), capacity)
    };
    let groups = build(&ni, &t, CapacityType::OnDemand).unwrap();
    assert_eq!(groups.len(), 2);
    let keys: Vec<_> = groups.keys().copied().collect();
    for plan in groups.into_values() {
        let data = plan.data.request().unwrap();
        let disk = data.block_device_mappings()[0].ebs().unwrap();
        let names: Vec<_> = plan
            .overrides
            .iter()
            .map(|o| {
                assert_eq!(o.subnet_id(), Some("subnet-a"));
                o.instance_type().unwrap().as_str()
            })
            .collect();
        let mime = String::from_utf8(STANDARD.decode(data.user_data().unwrap()).unwrap()).unwrap();
        let config: serde_json::Value = serde_json::from_str(
            mime.split("\r\n\r\n")
                .nth(2)
                .unwrap()
                .split("\r\n")
                .next()
                .unwrap(),
        )
        .unwrap();
        let (size, pods) = match names.as_slice() {
            ["c5.large", "m5.large"] => (40, 29),
            ["m5.xlarge"] => (44, 58),
            _ => panic!("unexpected group {names:?}"),
        };
        assert_eq!(disk.volume_size(), Some(size));
        assert_eq!(config["spec"]["kubelet"]["config"]["maxPods"], pods);
        assert_eq!(config["spec"]["cluster"]["certificateAuthority"], "Q0E=");
        assert_eq!(
            config["spec"]["kubelet"]["flags"],
            json!([
                "--node-labels=example.com/team=platform,kaptain.sh/capacity-type=on-demand,kaptain.sh/nodepool=workers",
                "--register-with-taints=dedicated=ci:NoSchedule,init=:NoExecute"
            ])
        );
    }
    t.status.as_mut().unwrap().security_groups.reverse();
    ni.metadata.name = Some("another".into());
    assert_eq!(
        build(&ni, &t, CapacityType::OnDemand)
            .unwrap()
            .into_keys()
            .collect::<Vec<_>>(),
        keys
    );
    assert!(build(&ni, &t, CapacityType::Spot).is_err());
    ni.spec.requests.insert(
        "cpu".into(),
        k8s_openapi::apimachinery::pkg::api::resource::Quantity("3".into()),
    );
    assert_eq!(build(&ni, &t, CapacityType::OnDemand).unwrap().len(), 1);
    t.metadata.generation = Some(5);
    assert!(ready_status(&ni, &t).is_err());
}

#[test]
fn extra_disks_split_groups_and_snapshot_sizes_stay_unset() {
    let mut t = template();
    let ni = instance();
    let mut extra = t.spec.block_device_mappings[0].clone();
    extra.device_name = "/dev/xvdf".into();
    extra.ebs.volume_size_gib = Some(IntOrString::String("$MEMORY_GIB".into()));
    t.spec.block_device_mappings.push(extra.clone());
    extra.device_name = "/dev/xvdg".into();
    extra.ebs.volume_size_gib = None;
    extra.ebs.snapshot_id = Some("snap-123".into());
    t.spec.block_device_mappings.push(extra);
    let groups = plans(
        &launch_catalog(),
        &ni,
        &t,
        ready_status(&ni, &t).unwrap(),
        &cluster(),
        CapacityType::OnDemand,
    )
    .unwrap();
    assert_eq!(groups.len(), 3);
    let request = groups.into_values().next().unwrap().data.request().unwrap();
    assert_eq!(
        request.block_device_mappings()[2]
            .ebs()
            .unwrap()
            .volume_size(),
        None
    );
}

#[test]
fn user_scripts_are_separate_mime_parts() {
    let render = |script| cluster().user_data(&instance(), CapacityType::Spot, 29, Some(script));
    let data = render("#!/bin/bash\necho test").unwrap();
    let mime = String::from_utf8(STANDARD.decode(data).unwrap()).unwrap();
    assert!(mime.contains("kaptain.sh/capacity-type=spot"));
    assert!(mime.contains("text/x-shellscript\r\n\r\n#!/bin/bash\necho test\r\n--KAPTAIN--"));
    assert!(render("#cloud-config").is_err());
    assert!(render("#!/bin/sh\n--KAPTAIN--").is_err());
}

#[tokio::test]
async fn only_groups_large_enough_for_the_ami_survive() {
    let mut provider = provider();
    let catalog = launch_catalog();
    *provider.instance_types.get_mut() = catalog.clone();
    let cache = &provider.launch_templates;
    assert!(cache.cluster.set(cluster()).is_ok());
    let image = Image::builder()
        .image_id("ami-test")
        .root_device_name(AL2023_KUBELET_DEVICE)
        .block_device_mappings(
            ImageDevice::builder()
                .device_name(AL2023_KUBELET_DEVICE)
                .ebs(EbsBlockDevice::builder().volume_size(42).build())
                .build(),
        )
        .build();
    cache.record_image(&image).await;

    let mut ni = instance();
    let t = template();
    let capacity = CapacityType::OnDemand;
    let status = ready_status(&ni, &t).unwrap();
    // Both groups are cached, but the AMI needs more than the smaller group's 40 GiB.
    for key in plans(&catalog, &ni, &t, status, &cluster(), capacity)
        .unwrap()
        .into_keys()
    {
        cache
            .get_or_create(key, async |token| {
                Ok(TemplateVersion::builder()
                    .launch_template_id(token)
                    .version("1")
                    .build())
            })
            .await
            .unwrap();
    }
    let groups = provider
        .ensure_launch_templates(&ni, &t, capacity)
        .await
        .unwrap();
    assert_eq!(groups.len(), 1);
    let [only] = groups[0].overrides() else {
        panic!("expected one compatible override")
    };
    assert_eq!(only.instance_type().unwrap().as_str(), "m5.xlarge");
    ni.spec.requirements[0].values = vec!["m5.large".into()];
    assert!(matches!(
        provider.ensure_launch_templates(&ni, &t, capacity).await,
        Err(Invalid(_))
    ));
}

#[tokio::test]
async fn concurrent_creates_share_one_version_until_evicted() {
    let provider = provider();
    let templates = &provider.launch_templates;
    let calls = Cell::new(0);
    let mut retry_token = String::new();
    let failed = templates
        .get_or_create([0; 32], async |token| {
            retry_token = token.into();
            Err(Invalid("lost response"))
        })
        .await;
    assert!(failed.is_err());
    let get = || {
        templates.get_or_create([0; 32], async |token| {
            calls.set(calls.get() + 1);
            tokio::task::yield_now().await;
            Ok(TemplateVersion::builder()
                .launch_template_id(token)
                .version("1")
                .build())
        })
    };
    let (first, second) = tokio::try_join!(get(), get()).unwrap();
    assert_eq!(first, second);
    assert_eq!(first.launch_template_id(), Some(retry_token.as_str()));
    assert_eq!(calls.get(), 1);
    provider.invalidate_launch_template(&retry_token).await;
    assert_ne!(get().await.unwrap(), first);
}
