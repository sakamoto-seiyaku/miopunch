//! A read of one applied revision. No storage, transport or lifecycle operations.
use p2panda_auth::Access;
use p2panda_core::VerifyingKey;

use crate::{
    admission_progress::{AdmissionAttempt, ApplicationProgress},
    device_name::DeviceNames,
    service_policy::GuestPhase,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManualJoinPhase {
    Contacting,
    AwaitingApproval,
    Joining,
    Complete,
}

impl ManualJoinPhase {
    pub fn awaiting_delivery(attempt: Option<AdmissionAttempt>) -> Self {
        if attempt.is_some_and(|attempt| attempt.progress == ApplicationProgress::Delivered) {
            Self::AwaitingApproval
        } else {
            Self::Contacting
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct StageFacts {
    pub admission: ManualJoinPhase,
    pub guest: Option<GuestPhase>,
    pub membership_ended: bool,
    pub holds_genesis: bool,
    pub recovery_saved: bool,
    pub manual_rejected: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MembershipStage {
    Guest(GuestPhase),
    Removed,
    RecoveryRequired,
    Rejected,
    Contacting,
    AwaitingApproval,
    Joining,
    Ready,
}

impl StageFacts {
    pub fn stage(self) -> MembershipStage {
        use MembershipStage::*;
        // A scoped guest has its own lifecycle, including after expiry.
        if let Some(guest) = self.guest {
            return Guest(guest);
        }
        if self.membership_ended {
            return Removed;
        }
        if self.admission == ManualJoinPhase::Complete && self.holds_genesis && !self.recovery_saved
        {
            return RecoveryRequired;
        }
        if self.manual_rejected {
            return Rejected;
        }
        match self.admission {
            ManualJoinPhase::Contacting => Contacting,
            ManualJoinPhase::AwaitingApproval => AwaitingApproval,
            ManualJoinPhase::Joining => Joining,
            ManualJoinPhase::Complete => Ready,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ViewScope {
    Host,
    Members,
    PendingAdmissions,
}

pub struct MembershipFacts<'a, P> {
    pub cursor: u64,
    pub local: VerifyingKey,
    pub stage: StageFacts,
    pub members: &'a [(VerifyingKey, Access)],
    pub pending_admissions: P,
    /// Full authenticated cache, not a map filtered to current members.
    pub admission_display_names: &'a DeviceNames,
}

#[derive(Debug, Eq, PartialEq)]
pub struct MemberView {
    pub id: VerifyingKey,
    pub display_name: Option<String>,
    pub current: bool,
    pub administrator: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub struct PendingAdmissionView {
    pub applicant: VerifyingKey,
    pub request_id: [u8; 16],
    pub display_name: Option<String>,
}

impl PendingAdmissionView {
    pub fn id(&self) -> String {
        request_id(self.request_id)
    }
}

pub fn request_id(id: [u8; 16]) -> String {
    hex::encode(id)
}

#[derive(Debug, Eq, PartialEq)]
pub struct MembershipView {
    pub cursor: u64,
    pub stage: MembershipStage,
    pub administrator: bool,
    pub members: Vec<MemberView>,
    pub pending_admissions: Vec<PendingAdmissionView>,
}

impl MembershipView {
    pub fn project(
        facts: MembershipFacts<'_, impl IntoIterator<Item = (VerifyingKey, [u8; 16])>>,
        scope: ViewScope,
    ) -> Self {
        let stage = facts.stage.stage();
        let administrator = facts
            .members
            .iter()
            .any(|(id, access)| *id == facts.local && access.is_manage());
        let mut members = Vec::new();
        if scope != ViewScope::PendingAdmissions {
            members.extend(facts.members.iter().map(|(id, access)| MemberView {
                id: *id,
                display_name: facts.admission_display_names.name(*id).map(str::to_owned),
                current: *id == facts.local,
                administrator: access.is_manage(),
            }));
            members.sort_by_key(|member| *member.id.as_bytes());
        }
        // Keep ledger order and the full (applicant, request) pair. Neither
        // display names nor request IDs alone are unique across devices.
        let pending_admissions =
            if scope != ViewScope::Members && administrator && stage == MembershipStage::Ready {
                facts
                    .pending_admissions
                    .into_iter()
                    .map(|(applicant, request_id)| PendingAdmissionView {
                        applicant,
                        request_id,
                        display_name: facts
                            .admission_display_names
                            .name(applicant)
                            .map(str::to_owned),
                    })
                    .collect()
            } else {
                Vec::new()
            };
        Self {
            cursor: facts.cursor,
            stage,
            administrator,
            members,
            pending_admissions,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use p2panda_core::SigningKey;

    const READY: StageFacts = StageFacts {
        admission: ManualJoinPhase::Complete,
        guest: None,
        membership_ended: false,
        holds_genesis: false,
        recovery_saved: true,
        manual_rejected: false,
    };

    #[test]
    fn terminal_states_win_over_recovery_and_stale_attempts() {
        let recovery = StageFacts {
            holds_genesis: true,
            recovery_saved: false,
            manual_rejected: true,
            ..READY
        };
        assert_eq!(recovery.stage(), MembershipStage::RecoveryRequired);
        let removed = StageFacts {
            membership_ended: true,
            ..recovery
        };
        assert_eq!(removed.stage(), MembershipStage::Removed);
        let non_creator = StageFacts {
            recovery_saved: false,
            ..READY
        };
        assert_eq!(non_creator.stage(), MembershipStage::Ready);
        for guest in [GuestPhase::Ended, GuestPhase::Expired] {
            let facts = StageFacts {
                guest: Some(guest),
                ..removed
            };
            assert_eq!(facts.stage(), MembershipStage::Guest(guest));
        }
        let rejected = StageFacts {
            admission: ManualJoinPhase::AwaitingApproval,
            ..recovery
        };
        assert_eq!(rejected.stage(), MembershipStage::Rejected);
    }

    #[test]
    fn same_name_and_request_bytes_do_not_merge_applicants_or_confer_a_role() {
        let local = SigningKey::generate();
        let other = SigningKey::generate();
        let first = SigningKey::generate();
        let second = SigningKey::generate();
        let mut names = DeviceNames::default();
        for key in [&local, &first, &second] {
            names.set_local(key, "Laptop").unwrap();
        }
        let members = [
            (local.verifying_key(), Access::manage()),
            (other.verifying_key(), Access::write()),
        ];
        let project = |local, stage, scope| {
            MembershipView::project(
                MembershipFacts {
                    cursor: 9,
                    local,
                    members: &members,
                    stage,
                    pending_admissions: [
                        (first.verifying_key(), [0xab; 16]),
                        (second.verifying_key(), [0xab; 16]),
                    ],
                    admission_display_names: &names,
                },
                scope,
            )
        };
        let view = project(local.verifying_key(), READY, ViewScope::Host);
        assert!(view.administrator);
        assert_eq!(view.members.len(), 2);
        assert_eq!(view.pending_admissions.len(), 2);
        for (row, key) in view.pending_admissions.iter().zip([&first, &second]) {
            assert_eq!(row.applicant, key.verifying_key());
            assert_eq!(row.id(), "ab".repeat(16));
            assert_eq!(row.display_name.as_deref(), Some("Laptop"));
        }
        let pending = project(local.verifying_key(), READY, ViewScope::PendingAdmissions);
        assert!(pending.members.is_empty());
        assert_eq!(pending.pending_admissions, view.pending_admissions);
        let member = project(other.verifying_key(), READY, ViewScope::Host);
        assert!(!member.administrator);
        assert!(member.pending_admissions.is_empty());
        let removed = StageFacts {
            membership_ended: true,
            ..READY
        };
        assert!(
            project(local.verifying_key(), removed, ViewScope::Host)
                .pending_admissions
                .is_empty()
        );
    }
}
