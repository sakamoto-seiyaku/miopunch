//! A read of one applied revision. No storage, transport or lifecycle operations.
use miocube_types::{
    NodeId,
    host_ipc::{GuestDepartureReceipt, MemberRoleDto, ServiceDeviceDto, ServiceJoinRequestDto},
};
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

/// The host observes durable attempts for the lifetime of the runtime.
/// Replacing a request joins the old contact task before starting the new one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdmissionWork {
    Unchanged,
    Stop,
    Contact([u8; 16]),
}

/// Work that a host can resume before ordinary services are enabled.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReplacementWork {
    /// Only other current members; an empty list means no known candidate yet.
    CheckMembers(Vec<VerifyingKey>),
    /// Use the restored guest invitation's issuer and the existing redemption path.
    RedeemGuest,
}

impl MembershipStage {
    pub fn admission_work(
        self,
        attempt: Option<AdmissionAttempt>,
        running: Option<[u8; 16]>,
    ) -> AdmissionWork {
        let desired = attempt
            .filter(|attempt| {
                matches!(
                    self,
                    Self::Contacting | Self::AwaitingApproval | Self::Joining
                ) && !matches!(
                    attempt.progress,
                    ApplicationProgress::Complete | ApplicationProgress::Rejected
                )
            })
            .map(|attempt| attempt.request_id);
        if desired == running {
            AdmissionWork::Unchanged
        } else {
            desired.map_or(AdmissionWork::Stop, AdmissionWork::Contact)
        }
    }

    /// Build a cumulative read model from a verified local EndGuest only.
    /// A later missed acknowledgement cannot undo an earlier confirmed save.
    pub fn guest_departure(
        self,
        exit: Option<&crate::service_policy::GuestExit>,
        previous: Option<&GuestDepartureReceipt>,
        saved: impl IntoIterator<Item = NodeId>,
    ) -> Option<GuestDepartureReceipt> {
        if self != Self::Guest(GuestPhase::Ended) {
            return None;
        }
        Some(Self::merge_guest_delivery(exit?.receipt(), previous, saved))
    }

    fn merge_guest_delivery(
        current: &GuestDepartureReceipt,
        previous: Option<&GuestDepartureReceipt>,
        saved: impl IntoIterator<Item = NodeId>,
    ) -> GuestDepartureReceipt {
        let prior = previous.filter(|p| p.ended_locally && p.record == current.record);
        let mut receipt = current.clone();
        for node in saved {
            if let Some(row) = receipt.delivery.iter_mut().find(|row| row.node == node) {
                row.saved = true;
            }
        }
        if let Some(prior) = prior {
            for row in &mut receipt.delivery {
                row.saved |= prior.delivery.iter().any(|p| p.node == row.node && p.saved);
            }
        }
        receipt
    }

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
    /// Use the same verified snapshot as the stage projection. These are
    /// contact candidates, not proof of current authorization: the exchange
    /// still has to verify and save a receipt before enabling services.
    pub fn replacement_work(
        self,
        local: VerifyingKey,
        members: &[(VerifyingKey, Access)],
    ) -> Option<ReplacementWork> {
        if self.stage() != MembershipStage::RestoringAuthorization {
            return None;
        }
        if self.guest.is_some() {
            return Some(ReplacementWork::RedeemGuest);
        }
        if !members.iter().any(|(id, _)| *id == local) {
            return None;
        }
        Some(ReplacementWork::CheckMembers(
            members
                .iter()
                .filter_map(|(id, _)| (*id != local).then_some(*id))
                .collect(),
        ))
    }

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

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct HostMembership {
    pub cursor: u64,
    pub administrator: bool,
    pub devices: Vec<ServiceDeviceDto>,
    pub requests: Vec<ServiceJoinRequestDto>,
}

impl MembershipView {
    /// Pass the result of authorizing ListRequests on this connection, not
    /// an inferred network role. Link observations only annotate known IDs.
    pub fn host_snapshot(
        &self,
        can_list_requests: bool,
        online: impl Fn(VerifyingKey) -> bool,
    ) -> HostMembership {
        let devices = self
            .members
            .iter()
            .map(|member| ServiceDeviceDto {
                id: member.id.to_string(),
                name: member.display_name.clone(),
                current: member.current,
                role: if member.administrator {
                    MemberRoleDto::Administrator
                } else {
                    MemberRoleDto::Member
                },
                online: member.current || online(member.id),
            })
            .collect();
        let requests =
            if can_list_requests && self.stage == MembershipStage::Ready && self.administrator {
                self.pending_admissions
                    .iter()
                    .map(|row| ServiceJoinRequestDto {
                        id: row.id(),
                        applicant: row.applicant.to_string(),
                        name: row.display_name.clone(),
                    })
                    .collect()
            } else {
                Vec::new()
            };
        HostMembership {
            cursor: self.cursor,
            administrator: self.administrator,
            devices,
            requests,
        }
    }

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
    fn restored_members_schedule_qualification_without_an_admission_attempt() {
        let local = SigningKey::generate().verifying_key();
        let peer = SigningKey::generate().verifying_key();
        let members = [(local, Access::manage()), (peer, Access::read())];
        let restored = StageFacts {
            replacement_pending: true,
            ..READY
        };
        assert_eq!(
            restored.replacement_work(local, &members),
            Some(ReplacementWork::CheckMembers(vec![peer]))
        );
        assert_eq!(
            restored.replacement_work(local, &members[..1]),
            Some(ReplacementWork::CheckMembers(Vec::new()))
        );
        assert_eq!(restored.replacement_work(local, &members[1..]), None);
        assert_eq!(
            restored.stage().admission_work(None, Some([1; 16])),
            AdmissionWork::Stop
        );
        assert!(!restored.stage().is_ready());
        assert_eq!(READY.replacement_work(local, &members), None);
        for terminal in [
            StageFacts {
                membership_ended: true,
                ..restored
            },
            StageFacts {
                manual_rejected: true,
                ..restored
            },
            StageFacts {
                guest: Some(GuestPhase::Expired),
                ..restored
            },
            StageFacts {
                guest: Some(GuestPhase::Ended),
                ..restored
            },
        ] {
            assert_eq!(terminal.replacement_work(local, &members), None);
            assert!(!terminal.stage().is_ready());
        }
        assert_eq!(
            StageFacts {
                guest: Some(GuestPhase::Pending),
                ..restored
            }
            .replacement_work(local, &members[1..]),
            Some(ReplacementWork::RedeemGuest)
        );
    }

