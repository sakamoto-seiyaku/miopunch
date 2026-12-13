//! Shared description of a migration and the old network's departure evidence.
use p2panda_core::{Hash, VerifyingKey};
use serde::Serialize;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub enum MigrationPhase {
    Cancelling,
    Cancelled,
    Preparing,
    PendingMaterials,
    MaterialsSaved,
    Validated,
    Switched,
    SourceExited,
}

/// The result of the original network's independent signed departure process.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "stage")]
pub enum SourceExit {
    NotStarted,
    GenesisConfirmationRequired,
    MembershipAlreadyEnded,
    PendingDelivery {
        record: Hash,
    },
    Delivered {
        record: Hash,
        recipient: VerifyingKey,
    },
}

/// New-network availability is independent of permission to retire this host.
/// No implicit waiver of a pending genesis confirmation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub enum ReplacementReadiness {
    Ready,
    AwaitPreparation,
    AwaitDeparture,
    ConfirmSourceExit,
    AwaitDelivery { record: Hash },
}

impl SourceExit {
    pub fn replacement_readiness(
        self,
        switched: bool,
        preparation_ended: bool,
    ) -> ReplacementReadiness {
        use ReplacementReadiness::*;
        if !switched {
            return if preparation_ended {
                Ready
            } else {
                AwaitPreparation
            };
        }
        match self {
            Self::NotStarted => AwaitDeparture,
            Self::GenesisConfirmationRequired => ConfirmSourceExit,
            Self::PendingDelivery { record } => AwaitDelivery { record },
            Self::Delivered { .. } | Self::MembershipAlreadyEnded => Ready,
        }
    }

    pub fn phase_after_switch(self) -> MigrationPhase {
        match self {
            Self::Delivered { .. } | Self::MembershipAlreadyEnded => MigrationPhase::SourceExited,
            Self::NotStarted | Self::GenesisConfirmationRequired | Self::PendingDelivery { .. } => {
                MigrationPhase::Switched
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn switching_does_not_discharge_source_responsibility() {
        use ReplacementReadiness::*;
        let record = Hash::digest(b"departure");
        for (exit, readiness) in [
            (SourceExit::NotStarted, AwaitDeparture),
            (SourceExit::GenesisConfirmationRequired, ConfirmSourceExit),
            (
                SourceExit::PendingDelivery { record },
                AwaitDelivery { record },
            ),
            (
                SourceExit::Delivered {
                    record,
                    recipient: p2panda_core::SigningKey::generate().verifying_key(),
                },
                Ready,
            ),
            (SourceExit::MembershipAlreadyEnded, Ready),
        ] {
            assert_eq!(exit.replacement_readiness(true, false), readiness);
            assert_eq!(exit.replacement_readiness(false, false), AwaitPreparation);
        }
    }
}
