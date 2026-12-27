//! Connection-scoped volume scan and USN journal ownership registry.

use std::collections::BTreeMap;

use ff_protocol::commands::VolumeId;
use parking_lot::Mutex;

pub type ConnectionId = u64;

/// Tracks which live connection owns which active volume scan and USN journal.
#[derive(Debug, Default)]
pub struct ConnectionRegistry {
    inner: Mutex<RegistryInner>,
}

#[derive(Debug, Default)]
struct RegistryInner {
    next_journal_lease_token: u64,
    volume_scan_owners: BTreeMap<u32, ConnectionId>,
    usn_journal_owners: BTreeMap<u32, (ConnectionId, u64)>,
}

impl ConnectionRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Grants scan ownership to `owner` if unowned or already owned by `owner`.
    pub fn try_mark_volume_scan_started(&self, owner: ConnectionId, volume_id: VolumeId) -> bool {
        let mut guard = self.inner.lock();
        if let Some(&existing) = guard.volume_scan_owners.get(&volume_id.0)
            && existing != owner
        {
            return false;
        }
        guard.volume_scan_owners.insert(volume_id.0, owner);
        true
    }

    /// Releases scan ownership iff `requester` currently owns `volume_id`.
    pub fn try_stop_volume_scan(&self, requester: ConnectionId, volume_id: VolumeId) -> bool {
        let mut guard = self.inner.lock();
        match guard.volume_scan_owners.get(&volume_id.0) {
            Some(&existing) if existing == requester => {
                guard.volume_scan_owners.remove(&volume_id.0);
                true
            }
            _ => false,
        }
    }

    /// Grants USN journal ownership to `owner` if unowned or already owned by `owner`,
    /// returning a unique lease token that can safely release the registration on worker exit.
    pub fn try_acquire_usn_journal_lease(
        &self,
        owner: ConnectionId,
        volume_id: VolumeId,
    ) -> Option<u64> {
        let mut guard = self.inner.lock();
        if let Some(&(existing, _)) = guard.usn_journal_owners.get(&volume_id.0)
            && existing != owner
        {
            return None;
        }
        guard.next_journal_lease_token = guard.next_journal_lease_token.wrapping_add(1).max(1);
        let token = guard.next_journal_lease_token;
        guard.usn_journal_owners.insert(volume_id.0, (owner, token));
        Some(token)
    }

    /// Grants USN journal ownership to `owner` if unowned or already owned by `owner`.
    pub fn try_mark_usn_journal_opened(&self, owner: ConnectionId, volume_id: VolumeId) -> bool {
        self.try_acquire_usn_journal_lease(owner, volume_id)
            .is_some()
    }

    /// Releases USN journal ownership iff `requester` currently owns `volume_id`.
    pub fn try_close_usn_journal(&self, requester: ConnectionId, volume_id: VolumeId) -> bool {
        let mut guard = self.inner.lock();
        match guard.usn_journal_owners.get(&volume_id.0) {
            Some(&(existing, _)) if existing == requester => {
                guard.usn_journal_owners.remove(&volume_id.0);
                true
            }
            _ => false,
        }
    }

    /// Releases USN journal ownership iff `(owner, lease_token)` still matches the active lease.
    pub fn release_usn_journal_lease(
        &self,
        owner: ConnectionId,
        volume_id: VolumeId,
        lease_token: u64,
    ) -> bool {
        let mut guard = self.inner.lock();
        match guard.usn_journal_owners.get(&volume_id.0) {
            Some(&(existing_owner, existing_token))
                if existing_owner == owner && existing_token == lease_token =>
            {
                guard.usn_journal_owners.remove(&volume_id.0);
                true
            }
            _ => false,
        }
    }

    /// Returns `true` if another connection currently owns the USN journal for `volume_id`.
    #[must_use]
    pub fn is_usn_journal_owned_by_other(
        &self,
        requester: ConnectionId,
        volume_id: VolumeId,
    ) -> bool {
        let guard = self.inner.lock();
        matches!(
            guard.usn_journal_owners.get(&volume_id.0),
            Some(&(existing, _)) if existing != requester
        )
    }

    /// Returns the current owner of `volume_id`'s USN journal, if any.
    #[must_use]
    pub fn usn_journal_owner(&self, volume_id: VolumeId) -> Option<ConnectionId> {
        self.inner
            .lock()
            .usn_journal_owners
            .get(&volume_id.0)
            .map(|&(owner, _)| owner)
    }

    /// Removes all scan and journal ownership entries held by `owner`.
    pub fn teardown_connection(&self, owner: ConnectionId) {
        let mut guard = self.inner.lock();
        guard
            .volume_scan_owners
            .retain(|_, &mut entry_owner| entry_owner != owner);
        guard
            .usn_journal_owners
            .retain(|_, &mut (entry_owner, _)| entry_owner != owner);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_connection_scoped_ownership() {
        let reg = ConnectionRegistry::new();
        let v1 = VolumeId(1);
        let v2 = VolumeId(2);

        assert!(reg.try_mark_volume_scan_started(10, v1));
        assert!(reg.try_mark_volume_scan_started(10, v1)); // idempotent restart by owner
        assert!(!reg.try_mark_volume_scan_started(20, v1)); // cross-connection blocked
        assert!(!reg.try_stop_volume_scan(20, v1));
        assert!(reg.try_stop_volume_scan(10, v1));
        assert!(reg.try_mark_volume_scan_started(20, v1));

        assert!(reg.try_mark_usn_journal_opened(10, v2));
        assert!(!reg.try_mark_usn_journal_opened(20, v2));
        assert!(!reg.try_close_usn_journal(20, v2));

        reg.teardown_connection(10);
        assert!(reg.try_mark_usn_journal_opened(20, v2));
    }
}
