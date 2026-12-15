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

use k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition;
use kube::core::Status;

use super::*;

const KIND: &str = "AWSNodeTemplate";

fn pool() -> NodePool {
    let mut pool: NodePool =
        serde_saphyr::from_str(include_str!("../../../../config/samples/nodepool.yaml")).unwrap();
    pool.metadata.generation = Some(3);
    pool
}

fn template(ready: Option<(&str, i64)>) -> NodeTemplate {
    let mut template: NodeTemplate = serde_saphyr::from_str(include_str!(
        "../../../../config/samples/awsnodetemplate.yaml"
    ))
    .unwrap();
    template.metadata.generation = Some(5);
    if let Some((state, generation)) = ready {
        set_condition(
            &mut template.status.get_or_insert_default().conditions,
            READY,
            state,
            RESOLVED,
            String::new(),
            generation,
            &Time(k8s_openapi::jiff::Timestamp::now()),
        );
    }
    template
}

async fn found() -> kube::Result<Option<NodeTemplate>> {
    Ok(Some(template(Some((STATUS_TRUE, 5)))))
}

fn condition<'a>(status: &'a ResourceStatus, kind: &str) -> &'a Condition {
    status
        .conditions
        .iter()
        .find(|c| c.type_ == kind)
        .unwrap_or_else(|| panic!("missing condition {kind}"))
}

#[tokio::test]
async fn ready_uses_the_pool_generation_and_skips_unchanged_status() {
    let mut pool = pool();
    let (status, action) = resolve_template(&pool, KIND, found()).await;
    assert_eq!(action, Action::requeue(REFRESH_INTERVAL));
    assert_eq!(status.observed_generation, Some(3));
    assert_eq!(status.conditions.len(), 2);
    for kind in [TEMPLATE_REF_RESOLVED, READY] {
        let current = condition(&status, kind);
        assert_eq!(current.status, STATUS_TRUE);
        assert_eq!(current.observed_generation, Some(3));
    }

    pool.status = Some(status.clone());
    let (unchanged, _) = resolve_template(&pool, KIND, found()).await;
    assert_eq!(unchanged, status);
}

#[tokio::test]
async fn a_resolved_template_must_report_current_readiness() {
    let mut pool = pool();
    let (ready, _) = resolve_template(&pool, KIND, found()).await;
    pool.status = Some(ready);
    for (reported, expected) in [
        (None, STATUS_UNKNOWN),
        (Some((STATUS_TRUE, 4)), STATUS_UNKNOWN),
        (Some((STATUS_UNKNOWN, 5)), STATUS_UNKNOWN),
        (Some((STATUS_FALSE, 5)), STATUS_FALSE),
    ] {
        let lookup = async { Ok(Some(template(reported))) };
        let (status, action) = resolve_template(&pool, KIND, lookup).await;
        assert_eq!(action, Action::requeue(RETRY_INTERVAL));
        assert_eq!(
            condition(&status, TEMPLATE_REF_RESOLVED).status,
            STATUS_TRUE
        );
        assert_eq!(condition(&status, READY).status, expected);
    }
}

#[tokio::test]
async fn unsupported_kind_waits_for_a_spec_change_without_reading_a_template() {
    let mut pool = pool();
    pool.spec.template_ref.kind = "OtherTemplate".into();
    let (status, action) = resolve_template(&pool, KIND, async {
        panic!("unexpected template lookup");
    })
    .await;
    assert_eq!(action, Action::await_change());
    let reference = condition(&status, TEMPLATE_REF_RESOLVED);
    assert_eq!(reference.status, STATUS_FALSE);
    assert_eq!(reference.reason, UNSUPPORTED_KIND);
    assert_eq!(condition(&status, READY).status, STATUS_FALSE);
}

#[tokio::test]
async fn missing_and_deleting_templates_retry_until_replaced() {
    let mut pool = pool();
    let (missing, action) = resolve_template(&pool, KIND, async { Ok(None) }).await;
    assert_eq!(action, Action::requeue(RETRY_INTERVAL));
    let reference = condition(&missing, TEMPLATE_REF_RESOLVED);
    assert_eq!(reference.status, STATUS_FALSE);
    assert_eq!(reference.reason, TEMPLATE_NOT_FOUND);
    assert_eq!(condition(&missing, READY).status, STATUS_FALSE);
    let transition_time = reference.last_transition_time.clone();

    let mut deleting = template(Some((STATUS_TRUE, 5)));
    deleting.metadata.deletion_timestamp = Some(Time(k8s_openapi::jiff::Timestamp::now()));
    pool.status = Some(missing);
    let (status, action) = resolve_template(&pool, KIND, async { Ok(Some(deleting)) }).await;
    assert_eq!(action, Action::requeue(RETRY_INTERVAL));
    let deleting_ref = condition(&status, TEMPLATE_REF_RESOLVED);
    assert_eq!(deleting_ref.reason, TEMPLATE_DELETING);
    assert_eq!(deleting_ref.status, STATUS_FALSE);
    assert_eq!(deleting_ref.last_transition_time, transition_time);
    assert_eq!(condition(&status, READY).status, STATUS_FALSE);

    pool.status = Some(status);
    let (recovered, _) = resolve_template(&pool, KIND, found()).await;
    assert_eq!(condition(&recovered, READY).status, STATUS_TRUE);
    assert_eq!(
        condition(&recovered, TEMPLATE_REF_RESOLVED).status,
        STATUS_TRUE
    );
}

#[tokio::test]
async fn failed_lookup_replaces_stale_success_and_preserves_other_conditions() {
    let mut pool = pool();
    let (mut status, _) = resolve_template(&pool, KIND, found()).await;
    let mut other = condition(&status, TEMPLATE_REF_RESOLVED).clone();
    other.type_ = "OtherCondition".into();
    status.conditions.insert(0, other.clone());
    pool.status = Some(status);
    pool.metadata.generation = Some(4);
    let (status, action) = resolve_template(&pool, KIND, async {
        Err(kube::Error::Api(
            Status::failure("unavailable", "ServiceUnavailable").boxed(),
        ))
    })
    .await;

    assert_eq!(action, Action::requeue(RETRY_INTERVAL));
    assert_eq!(status.observed_generation, Some(4));
    assert_eq!(status.conditions.len(), 3);
    let reference = condition(&status, TEMPLATE_REF_RESOLVED);
    assert_eq!(reference.observed_generation, Some(4));
    assert_eq!(reference.status, STATUS_UNKNOWN);
    assert_eq!(reference.reason, RESOLUTION_FAILED);
    assert_eq!(condition(&status, READY).status, STATUS_UNKNOWN);
    assert_eq!(condition(&status, &other.type_), &other);
}
