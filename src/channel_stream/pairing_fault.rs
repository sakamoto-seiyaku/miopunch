//! Test-only fault at the authenticated terminal pair boundary.
use std::sync::Mutex;

use iroh::endpoint::{MemberStream, StreamControl};
use tokio::sync::Notify;

use super::{Attempt, REPLACE_CARRIER};

#[derive(Default)]
pub(crate) struct PairingFault {
    armed: Mutex<Option<DelayedAttempts>>,
    release: Notify,
}

struct DelayedAttempts {
    channel: [u8; 16],
    attempts: [DelayedAttempt; 2],
}

#[derive(Default)]
struct DelayedAttempt {
    control: Option<StreamControl>,
    data_arrived: bool,
    data_released: bool,
    data_unmatched: bool,
}

impl PairingFault {
    pub(crate) fn arm(&self, channel: &str) -> bool {
        let mut id = [0; 16];
        if hex::decode_to_slice(channel, &mut id).is_err() {
            return false;
        }
        *self.armed.lock().unwrap() = Some(DelayedAttempts {
            channel: id,
            attempts: Default::default(),
        });
        self.release.notify_waiters();
        true
    }

    pub(crate) fn seen(&self, generation: usize) -> Option<(bool, bool, bool)> {
        let state = self.armed.lock().unwrap();
        let part = state.as_ref()?.attempts.get(generation.checked_sub(1)?)?;
        Some((
            part.control.is_some(),
            part.data_arrived,
            part.data_unmatched,
        ))
    }

    pub(crate) fn interrupt_first_control(&self) -> bool {
        let state = self.armed.lock().unwrap();
        let Some(control) = state
            .as_ref()
            .and_then(|state| state.attempts[0].control.as_ref())
        else {
            return false;
        };
        control.abort(REPLACE_CARRIER.into());
        true
    }

    pub(crate) fn release_data(&self, generation: usize) -> bool {
        let mut state = self.armed.lock().unwrap();
        let Some(part) = generation
            .checked_sub(1)
            .and_then(|index| state.as_mut()?.attempts.get_mut(index))
        else {
            return false;
        };
        part.data_released = true;
        drop(state);
        self.release.notify_waiters();
        true
    }

    pub(super) async fn arrive(&self, attempt: Attempt, control: bool, stream: &MemberStream) {
        loop {
            let released = self.release.notified();
            {
                let mut state = self.armed.lock().unwrap();
                let Some(part) = state.as_mut().and_then(|state| state.part(attempt)) else {
                    return;
                };
                if control {
                    part.control = Some(stream.control());
                    return;
                }
                part.data_arrived = true;
                if part.data_released {
                    return;
                }
            }
            released.await;
        }
    }

    pub(super) fn waiting_for_partner(&self, attempt: Attempt) {
        if let Some(part) = self
            .armed
            .lock()
            .unwrap()
            .as_mut()
            .and_then(|state| state.part(attempt))
        {
            part.data_unmatched = true;
        }
    }
}

impl DelayedAttempts {
    fn part(&mut self, attempt: Attempt) -> Option<&mut DelayedAttempt> {
        if attempt.id != self.channel {
            return None;
        }
        self.attempts
            .get_mut(usize::try_from(attempt.generation.checked_sub(1)?).ok()?)
    }
}
