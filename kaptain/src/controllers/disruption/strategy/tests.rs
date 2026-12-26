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

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use http::Method;
use k8s_openapi::api::policy::v1::PodDisruptionBudget;
use kaptain_api::v1alpha1::node_pool::DisruptionReason::{Cheaper, Drifted, Empty};
use kube::ResourceExt;
use serde_json::json;

use super::super::tests::{
    controller, destination, drift_waiting, drifted_worker, planner, pool, ready_pool,
    second_worker, source, workload,
};
use super::super::workload::EvictionLimits;
use super::super::{Activity, VALIDATION_DELAY, active_pools};
use super::*;
use crate::controllers::nomination::NOMINATED_PODS;
use crate::controllers::tests::synced;
use crate::labels::{LABEL_CAPACITY_TYPE, LABEL_INSTANCE_TYPE, LABEL_ZONE};
use crate::providers::aws::test_provider;

#[test]
fn only_active_delete_pools_can_reclaim_empty_nodes() {
    let enabled = |pool: &NodePool| Strategy::active(Empty, pool).is_some();
    let mut pool = pool();
    assert!(enabled(&pool));
    pool.spec.reuse_ttl = "6h".into();
    assert!(!enabled(&pool));
    pool.spec.reuse_ttl = "0s".into();
    pool.spec.coordinated_disruption = true;
    assert!(!enabled(&pool));
    pool.spec.coordinated_disruption = false;
    pool.spec.disruption_rules.clear();
    assert!(!enabled(&pool));
}

#[tokio::test]
async fn planning_a_drifted_source_only_reads_cluster_state() {
    let (ni, node, provider, template) = source();
    let live_template = template.clone();
    let mut c = controller(move |method, path, _| match (method, path) {
        (Method::GET, "/apis/kaptain.sh/v1alpha1/awsnodetemplates/default") => {
            Ok(json!(live_template))
        }
        (Method::GET, "/api/v1/pods") => Ok(json!({"items":[workload()]})),
        (Method::GET, "/apis/policy/v1/poddisruptionbudgets") => Ok(json!({"items":[]})),
        other => panic!("unexpected request {other:?}"),
    });
    c.pools = synced([ready_pool()]);
    c.nodes = synced([node.clone()]);
    c.pods = synced([workload()]);
    let mut waiting = drift_waiting(&ni);
    let pools = [Arc::new(ready_pool())];
    let nodes = [Arc::new(node)];
    let instances = [Arc::new(ni)];
    let pods = [Arc::new(workload())];
    let snapshot = Snapshot::new(&instances, &nodes, &pods);
    let candidates = snapshot
        .select(
            &active_pools(&pools),
            &c.activity,
            &mut waiting,
            Timestamp::now(),
        )
        .take(Drifted);
    let mut planner = planner(&c, provider, Some(template));

    let plans = plan(Drifted, &mut planner, &c, &pools, &snapshot, candidates)
        .await
        .unwrap();
    let [(_, planned)] = plans.as_slice() else {
        panic!("expected one drift plan");
    };
    assert_eq!(planned.reason, Drifted);
    assert_eq!(planned.remove[0].ni.name_any(), "worker");
    assert_eq!(planned.create.len(), 1);
    assert_eq!(
        planned.create[0].annotations()[NOMINATED_PODS],
        "default/api"
    );
}

#[tokio::test]
async fn exhausted_budget_skips_pdb_lookup() {
    let (ni, node) = drifted_worker();
    let mut pool = ready_pool();
    pool.spec.disruption_rules[0].node_budget = 0;
    let mut c = controller(|_, _, _| panic!("no API requests without a slot"));
    c.pools = synced([pool]);
    c.nodes = synced([node]);
    c.pods = synced([workload()]);
    let mut waiting = drift_waiting(&ni);
    c.instances = synced([ni]);
    let mut planner = planner(&c, test_provider(), None);
    c.scan(&mut waiting, &mut planner).await.unwrap();
    assert_eq!(waiting[&Drifted].len(), 1);
}

