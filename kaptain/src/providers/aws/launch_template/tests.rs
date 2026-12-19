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

use aws_sdk_eks::types::{Certificate, Cluster as EKSCluster, KubernetesNetworkConfigResponse};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use serde_json::json;

use super::super::instance_type::tests::launch_catalog;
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
        let data = plan.data;
        let disk = &data.disks[0].ebs;
        let names: Vec<_> = plan
            .overrides
            .iter()
            .map(|o| {
                assert_eq!(o.subnet_id(), Some("subnet-a"));
                o.instance_type().unwrap().as_str()
            })
            .collect();
        let mime = String::from_utf8(STANDARD.decode(data.user_data).unwrap()).unwrap();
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
        assert_eq!(disk.volume_size_gib, Some(IntOrString::Int(size)));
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
    let data = groups.into_values().next().unwrap().data;
    assert_eq!(data.disks[2].ebs.volume_size_gib, None);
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
