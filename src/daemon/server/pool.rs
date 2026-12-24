//! Pool of warm language server sessions with LRU and idle eviction.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::OnceCell;

use super::session::WorkspaceSession;
use super::{lock, DaemonState};
use crate::daemon::root::WorkspaceKey;
use crate::error::{DaemonError, FastLspError, Result};

/// Deterministic LRU + idle-TTL eviction tracker for active workspace sessions.
#[derive(Debug)]
pub struct WorkspaceLru<K: Eq + std::hash::Hash + Clone> {
    max_entries: usize,
    last_used: HashMap<K, Instant>,
}

impl<K: Eq + std::hash::Hash + Clone> WorkspaceLru<K> {
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            last_used: HashMap::new(),
        }
    }

    /// Marks `key` as recently used at `now`. If inserting `key` exceeds `max_entries`,
    /// evicts and returns the least-recently-used key.
    pub fn touch(&mut self, key: K, now: Instant) -> Option<K> {
        if let Some(slot) = self.last_used.get_mut(&key) {
            *slot = now;
            return None;
        }

        let evicted = if self.last_used.len() >= self.max_entries {
            self.last_used
                .iter()
                .min_by_key(|(_, ts)| **ts)
                .map(|(k, _)| k.clone())
        } else {
            None
        };

        if let Some(ref old_key) = evicted {
            self.last_used.remove(old_key);
        }

        self.last_used.insert(key, now);
        evicted
    }

    pub fn remove(&mut self, key: &K) {
        self.last_used.remove(key);
    }

    /// Removes and returns all keys idle for at least `ttl`.
    pub fn evict_idle(&mut self, now: Instant, ttl: Duration) -> Vec<K> {
        let expired: Vec<K> = self
            .last_used
            .iter()
            .filter_map(|(k, ts)| {
                if now.saturating_duration_since(*ts) >= ttl {
                    Some(k.clone())
                } else {
                    None
                }
            })
            .collect();

        for key in &expired {
            self.last_used.remove(key);
        }
        expired
    }

    pub fn len(&self) -> usize {
        self.last_used.len()
    }

    pub fn is_empty(&self) -> bool {
        self.last_used.is_empty()
    }
}

/// Place of one workspace in the pool.
///
/// The cell is filled by the first request for the workspace while concurrent ones wait for
/// its outcome, so a server is never started twice. A failed start is shared with those
/// waiting and then removed from the pool, which lets later requests try again.
type SessionSlot = OnceCell<std::result::Result<Arc<WorkspaceSession>, Arc<FastLspError>>>;

fn ready_session(slot: &SessionSlot) -> Option<&Arc<WorkspaceSession>> {
    slot.get().and_then(|outcome| outcome.as_ref().ok())
}

/// Bookkeeping of all sessions. Its lock only guards lookups and is never held while
/// waiting for a language server or the disk.
pub(super) struct SessionPool {
    pub(super) slots: HashMap<WorkspaceKey, Arc<SessionSlot>>,
    /// Use order of the sessions that finished starting.
    pub(super) lru: WorkspaceLru<WorkspaceKey>,
    /// Set on shutdown, after which no session is started anymore.
    pub(super) closed: bool,
}

impl SessionPool {
    pub(super) fn new(max_workspaces: usize) -> Self {
        Self {
            slots: HashMap::new(),
            lru: WorkspaceLru::new(max_workspaces),
            closed: false,
        }
    }

    pub(super) fn remove(&mut self, key: &WorkspaceKey) -> Option<Arc<WorkspaceSession>> {
        self.lru.remove(key);
        ready_session(&*self.slots.remove(key)?).cloned()
    }

    /// Returns true while `slot` has not been removed or replaced.
    pub(super) fn is_current(&self, key: &WorkspaceKey, slot: &Arc<SessionSlot>) -> bool {
        self.slots
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, slot))
    }

    pub(super) fn ready(&self) -> Vec<(WorkspaceKey, Arc<WorkspaceSession>)> {
        self.slots
            .iter()
            .filter_map(|(key, slot)| Some((key.clone(), Arc::clone(ready_session(slot)?))))
            .collect()
    }

    /// Removes every session whose language server process is gone.
    pub(super) fn take_dead(&mut self) -> Vec<(WorkspaceKey, Arc<WorkspaceSession>)> {
        let mut dead = self.ready();
        dead.retain(|(_, session)| !session.client.is_alive());
        for (key, _) in &dead {
            self.remove(key);
        }
        dead
    }

    /// Drops slots left empty by requests that were cancelled while starting a server.
    pub(super) fn drop_abandoned(&mut self) {
        self.slots
            .retain(|_, slot| slot.initialized() || Arc::strong_count(slot) > 1);
    }
}

/// Shuts down replaced sessions in the background.
pub(super) fn retire_sessions(sessions: impl IntoIterator<Item = Arc<WorkspaceSession>>) {
    for session in sessions {
        tokio::spawn(async move { session.client.shutdown().await });
    }
}

