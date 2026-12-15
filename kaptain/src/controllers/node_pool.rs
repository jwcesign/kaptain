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

//! Resolve NodePool template references and track current template readiness.

use std::sync::Arc;

use futures_util::StreamExt;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
use kaptain_api::v1alpha1::{NodePool, common::ResourceStatus};
use kube::api::PostParams;
use kube::core::{ApiResource, NotUsed, Object};
use kube::runtime::controller::{Action, Config as ControllerConfig};
use kube::runtime::reflector::ObjectRef;
use kube::runtime::{Controller, watcher};
use kube::{Api, Client, ResourceExt};

use super::conditions::{
    DEPENDENCIES_NOT_READY, DEPENDENCIES_UNKNOWN, READY, RESOLUTION_FAILED, RESOLVED, STATUS_FALSE,
    STATUS_TRUE, STATUS_UNKNOWN, TEMPLATE_DELETING, TEMPLATE_NOT_FOUND, TEMPLATE_REF_RESOLVED,
    UNSUPPORTED_KIND, set_condition,
};
use super::defaults::{
    CONFLICT_RETRY_INTERVAL, DEFAULT_MAX_CONCURRENT_RECONCILES, REFRESH_INTERVAL, RETRY_INTERVAL,
};

// Read only the metadata and conditions shared by all provider templates.
type NodeTemplate = Object<NotUsed, ResourceStatus>;

struct Context {
    pools: Api<NodePool>,
    templates: Api<NodeTemplate>,
    template_kind: String,
}

pub(crate) async fn run(client: Client, template: ApiResource) {
    let pools = Api::all(client.clone());
    let controller = Controller::<NodePool>::new(pools.clone(), watcher::Config::default());
    let store = controller.store();
    let kind = template.kind.clone();
    let context = Arc::new(Context {
        pools,
        templates: Api::all_with(client, &template),
        template_kind: kind.clone(),
    });
    controller
        .with_config(ControllerConfig::default().concurrency(DEFAULT_MAX_CONCURRENT_RECONCILES))
        .watches_with(
            context.templates.clone(),
            template,
            watcher::Config::default(),
            move |template| {
                let name = template.name_any();
                store
                    .state_filter(|pool| {
                        let reference = &pool.spec.template_ref;
                        reference.kind == kind && reference.name == name
                    })
                    .into_iter()
                    .map(|pool| ObjectRef::from_obj(pool.as_ref()))
            },
        )
        .shutdown_on_signal()
        .run(reconcile, error_policy, context)
        .for_each(|result| async move {
            if let Err(error) = result {
                tracing::warn!(%error, "NodePool reconciliation failed");
            }
        })
        .await;
}

async fn reconcile(pool: Arc<NodePool>, context: Arc<Context>) -> Result<Action, kube::Error> {
    if pool.metadata.deletion_timestamp.is_some() {
        return Ok(Action::await_change());
    }
    let lookup = context.templates.get_opt(&pool.spec.template_ref.name);
    let (status, action) = resolve_template(&pool, &context.template_kind, lookup).await;
    if pool.status.as_ref() != Some(&status) {
        let mut updated = (*pool).clone();
        updated.status = Some(status);
        context
            .pools
            .replace_status(&pool.name_any(), &PostParams::default(), &updated)
            .await?;
    }
    Ok(action)
}

fn error_policy(_: Arc<NodePool>, error: &kube::Error, _: Arc<Context>) -> Action {
    match error {
        kube::Error::Api(status) if status.is_not_found() => Action::await_change(),
        kube::Error::Api(status) if status.is_conflict() => {
            Action::requeue(CONFLICT_RETRY_INTERVAL)
        }
        _ => Action::requeue(RETRY_INTERVAL),
    }
}

async fn resolve_template(
    pool: &NodePool,
    template_kind: &str,
    lookup: impl Future<Output = kube::Result<Option<NodeTemplate>>>,
) -> (ResourceStatus, Action) {
    let reference = &pool.spec.template_ref;
    let name = &reference.name;
    let supported = reference.kind == template_kind;
    let mut readiness = None;
    let (ref_status, ref_reason, ref_message) = if !supported {
        (
            STATUS_FALSE,
            UNSUPPORTED_KIND,
            format!("Expected {template_kind}, got {}", reference.kind),
        )
    } else {
        match lookup.await {
            Ok(Some(template)) if template.metadata.deletion_timestamp.is_some() => (
                STATUS_FALSE,
                TEMPLATE_DELETING,
                format!("{template_kind} {name} is being deleted"),
            ),
            Ok(Some(template)) => {
                readiness = Some(template_readiness(&template, template_kind, name));
                (STATUS_TRUE, RESOLVED, String::new())
            }
            Ok(None) => (
                STATUS_FALSE,
                TEMPLATE_NOT_FOUND,
                format!("{template_kind} {name} not found"),
            ),
            Err(error) => {
                tracing::warn!(pool = %pool.name_any(), template = %name, %error, "Template lookup failed");
                (
                    STATUS_UNKNOWN,
                    RESOLUTION_FAILED,
                    format!("Failed to read {template_kind} {name}"),
                )
            }
        }
    };
    let generation = pool.metadata.generation.unwrap_or_default();
    let now = Time(k8s_openapi::jiff::Timestamp::now());
    let mut status = pool.status.clone().unwrap_or_default();
    status.observed_generation = Some(generation);
    set_condition(
        &mut status.conditions,
        TEMPLATE_REF_RESOLVED,
        ref_status,
        ref_reason,
        ref_message.clone(),
        generation,
        &now,
    );
    let (ready_status, ready_reason, ready_message) =
        readiness.unwrap_or((ref_status, ref_reason, ref_message));
    set_condition(
        &mut status.conditions,
        READY,
        ready_status,
        ready_reason,
        ready_message,
        generation,
        &now,
    );
    let action = if !supported {
        Action::await_change()
    } else if ready_status == STATUS_TRUE {
        Action::requeue(REFRESH_INTERVAL)
    } else {
        Action::requeue(RETRY_INTERVAL)
    };
    (status, action)
}

fn template_readiness(
    template: &NodeTemplate,
    kind: &str,
    name: &str,
) -> (&'static str, &'static str, String) {
    let ready = template.status.as_ref().and_then(|status| {
        let generation = template.metadata.generation?;
        status.conditions.iter().find(|condition| {
            condition.type_ == READY && condition.observed_generation == Some(generation)
        })
    });
    match ready.map(|condition| condition.status.as_str()) {
        Some(STATUS_TRUE) => (STATUS_TRUE, RESOLVED, String::new()),
        Some(STATUS_FALSE) => (
            STATUS_FALSE,
            DEPENDENCIES_NOT_READY,
            format!("{kind} {name} is not ready"),
        ),
        _ => (
            STATUS_UNKNOWN,
            DEPENDENCIES_UNKNOWN,
            format!("Waiting for {kind} {name} to report readiness for its current generation"),
        ),
    }
}

#[cfg(test)]
mod tests;
