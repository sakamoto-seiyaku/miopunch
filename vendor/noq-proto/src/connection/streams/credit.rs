//! Cumulative consumption of the dedicated member control reserve.
use crate::{Dir, TransportError, frame::MemberCredit};

use super::StreamsState;

impl StreamsState {
    pub(crate) fn received_member_credit(
        &mut self,
        frame: MemberCredit,
    ) -> Result<(), TransportError> {
        if !self.bi_control_reserve || frame.id.dir() != Dir::Bi {
            return Err(TransportError::PROTOCOL_VIOLATION(
                "unexpected member credit frame",
            ));
        }
        if frame.operation.into_inner() != MemberCredit::CONTROL_CONSUMED {
            return Err(TransportError::FRAME_ENCODING_ERROR(
                "invalid member control operation",
            ));
        }
        let consumed = frame.offset.into_inner();
        if consumed > self.control_sent {
            return Err(TransportError::FLOW_CONTROL_ERROR(
                "invalid member control credit",
            ));
        }
        self.peer_control_consumed = self.peer_control_consumed.max(consumed);
        Ok(())
    }
}
