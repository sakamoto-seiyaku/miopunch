//! Connection-scoped lease registry with atomic RAII disconnect cleanup.
//!
//! Every lease acquired over a local Named Pipe connection is bound to its
//! [`ConnectionId`]. Dropping the connection's [`ConnectionLeaseGuard`] or
//! calling [`LeaseRegistry::release_connection`] atomically releases all leases
//! owned by that connection so neither `StreamInputSuspension` nor stale
//! `UserCompanion` state can ever wedge after a crash or disconnect.

use std::{
    collections::{BTreeSet, HashMap},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use p2panda_core::VerifyingKey;
use serde::{Deserialize, Serialize};
use tokio::sync::{oneshot, watch};

/// Monotonic identifier assigned to each accepted local IPC connection.
pub type ConnectionId = u64;

/// Maximum number of simultaneous leases a single IPC connection may hold.
pub const MAX_LEASES_PER_CONNECTION: usize = 16;

/// Maximum number of simultaneous leases allowed globally across all connections.
pub const MAX_TOTAL_LEASES: usize = 64;

/// Reason why [`LeaseRegistry::try_acquire`] rejected a lease request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LeaseAcquireError {
    /// This connection already holds an identical lease.
    Duplicate,
    /// The connection reached [`MAX_LEASES_PER_CONNECTION`].
    PerConnectionLimitExceeded,
    /// The registry reached [`MAX_TOTAL_LEASES`].
    GlobalLimitExceeded,
    /// `StreamInputSuspension` peer bytes are not a valid non-zero Ed25519 verifying key.
    InvalidPeerKey,
    /// Another connection already holds the authoritative `UserCompanion` lease for that console session.
    CompanionAlreadyRegistered,
    /// The console session already has a Conn #4 file data owner.
    FileDataAlreadyRegistered,
}

impl LeaseAcquireError {
    pub fn description(self) -> &'static str {
        match self {
            Self::Duplicate => "lease is already held by this connection",
            Self::PerConnectionLimitExceeded => "per-connection lease limit exceeded",
            Self::GlobalLimitExceeded => "global lease limit exceeded",
            Self::InvalidPeerKey => "invalid peer verifying key for stream input suspension",
            Self::CompanionAlreadyRegistered => {
                "an authoritative UserCompanion is already registered for this console session"
            }
            Self::FileDataAlreadyRegistered => {
                "a UserFileData connection is already registered for this console session"
            }
        }
    }
}

/// Validates that `peer` encodes a non-zero Ed25519 verifying key.
pub fn is_valid_peer_key(peer: &[u8; 32]) -> bool {
    *peer != [0u8; 32] && VerifyingKey::from_bytes(peer).is_ok()
}

/// Capabilities leased for the lifetime of an IPC connection.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LeaseKind {
    /// Suspends same-peer edge-crossing DesktopInput while a viewer window is open.
    StreamInputSuspension { peer: [u8; 32] },
    /// Identifies the active interactive Session N User companion process.
    UserCompanion { pid: u32, session_id: u32 },
    /// Identifies the single companion file data connection in a console session.
    UserFileData { session_id: u32 },
    /// Owns a dedicated foreground LocalAPI stream for the life of its connection.
    LocalApiStream { stream_id: u64 },
}

struct ViewerWindow {
    token: u64,
    // Only Windows and duplex tests run the native input coordinator.
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    ready: Option<oneshot::Sender<()>>,
}

struct RegisteredLease {
    kind: LeaseKind,
    window: Option<ViewerWindow>,
}

#[derive(Default)]
struct LeaseRegistryInner {
    by_connection: HashMap<ConnectionId, Vec<RegisteredLease>>,
}

/// Thread-safe, cheaply cloneable registry of connection-scoped leases.
#[derive(Clone)]
pub struct LeaseRegistry {
    next_id: Arc<AtomicU64>,
    inner: Arc<Mutex<LeaseRegistryInner>>,
    changes_tx: Arc<watch::Sender<u64>>,
}

impl Default for LeaseRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for LeaseRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self
            .inner
            .lock()
            .map(|guard| guard.by_connection.len())
            .unwrap_or(0);
        f.debug_struct("LeaseRegistry")
            .field("active_connections", &count)
            .finish()
    }
}

