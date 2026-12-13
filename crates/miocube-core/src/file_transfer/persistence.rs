//! Local task records. Neither a ready checkpoint nor a publication intent is
//! another wire request or authority to replay a transfer.
use super::{FileError, FileFuture, FileOffer, FileReceipt, FileTaskStatus};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub offer: FileOffer,
    pub peer: String,
    pub attempts: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guest_grant: Option<p2panda_core::Hash>,
}

impl Identity {
    pub fn from_task(offer: &FileOffer, task: &FileTaskStatus) -> Self {
        Self {
            offer: offer.clone(),
            peer: task.peer.clone(),
            attempts: task.attempts,
            guest_grant: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SendCheckpoint {
    pub identity: Identity,
    pub bytes: u64,
    pub resumed: u64,
    pub commit_possible: bool,
    #[serde(default)]
    pub restart_required: bool,
}

/// Sender history has no authority to open a source or a saved destination.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SettledSend {
    pub identity: Identity,
    pub receipt: FileReceipt,
    pub resumed: u64,
}

pub trait ReceiptJournal {
    fn persist<'a>(&'a self, sent: &'a SettledSend) -> FileFuture<'a, ()>;
    fn prune<'a>(&'a self, sent: &'a SettledSend) -> FileFuture<'a, ()>;
    fn diagnostic(&self, id: &str, operation: &'static str, error: FileError);
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiveCheckpoint {
    pub identity: Identity,
    pub offset: u64,
    pub prefix: String,
    pub next_entry: u64,
    /// A registered directory entry can be incomplete even at offset zero.
    pub current_offset: Option<u64>,
}

impl ReceiveCheckpoint {
    pub fn file_offset(&self) -> u64 {
        if self.identity.offer.tree_entries.is_some() {
            self.current_offset.unwrap_or(0)
        } else {
            self.offset
        }
    }

    pub fn entries(&self) -> u64 {
        self.next_entry - u64::from(self.current_offset.is_none())
    }

    pub fn receipt(&self, saved_name: String) -> FileReceipt {
        FileReceipt {
            id: self.identity.offer.id.clone(),
            size: self.offset,
            sha256: self.identity.offer.sha256.clone(),
            saved_name,
        }
    }

    fn validate(&self) -> Result<(), FileError> {
        let offer = &self.identity.offer;
        let entries_valid = self.next_entry > 0
            && offer.tree_entries.map_or(
                self.next_entry == 1 && self.current_offset.is_none(),
                |count| self.entries() <= count,
            );
        if self.offset > offer.size
            || self.file_offset() > self.offset
            || !entries_valid
            || self.prefix.len() != 64
            || hex::decode(&self.prefix).is_err()
        {
            return Err(FileError::SaveFailed);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Record<Source, Partial, Saved> {
    Send {
        checkpoint: SendCheckpoint,
        source: Source,
    },
    Sent(SettledSend),
    Receive {
        checkpoint: ReceiveCheckpoint,
        location: Partial,
    },
    Publishing {
        checkpoint: ReceiveCheckpoint,
        location: Partial,
        receipt: FileReceipt,
        destination: Saved,
    },
    Cleared {
        identity: Identity,
        // A persisted deletion intent is replayed only against its owned staging object.
        #[serde(skip_serializing_if = "Option::is_none")]
        staging: Option<(ReceiveCheckpoint, Partial)>,
    },
    Saved {
        identity: Identity,
        receipt: FileReceipt,
        location: Saved,
    },
}

/// Owned handoff for a private regular file. Persist this with the export
/// attempt before allowing the Saved record to be evicted, even before reserve.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReceivedFile<F> {
    pub identity: Identity,
    pub receipt: FileReceipt,
    pub location: F,
}

impl<S, P, F> Record<S, P, F> {
    pub fn received_file(&self) -> Option<ReceivedFile<F>>
    where
        F: Clone,
    {
        match self {
            Self::Saved {
                identity,
                receipt,
                location,
            } if identity.offer.tree_entries.is_none() => Some(ReceivedFile {
                identity: identity.clone(),
                receipt: receipt.clone(),
                location: location.clone(),
            }),
            _ => None,
        }
    }

    /// Keep a private Saved record pinned until the independent export journal
    /// owns its source or terminal result. Other platforms use evictable().
    pub fn evictable_after_export(&self, accounted: impl FnOnce(&Identity) -> bool) -> bool {
        match self {
            Self::Saved { identity, .. } if identity.offer.tree_entries.is_none() => {
                accounted(identity)
            }
            _ => self.evictable(),
        }
    }

    pub fn evictable(&self) -> bool {
        matches!(self, Self::Saved { .. } | Self::Sent(_))
    }

    pub fn identity(&self) -> &Identity {
        match self {
            Self::Sent(sent) => &sent.identity,
            Self::Send { checkpoint, .. } => &checkpoint.identity,
            Self::Receive { checkpoint, .. } | Self::Publishing { checkpoint, .. } => {
                &checkpoint.identity
            }
            Self::Saved { identity, .. } | Self::Cleared { identity, .. } => identity,
        }
    }

    pub fn validate(&self) -> Result<(), FileError> {
        let identity = self.identity();
        identity
            .offer
            .validate()
            .map_err(|_| FileError::SaveFailed)?;
        if identity.peer.parse::<iroh::EndpointId>().is_err() || identity.attempts == 0 {
            return Err(FileError::SaveFailed);
        }
        match self {
            Self::Send { checkpoint, .. }
                if checkpoint.resumed <= checkpoint.bytes
                    && checkpoint.bytes <= identity.offer.size
                    && !(checkpoint.restart_required && checkpoint.commit_possible) =>
            {
                Ok(())
            }
            Self::Sent(sent) if sent.resumed <= sent.receipt.size => {
                check_receipt(identity, &sent.receipt)
            }
            Self::Receive { checkpoint, .. } => checkpoint.validate(),
            Self::Publishing {
                checkpoint,
                receipt,
                ..
            } => {
                checkpoint.validate()?;
                if checkpoint.offset != receipt.size
                    || checkpoint.current_offset.is_some()
                    || identity
                        .offer
                        .tree_entries
                        .is_some_and(|count| checkpoint.entries() != count)
                {
                    return Err(FileError::SaveFailed);
                }
                check_receipt(identity, receipt)
            }
            Self::Saved { receipt, .. } => check_receipt(identity, receipt),
            Self::Cleared { staging: None, .. } => Ok(()),
            Self::Cleared {
                staging: Some((checkpoint, _)),
                ..
            } if checkpoint.identity == *identity => checkpoint.validate(),
            _ => Err(FileError::SaveFailed),
        }
    }
}

fn check_receipt(identity: &Identity, receipt: &FileReceipt) -> Result<(), FileError> {
    super::checked_receipt(&identity.offer, receipt.clone())
        .map(|_| ())
        .map_err(|_| FileError::SaveFailed)
}
