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
    /// The restored identity has no committed current-peer receipt yet.
    pub replacement_pending: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MembershipStage {
    Guest(GuestPhase),
    Removed,
    RestoringAuthorization,
    RecoveryRequired,
    Rejected,
    Contacting,
    AwaitingApproval,
    Joining,
    Ready,
}

impl MembershipStage {
    pub fn is_ready(self) -> bool {
        matches!(self, Self::Ready | Self::Guest(GuestPhase::Active))
    }

    /// The SDK and browser expose delivery details separately in admission_attempt.
    pub fn client_label(self) -> &'static str {
        match self {
            Self::Guest(GuestPhase::Pending) => "GuestPending",
            Self::Guest(GuestPhase::Active) => "GuestActive",
            Self::Guest(GuestPhase::Ended) => "GuestEnded",
            Self::Guest(GuestPhase::Expired) => "GuestExpired",
            Self::Removed => "Removed",
            Self::Rejected => "Rejected",
            Self::RestoringAuthorization => "RestoringAuthorization",
            Self::RecoveryRequired => "AwaitingRecoverySave",
            Self::Contacting | Self::AwaitingApproval => "AwaitingApproval",
            Self::Joining => "PendingMaterials",
            Self::Ready => "Complete",
        }
    }
}

impl StageFacts {
    pub fn stage(self) -> MembershipStage {
        use MembershipStage::*;
        if let Some(guest @ (GuestPhase::Ended | GuestPhase::Expired)) = self.guest {
            return Guest(guest);
        }
        if self.membership_ended {
            return Removed;
        }
        if self.manual_rejected {
            return Rejected;
        }
        if self.replacement_pending {
            return RestoringAuthorization;
        }
        if let Some(guest) = self.guest {
            return Guest(guest);
        }
        match self.admission {
            ManualJoinPhase::Contacting => Contacting,
            ManualJoinPhase::AwaitingApproval => AwaitingApproval,
            ManualJoinPhase::Joining => Joining,
            ManualJoinPhase::Complete if self.holds_genesis && !self.recovery_saved => {
                RecoveryRequired
            }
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
        replacement_pending: false,
    };

    #[test]
    fn only_a_ready_administrator_sees_the_saved_request() {
        use MembershipStage::*;
        let local = SigningKey::generate().verifying_key();
        let applicant = SigningKey::generate().verifying_key();
        let restoring = StageFacts {
            holds_genesis: true,
            replacement_pending: true,
            ..READY
        };
        let unsaved = StageFacts {
            recovery_saved: false,
            ..restoring
        };
        let check = |stage: StageFacts, expected| {
            for scope in [
                ViewScope::Host,
                ViewScope::PendingAdmissions,
                ViewScope::Members,
            ] {
                let view = MembershipView::project(
                    MembershipFacts {
                        cursor: 7,
                        local,
                        stage,
                        members: &[(local, Access::manage())],
                        pending_admissions: [(applicant, [1; 16])],
                        admission_display_names: &DeviceNames::default(),
                    },
                    scope,
                );
                assert_eq!(view.stage, expected, "{stage:?}");
                assert!(view.administrator);
                if expected == Ready && scope != ViewScope::Members {
                    assert_eq!(view.pending_admissions.len(), 1);
                    assert_eq!(view.pending_admissions[0].applicant, applicant);
                    assert_eq!(view.pending_admissions[0].request_id, [1; 16]);
                } else {
                    assert!(view.pending_admissions.is_empty());
                }
            }
        };
        check(restoring, RestoringAuthorization);
        check(unsaved, RestoringAuthorization);
        check(
            StageFacts {
                holds_genesis: true,
                ..READY
            },
            Ready,
        );
        check(
            StageFacts {
                replacement_pending: false,
                ..unsaved
            },
            RecoveryRequired,
        );
        check(
            StageFacts {
                recovery_saved: false,
                ..READY
            },
            Ready,
        );
        for replacement_pending in [false, true] {
            let rejected = StageFacts {
                replacement_pending,
                manual_rejected: true,
                ..unsaved
            };
            check(rejected, Rejected);
            check(
                StageFacts {
                    admission: ManualJoinPhase::AwaitingApproval,
                    ..rejected
                },
                Rejected,
            );
            let removed = StageFacts {
                membership_ended: true,
                ..rejected
            };
            check(removed, Removed);
            for phase in [GuestPhase::Ended, GuestPhase::Expired] {
                check(
                    StageFacts {
                        guest: Some(phase),
                        ..removed
                    },
                    Guest(phase),
                );
            }
        }
        for phase in [GuestPhase::Pending, GuestPhase::Active] {
            check(
                StageFacts {
                    guest: Some(phase),
                    ..restoring
                },
                RestoringAuthorization,
            );
            check(
                StageFacts {
                    guest: Some(phase),
                    ..READY
                },
                Guest(phase),
            );
        }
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