impl LeaseRegistry {
    pub fn new() -> Self {
        let (changes_tx, _) = watch::channel(0u64);
        Self {
            next_id: Arc::new(AtomicU64::new(1)),
            inner: Arc::new(Mutex::new(LeaseRegistryInner::default())),
            changes_tx: Arc::new(changes_tx),
        }
    }

    fn notify_change(&self) {
        self.changes_tx
            .send_modify(|rev| *rev = rev.wrapping_add(1));
    }

    /// Subscribes to monotonic revision ticks emitted whenever any lease is
    /// acquired, released, or cleaned up via connection disconnect.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changes_tx.subscribe()
    }

    /// Allocates a fresh unique [`ConnectionId`].
    pub fn next_connection_id(&self) -> ConnectionId {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Attempts to acquire `lease` under `conn_id`, enforcing per-connection and
    /// global bounds, valid Ed25519 peer keys, and single authoritative
    /// `UserCompanion` and `UserFileData` registrations per console session.
    pub fn try_acquire(
        &self,
        conn_id: ConnectionId,
        lease: LeaseKind,
    ) -> Result<(), LeaseAcquireError> {
        self.register(conn_id, lease, None)
    }

    fn register(
        &self,
        conn_id: ConnectionId,
        lease: LeaseKind,
        window: Option<ViewerWindow>,
    ) -> Result<(), LeaseAcquireError> {
        if let LeaseKind::StreamInputSuspension { peer } = &lease
            && !is_valid_peer_key(peer)
        {
            return Err(LeaseAcquireError::InvalidPeerKey);
        }

        {
            let mut guard = self.inner.lock().expect("lease registry lock poisoned");
            if let Some(existing) = guard.by_connection.get(&conn_id)
                && existing.iter().any(|entry| match (&entry.window, &window) {
                    (Some(held), Some(new)) => held.token == new.token,
                    (None, None) => entry.kind == lease,
                    _ => false,
                })
            {
                return Err(LeaseAcquireError::Duplicate);
            }
            if let LeaseKind::UserCompanion { session_id, .. } = lease {
                let already_claimed = guard.by_connection.iter().any(|(&other_conn, leases)| {
                    other_conn != conn_id
                        && leases.iter().any(|item| {
                            matches!(
                                &item.kind,
                                LeaseKind::UserCompanion {
                                    session_id: other_sid,
                                    ..
                                } if *other_sid == session_id
                            )
                        })
                });
                if already_claimed {
                    return Err(LeaseAcquireError::CompanionAlreadyRegistered);
                }
            }
            if matches!(lease, LeaseKind::UserFileData { .. })
                && guard
                    .by_connection
                    .values()
                    .any(|leases| leases.iter().any(|entry| entry.kind == lease))
            {
                return Err(LeaseAcquireError::FileDataAlreadyRegistered);
            }
            let per_conn_len = guard.by_connection.get(&conn_id).map(Vec::len).unwrap_or(0);
            if per_conn_len >= MAX_LEASES_PER_CONNECTION {
                return Err(LeaseAcquireError::PerConnectionLimitExceeded);
            }
            let total_len: usize = guard.by_connection.values().map(Vec::len).sum();
            if total_len >= MAX_TOTAL_LEASES {
                return Err(LeaseAcquireError::GlobalLimitExceeded);
            }
            guard
                .by_connection
                .entry(conn_id)
                .or_default()
                .push(RegisteredLease {
                    kind: lease,
                    window,
                });
        }

        self.notify_change();
        Ok(())
    }

    /// Acquires `lease` under `conn_id`. Returns `true` if newly added, or
    /// `false` if rejected (duplicate, invalid peer, limit exceeded, or duplicate companion).
    pub fn acquire(&self, conn_id: ConnectionId, lease: LeaseKind) -> bool {
        self.try_acquire(conn_id, lease).is_ok()
    }

    /// Releases a single `lease` owned by `conn_id`. Returns `true` if present.
    pub fn release(&self, conn_id: ConnectionId, lease: &LeaseKind) -> bool {
        self.release_matching(conn_id, |entry| {
            entry.window.is_none() && &entry.kind == lease
        })
    }

    pub(super) fn release_viewer_input(&self, conn_id: ConnectionId, token: u64) -> bool {
        self.release_matching(conn_id, |entry| {
            entry
                .window
                .as_ref()
                .is_some_and(|window| window.token == token)
        })
    }

    fn release_matching(
        &self,
        conn_id: ConnectionId,
        matches: impl Fn(&RegisteredLease) -> bool,
    ) -> bool {
        let removed = {
            let mut guard = self.inner.lock().expect("lease registry lock poisoned");
            let Some(leases) = guard.by_connection.get_mut(&conn_id) else {
                return false;
            };
            let Some(pos) = leases.iter().position(matches) else {
                return false;
            };
            leases.remove(pos);
            if leases.is_empty() {
                guard.by_connection.remove(&conn_id);
            }
            true
        };
        if removed {
            self.notify_change();
        }
        removed
    }

    /// Releases any [`LeaseKind::UserCompanion`] lease owned by `conn_id`
    /// without waiting for the entire connection teardown to finish, immediately
    /// unblocking same-session reconnects and clearing stale companion PIDs.
    pub fn release_user_companion(&self, conn_id: ConnectionId) -> bool {
        let removed = {
            let mut guard = self.inner.lock().expect("lease registry lock poisoned");
            let Some(leases) = guard.by_connection.get_mut(&conn_id) else {
                return false;
            };
            let before = leases.len();
            leases.retain(|entry| {
                entry.window.is_none() && !matches!(entry.kind, LeaseKind::UserCompanion { .. })
            });
            let changed = leases.len() != before;
            if leases.is_empty() {
                guard.by_connection.remove(&conn_id);
            }
            changed
        };
        if removed {
            self.notify_change();
        }
        removed
    }

    /// Atomically releases every lease owned by `conn_id` and returns them in
    /// acquisition order.
    pub fn release_connection(&self, conn_id: ConnectionId) -> Vec<LeaseKind> {
        let released = {
            let mut guard = self.inner.lock().expect("lease registry lock poisoned");
            guard.by_connection.remove(&conn_id).unwrap_or_default()
        };
        if !released.is_empty() {
            self.notify_change();
        }
        released.into_iter().map(|entry| entry.kind).collect()
    }

    /// Returns a snapshot of leases currently held by `conn_id`.
    pub fn leases_for_connection(&self, conn_id: ConnectionId) -> Vec<LeaseKind> {
        let guard = self.inner.lock().expect("lease registry lock poisoned");
        guard
            .by_connection
            .get(&conn_id)
            .into_iter()
            .flatten()
            .map(|entry| entry.kind.clone())
            .collect()
    }

    /// Returns `true` if any active connection holds a
    /// [`LeaseKind::StreamInputSuspension`] lease for `peer`.
    pub fn is_input_suspended_for(&self, peer: &[u8; 32]) -> bool {
        let guard = self.inner.lock().expect("lease registry lock poisoned");
        guard.by_connection.values().any(|leases| {
            leases.iter().any(|lease| {
                matches!(
                    &lease.kind,
                    LeaseKind::StreamInputSuspension { peer: held } if held == peer
                )
            })
        })
    }

    /// Returns the deduplicated set of peers currently holding at least one
    /// [`LeaseKind::StreamInputSuspension`] lease.
    pub fn suspended_peers(&self) -> BTreeSet<[u8; 32]> {
        let guard = self.inner.lock().expect("lease registry lock poisoned");
        let mut peers = BTreeSet::new();
        for leases in guard.by_connection.values() {
            for lease in leases {
                if let LeaseKind::StreamInputSuspension { peer } = lease.kind {
                    peers.insert(peer);
                }
            }
        }
        peers
    }

    /// Only the coordinator holding the native guards can acknowledge a window.
    /// A removed window drops its sender, even if a handoff is still in progress.
    #[cfg(any(windows, test))]
    pub(super) fn confirm_viewer_inputs(&self, active: impl Fn(&[u8; 32]) -> bool) {
        let mut guard = self.inner.lock().expect("lease registry lock poisoned");
        for entry in guard.by_connection.values_mut().flatten() {
            if let LeaseKind::StreamInputSuspension { peer } = &entry.kind
                && let Some(window) = &mut entry.window
                && active(peer)
                && let Some(ready) = window.ready.take()
            {
                let _ = ready.send(());
            }
        }
    }

    /// Returns `(pid, session_id)` if an active User companion holds a lease.
    pub fn active_user_companion(&self) -> Option<(u32, u32)> {
        let guard = self.inner.lock().expect("lease registry lock poisoned");
        let mut best: Option<(ConnectionId, u32, u32)> = None;
        for (&conn_id, leases) in &guard.by_connection {
            for lease in leases {
                if let LeaseKind::UserCompanion { pid, session_id } = lease.kind {
                    match best {
                        Some((best_id, _, _)) if best_id >= conn_id => {}
                        _ => best = Some((conn_id, pid, session_id)),
                    }
                }
            }
        }
        best.map(|(_, pid, session_id)| (pid, session_id))
    }

    /// Returns the total number of active leases across all connections.
    pub fn total_lease_count(&self) -> usize {
        let guard = self.inner.lock().expect("lease registry lock poisoned");
        guard.by_connection.values().map(Vec::len).sum()
    }
}

