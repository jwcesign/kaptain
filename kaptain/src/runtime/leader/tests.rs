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

use std::convert::Infallible;
use std::future::pending;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http::{Method, Request, Response, StatusCode};
use k8s_openapi::api::coordination::v1::{Lease, LeaseSpec};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::MicroTime;
use k8s_openapi::jiff::Timestamp;
use kube::Client;
use kube::client::Body;
use serde_json::json;
use tokio::time::{Instant, sleep};

use super::{LeaderElection, LeaderElectionConfig};

/// Store one Lease and reject stale writes like the API server.
#[derive(Clone, Default)]
struct Server(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    lease: Option<Lease>,
    version: u64,
    down: bool,
}

impl Server {
    fn held_by(holder: &str) -> Self {
        let server = Self::default();
        server.renew(holder);
        server
    }

    fn renew(&self, holder: &str) {
        let state = &mut *self.0.lock().unwrap();
        let mut lease = Lease {
            spec: Some(LeaseSpec {
                holder_identity: Some(holder.into()),
                lease_duration_seconds: Some(15),
                // A holder with a slow clock always looks expired by its own timestamp.
                renew_time: Some(MicroTime(
                    Timestamp::from_second(state.version as i64).unwrap(),
                )),
                ..Default::default()
            }),
            ..Default::default()
        };
        state.store(&mut lease);
    }

    fn holder(&self) -> Option<String> {
        let state = self.0.lock().unwrap();
        state.lease.as_ref()?.spec.as_ref()?.holder_identity.clone()
    }

    fn candidate(&self, config: &str) -> LeaderElection {
        let state = self.0.clone();
        let service = tower::service_fn(move |request: Request<Body>| {
            let state = state.clone();
            async move {
                let (parts, body) = request.into_parts();
                let body = body.collect_bytes().await.unwrap();
                if state.lock().unwrap().down {
                    return pending().await;
                }
                Ok::<_, Infallible>(state.lock().unwrap().respond(&parts.method, &body))
            }
        });
        let config: LeaderElectionConfig = serde_saphyr::from_str(config).unwrap();
        LeaderElection::new(Client::new(service, "kaptain-system"), config).unwrap()
    }
}

impl State {
    fn store(&mut self, lease: &mut Lease) {
        self.version += 1;
        lease.metadata.resource_version = Some(self.version.to_string());
        self.lease = Some(lease.clone());
    }

    fn respond(&mut self, method: &Method, body: &[u8]) -> Response<Body> {
        let current = self.lease.as_ref();
        let version = current.and_then(|l| l.metadata.resource_version.clone());
        if method == Method::GET {
            return match current {
                Some(lease) => reply(StatusCode::OK, lease),
                None => failure(StatusCode::NOT_FOUND, "NotFound"),
            };
        }
        let mut lease: Lease = serde_json::from_slice(body).unwrap();
        if lease.metadata.resource_version != version {
            return failure(StatusCode::CONFLICT, "Conflict");
        }
        self.store(&mut lease);
        reply(StatusCode::OK, &lease)
    }
}

fn reply(status: StatusCode, body: &impl serde::Serialize) -> Response<Body> {
    Response::builder()
        .status(status)
        .body(Body::from(serde_json::to_vec(body).unwrap()))
        .unwrap()
}

fn failure(status: StatusCode, reason: &str) -> Response<Body> {
    let body = json!({
        "kind": "Status", "apiVersion": "v1", "metadata": {}, "status": "Failure",
        "message": reason, "reason": reason, "code": status.as_u16(),
    });
    reply(status, &body)
}

#[tokio::test(start_paused = true)]
async fn one_candidate_works_at_a_time_and_hands_over_on_exit() {
    let server = Server::default();
    let active = AtomicBool::new(false);
    let start = Instant::now();
    let run = || {
        let candidate = server.candidate("{leaseName: custom-lease, identityPrefix: custom}");
        let identity = candidate.identity.clone();
        assert!(identity.starts_with("custom_"), "{identity}");
        let (server, active) = (&server, &active);
        candidate.run_with_shutdown(pending(), async move {
            assert!(!active.swap(true, Ordering::Relaxed), "two leaders at once");
            // Outlive several Lease durations so the leader has to renew.
            for _ in 0..60 {
                assert_eq!(server.holder().as_ref(), Some(&identity));
                sleep(Duration::from_secs(1)).await;
            }
            active.store(false, Ordering::Relaxed);
            Ok(())
        })
    };
    let (first, second) = tokio::join!(run(), run());
    first.unwrap();
    second.unwrap();
    assert_eq!(server.holder(), None);
    let lease = server.0.lock().unwrap().lease.take().unwrap();
    assert_eq!(lease.metadata.name.as_deref(), Some("custom-lease"));
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(125),
        "slow handover: {elapsed:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn standby_waits_until_the_holder_stops_renewing() {
    let server = Server::held_by("other");
    let start = Instant::now();
    let mut standby = server.candidate("{}");
    let ((), acquired) = tokio::join!(
        async {
            for _ in 0..10 {
                sleep(Duration::from_secs(10)).await;
                server.renew("other");
            }
        },
        standby.acquire()
    );
    let waited = acquired - start;
    assert!(
        waited > Duration::from_secs(115),
        "took over after {waited:?}"
    );
    assert!(
        waited < Duration::from_secs(120),
        "took over after {waited:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn work_stops_at_the_configured_deadline_when_renewals_fail() {
    let server = Server::default();
    let start = Instant::now();
    server
        .candidate("{leaseDuration: 1m, renewDeadline: 40s, retryPeriod: 5s}")
        .run_with_shutdown(pending(), async {
            sleep(Duration::from_secs(62)).await;
            server.0.lock().unwrap().down = true;
            pending().await
        })
        .await
        .unwrap_err();
    // The last renewal was at 60s.
    assert_eq!(start.elapsed(), Duration::from_secs(100));
    let lease = server.0.lock().unwrap().lease.take().unwrap();
    assert_eq!(lease.spec.unwrap().lease_duration_seconds, Some(60));
}

#[tokio::test(start_paused = true)]
async fn work_stops_when_another_process_takes_the_lease() {
    let server = Server::default();
    let start = Instant::now();
    server
        .candidate("{}")
        .run_with_shutdown(pending(), async {
            server.renew("other");
            pending().await
        })
        .await
        .unwrap_err();
    // The first renewal attempt sees the new holder.
    assert_eq!(start.elapsed(), Duration::from_secs(2));
    assert_eq!(server.holder().as_deref(), Some("other"));
}

#[tokio::test(start_paused = true)]
async fn standby_exits_on_shutdown_without_starting_work() {
    let server = Server::held_by("other");
    let shutdown = async {
        sleep(Duration::from_secs(5)).await;
        Ok(())
    };
    let work = async { Err(io::Error::other("a standby started work")) };
    server
        .candidate("{}")
        .run_with_shutdown(shutdown, work)
        .await
        .unwrap();
    assert_eq!(server.holder().as_deref(), Some("other"));
}