    #[test]
    fn only_a_new_committed_attempt_restarts_contact() {
        let attempt = |id, progress| {
            Some(AdmissionAttempt {
                request_id: [id; 16],
                progress,
            })
        };
        assert_eq!(
            MembershipStage::Rejected
                .admission_work(attempt(1, ApplicationProgress::Rejected), Some([1; 16])),
            AdmissionWork::Stop
        );
        let new = attempt(2, ApplicationProgress::Created);
        assert_eq!(
            MembershipStage::Contacting.admission_work(new, None),
            AdmissionWork::Contact([2; 16])
        );
        assert_eq!(
            MembershipStage::Contacting.admission_work(new, Some([2; 16])),
            AdmissionWork::Unchanged
        );
    }

    #[test]
    fn guest_retry_keeps_confirmed_peers_without_inventing_an_expiry_receipt() {
        use miocube_types::{
            DigestId,
            host_ipc::{GuestDepartureDelivery, GuestDepartureTarget},
        };
        let first = NodeId::from_bytes([1; 32]);
        let second = NodeId::from_bytes([2; 32]);
        let receipt = GuestDepartureReceipt {
            ended_locally: true,
            record: DigestId::from_bytes([3; 32]),
            delivery: vec![
                GuestDepartureDelivery {
                    target: GuestDepartureTarget::Issuer,
                    node: first,
                    saved: false,
                },
                GuestDepartureDelivery {
                    target: GuestDepartureTarget::Provider,
                    node: second,
                    saved: false,
                },
            ],
        };
        let initial = MembershipStage::merge_guest_delivery(&receipt, None, [first]);
        assert!(initial.delivery[0].saved && !initial.delivery[1].saved);
        let retry = MembershipStage::merge_guest_delivery(&receipt, Some(&initial), [second]);
        assert!(retry.delivery.iter().all(|row| row.saved));
        let mut other = retry.clone();
        other.record = DigestId::from_bytes([4; 32]);
        assert_eq!(
            MembershipStage::merge_guest_delivery(&receipt, Some(&other), []),
            receipt
        );
        assert!(
            MembershipStage::Guest(GuestPhase::Expired)
                .guest_departure(None, Some(&retry), [])
                .is_none()
        );
    }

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
                    let snapshot = view.host_snapshot(true, |_| false);
                    assert_eq!(snapshot.cursor, 7);
                    assert!(snapshot.administrator);
                    assert_eq!(snapshot.requests[0].applicant, applicant.to_string());
                    assert_eq!(snapshot.requests[0].id, request_id([1; 16]));
                    assert!(view.host_snapshot(false, |_| false).requests.is_empty());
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
