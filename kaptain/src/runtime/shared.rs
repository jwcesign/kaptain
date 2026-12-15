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

//! Track the validity of a shared reflector snapshot across watch failures and relists.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{Stream, StreamExt, stream};
use http::StatusCode;
use kube::Resource;
use kube::runtime::reflector::{ObjectRef, Store};
use kube::runtime::watcher::{self, Event};
use tokio::sync::watch;
use tokio::time::timeout;

use super::RETRY_INTERVAL;

#[derive(Clone)]
pub(crate) struct SharedStore<K: Resource<DynamicType = ()> + 'static> {
    store: Store<K>,
    healthy: watch::Receiver<bool>,
}

impl<K: Resource<DynamicType = ()> + Clone + 'static> SharedStore<K> {
    /// Observe events after the reflector has updated the store. Initial readiness
    /// is handled by wait_until_ready, so the first list needs no extra resync.
    pub(crate) fn track(store: Store<K>) -> (Self, impl FnMut(&watcher::Result<Event<K>>)) {
        let (health, healthy) = watch::channel(true);
        let mut initialized = false;
        let observe = move |event: &watcher::Result<Event<K>>| {
            let available = match event {
                Err(_) => false,
                Ok(Event::InitDone) if initialized => {
                    // No delete event is delivered for objects missing from a new list.
                    health.send_replace(true);
                    return;
                }
                Ok(Event::InitDone) => {
                    initialized = true;
                    true
                }
                Ok(Event::Apply(_) | Event::Delete(_)) => true,
                Ok(Event::Init | Event::InitApply(_)) => return,
            };
            if *health.borrow() != available {
                health.send_replace(available);
            }
        };
        (Self { store, healthy }, observe)
    }

    /// Only a synchronized snapshot can distinguish a missing object from a failed lookup.
    pub(crate) async fn get(&self, key: &ObjectRef<K>) -> Result<Option<Arc<K>>, CacheUnavailable> {
        if !matches!(
            timeout(RETRY_INTERVAL, self.store.wait_until_ready()).await,
            Ok(Ok(()))
        ) || !*self.healthy.borrow()
        {
            return Err(CacheUnavailable);
        }
        Ok(self.store.get(key))
    }

    /// Notify dependents on watch failure, recovery, or completion of a relist.
    pub(crate) fn resyncs(&self) -> impl Stream<Item = ()> + use<K> {
        stream::unfold(self.healthy.clone(), |mut health| async move {
            health.changed().await.ok()?;
            Some(((), health))
        })
    }
}

#[derive(Debug)]
pub(crate) struct CacheUnavailable;

/// kube-rs resumes from the last resource version. A quiet reconnect emits no
/// event, so force a fresh list if recovery cannot be confirmed within one retry.
pub(super) fn recovering_watch<K, S>(
    mut start: impl FnMut() -> S,
    recovery_timeout: Duration,
) -> impl Stream<Item = watcher::Result<Event<K>>>
where
    S: Stream<Item = watcher::Result<Event<K>>>,
{
    stream::unfold(
        (Box::pin(start()), start, false),
        move |(mut watch, mut start, failed)| async move {
            let event = if failed {
                match timeout(recovery_timeout, watch.next()).await {
                    Ok(event) => event,
                    Err(_) => {
                        watch = Box::pin(start());
                        watch.next().await
                    }
                }
            } else {
                watch.next().await
            }?;
            // A rejected watch request can retain the expired resource version in kube-rs.
            // Report the failure to the cache, then start a fresh list on the next poll.
            let failed = match &event {
                Err(
                    watcher::Error::WatchStartFailed(kube::Error::Api(status))
                    | watcher::Error::WatchFailed(kube::Error::Api(status))
                    | watcher::Error::WatchError(status),
                ) if status.code == StatusCode::GONE.as_u16() => {
                    watch = Box::pin(start());
                    false
                }
                Err(_) => true,
                Ok(_) => false,
            };
            Some((event, (watch, start, failed)))
        },
    )
}

#[cfg(test)]
mod tests;
