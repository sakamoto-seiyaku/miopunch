//! Browser admission and retention are independent of standby scheduling.
const MAX_CONTROL_SESSIONS: usize = 32;

pub(crate) fn retention_limit(configured: Option<usize>) -> usize {
    configured.unwrap_or(usize::MAX)
}

pub(crate) fn has_gate_slot<'a>(
    existing: impl Iterator<Item = &'a [u8]>,
    requested: &[u8],
) -> bool {
    use miocube_core::member_service::FUSED_MEMBER_ALPN;
    // The endpoint budgets idle fused members after handoff. Its retention
    // limit is not an admission limit on foreground dials or active streams.
    requested == FUSED_MEMBER_ALPN
        || existing.filter(|&alpn| alpn != FUSED_MEMBER_ALPN).count() < MAX_CONTROL_SESSIONS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retention_follows_the_configured_budget() {
        assert_eq!(retention_limit(None), usize::MAX);
        assert_eq!(retention_limit(Some(64)), 64);
        assert_eq!(retention_limit(Some(0)), 0);
    }

    #[test]
    fn full_standby_does_not_reject_fusion_or_consume_control_slots() {
        use miocube_core::{
            admission_rotation_wire::{ADMISSION_ROTATION_ALPN, ROTATION_DELIVERY_ALPN},
            connection_coordinator::{
                ADMISSION_RECEIPT_ALPN, ADMISSION_REQUEST_ALPN, REPLICA_ALPN,
            },
            member_service::FUSED_MEMBER_ALPN,
        };
        let mut live = vec![FUSED_MEMBER_ALPN; retention_limit(Some(64))];
        assert!(has_gate_slot(live.iter().copied(), FUSED_MEMBER_ALPN));
        for alpn in [
            ADMISSION_REQUEST_ALPN,
            ADMISSION_RECEIPT_ALPN,
            ADMISSION_ROTATION_ALPN,
            ROTATION_DELIVERY_ALPN,
            REPLICA_ALPN,
        ] {
            assert!(has_gate_slot(live.iter().copied(), alpn));
            live.push(alpn);
        }
        live.resize(64 + 31, REPLICA_ALPN);
        assert!(has_gate_slot(live.iter().copied(), REPLICA_ALPN));
        live.push(REPLICA_ALPN);
        assert!(!has_gate_slot(live.iter().copied(), REPLICA_ALPN));
        assert!(has_gate_slot(live.iter().copied(), FUSED_MEMBER_ALPN));
    }
}
