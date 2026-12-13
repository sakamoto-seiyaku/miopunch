//! Private interactive bridge. Only NotificationHostStatus belongs in a snapshot.
use crate::NodeId;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::fmt;

#[derive(Clone, Copy, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct NotificationId(pub [u8; 16]);

impl fmt::Debug for NotificationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("NotificationId(..)")
    }
}

impl Serialize for NotificationId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use fmt::Write;
        let mut value = String::with_capacity(32);
        for b in self.0 {
            write!(value, "{b:02x}").unwrap();
        }
        serializer.serialize_str(&value)
    }
}

impl<'de> Deserialize<'de> for NotificationId {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        let s = String::deserialize(input)?;
        if s.len() != 32
            || !s
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(de::Error::custom("invalid notification id"));
        }
        let mut bytes = [0; 16];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).map_err(de::Error::custom)?;
        }
        Ok(Self(bytes))
    }
}

/// Canonical decimal string, including on the JS bridge.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd)]
pub struct NotificationCounter(pub u64);

impl Serialize for NotificationCounter {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for NotificationCounter {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        let s = String::deserialize(input)?;
        if let Ok(n) = s.parse::<u64>()
            && n.to_string() == s
        {
            return Ok(Self(n));
        }
        Err(de::Error::custom("invalid notification counter"))
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationPreviewPolicy {
    Always,
    #[default]
    WhenUnlocked,
    Never,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationCapabilityState {
    #[default]
    Unsupported,
    PermissionRequired,
    Denied,
    Detached,
    Suspended,
    Ready,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotificationHostStatus {
    pub enabled: bool,
    pub capture: NotificationCapabilityState,
    pub receive: NotificationCapabilityState,
    pub popup: NotificationCapabilityState,
    pub active_subscriptions: u16,
    pub visible_cards: u16,
}

/// User-private selectors, not a network ACL. None means all ordinary apps.
#[derive(Clone, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotificationPreferencesDto {
    pub enabled: bool,
    pub preview: NotificationPreviewPolicy,
    pub app_blocklist: Vec<String>,
    pub app_allowlist: Option<Vec<String>>,
    pub allow_dismiss: bool,
    pub allow_reply: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationDirection {
    Provide,
    Receive,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationSourceKind {
    Ordinary,
    MioCube,
    Mirror,
    Call,
    Alarm,
    Media,
    Navigation,
    System,
    Unknown,
}

/// The host maps OS keys to increasing lifetime numbers; never send an OS key.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotificationPostDto {
    pub lifetime: NotificationCounter,
    pub revision: NotificationCounter,
    pub app_id: String,
    pub app_name: String,
    pub title: Option<String>,
    pub preview: Option<String>,
    pub source: NotificationSourceKind,
    pub ongoing: bool,
    pub foreground_service: bool,
    pub clearable: bool,
    pub private_or_hidden: bool,
    pub sensitive: bool,
    /// Exactly one eligible free-form Android RemoteInput, checked by the host.
    pub single_remote_input: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationActionKind {
    Dismiss,
    Reply,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotificationActionDto {
    pub action_id: NotificationId,
    pub kind: NotificationActionKind,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum NotificationAction {
    Dismiss,
    Reply { text: String },
}

impl NotificationAction {
    pub fn kind(&self) -> NotificationActionKind {
        match self {
            Self::Dismiss => NotificationActionKind::Dismiss,
            Self::Reply { .. } => NotificationActionKind::Reply,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationActionOutcomeDto {
    Dispatched,
    ConfirmedRemoved,
    Stale,
    Denied,
    Unsupported,
    Failed,
    Unknown,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotificationCardDto {
    pub item_id: NotificationId,
    pub revision: NotificationCounter,
    pub app_name: String,
    pub title: Option<String>,
    pub preview: Option<String>,
    pub actions: Vec<NotificationActionDto>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotificationFeedItemDto {
    pub origin_device_id: NodeId,
    pub epoch: NotificationId,
    pub card: NotificationCardDto,
    pub remaining_ms: u32,
    pub action_remaining_ms: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum NotificationClickTarget {
    OpenDesktopStream { origin_device_id: NodeId },
    OpenDeviceDetail { origin_device_id: NodeId },
}

impl NotificationClickTarget {
    pub fn resolve(origin_device_id: NodeId, stream_permitted: bool) -> Self {
        if stream_permitted {
            Self::OpenDesktopStream { origin_device_id }
        } else {
            Self::OpenDeviceDetail { origin_device_id }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum NotificationIntent {
    HideLocal,
    Click,
    Act {
        action_id: NotificationId,
        action: NotificationAction,
    },
}

/// Bind the bridge to the authenticated session before dispatching any event.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum NotificationHostEvent {
    Ready {
        user_session: NotificationCounter,
    },
    Lost {
        user_session: NotificationCounter,
    },
    Preferences {
        user_session: NotificationCounter,
        peer: NodeId,
        direction: NotificationDirection,
        preferences: NotificationPreferencesDto,
    },
    Post {
        user_session: NotificationCounter,
        post: NotificationPostDto,
    },
    Remove {
        user_session: NotificationCounter,
        lifetime: NotificationCounter,
    },
    Intent {
        user_session: NotificationCounter,
        origin_device_id: NodeId,
        epoch: NotificationId,
        item_id: NotificationId,
        revision: NotificationCounter,
        intent: NotificationIntent,
    },
    Outcome {
        user_session: NotificationCounter,
        epoch: NotificationId,
        request_id: NotificationId,
        outcome: NotificationActionOutcomeDto,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum NotificationHostCommand {
    Show {
        user_session: NotificationCounter,
        item: NotificationFeedItemDto,
        popup: bool,
    },
    Hide {
        user_session: NotificationCounter,
        origin_device_id: NodeId,
        epoch: NotificationId,
        item_id: NotificationId,
    },
    ClearScope {
        user_session: NotificationCounter,
        origin_device_id: NodeId,
        epoch: NotificationId,
    },
    Pending {
        user_session: NotificationCounter,
        origin_device_id: NodeId,
        epoch: NotificationId,
        item_id: NotificationId,
        revision: NotificationCounter,
        request_id: NotificationId,
    },
    Invoke {
        user_session: NotificationCounter,
        recipient_device_id: NodeId,
        action_id: NotificationId,
        remaining_ms: u32,
        epoch: NotificationId,
        request_id: NotificationId,
        lifetime: NotificationCounter,
        revision: NotificationCounter,
        action: NotificationAction,
    },
    Result {
        user_session: NotificationCounter,
        origin_device_id: NodeId,
        epoch: NotificationId,
        request_id: NotificationId,
        outcome: NotificationActionOutcomeDto,
    },
    Navigate {
        user_session: NotificationCounter,
        target: NotificationClickTarget,
    },
}

macro_rules! private_debug {
    ($($name:ident),+) => {
        $(impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(concat!(stringify!($name), "(redacted)"))
            }
        })+
    };
}
private_debug!(
    NotificationPostDto,
    NotificationPreferencesDto,
    NotificationCardDto,
    NotificationAction
);

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disabled_without_status_and_private_payloads_stay_private() {
        let status: NotificationHostStatus = serde_json::from_str("{}").unwrap();
        assert_eq!(status, NotificationHostStatus::default());
        assert!(!status.enabled);
        let action = NotificationAction::Reply {
            text: "private".into(),
        };
        let cmd = NotificationHostCommand::Invoke {
            user_session: NotificationCounter(1),
            recipient_device_id: NodeId::from_bytes([1; 32]),
            action_id: NotificationId([2; 16]),
            remaining_ms: 100,
            epoch: NotificationId([3; 16]),
            request_id: NotificationId([4; 16]),
            lifetime: NotificationCounter(1),
            revision: NotificationCounter(1),
            action,
        };
        assert!(!format!("{cmd:?}").contains("private"));
        assert_eq!(
            serde_json::from_slice::<NotificationHostCommand>(&serde_json::to_vec(&cmd).unwrap())
                .unwrap(),
            cmd
        );
        let origin_device_id = NodeId::from_bytes([1; 32]);
        assert_eq!(
            NotificationClickTarget::resolve(origin_device_id, true),
            NotificationClickTarget::OpenDesktopStream { origin_device_id }
        );
        assert_eq!(
            NotificationClickTarget::resolve(origin_device_id, false),
            NotificationClickTarget::OpenDeviceDetail { origin_device_id }
        );
    }
}
