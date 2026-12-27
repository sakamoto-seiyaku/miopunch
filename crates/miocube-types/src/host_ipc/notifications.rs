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

const fn default_true() -> bool {
    true
}

const fn is_true(value: &bool) -> bool {
    *value
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotificationHostStatus {
    pub enabled: bool,
    pub capture: NotificationCapabilityState,
    pub receive: NotificationCapabilityState,
    pub popup: NotificationCapabilityState,
    pub active_subscriptions: u16,
    pub visible_cards: u16,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub sound_enabled: bool,
}

impl Default for NotificationHostStatus {
    fn default() -> Self {
        Self {
            enabled: false,
            capture: NotificationCapabilityState::default(),
            receive: NotificationCapabilityState::default(),
            popup: NotificationCapabilityState::default(),
            active_subscriptions: 0,
            visible_cards: 0,
            sound_enabled: true,
        }
    }
}

/// User-private selectors, not a network ACL. None means all ordinary apps.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotificationPreferencesDto {
    pub enabled: bool,
    pub preview: NotificationPreviewPolicy,
    pub app_blocklist: Vec<String>,
    pub app_allowlist: Option<Vec<String>>,
    /// Receive only, scoped to this peer. Display names can be shared by
    /// multiple apps; stable source app identifiers never cross devices.
    pub hidden_app_names: Vec<String>,
    pub allow_dismiss: bool,
    pub allow_reply: bool,
    #[serde(default = "default_true")]
    pub sound_enabled: bool,
}

impl Default for NotificationPreferencesDto {
    fn default() -> Self {
        Self {
            enabled: false,
            preview: NotificationPreviewPolicy::default(),
            app_blocklist: Vec::new(),
            app_allowlist: None,
            hidden_app_names: Vec::new(),
            allow_dismiss: false,
            allow_reply: false,
            sound_enabled: true,
        }
    }
}

impl NotificationPreferencesDto {
    /// Apply the origin's receive preferences before spending a popup slot
    /// or publishing a Show. Hiding locally never dismisses the original.
    pub fn should_present(&self, card: &NotificationCardDto) -> bool {
        self.enabled && !self.hidden_app_names.contains(&card.app_name)
    }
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
    /// Currently available actions, not a record of what was originally
    /// offered. A silent update may remove an action at the same revision.
    pub actions: Vec<NotificationActionDto>,
}

impl NotificationCardDto {
    /// Remove Reply without withdrawing the card or advancing its revision.
    /// Returns true only if Reply was present.
    pub fn revoke_reply(&mut self) -> bool {
        let before = self.actions.len();
        self.actions
            .retain(|action| action.kind != NotificationActionKind::Reply);
        self.actions.len() != before
    }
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
    OpenDesktopStreamViewOnly { origin_device_id: NodeId },
    OpenDeviceDetail { origin_device_id: NodeId },
}

impl NotificationClickTarget {
    pub fn resolve(origin_device_id: NodeId, stream_permitted: bool) -> Self {
        if stream_permitted {
            Self::OpenDesktopStreamViewOnly { origin_device_id }
        } else {
            Self::OpenDeviceDetail { origin_device_id }
        }
    }
}

/// One private, process-local drawer read. The visible set replaces the
/// previous one, even when empty. Lifetimes are remaining at the time of this
/// read. Transient events are drained separately from the visible-card budget.
/// Never serialize or place this in a host status snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NotificationDrawerSnapshot {
    pub user_session: NotificationCounter,
    pub items: Vec<NotificationFeedItemDto>,
    pub events: Vec<NotificationDrawerEvent>,
}

/// One-shot effects from the same user session as the drawer read.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NotificationDrawerEvent {
    /// Retire pending actions and local drawer state for this scope. The
    /// snapshot already reflects the current visible cards after the clear.
    ClearScope {
        origin_device_id: NodeId,
        epoch: NotificationId,
    },
    Pending {
        origin_device_id: NodeId,
        epoch: NotificationId,
        item_id: NotificationId,
        revision: NotificationCounter,
        request_id: NotificationId,
    },
    Result {
        origin_device_id: NodeId,
        epoch: NotificationId,
        request_id: NotificationId,
        outcome: NotificationActionOutcomeDto,
    },
    Navigate {
        target: NotificationClickTarget,
    },
}