#[tokio::test]
async fn simulation_excludes_all_sources_and_rejects_partial_placement() {
    let (_, _, provider, template) = source();
    let mut c = controller(|_, _, _| panic!("simulation must not write"));
    c.pools = synced([ready_pool()]);
    c.nodes = synced([destination("node"), destination("other")]);
    let mut simulator = planner(&c, provider, Some(template)).scheduler;
    assert!(
        simulator
            .simulate(&["node"], vec![workload()])
            .await
            .unwrap()
            .is_empty()
    );
    let sources = &["node", "other"];
    let mut second = workload();
    second.metadata.name = Some("api-2".into());
    second.spec.as_mut().unwrap().node_name = Some("other".into());
    let plan = simulator
        .simulate(sources, vec![workload(), second.clone()])
        .await
        .unwrap();
    assert_eq!(plan.len(), 1);
    assert_eq!(
        plan[0].annotations()[NOMINATED_PODS],
        "default/api,default/api-2"
    );
    let mut blocked = second;
    blocked.spec.as_mut().unwrap().node_selector =
        Some([("missing".into(), "label".into())].into());
    assert!(
        simulator
            .simulate(sources, vec![workload(), blocked])
            .await
            .is_none()
    );
}

#[tokio::test]
async fn draining_pods_take_capacity_before_the_next_rotation() {
    let mut c = controller(|_, _, _| panic!("simulation must not write"));
    c.nodes = synced([destination("other")]);
    c.pods = synced([workload()]);
    let mut simulator = planner(&c, test_provider(), None).scheduler;
    let mut next = workload();
    next.metadata.name = Some("next".into());
    next.spec.as_mut().unwrap().node_name = Some("second".into());
    next.spec.as_mut().unwrap().containers[0].resources =
        Some(serde_json::from_value(json!({"requests":{"cpu":"2"}})).unwrap());
    assert!(
        simulator
            .simulate(&["second"], vec![next.clone()])
            .await
            .unwrap()
            .is_empty()
    );
    c.activity.retire("node");
    assert!(simulator.simulate(&["second"], vec![next]).await.is_none());
}

fn pdb_with_allowance(allowed: i32) -> PodDisruptionBudget {
    serde_json::from_value(json!({
        "metadata":{"namespace":"default","generation":1},
        "spec":{"selector":{"matchLabels":{"app":"api"}}},
        "status":{"observedGeneration":1, "disruptionsAllowed":allowed, "currentHealthy":2,
            "desiredHealthy":1, "expectedPods":2}
    }))
    .unwrap()
}

#[test]
fn eviction_requires_one_available_slot_and_a_single_current_budget() {
    let pod = workload();
    let mut pdb = pdb_with_allowance(1);
    assert!(EvictionLimits::new(vec![pdb.clone()]).allows(&pod));
    assert!(!EvictionLimits::new(vec![pdb.clone(), pdb_with_allowance(1)]).allows(&pod));
    pdb.metadata.generation = Some(2);
    assert!(!EvictionLimits::new(vec![pdb]).allows(&pod));
}

#[test]
fn always_allow_only_exempts_explicitly_unready_pods() {
    let mut pod = workload();
    let mut pdb = pdb_with_allowance(0);
    pdb.spec.as_mut().unwrap().unhealthy_pod_eviction_policy = Some("AlwaysAllow".into());
    let limits = EvictionLimits::new(vec![pdb]);
    assert!(!limits.allows(&pod));
    pod.status = Some(
        serde_json::from_value(json!({
            "phase":"Running", "conditions":[{"type":"Ready","status":"False"}]
        }))
        .unwrap(),
    );
    assert!(limits.allows(&pod));
    assert!(!EvictionLimits::new(vec![pdb_with_allowance(0)]).allows(&pod));
}

#[test]
fn candidate_filter_allows_sequential_eviction_but_skips_blocked_nodes() {
    let (ni, node) = drifted_worker();
    let mut waiting = drift_waiting(&ni);
    let instances = [Arc::new(ni)];
    let nodes = [Arc::new(node)];
    let mut second = workload();
    second.metadata.name = Some("api-2".into());
    let pods = [Arc::new(workload()), Arc::new(second)];
    let snapshot = Snapshot::new(&instances, &nodes, &pods);
    let pools = [Arc::new(ready_pool())];
    let mut candidates = snapshot
        .select(
            &active_pools(&pools),
            &Activity::default(),
            &mut waiting,
            Timestamp::now(),
        )
        .take(Drifted)
        .remove("workers")
        .unwrap()
        .into_iter()
        .map(|c| (pools[0].as_ref(), c))
        .collect();
    EvictionLimits::new(vec![pdb_with_allowance(1)]).filter_candidates(&mut candidates, &pods);
    assert_eq!(candidates.len(), 1);
    EvictionLimits::new(vec![pdb_with_allowance(0)]).filter_candidates(&mut candidates, &pods);
    assert!(candidates.is_empty());
}