/// RAII guard binding all leases acquired on one connection to its scope.
pub struct ConnectionLeaseGuard {
    registry: LeaseRegistry,
    conn_id: ConnectionId,
    released: bool,
}

impl ConnectionLeaseGuard {
    pub fn new(registry: LeaseRegistry, conn_id: ConnectionId) -> Self {
        Self {
            registry,
            conn_id,
            released: false,
        }
    }

    /// Allocates a new [`ConnectionId`] from `registry` and returns its guard.
    pub fn allocate(registry: LeaseRegistry) -> Self {
        let conn_id = registry.next_connection_id();
        Self::new(registry, conn_id)
    }

    pub fn connection_id(&self) -> ConnectionId {
        self.conn_id
    }

    pub fn try_acquire(&self, lease: LeaseKind) -> Result<(), LeaseAcquireError> {
        self.registry.try_acquire(self.conn_id, lease)
    }

    pub(super) fn acquire_viewer_input(
        &self,
        peer: [u8; 32],
        token: u64,
    ) -> Result<oneshot::Receiver<()>, LeaseAcquireError> {
        let (ready, rx) = oneshot::channel();
        self.registry.register(
            self.conn_id,
            LeaseKind::StreamInputSuspension { peer },
            Some(ViewerWindow {
                token,
                ready: Some(ready),
            }),
        )?;
        Ok(rx)
    }

