//! Platform-independent rules for a *new* designated-node redemption.
//! Existing results instead revalidate their original membership episode.
use crate::{
    admission_progress::{AdmissionAttempt, ApplicationProgress},
    admission_request_id::precode_request_id,
    client_invitation::ClientInvitation,
    migration_progress::MigrationPhase,
};
use std::io;

/// Rebind the contact only. The target key, attempt seed, prior grants and
/// committed results stay in the same store. Only this request may advance it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MigrationRedemption {
    pub target: crate::management_auth::NetworkAnchor,
    pub request: [u8; 16],
    pub contact: iroh::EndpointId,
}

impl MigrationRedemption {
    /// Capture this identity when dispatching the current attempt, including after reopen.
    pub fn binding(seed: [u8; 16], invitation: &ClientInvitation) -> io::Result<Self> {
        let code = invitation.precode_bytes()?.ok_or_else(invalid_renewal)?;
        Ok(Self {
            target: invitation.anchor()?,
            request: precode_request_id(seed, code[96..].try_into().unwrap()),
            contact: invitation.contact(),
        })
    }

    /// An explicit user action, never a response to a timeout. Identical
    /// code retries keep their progress and use the normal contact loop.
    pub fn renew(
        phase: MigrationPhase,
        seed: [u8; 16],
        local: iroh::EndpointId,
        current: &ClientInvitation,
        replacement: &ClientInvitation,
        attempt: Option<AdmissionAttempt>,
    ) -> io::Result<Self> {
        if !matches!(
            phase,
            MigrationPhase::Preparing | MigrationPhase::PendingMaterials
        ) || current.anchor()? != replacement.anchor()?
            || local == replacement.contact()
        {
            return Err(invalid_renewal());
        }
        let old = Self::binding(seed, current)?;
        let new = Self::binding(seed, replacement)?;
        if attempt.is_some_and(|a| {
            a.request_id != old.request
                || matches!(
                    a.progress,
                    ApplicationProgress::Complete | ApplicationProgress::Rejected
                )
        }) || old.request == new.request
        {
            return Err(invalid_renewal());
        }
        Ok(new)
    }

    /// Re-read under the same write lease before accepting a delayed reply.
    pub fn is_current(self, seed: [u8; 16], saved: &ClientInvitation) -> bool {
        Self::binding(seed, saved).is_ok_and(|binding| binding == self)
    }
}

fn invalid_renewal() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "expected a fresh precode for the pending migration target",
    )
}

#[derive(Clone, Copy)]
pub struct RedemptionPolicy {
    pub expires: u64,
    pub max_uses: Option<u64>,
    pub used: u64,
    pub stopped: bool,
    pub revoked: bool,
    pub ledger_consistent: bool,
    pub issuer_authorized: bool,
}
impl RedemptionPolicy {
    pub fn permits_new(self, now: u64) -> bool {
        valid_limits(self.expires, self.max_uses, now)
            && !self.stopped
            && !self.revoked
            && self.ledger_consistent
            && self.issuer_authorized
            && self.used < i64::MAX as u64
            && self.max_uses.is_none_or(|limit| self.used < limit)
    }
}
pub fn valid_limits(expires: u64, max_uses: Option<u64>, now: u64) -> bool {
    expires > now
        && expires <= i64::MAX as u64
        && max_uses.is_none_or(|limit| limit > 0 && limit <= i64::MAX as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn renewal_fences_old_replies_and_cannot_reopen_a_completed_target() {
        let local = iroh::SecretKey::generate().public();
        let contact = iroh::SecretKey::generate().public();
        let invite = |token, genesis| {
            let mut code = [token; 128];
            code[..32].copy_from_slice(local.as_bytes());
            code[32..64].fill(genesis);
            code[64..96].copy_from_slice(contact.as_bytes());
            ClientInvitation::new(
                code[..96].try_into().unwrap(),
                iroh::EndpointAddr::new(contact),
                Some(code),
                Default::default(),
            )
            .unwrap()
        };
        let seed = [1; 16];
        let first = invite(1, 2);
        let fresh = invite(2, 2);
        let old = MigrationRedemption::binding(seed, &first).unwrap();
        let renew = |next: &ClientInvitation, progress| {
            MigrationRedemption::renew(
                MigrationPhase::PendingMaterials,
                seed,
                local,
                &first,
                next,
                Some(AdmissionAttempt {
                    request_id: old.request,
                    progress,
                }),
            )
        };
        for progress in [
            ApplicationProgress::Created,
            ApplicationProgress::Authorized,
        ] {
            let current = renew(&fresh, progress).unwrap();
            assert!(current.is_current(seed, &fresh));
            assert!(!old.is_current(seed, &fresh));
            assert!(renew(&first, progress).is_err());
            assert!(renew(&invite(2, 3), progress).is_err());
        }
        assert!(renew(&fresh, ApplicationProgress::Complete).is_err());
    }
}