#[tokio::test]
async fn cheaper_strategy_skips_optimal_nodes_and_plans_after_consolidate_after() {
    let (mut first, node, mut provider, template) = source();
    provider.set_test_on_demand_prices(&[("m5.large", 80_000), ("m5.xlarge", 200_000)]);
    let label_offering = |ni: &mut NodeInstance, machine: &str| {
        ni.labels_mut().extend([
            (LABEL_INSTANCE_TYPE.into(), machine.into()),
            (LABEL_ZONE.into(), "us-east-1a".into()),
            (LABEL_CAPACITY_TYPE.into(), "on-demand".into()),
        ]);
    };
    label_offering(&mut first, "m5.large");
    let (mut second, other) = second_worker(first.clone(), node.clone());
    label_offering(&mut second, "m5.xlarge");

    let mut cheaper_pool = ready_pool();
    cheaper_pool.spec.disruption_rules[0].reasons = vec![Cheaper.into()];
    assert!(Strategy::active(Cheaper, &cheaper_pool).is_some());
    assert!(Strategy::active(Cheaper, &pool()).is_none());

    let mut second_pod = workload();
    second_pod.metadata.name = Some("api-2".into());
    second_pod.spec.as_mut().unwrap().node_name = Some("node-b".into());
    let live_template = template.clone();
    let p1 = workload();
    let p2 = second_pod.clone();
    let pod_calls = AtomicUsize::new(0);
    let mut c = controller(move |method, path, _| match (method, path) {
        (Method::GET, "/apis/kaptain.sh/v1alpha1/awsnodetemplates/default") => {
            Ok(json!(live_template))
        }
        (Method::GET, "/api/v1/pods") => {
            let pod = if pod_calls.fetch_add(1, Ordering::Relaxed) == 0 {
                &p1
            } else {
                &p2
            };
            Ok(json!({"items": [pod]}))
        }
        (Method::GET, "/apis/policy/v1/poddisruptionbudgets") => Ok(json!({"items": []})),
        other => panic!("unexpected request {other:?}"),
    });
    c.pools = synced([cheaper_pool.clone()]);
    c.nodes = synced([node.clone(), other.clone()]);
    c.pods = synced([workload(), second_pod.clone()]);
    c.instances = synced([first.clone(), second.clone()]);

    let pools = [Arc::new(cheaper_pool)];
    let nodes = [Arc::new(node), Arc::new(other)];
    let instances = [Arc::new(first.clone()), Arc::new(second.clone())];
    let pods = [Arc::new(workload()), Arc::new(second_pod)];
    let snapshot = Snapshot::new(&instances, &nodes, &pods);
    let since = Timestamp::now() - VALIDATION_DELAY;
    let mut waiting = HashMap::from([(
        Cheaper,
        HashMap::from([
            (first.uid().unwrap(), since),
            (second.uid().unwrap(), since),
        ]),
    )]);
    let candidates = snapshot
        .select(
            &active_pools(&pools),
            &c.activity,
            &mut waiting,
            Timestamp::now(),
        )
        .take(Cheaper);
    assert_eq!(candidates["workers"].len(), 2);

    let mut planner = planner(&c, provider, Some(template));
    let plans = plan(Cheaper, &mut planner, &c, &pools, &snapshot, candidates)
        .await
        .unwrap();
    let [(_, planned)] = plans.as_slice() else {
        panic!("expected one cheaper plan");
    };
    assert_eq!(planned.reason, Cheaper);
    assert_eq!(planned.remove[0].ni.name_any(), "worker-b");
    assert_eq!(planned.create.len(), 1);
    assert_eq!(
        planned.create[0].annotations()[NOMINATED_PODS],
        "default/api-2"
    );
}
