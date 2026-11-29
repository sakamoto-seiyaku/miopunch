//! Immutable signed service originals and their permission view for one exact
//! management-history version. Time-dependent guest checks stay on ServiceAccess.
use std::{ops::Deref, sync::{Arc, Mutex}};

use p2panda_core::VerifyingKey;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::{
    applied_history::AppliedHistory,
    management_auth::{ManagementAuth, NetworkAnchor},
    service_policy::{PolicyError, ServiceAccess, ServiceLedger},
};

#[derive(Default)]
struct ServiceHistory {
    records: Vec<Vec<u8>>,
    access: Mutex<Option<PreparedAccess>>,
}

struct PreparedAccess {
    management: AppliedHistory,
    anchor: NetworkAnchor,
    access: Arc<ServiceAccess>,
}

#[derive(Clone, Default)]
pub(crate) struct SavedServices(Arc<ServiceHistory>);

impl From<Vec<Vec<u8>>> for SavedServices {
    fn from(records: Vec<Vec<u8>>) -> Self {
        Self(Arc::new(ServiceHistory { records, access: Mutex::default() }))
    }
}

impl SavedServices {
    pub(crate) fn access(
        &self,
        management: &AppliedHistory,
        anchor: NetworkAnchor,
        local: VerifyingKey,
        auth: &Arc<ManagementAuth>,
    ) -> Result<Arc<ServiceAccess>, PolicyError> {
        let mut prepared = self.0.access.lock().expect("browser service view");
        if let Some(prepared) = prepared.as_ref()
            && prepared.management.same_version(management)
            && prepared.anchor == anchor
            && prepared.access.local == local
        {
            return Ok(prepared.access.clone());
        }
        let access = Arc::new(ServiceAccess {
            local,
            auth: auth.as_ref().clone(),
            ledger: ServiceLedger::replay(anchor, auth, &self.0.records)?,
        });
        *prepared = Some(PreparedAccess { management: management.clone(), anchor, access: access.clone() });
        Ok(access)
    }
}

impl Deref for SavedServices {
    type Target = Vec<Vec<u8>>;

    fn deref(&self) -> &Self::Target {
        &self.0.records
    }
}

impl Serialize for SavedServices {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.records.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for SavedServices {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Vec::<Vec<u8>>::deserialize(deserializer)?.into())
    }
}
