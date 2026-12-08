use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DeviceAction {
    AppointAdministrator,
    DemoteAdministrator,
    RemoveMember,
    Leave,
}