    pub fn acquire(&self, lease: LeaseKind) -> bool {
        self.registry.acquire(self.conn_id, lease)
    }

    pub fn release(&self, lease: &LeaseKind) -> bool {
        self.registry.release(self.conn_id, lease)
    }

    /// Immediately releases any [`LeaseKind::UserCompanion`] lease held by this
    /// connection so a replacement companion in the same session can connect
    /// while teardown drains remaining tasks.
    pub fn release_user_companion(&self) -> bool {
        self.registry.release_user_companion(self.conn_id)
    }

    /// Explicitly releases all leases owned by this connection and disarms
    /// the `Drop` implementation.
    pub fn release_now(mut self) -> Vec<LeaseKind> {
        self.released = true;
        self.registry.release_connection(self.conn_id)
    }
}

impl Drop for ConnectionLeaseGuard {
    fn drop(&mut self) {
        if !self.released {
            self.released = true;
            let _ = self.registry.release_connection(self.conn_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use p2panda_core::SigningKey;

    use super::*;

    fn test_peer(seed: u8) -> [u8; 32] {
        *SigningKey::from_bytes(&[seed; 32])
            .verifying_key()
            .as_bytes()
    }

    #[test]
    fn atomic_release_connection_clears_all_leases_for_dropped_peer() {
        let registry = LeaseRegistry::new();
        let peer_a = test_peer(0xAA);
        let peer_b = test_peer(0xBB);

        let conn1 = registry.next_connection_id();
        let conn2 = registry.next_connection_id();
        assert_ne!(conn1, conn2);

        assert!(registry.acquire(
            conn1,
            LeaseKind::UserCompanion {
                pid: 4100,
                session_id: 1,
            }
        ));
        assert!(registry.acquire(conn1, LeaseKind::StreamInputSuspension { peer: peer_a }));
        // Duplicate acquire on same connection is idempotent.
        assert!(!registry.acquire(conn1, LeaseKind::StreamInputSuspension { peer: peer_a }));
        assert!(registry.acquire(conn2, LeaseKind::StreamInputSuspension { peer: peer_b }));

        assert!(registry.is_input_suspended_for(&peer_a));
        assert!(registry.is_input_suspended_for(&peer_b));
        assert_eq!(registry.active_user_companion(), Some((4100, 1)));
        assert_eq!(registry.total_lease_count(), 3);

        let released = registry.release_connection(conn1);
        assert_eq!(
            released,
            vec![
                LeaseKind::UserCompanion {
                    pid: 4100,
                    session_id: 1,
                },
                LeaseKind::StreamInputSuspension { peer: peer_a },
            ]
        );
        assert!(!registry.is_input_suspended_for(&peer_a));
        assert!(registry.is_input_suspended_for(&peer_b));
        assert_eq!(registry.active_user_companion(), None);
        assert_eq!(registry.total_lease_count(), 1);
    }

    #[test]
    fn connection_lease_guard_releases_on_drop_and_preserves_other_connections() {
        let registry = LeaseRegistry::new();
        let shared_peer = test_peer(0x11);
        let exclusive_peer = test_peer(0x22);
        let other_conn = registry.next_connection_id();
        assert!(registry.acquire(
            other_conn,
            LeaseKind::StreamInputSuspension { peer: shared_peer }
        ));

        {
            let guard = ConnectionLeaseGuard::allocate(registry.clone());
            assert!(guard.acquire(LeaseKind::UserCompanion {
                pid: 9001,
                session_id: 2,
            }));
            assert!(guard.acquire(LeaseKind::StreamInputSuspension { peer: shared_peer }));
            assert!(guard.acquire(LeaseKind::StreamInputSuspension {
                peer: exclusive_peer,
            }));
            assert_eq!(registry.active_user_companion(), Some((9001, 2)));
            assert!(registry.is_input_suspended_for(&exclusive_peer));
        }

        // Guard dropped: exclusive leases gone, shared peer still held by other_conn.
        assert_eq!(registry.active_user_companion(), None);
        assert!(!registry.is_input_suspended_for(&exclusive_peer));
        assert!(registry.is_input_suspended_for(&shared_peer));
        assert_eq!(registry.total_lease_count(), 1);
    }

    #[test]
    fn explicit_release_and_release_now_work_cleanly() {
        let registry = LeaseRegistry::new();
        let guard = ConnectionLeaseGuard::allocate(registry.clone());
        let lease_a = LeaseKind::StreamInputSuspension {
            peer: test_peer(0x01),
        };
        let lease_b = LeaseKind::UserCompanion {
            pid: 77,
            session_id: 1,
        };
        assert!(guard.acquire(lease_a.clone()));
        assert!(guard.acquire(lease_b.clone()));
        assert!(guard.release(&lease_a));
        assert!(!guard.release(&lease_a));

        let remaining = guard.release_now();
        assert_eq!(remaining, vec![lease_b]);
        assert_eq!(registry.total_lease_count(), 0);
    }

    #[test]
    fn enforces_peer_validation_single_companion_per_session_and_lease_bounds() {
        let registry = LeaseRegistry::new();
        let conn1 = registry.next_connection_id();
        let conn2 = registry.next_connection_id();

        // All-zero peer key must be rejected.
        assert_eq!(
            registry.try_acquire(conn1, LeaseKind::StreamInputSuspension { peer: [0u8; 32] }),
            Err(LeaseAcquireError::InvalidPeerKey)
        );

        // First UserCompanion in session 1 succeeds; a second connection in session 1 is rejected.
        assert_eq!(
            registry.try_acquire(
                conn1,
                LeaseKind::UserCompanion {
                    pid: 1001,
                    session_id: 1,
                }
            ),
            Ok(())
        );
        assert_eq!(
            registry.try_acquire(
                conn2,
                LeaseKind::UserCompanion {
                    pid: 2002,
                    session_id: 1,
                }
            ),
            Err(LeaseAcquireError::CompanionAlreadyRegistered)
        );
        assert_eq!(registry.active_user_companion(), Some((1001, 1)));

        // Per-connection limit (16 total including the UserCompanion lease).
        for idx in 1..MAX_LEASES_PER_CONNECTION {
            let mut seed = [0u8; 32];
            seed[0] = idx as u8;
            let peer = *SigningKey::from_bytes(&seed).verifying_key().as_bytes();
            assert_eq!(
                registry.try_acquire(conn1, LeaseKind::StreamInputSuspension { peer }),
                Ok(())
            );
        }
        let overflow_peer = test_peer(0xFE);
        assert_eq!(
            registry.try_acquire(
                conn1,
                LeaseKind::StreamInputSuspension {
                    peer: overflow_peer
                }
            ),
            Err(LeaseAcquireError::PerConnectionLimitExceeded)
        );

        // Global limit (64 across all connections).
        let mut seed_counter = 100u16;
        while registry.total_lease_count() < MAX_TOTAL_LEASES {
            let conn = registry.next_connection_id();
            for _ in 0..MAX_LEASES_PER_CONNECTION {
                if registry.total_lease_count() >= MAX_TOTAL_LEASES {
                    break;
                }
                seed_counter += 1;
                let mut seed = [0u8; 32];
                seed[0..2].copy_from_slice(&seed_counter.to_le_bytes());
                let peer = *SigningKey::from_bytes(&seed).verifying_key().as_bytes();
                assert_eq!(
                    registry.try_acquire(conn, LeaseKind::StreamInputSuspension { peer }),
                    Ok(())
                );
            }
        }
        let global_overflow_conn = registry.next_connection_id();
        assert_eq!(
            registry.try_acquire(
                global_overflow_conn,
                LeaseKind::StreamInputSuspension {
                    peer: overflow_peer
                }
            ),
            Err(LeaseAcquireError::GlobalLimitExceeded)
        );
    }

    #[test]
    fn early_companion_lease_release_unblocks_same_session_reconnect_immediately() {
        let registry = LeaseRegistry::new();
        let mut changes = registry.subscribe();
        let old_guard = ConnectionLeaseGuard::allocate(registry.clone());
        let new_guard = ConnectionLeaseGuard::allocate(registry.clone());
        let peer = test_peer(0x55);

        assert_eq!(
            old_guard.try_acquire(LeaseKind::UserCompanion {
                pid: 4100,
                session_id: 1,
            }),
            Ok(())
        );
        assert_eq!(
            old_guard.try_acquire(LeaseKind::StreamInputSuspension { peer }),
            Ok(())
        );
        let rev_before = *changes.borrow_and_update();

        // While old_guard still owns the session-1 UserCompanion lease, reconnect is blocked.
        assert_eq!(
            new_guard.try_acquire(LeaseKind::UserCompanion {
                pid: 4200,
                session_id: 1,
            }),
            Err(LeaseAcquireError::CompanionAlreadyRegistered)
        );

        // Releasing only the companion lease immediately clears active_user_companion(),
        // notifies watchers, keeps any unrelated lease intact until drop, and unblocks
        // same-session reconnect with the new PID.
        assert!(old_guard.release_user_companion());
        assert!(!old_guard.release_user_companion());
        assert!(*changes.borrow_and_update() > rev_before);
        assert_eq!(registry.active_user_companion(), None);
        assert!(registry.is_input_suspended_for(&peer));

        assert_eq!(
            new_guard.try_acquire(LeaseKind::UserCompanion {
                pid: 4200,
                session_id: 1,
            }),
            Ok(())
        );
        assert_eq!(registry.active_user_companion(), Some((4200, 1)));

        // Dropping the draining old_guard later must NOT affect new_guard's lease.
        drop(old_guard);
        assert_eq!(registry.active_user_companion(), Some((4200, 1)));
        assert!(!registry.is_input_suspended_for(&peer));
    }
}
