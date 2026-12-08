//! Connection-scoped lease registry with atomic RAII disconnect cleanup.
//!
//! Every lease acquired over a local Named Pipe connection is bound to its
//! [`ConnectionId`]. Dropping the connection's [`ConnectionLeaseGuard`] or
//! calling [`LeaseRegistry::release_connection`] atomically releases all leases
//! owned by that connection so neither `StreamInputSuspension` nor stale
//! `UserCompanion` state can ever wedge after a crash or disconnect.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use serde::{Deserialize, Serialize};

/// Monotonic identifier assigned to each accepted local IPC connection.
pub type ConnectionId = u64;

/// Capabilities leased for the lifetime of an IPC connection.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LeaseKind {
    /// Suspends same-peer edge-crossing DesktopInput while a viewer stream is open.
    StreamInputSuspension { peer: [u8; 32] },
    /// Identifies the active interactive Session N User companion process.
    UserCompanion { pid: u32, session_id: u32 },
}

#[derive(Default)]
struct LeaseRegistryInner {
    by_connection: HashMap<ConnectionId, Vec<LeaseKind>>,
}

/// Thread-safe, cheaply cloneable registry of connection-scoped leases.
#[derive(Clone, Default)]
pub struct LeaseRegistry {
    next_id: Arc<AtomicU64>,
    inner: Arc<Mutex<LeaseRegistryInner>>,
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
        Self {
            next_id: Arc::new(AtomicU64::new(1)),
            inner: Arc::new(Mutex::new(LeaseRegistryInner::default())),
        }
    }

    /// Allocates a fresh unique [`ConnectionId`].
    pub fn next_connection_id(&self) -> ConnectionId {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Acquires `lease` under `conn_id`. Returns `true` if newly added, or
    /// `false` if this connection already held an identical lease.
    pub fn acquire(&self, conn_id: ConnectionId, lease: LeaseKind) -> bool {
        let mut guard = self.inner.lock().expect("lease registry lock poisoned");
        let entry = guard.by_connection.entry(conn_id).or_default();
        if entry.contains(&lease) {
            return false;
        }
        entry.push(lease);
        true
    }

    /// Releases a single `lease` owned by `conn_id`. Returns `true` if present.
    pub fn release(&self, conn_id: ConnectionId, lease: &LeaseKind) -> bool {
        let mut guard = self.inner.lock().expect("lease registry lock poisoned");
        let Some(leases) = guard.by_connection.get_mut(&conn_id) else {
            return false;
        };
        let Some(pos) = leases.iter().position(|item| item == lease) else {
            return false;
        };
        leases.remove(pos);
        if leases.is_empty() {
            guard.by_connection.remove(&conn_id);
        }
        true
    }

    /// Atomically releases every lease owned by `conn_id` and returns them in
    /// acquisition order.
    pub fn release_connection(&self, conn_id: ConnectionId) -> Vec<LeaseKind> {
        let mut guard = self.inner.lock().expect("lease registry lock poisoned");
        guard.by_connection.remove(&conn_id).unwrap_or_default()
    }

    /// Returns a snapshot of leases currently held by `conn_id`.
    pub fn leases_for_connection(&self, conn_id: ConnectionId) -> Vec<LeaseKind> {
        let guard = self.inner.lock().expect("lease registry lock poisoned");
        guard
            .by_connection
            .get(&conn_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Returns `true` if any active connection holds a
    /// [`LeaseKind::StreamInputSuspension`] lease for `peer`.
    pub fn is_input_suspended_for(&self, peer: &[u8; 32]) -> bool {
        let guard = self.inner.lock().expect("lease registry lock poisoned");
        guard.by_connection.values().any(|leases| {
            leases.iter().any(|lease| {
                matches!(
                    lease,
                    LeaseKind::StreamInputSuspension { peer: held } if held == peer
                )
            })
        })
    }

    /// Returns `(pid, session_id)` if an active User companion holds a lease.
    pub fn active_user_companion(&self) -> Option<(u32, u32)> {
        let guard = self.inner.lock().expect("lease registry lock poisoned");
        let mut best: Option<(ConnectionId, u32, u32)> = None;
        for (&conn_id, leases) in &guard.by_connection {
            for lease in leases {
                if let LeaseKind::UserCompanion { pid, session_id } = *lease {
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

    pub fn acquire(&self, lease: LeaseKind) -> bool {
        self.registry.acquire(self.conn_id, lease)
    }

    pub fn release(&self, lease: &LeaseKind) -> bool {
        self.registry.release(self.conn_id, lease)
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
    use super::*;

    #[test]
    fn atomic_release_connection_clears_all_leases_for_dropped_peer() {
        let registry = LeaseRegistry::new();
        let peer_a = [0xAA; 32];
        let peer_b = [0xBB; 32];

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
        let shared_peer = [0x11; 32];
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
            assert!(guard.acquire(LeaseKind::StreamInputSuspension { peer: [0x22; 32] }));
            assert_eq!(registry.active_user_companion(), Some((9001, 2)));
            assert!(registry.is_input_suspended_for(&[0x22; 32]));
        }

        // Guard dropped: exclusive leases gone, shared peer still held by other_conn.
        assert_eq!(registry.active_user_companion(), None);
        assert!(!registry.is_input_suspended_for(&[0x22; 32]));
        assert!(registry.is_input_suspended_for(&shared_peer));
        assert_eq!(registry.total_lease_count(), 1);
    }

    #[test]
    fn explicit_release_and_release_now_work_cleanly() {
        let registry = LeaseRegistry::new();
        let guard = ConnectionLeaseGuard::allocate(registry.clone());
        let lease_a = LeaseKind::StreamInputSuspension { peer: [0x01; 32] };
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
}
