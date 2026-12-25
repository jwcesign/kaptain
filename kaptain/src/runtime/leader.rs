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

//! Run work only while this process holds the leader Lease.

use std::io;
use std::time::Duration;

use k8s_openapi::api::coordination::v1::{Lease, LeaseSpec};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::MicroTime;
use k8s_openapi::jiff::Timestamp;
use kube::api::PostParams;
use kube::{Api, Client};
use tokio::time::{Instant, sleep, timeout, timeout_at};

use super::{ErrorPolicy, shutdown_signal};
use crate::LeaderElectionConfig;

pub(crate) struct LeaderElection {
    api: Api<Lease>,
    lease_name: String,
    identity: String,
    lease_seconds: i32,
    renew_deadline: Duration,
    retry_period: Duration,
    /// Another holder's record and when this process first saw it.
    observed: Option<(LeaseSpec, Instant)>,
}

impl LeaderElection {
    /// Use a Lease in the client's default namespace, which is the Pod namespace in a cluster.
    pub(crate) fn new(client: Client, config: LeaderElectionConfig) -> io::Result<Self> {
        let lease_seconds = Duration::from(config.lease_duration).as_secs();
        let suffix = getrandom::u64().map_err(io::Error::other)?;
        Ok(Self {
            api: Api::default_namespaced(client),
            lease_name: config.lease_name,
            identity: format!("{}_{suffix:016x}", config.identity_prefix),
            lease_seconds: i32::try_from(lease_seconds).map_err(io::Error::other)?,
            renew_deadline: config.renew_deadline.into(),
            retry_period: config.retry_period.into(),
            observed: None,
        })
    }

    /// Start `work` once elected. Drop it immediately if the Lease is lost.
    pub(crate) async fn run(self, work: impl Future<Output = io::Result<()>>) -> io::Result<()> {
        self.run_with_shutdown(shutdown_signal(), work).await
    }

    // `work` handles shutdown after the election. `shutdown` only covers the wait before it.
    async fn run_with_shutdown(
        mut self,
        shutdown: impl Future<Output = io::Result<()>>,
        work: impl Future<Output = io::Result<()>>,
    ) -> io::Result<()> {
        let acquired = tokio::select! {
            biased;
            result = shutdown => return result,
            acquired = self.acquire() => acquired,
        };
        tracing::info!(identity = self.identity, "Became leader");
        let result = tokio::select! {
            biased;
            error = self.keep(acquired) => return Err(error),
            result = work => result,
        };
        self.release().await;
        result
    }

    /// Leave time for another attempt before the deadline.
    fn request_timeout(&self) -> Duration {
        self.renew_deadline / 2
    }

    async fn acquire(&mut self) -> Instant {
        loop {
            let started = Instant::now();
            if self.attempt().await == Some(true) {
                return started;
            }
            sleep(self.retry_period).await;
        }
    }

    /// Renew until the Lease is lost. Measure from before each request to stay conservative.
    async fn keep(&mut self, mut renewed: Instant) -> io::Error {
        loop {
            let deadline = renewed + self.renew_deadline;
            let renewal = async {
                sleep(self.retry_period).await;
                let started = Instant::now();
                (self.attempt().await, started)
            };
            match timeout_at(deadline, renewal).await {
                Ok((Some(true), started)) => renewed = started,
                Ok((Some(false), _)) => {
                    return io::Error::other("lost leadership: another process took the Lease");
                }
                Ok((None, _)) => {}
                Err(_) => {
                    return io::Error::other("lost leadership: could not renew the Lease in time");
                }
            }
        }
    }

    /// Return whether this process holds the Lease, or `None` if the request failed.
    async fn attempt(&mut self) -> Option<bool> {
        match timeout(self.request_timeout(), self.hold()).await {
            Ok(Ok(held)) => return Some(held),
            // Another write won the race. The next attempt reads its result.
            Ok(Err(error)) if error.is_conflict() => {}
            Ok(Err(error)) => tracing::warn!(%error, "Could not update the leader Lease"),
            Err(_) => tracing::warn!("Leader Lease request timed out"),
        }
        None
    }

    async fn hold(&mut self) -> Result<bool, kube::Error> {
        let mut lease = self
            .api
            .get_opt(&self.lease_name)
            .await?
            .unwrap_or_default();
        lease.metadata.name = Some(self.lease_name.clone());
        let spec = lease.spec.get_or_insert_default();
        let now = MicroTime(Timestamp::now());
        if !self.is_holder(spec) {
            if !self.is_available(spec) {
                return Ok(false);
            }
            spec.holder_identity = Some(self.identity.clone());
            spec.acquire_time = Some(now.clone());
            spec.lease_transitions = Some(spec.lease_transitions.map_or(0, |n| n + 1));
        }
        spec.lease_duration_seconds = Some(self.lease_seconds);
        spec.renew_time = Some(now);
        let params = PostParams::default();
        // The resourceVersion from the read rejects this write if anyone else wrote first.
        if lease.metadata.resource_version.is_some() {
            self.api.replace(&self.lease_name, &params, &lease).await?;
        } else {
            self.api.create(&params, &lease).await?;
        }
        Ok(true)
    }

    fn is_holder(&self, spec: &LeaseSpec) -> bool {
        spec.holder_identity.as_ref() == Some(&self.identity)
    }

    /// Time how long the record stays unchanged. Its timestamps come from another machine's clock.
    fn is_available(&mut self, spec: &LeaseSpec) -> bool {
        let Some(holder) = spec.holder_identity.as_deref().filter(|h| !h.is_empty()) else {
            return true;
        };
        if let Some((last, since)) = &self.observed
            && last == spec
        {
            let seconds = spec.lease_duration_seconds.unwrap_or(self.lease_seconds);
            return since.elapsed() > Duration::from_secs(seconds.max(0).unsigned_abs().into());
        }
        let last = self.observed.replace((spec.clone(), Instant::now()));
        if last.is_none_or(|(last, _)| last.holder_identity != spec.holder_identity) {
            tracing::info!(holder, "Waiting for the current leader");
        }
        false
    }

    /// Let a standby take over without waiting for the Lease to expire.
    async fn release(&self) {
        let release = async {
            let mut lease = self.api.get(&self.lease_name).await?;
            if let Some(spec) = lease.spec.as_mut().filter(|spec| self.is_holder(spec)) {
                spec.holder_identity = None;
                let params = PostParams::default();
                self.api.replace(&self.lease_name, &params, &lease).await?;
            }
            Ok::<_, kube::Error>(())
        };
        match timeout(self.request_timeout(), release).await {
            Ok(Ok(())) => tracing::info!("Released the leader Lease"),
            Ok(Err(error)) => tracing::warn!(%error, "Could not release the leader Lease"),
            Err(_) => tracing::warn!("Releasing the leader Lease timed out"),
        }
    }
}

#[cfg(test)]
mod tests;