impl NotificationDrawerEvent {
    /// Project only one-shot drawer effects for the current attached session.
    /// The host applies Show, Hide and ClearScope to its live set separately.
    pub fn from_command(
        session: NotificationCounter,
        command: &NotificationHostCommand,
    ) -> Option<Self> {
        match *command {
            NotificationHostCommand::ClearScope {
                user_session,
                origin_device_id,
                epoch,
            } if user_session == session => Some(Self::ClearScope {
                origin_device_id,
                epoch,
            }),
            NotificationHostCommand::Pending {
                user_session,
                origin_device_id,
                epoch,
                item_id,
                revision,
                request_id,
            } if user_session == session => Some(Self::Pending {
                origin_device_id,
                epoch,
                item_id,
                revision,
                request_id,
            }),
            NotificationHostCommand::Result {
                user_session,
                origin_device_id,
                epoch,
                request_id,
                outcome,
            } if user_session == session => Some(Self::Result {
                origin_device_id,
                epoch,
                request_id,
                outcome,
            }),
            NotificationHostCommand::Navigate {
                user_session,
                ref target,
            } if user_session == session => Some(Self::Navigate {
                target: target.clone(),
            }),
            _ => None,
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

/// Key for a pending, already consumed provider action. The private bridge
/// binds the user session and runtime; never send OS handles or reply text here.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotificationInvocation {
    pub recipient_device_id: NodeId,
    pub epoch: NotificationId,
    pub item_id: NotificationId,
    pub lifetime: NotificationCounter,
    pub revision: NotificationCounter,
    pub action_id: NotificationId,
    pub kind: NotificationActionKind,
    pub request_id: NotificationId,
}

/// One execution check, not an OS outcome. Only the original live gate can
/// grant it, once, and never extend the original deadline.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum NotificationInvocationDecision {
    Allowed { remaining_ms: std::num::NonZeroU32 },
    Stale,
    Denied,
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
    /// Recheck after dequeue, immediately before dispatching to the OS.
    CheckInvocation {
        user_session: NotificationCounter,
        invocation: NotificationInvocation,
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
        #[serde(default = "default_true", skip_serializing_if = "is_true")]
        sound_enabled: bool,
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
    /// A queued request alone does not authorize an OS operation.
    Invoke {
        user_session: NotificationCounter,
        recipient_device_id: NodeId,
        item_id: NotificationId,
        action_id: NotificationId,
        remaining_ms: u32,
        epoch: NotificationId,
        request_id: NotificationId,
        lifetime: NotificationCounter,
        revision: NotificationCounter,
        action: NotificationAction,
    },
    InvocationChecked {
        user_session: NotificationCounter,
        invocation: NotificationInvocation,
        decision: NotificationInvocationDecision,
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

impl NotificationHostCommand {
    /// Preserve the original invocation identity across a delayed bridge.
    pub fn invocation_check(&self) -> Option<NotificationHostEvent> {
        let Self::Invoke {
            user_session,
            recipient_device_id,
            item_id,
            action_id,
            epoch,
            request_id,
            lifetime,
            revision,
            action,
            ..
        } = self
        else {
            return None;
        };
        Some(NotificationHostEvent::CheckInvocation {
            user_session: *user_session,
            invocation: NotificationInvocation {
                recipient_device_id: *recipient_device_id,
                epoch: *epoch,
                item_id: *item_id,
                lifetime: *lifetime,
                revision: *revision,
                action_id: *action_id,
                kind: action.kind(),
                request_id: *request_id,
            },
        })
    }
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
    fn reply_revocation_preserves_the_card_revision_and_dismissal() {
        let dismiss = NotificationActionDto {
            action_id: NotificationId([2; 16]),
            kind: NotificationActionKind::Dismiss,
        };
        let mut card = NotificationCardDto {
            item_id: NotificationId([1; 16]),
            revision: NotificationCounter(7),
            app_name: "App".into(),
            title: None,
            preview: None,
            actions: vec![
                dismiss.clone(),
                NotificationActionDto {
                    action_id: NotificationId([3; 16]),
                    kind: NotificationActionKind::Reply,
                },
            ],
        };
        assert!(card.revoke_reply());
        assert!(!card.revoke_reply());
        assert_eq!(card.item_id, NotificationId([1; 16]));
        assert_eq!(card.revision, NotificationCounter(7));
        assert_eq!(card.actions, [dismiss]);
    }

    #[test]
    fn drawer_events_do_not_replay_across_user_sessions() {
        let session = NotificationCounter(1);
        let origin_device_id = NodeId::from_bytes([1; 32]);
        let epoch = NotificationId([1; 16]);
        let request_id = NotificationId([2; 16]);
        let result = NotificationHostCommand::Result {
            user_session: session,
            origin_device_id,
            epoch,
            request_id,
            outcome: NotificationActionOutcomeDto::Dispatched,
        };
        assert_eq!(
            NotificationDrawerEvent::from_command(session, &result),
            Some(NotificationDrawerEvent::Result {
                origin_device_id,
                epoch,
                request_id,
                outcome: NotificationActionOutcomeDto::Dispatched,
            })
        );
        assert_eq!(
            NotificationDrawerEvent::from_command(NotificationCounter(2), &result),
            None
        );
        let hide = NotificationHostCommand::Hide {
            user_session: session,
            origin_device_id,
            epoch,
            item_id: NotificationId([3; 16]),
        };
        assert_eq!(NotificationDrawerEvent::from_command(session, &hide), None);
    }

    #[test]
    fn hiding_by_display_name_is_per_origin_and_covers_all_namesakes() {
        let mut first = NotificationPreferencesDto {
            enabled: true,
            ..Default::default()
        };
        let other = first.clone();
        first.hidden_app_names.push("App".into());
        for n in [1, 2] {
            let card = NotificationCardDto {
                item_id: NotificationId([n; 16]),
                revision: NotificationCounter(1),
                app_name: "App".into(),
                title: None,
                preview: None,
                actions: vec![],
            };
            assert!(!first.should_present(&card));
            assert!(other.should_present(&card));
        }
    }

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
            item_id: NotificationId([5; 16]),
            action_id: NotificationId([2; 16]),
            remaining_ms: 100,
            epoch: NotificationId([3; 16]),
            request_id: NotificationId([4; 16]),
            lifetime: NotificationCounter(1),
            revision: NotificationCounter(1),
            action,
        };
        assert!(!format!("{cmd:?}").contains("private"));
        let check = cmd.invocation_check().unwrap();
        let json = serde_json::to_string(&check).unwrap();
        assert!(!json.contains("private"));
        let NotificationHostEvent::CheckInvocation {
            user_session,
            invocation,
        } = serde_json::from_str(&json).unwrap()
        else {
            panic!("expected invocation check");
        };
        assert_eq!(user_session, NotificationCounter(1));
        assert_eq!(invocation.item_id, NotificationId([5; 16]));
        assert_eq!(invocation.kind, NotificationActionKind::Reply);
        assert_eq!(invocation.epoch, NotificationId([3; 16]));
        assert_eq!(invocation.request_id, NotificationId([4; 16]));
        assert_eq!(
            serde_json::from_slice::<NotificationHostCommand>(&serde_json::to_vec(&cmd).unwrap())
                .unwrap(),
            cmd
        );
        let origin_device_id = NodeId::from_bytes([1; 32]);
        let target = NotificationClickTarget::resolve(origin_device_id, true);
        let wire = serde_json::json!({
            "open_desktop_stream_view_only": { "origin_device_id": origin_device_id }
        });
        assert_eq!(serde_json::to_value(&target).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<NotificationClickTarget>(wire).unwrap(),
            NotificationClickTarget::OpenDesktopStreamViewOnly { origin_device_id }
        );
        assert_eq!(
            NotificationClickTarget::resolve(origin_device_id, false),
            NotificationClickTarget::OpenDeviceDetail { origin_device_id }
        );
    }

    #[test]
    fn sound_enabled_defaults_true_and_roundtrips_cleanly() {
        let default_status = NotificationHostStatus::default();
        assert!(default_status.sound_enabled);
        let default_json = serde_json::to_value(&default_status).unwrap();
        assert!(default_json.get("sound_enabled").is_none());
        let decoded_status: NotificationHostStatus = serde_json::from_str("{}").unwrap();
        assert_eq!(decoded_status, default_status);
        assert!(decoded_status.sound_enabled);

        let muted_status = NotificationHostStatus {
            sound_enabled: false,
            ..Default::default()
        };
        let muted_json = serde_json::to_string(&muted_status).unwrap();
        assert!(muted_json.contains("\"sound_enabled\":false"));
        let decoded_muted: NotificationHostStatus = serde_json::from_str(&muted_json).unwrap();
        assert_eq!(decoded_muted, muted_status);
        assert!(!decoded_muted.sound_enabled);

        let default_prefs = NotificationPreferencesDto::default();
        assert!(default_prefs.sound_enabled);
        let decoded_prefs: NotificationPreferencesDto = serde_json::from_str("{}").unwrap();
        assert_eq!(decoded_prefs, default_prefs);
        assert!(decoded_prefs.sound_enabled);

        let muted_prefs = NotificationPreferencesDto {
            enabled: true,
            sound_enabled: false,
            ..Default::default()
        };
        let roundtrip: NotificationPreferencesDto =
            serde_json::from_str(&serde_json::to_string(&muted_prefs).unwrap()).unwrap();
        assert_eq!(roundtrip, muted_prefs);
        assert!(!roundtrip.sound_enabled);
    }
}
