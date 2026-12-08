use std::fmt;

use serde::{Deserialize, Serialize};

/// Access levels in increasing order of privilege.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub enum MemberAccessLevel {
    Pull,
    Read,
    Write,
    Manage,
}

/// A member's access grant. The wire object carries both conditions and level,
/// even for an unconditional grant.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MemberAccess<C = ()> {
    pub conditions: Option<C>,
    pub level: MemberAccessLevel,
}

impl<C> MemberAccess<C> {
    pub const fn pull() -> Self {
        Self {
            conditions: None,
            level: MemberAccessLevel::Pull,
        }
    }

    pub const fn read() -> Self {
        Self {
            conditions: None,
            level: MemberAccessLevel::Read,
        }
    }

    pub const fn write() -> Self {
        Self {
            conditions: None,
            level: MemberAccessLevel::Write,
        }
    }

    pub const fn manage() -> Self {
        Self {
            conditions: None,
            level: MemberAccessLevel::Manage,
        }
    }
}

impl<C> fmt::Display for MemberAccess<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.level {
            MemberAccessLevel::Pull => "pull",
            MemberAccessLevel::Read => "read",
            MemberAccessLevel::Write => "write",
            MemberAccessLevel::Manage => "manage",
        })
    }
}