impl DaemonState {
    /// Gracefully shuts down every active child language server and refuses to start more.
    pub async fn shutdown_all_sessions(&self) {
        let slots = {
            let mut pool = lock(&self.pool);
            pool.closed = true;
            pool.lru = WorkspaceLru::new(self.config.max_workspaces);
            std::mem::take(&mut pool.slots)
        };
        // A server that is still starting is shut down by the request that starts it.
        let shutdowns: Vec<_> = slots
            .values()
            .filter_map(|slot| ready_session(slot).cloned())
            .map(|session| tokio::spawn(async move { session.client.shutdown().await }))
            .collect();
        for shutdown in shutdowns {
            let _ = shutdown.await;
        }
    }

    /// Returns the warm session for `key`, starting one when there is none, its process
    /// died, or it can no longer be kept in sync.
    ///
    /// Concurrent requests for the same workspace share a single start, while requests for
    /// other workspaces are never held up by it. A new server is also looked for in
    /// `client_path`.
    pub(super) async fn acquire_session(
        &self,
        key: &WorkspaceKey,
        client_path: Option<&str>,
    ) -> Result<Arc<WorkspaceSession>> {
        loop {
            let slot = {
                let mut pool = lock(&self.pool);
                if pool.closed {
                    return Err(DaemonError::ShuttingDown.into());
                }
                Arc::clone(pool.slots.entry(key.clone()).or_default())
            };

            let was_ready = slot.initialized();
            let mut started_here = false;
            let outcome = slot
                .get_or_init(|| {
                    started_here = true;
                    async {
                        self.start_session(key, client_path)
                            .await
                            .map(Arc::new)
                            .map_err(Arc::new)
                    }
                })
                .await;
            let session = match outcome {
                Ok(session) => session,
                Err(err) => {
                    self.remove_slot(key, &slot);
                    if was_ready {
                        // This failure belongs to an earlier request.
                        continue;
                    }
                    return Err(FastLspError::SessionStart(Arc::clone(err)));
                }
            };

            // A server that dies right after its start is left to the retry limit of the
            // request, or a broken one would be started over and over here.
            if let Some(reason) = was_ready.then(|| session.stale_reason()).flatten() {
                if self.remove_slot(key, &slot) {
                    self.logger.warn(
                        "daemon:session",
                        &format!(
                            "restarting language server for {} ({:?}): {reason}",
                            key.manifest_root.display(),
                            key.language
                        ),
                    );
                    retire_sessions([Arc::clone(session)]);
                }
                continue;
            }

            let evicted = {
                let mut pool = lock(&self.pool);
                if !pool.is_current(key, &slot) {
                    drop(pool);
                    // Removed in the meantime. Whoever removes a slot also shuts down its
                    // session, unless the server was still starting at that point.
                    if started_here {
                        retire_sessions([Arc::clone(session)]);
                    }
                    continue;
                }
                pool.lru
                    .touch(key.clone(), Instant::now())
                    .and_then(|key| pool.remove(&key).map(|session| (key, session)))
            };
            if let Some((evicted_key, evicted_session)) = evicted {
                self.logger.info(
                    "daemon:lru",
                    &format!(
                        "evicted LRU workspace {} ({:?})",
                        evicted_key.manifest_root.display(),
                        evicted_key.language
                    ),
                );
                retire_sessions([evicted_session]);
            }
            return Ok(Arc::clone(session));
        }
    }

    /// Removes `slot` from the pool. Returns false if it had already been removed.
    fn remove_slot(&self, key: &WorkspaceKey, slot: &Arc<SessionSlot>) -> bool {
        let mut pool = lock(&self.pool);
        let current = pool.is_current(key, slot);
        if current {
            pool.remove(key);
        }
        current
    }

    /// Removes `session` from the pool. Returns false if it had already been removed.
    pub(super) fn remove_session(
        &self,
        key: &WorkspaceKey,
        session: &Arc<WorkspaceSession>,
    ) -> bool {
        let mut pool = lock(&self.pool);
        let current = pool
            .slots
            .get(key)
            .and_then(|slot| ready_session(slot))
            .is_some_and(|current| Arc::ptr_eq(current, session));
        if current {
            pool.remove(key);
        }
        current
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::server::{DEFAULT_IDLE_TTL, DEFAULT_MAX_WORKSPACES};

    #[test]
    fn workspace_lru_evicts_least_recently_used_above_capacity() {
        let mut lru = WorkspaceLru::new(DEFAULT_MAX_WORKSPACES);
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        let t2 = t0 + Duration::from_secs(2);
        let t3 = t0 + Duration::from_secs(3);
        let t4 = t0 + Duration::from_secs(4);

        assert!(lru.touch("ws-a", t0).is_none());
        assert!(lru.touch("ws-b", t1).is_none());
        assert!(lru.touch("ws-c", t2).is_none());
        // Refresh ws-a so ws-b becomes the oldest
        assert!(lru.touch("ws-a", t3).is_none());

        let evicted = lru.touch("ws-d", t4);
        assert_eq!(evicted, Some("ws-b"));
        assert_eq!(lru.len(), 3);
    }

    #[test]
    fn workspace_lru_evicts_idle_entries_after_ttl() {
        let mut lru = WorkspaceLru::new(3);
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(10 * 60);
        let t2 = t0 + Duration::from_secs(16 * 60);

        lru.touch("old-ws", t0);
        lru.touch("fresh-ws", t1);

        let expired = lru.evict_idle(t2, DEFAULT_IDLE_TTL);
        assert_eq!(expired, vec!["old-ws"]);
        assert_eq!(lru.len(), 1);
    }
}
