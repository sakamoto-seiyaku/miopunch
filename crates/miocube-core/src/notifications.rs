//! Live member subscriptions. One serialized owner per node, on Native and WASM.
//! Time, a fresh process secret, authenticated access and OS observations are inputs.
//! No handles, persistence, wall clock or transport work lives in this module.
use crate::forwarding::ChannelRequest;
use miocube_types::{NetworkId, NodeId, notifications::*};
use serde::{Deserialize, Serialize};

pub const WIRE_VERSION: u8 = 1;
pub const MAX_WIRE_FRAME_BYTES: usize = 8 * 1024;
pub const MAX_APP_BYTES: usize = 96;
pub const MAX_TITLE_BYTES: usize = 192;
pub const MAX_PREVIEW_BYTES: usize = 512;
pub const MAX_REPLY_BYTES: usize = 1024;
pub const MAX_ACTIONS: usize = 2;
pub const MAX_CARDS: usize = 64;
pub const MAX_RECORDS: usize = 256;
pub const MAX_PENDING: usize = 32;
pub const MAX_SUBSCRIPTION_BYTES: usize = 256 * 1024;
pub const MAX_NODE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_SUBSCRIPTIONS: usize = MAX_NODE_BYTES / MAX_SUBSCRIPTION_BYTES;
pub const COALESCE_MS: u64 = 250;
pub const POPUP_WINDOW_MS: u64 = 10_000;
pub const MAX_POPUPS: usize = 3;
pub const CARD_TTL_MS: u64 = 300_000;
pub const ACTION_TTL_MS: u64 = 60_000;
pub const DISPLAY_LEASE_MS: u64 = 30_000;
pub const RECOVERY_MS: u64 = 60_000;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotificationsOpen {
    pub version: u8,
    pub channel: ChannelRequest,
}

impl NotificationsOpen {
    pub fn new(channel: ChannelRequest) -> Self {
        Self {
            version: WIRE_VERSION,
            channel,
        }
    }

    pub fn is_supported(&self) -> bool {
        self.version == WIRE_VERSION
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveItem {
    pub item_id: NotificationId,
    pub revision: NotificationCounter,
    pub remaining_ms: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum WireFrame {
    Subscribe {
        nonce: NotificationId,
        preview: NotificationPreviewPolicy,
        dismiss: bool,
        reply: bool,
    },
    Accepted {
        nonce: NotificationId,
        epoch: NotificationId,
        origin_device_id: NodeId,
    },
    Upsert {
        epoch: NotificationId,
        seq: NotificationCounter,
        birth: NotificationCounter,
        remaining_ms: u32,
        action_remaining_ms: u32,
        card: NotificationCardDto,
    },
    Withdraw {
        epoch: NotificationId,
        seq: NotificationCounter,
        item_id: NotificationId,
        revision: NotificationCounter,
    },
    Revalidate {
        epoch: NotificationId,
        nonce: NotificationId,
        generation: NotificationCounter,
        known: Vec<LiveItem>,
    },
    LiveSet {
        epoch: NotificationId,
        nonce: NotificationId,
        generation: NotificationCounter,
        barrier: NotificationCounter,
        live: Vec<LiveItem>,
    },
    LeaseChallenge {
        epoch: NotificationId,
        nonce: NotificationId,
    },
    LeaseRenewed {
        epoch: NotificationId,
        nonce: NotificationId,
    },
    Act {
        epoch: NotificationId,
        item_id: NotificationId,
        revision: NotificationCounter,
        action_id: NotificationId,
        request_id: NotificationId,
        action: NotificationAction,
    },
    ActionResult {
        epoch: NotificationId,
        request_id: NotificationId,
        outcome: NotificationActionOutcomeDto,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    version: u8,
    frame: WireFrame,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum WireError {
    #[error("invalid notification frame length")]
    Length,
    #[error("invalid notification frame")]
    Invalid,
}

pub fn frame_length(prefix: [u8; 4]) -> Result<usize, WireError> {
    let n = u32::from_be_bytes(prefix) as usize;
    if (1..=MAX_WIRE_FRAME_BYTES).contains(&n) {
        Ok(n)
    } else {
        Err(WireError::Length)
    }
}

fn valid_live(items: &[LiveItem]) -> bool {
    items.len() <= MAX_CARDS
        && items.iter().enumerate().all(|(i, item)| {
            item.revision.0 > 0
                && valid_ttl(item.remaining_ms)
                && !items[..i].iter().any(|other| other.item_id == item.item_id)
        })
}

fn valid_ttl(ttl: u32) -> bool {
    (1..=CARD_TTL_MS).contains(&u64::from(ttl))
}

fn clean(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && sanitize_text(s, max) == s
}

fn valid_action(action: &NotificationAction) -> bool {
    match action {
        NotificationAction::Dismiss => true,
        NotificationAction::Reply { text } => clean(text, MAX_REPLY_BYTES) && !is_sensitive(text),
    }
}

impl WireFrame {
    fn valid(&self) -> bool {
        match self {
            Self::Upsert {
                seq,
                birth,
                remaining_ms,
                action_remaining_ms,
                card,
                ..
            } => {
                let actions = &card.actions;
                (1..=seq.0).contains(&birth.0)
                    && card.revision.0 > 0
                    && valid_ttl(*remaining_ms)
                    && clean(&card.app_name, MAX_APP_BYTES)
                    && !is_sensitive(&card.app_name)
                    && !card.app_name.eq_ignore_ascii_case("MioCube")
                    && card
                        .title
                        .as_deref()
                        .is_none_or(|s| clean(s, MAX_TITLE_BYTES))
                    && card
                        .preview
                        .as_deref()
                        .is_none_or(|s| clean(s, MAX_PREVIEW_BYTES))
                    && !sensitive_pair(card.title.as_deref(), card.preview.as_deref())
                    && actions.is_empty() == (*action_remaining_ms == 0)
                    && u64::from(*action_remaining_ms) <= ACTION_TTL_MS
                    && action_remaining_ms <= remaining_ms
                    && actions.len() <= MAX_ACTIONS
                    && (actions.len() < 2
                        || (actions[0].kind != actions[1].kind
                            && actions[0].action_id != actions[1].action_id))
            }
            Self::Withdraw { seq, revision, .. } => seq.0 != 0 && revision.0 != 0,
            Self::Revalidate {
                generation, known, ..
            } => generation.0 != 0 && valid_live(known),
            Self::LiveSet {
                generation, live, ..
            } => generation.0 != 0 && valid_live(live),
            Self::Act {
                revision, action, ..
            } => revision.0 > 0 && valid_action(action),
            _ => true,
        }
    }

    /// The length counts JSON bytes only. No raw serde errors cross this boundary.
    pub fn encode(&self) -> Result<Vec<u8>, WireError> {
        if !self.valid() {
            return Err(WireError::Invalid);
        }
        let mut bytes = vec![0; 4];
        serde_json::to_writer(
            &mut bytes,
            &Envelope {
                version: WIRE_VERSION,
                frame: self.clone(),
            },
        )
        .map_err(|_| WireError::Invalid)?;
        let n = bytes.len() - 4;
        if n > MAX_WIRE_FRAME_BYTES {
            return Err(WireError::Length);
        }
        bytes[..4].copy_from_slice(&(n as u32).to_be_bytes());
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, WireError> {
        let (prefix, body) = bytes.split_first_chunk::<4>().ok_or(WireError::Length)?;
        if frame_length(*prefix)? != body.len() {
            return Err(WireError::Length);
        }
        // Decode directly first so duplicate keys cannot disappear in a Value.
        let envelope: Envelope = serde_json::from_slice(body).map_err(|_| WireError::Invalid)?;
        if envelope.version != WIRE_VERSION || !envelope.frame.valid() {
            return Err(WireError::Invalid);
        }
        // Reject positional struct arrays, alternate NodeId spellings and noncanonical
        // unit variants that serde would otherwise accept. Object key order is free.
        let shape: serde_json::Value =
            serde_json::from_slice(body).map_err(|_| WireError::Invalid)?;
        if serde_json::to_value(&envelope).map_err(|_| WireError::Invalid)? != shape {
            return Err(WireError::Invalid);
        }
        Ok(envelope.frame)
    }
}

fn unsafe_char(ch: char) -> bool {
    ch.is_control()
        || matches!(ch, '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}' |
        '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

pub fn sanitize_text(value: &str, max_bytes: usize) -> String {
    let mut out = String::new();
    for ch in value.chars().filter(|ch| !unsafe_char(*ch)) {
        if out.len() + ch.len_utf8() > max_bytes {
            break;
        }
        out.push(ch);
    }
    out.trim().to_owned()
}

/// Scan the complete field before truncation.
pub fn is_sensitive(text: &str) -> bool {
    sensitive_pair(None, Some(text))
}

fn leading_digits(text: &str) -> usize {
    text.bytes().take_while(u8::is_ascii_digit).count()
}

// A four-digit year would otherwise match a standalone code.
fn followed_by_month_day(tail: &str) -> bool {
    let Some(separator @ ('-' | '/' | '.' | '年')) = tail.chars().next() else {
        return false;
    };
    let month = &tail[separator.len_utf8()..];
    let n = leading_digits(month);
    if !(1..=2).contains(&n) || !matches!(month[..n].parse::<u8>(), Ok(1..=12)) {
        return false;
    }
    let middle = if separator == '年' { '月' } else { separator };
    let Some(day) = month[n..].strip_prefix(middle) else {
        return false;
    };
    let n = leading_digits(day);
    (1..=2).contains(&n) && matches!(day[..n].parse::<u8>(), Ok(1..=31))
}

fn has_otp_number(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut end = 0;
    let mut group_end = None;
    while end < bytes.len() {
        if !bytes[end].is_ascii_digit() {
            end += 1;
            continue;
        }
        let start = end;
        let len = leading_digits(&text[start..]);
        end += len;
        if (start > 0 && bytes[start - 1].is_ascii_alphanumeric())
            || bytes.get(end).is_some_and(u8::is_ascii_alphanumeric)
        {
            continue;
        }
        if len == 4 && followed_by_month_day(&text[end..]) {
            continue;
        }
        if (4..=8).contains(&len) {
            return true;
        }
        // A 4-digit group already qualifies alone; only 3+3 needs a pair.
        if len == 3 {
            if group_end.is_some_and(|prev| matches!(&text[prev..start], "-" | " ")) {
                return true;
            }
            group_end = Some(end);
        }
    }
    false
}

fn sensitive_pair(title: Option<&str>, preview: Option<&str>) -> bool {
    let (title, preview) = (title.unwrap_or_default(), preview.unwrap_or_default());
    if title.len().saturating_add(preview.len()) > MAX_WIRE_FRAME_BYTES {
        return true;
    }
    // Keywords can span fields; numeric runs and groups must not.
    let mut folded = String::new();
    for field in [title, preview] {
        let normalized: String = field
            .chars()
            .filter(|ch| !unsafe_char(*ch) || ch.is_whitespace())
            .map(|ch| match ch {
                '！'..='～' => char::from_u32(ch as u32 - 0xfee0).unwrap_or(ch),
                _ if ch.is_whitespace() => ' ',
                _ => ch,
            })
            .collect();
        if has_otp_number(&normalized) {
            return true;
        }
        folded.extend(normalized.chars().filter(|ch| ch.is_alphanumeric()));
    }
    folded.make_ascii_lowercase();
    [
        "otp",
        "passphrase",
        "recoverykey",
        "secret",
        "confirm",
        "cvv",
        "cvc",
        "passwordreset",
        "驗証",
        "校正码",
        "动态密码",
        "取件码",
        "取件碼",
        "通行码",
        "通行碼",
        "密钥",
        "金鑰",
        "code",
        "pin",
        "password",
        "passkey",
        "onetime",
        "verif",
        "auth",
        "login",
        "signin",
        "security",
        "payment",
        "paid",
        "pay",
        "bank",
        "transaction",
        "transfer",
        "cardnumber",
        "fraud",
        "2fa",
        "mfa",
        "验证",
        "驗證",
        "校验",
        "校驗",
        "动态码",
        "動態碼",
        "口令",
        "密码",
        "密碼",
        "安全",
        "登录",
        "登入",
        "支付",
        "付款",
        "扣款",
        "收款",
        "银行",
        "銀行",
        "交易",
        "转账",
        "轉帳",
        "转帐",
        "轉賬",
        "信用卡",
        "银行卡",
        "認證",
        "认证",
        "授权",
        "授權",
        "一次性",
        "取款",
        "消费",
        "消費",
        "風險",
        "风险",
        "sensitivecontenthidden",
        "敏感内容",
        "敏感內容",
    ]
    .iter()
    .any(|word| folded.contains(*word))
}

pub fn preview_allowed(
    policy: NotificationPreviewPolicy,
    source_unlocked: bool,
    recipient_unlocked: bool,
    sensitive: bool,
) -> bool {
    !sensitive
        && match policy {
            NotificationPreviewPolicy::Always => true,
            NotificationPreviewPolicy::WhenUnlocked => source_unlocked && recipient_unlocked,
            NotificationPreviewPolicy::Never => false,
        }
}

/// Platform observations before constructing a private Post. Absent facts
/// never imply an ordinary, public, dismissible notification.
#[derive(Clone, Copy, Debug, Default)]
pub struct NotificationOrigin {
    pub source: Option<NotificationSourceKind>,
    pub ongoing: Option<bool>,
    pub foreground_service: Option<bool>,
    pub clearable: Option<bool>,
    pub private_or_hidden: Option<bool>,
}

impl NotificationOrigin {
    pub fn eligible(self) -> bool {
        self.source == Some(NotificationSourceKind::Ordinary)
            && self.ongoing == Some(false)
            && self.foreground_service == Some(false)
            && self.clearable == Some(true)
            && self.private_or_hidden == Some(false)
    }
}

/// Apply once before crossing a private IPC boundary and again at fan-out.
/// A rejected update must be reported as a removal, not silently forgotten.
pub fn prepare_post(
    mut post: NotificationPostDto,
    preferences: &NotificationPreferencesDto,
    source_unlocked: bool,
    recipient_unlocked: bool,
) -> Option<NotificationPostDto> {
    let origin = NotificationOrigin {
        source: Some(post.source),
        ongoing: Some(post.ongoing),
        foreground_service: Some(post.foreground_service),
        clearable: Some(post.clearable),
        private_or_hidden: Some(post.private_or_hidden),
    };
    if !preferences.enabled
        || !origin.eligible()
        || post.lifetime.0 == 0
        || post.revision.0 == 0
        || !clean(&post.app_id, 256)
        || post.app_id.to_ascii_lowercase().contains("miocube")
        || preferences.app_blocklist.contains(&post.app_id)
        || preferences
            .app_allowlist
            .as_ref()
            .is_some_and(|apps| !apps.contains(&post.app_id))
    {
        return None;
    }
    post.sensitive |= sensitive_pair(post.title.as_deref(), post.preview.as_deref());
    if is_sensitive(&post.app_name) {
        post.app_name = "App".into();
        post.sensitive = true;
    }
    post.app_name = sanitize_text(&post.app_name, MAX_APP_BYTES);
    if post.app_name.is_empty() || post.app_name.eq_ignore_ascii_case("MioCube") {
        return None;
    }
    if preview_allowed(
        preferences.preview,
        source_unlocked,
        recipient_unlocked,
        post.sensitive,
    ) {
        post.title = post
            .title
            .map(|s| sanitize_text(&s, MAX_TITLE_BYTES))
            .filter(|s| !s.is_empty());
        post.preview = post
            .preview
            .map(|s| sanitize_text(&s, MAX_PREVIEW_BYTES))
            .filter(|s| !s.is_empty());
        if !sensitive_pair(post.title.as_deref(), post.preview.as_deref()) {
            return Some(post);
        }
        post.sensitive = true;
    }

    post.title = None;
    post.preview = None;
    post.single_remote_input = false;
    Some(post)
}

pub use miocube_types::notifications::NotificationDirection as Direction;

/// generation is assigned monotonically by the node owner, not a carrier number.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NotificationScope {
    pub peer: NodeId,
    pub direction: Direction,
    pub user_session: NotificationCounter,
    pub generation: NotificationCounter,
}

/// Verified local facts. Never deserialize this from a peer or a UI request.
#[derive(Debug)]
pub struct NotificationAccess {
    pub(crate) network: NetworkId,
    pub(crate) local: NodeId,
    pub(crate) scope: NotificationScope,
    pub(crate) preferences: NotificationPreferencesDto,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Suspension {
    Locked,
    UserChanged,
    PermissionLost,
    SuspendDesktopAppsForTrayExit,
    Detached,
}

#[derive(Debug)]
pub enum NotificationInput {
    Activate {
        user_session: NotificationCounter,
    },
    Suspend {
        user_session: NotificationCounter,
        reason: Suspension,
    },
    Open {
        scope: NotificationScope,
        access: NotificationAccess,
    },
    Revoke {
        scope: NotificationScope,
    },
    LocalPost {
        user_session: NotificationCounter,
        post: NotificationPostDto,
    },
    LocalRemove {
        user_session: NotificationCounter,
        lifetime: NotificationCounter,
    },
    PeerFrame {
        scope: NotificationScope,
        frame: WireFrame,
    },
    Interrupted {
        scope: NotificationScope,
    },
    Reconnected {
        scope: NotificationScope,
        generation: NotificationCounter,
    },
    LocalIntent {
        scope: NotificationScope,
        epoch: NotificationId,
        item_id: NotificationId,
        revision: NotificationCounter,
        intent: NotificationIntent,
        stream_permitted: bool,
    },
    ActionOutcome {
        scope: NotificationScope,
        epoch: NotificationId,
        request_id: NotificationId,
        outcome: NotificationActionOutcomeDto,
    },
    Tick,
}

#[derive(Debug, Eq, PartialEq)]
pub enum NotificationEffect {
    Send {
        scope: NotificationScope,
        frame: WireFrame,
    },
    Host {
        scope: NotificationScope,
        command: NotificationHostCommand,
    },
    CancelScope {
        scope: NotificationScope,
    },
    ClearScope {
        scope: NotificationScope,
        epoch: Option<NotificationId>,
    },
}

type Effects = Vec<NotificationEffect>;

struct Receipt {
    peer: NodeId,
    epoch: NotificationId,
    item_id: NotificationId,
    revision: NotificationCounter,
    request_id: NotificationId,
    delivered: bool,
    outcome: Option<NotificationActionOutcomeDto>,
}

/// Private feed buffer for one authenticated user generation. Drop it on
/// detach or user change. Scope clears retire cards, not unread results.
pub struct NotificationReceipts {
    user_session: NotificationCounter,
    requests: Vec<Receipt>,
}

impl NotificationReceipts {
    pub fn new(user_session: NotificationCounter) -> Self {
        Self {
            user_session,
            requests: Vec::new(),
        }
    }

    /// Observe Pending, Result and ClearScope in bridge order. A false
    /// return signals backpressure: drain the feed before retrying Pending.
    pub fn observe(&mut self, command: &NotificationHostCommand) -> bool {
        use NotificationHostCommand::*;
        match command {
            Pending {
                user_session,
                origin_device_id,
                epoch,
                item_id,
                revision,
                request_id,
            } if *user_session == self.user_session => {
                if self.requests.iter().any(|r| {
                    (r.peer, r.epoch, r.request_id) == (*origin_device_id, *epoch, *request_id)
                }) {
                    return true;
                }
                if self.requests.len() == MAX_RECORDS {
                    return false;
                }
                self.requests.push(Receipt {
                    peer: *origin_device_id,
                    epoch: *epoch,
                    item_id: *item_id,
                    revision: *revision,
                    request_id: *request_id,
                    delivered: false,
                    outcome: None,
                });
            }
            Result {
                user_session,
                origin_device_id,
                epoch,
                request_id,
                outcome,
            } if *user_session == self.user_session => {
                if let Some(receipt) = self.requests.iter_mut().find(|r| {
                    (r.peer, r.epoch, r.request_id) == (*origin_device_id, *epoch, *request_id)
                }) {
                    receipt.outcome.get_or_insert(*outcome);
                }
            }
            ClearScope {
                user_session,
                origin_device_id,
                epoch,
            } if *user_session == self.user_session => {
                for receipt in &mut self.requests {
                    if receipt.peer == *origin_device_id && receipt.epoch == *epoch {
                        receipt
                            .outcome
                            .get_or_insert(NotificationActionOutcomeDto::Unknown);
                    }
                }
            }
            _ => {}
        }
        true
    }

    pub fn drain(&mut self) -> Vec<NotificationHostCommand> {
        let user_session = self.user_session;
        let mut commands = Vec::new();
        self.requests.retain_mut(|receipt| {
            if !receipt.delivered {
                commands.push(NotificationHostCommand::Pending {
                    user_session,
                    origin_device_id: receipt.peer,
                    epoch: receipt.epoch,
                    item_id: receipt.item_id,
                    revision: receipt.revision,
                    request_id: receipt.request_id,
                });
                receipt.delivered = true;
            }
            if let Some(outcome) = receipt.outcome {
                commands.push(NotificationHostCommand::Result {
                    user_session,
                    origin_device_id: receipt.peer,
                    epoch: receipt.epoch,
                    request_id: receipt.request_id,
                    outcome,
                });
                return false;
            }
            true
        });
        commands
    }
}

struct IdSource {
    secret: [u8; 32],
    counter: u128,
}

impl IdSource {
    fn next(&mut self) -> NotificationId {
        self.counter += 1;
        let mut input = [0; 48];
        input[..32].copy_from_slice(&self.secret);
        input[32..].copy_from_slice(&self.counter.to_be_bytes());
        NotificationId(blake3::hash(&input).as_bytes()[..16].try_into().unwrap())
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Phase {
    Opening,
    Active,
    Interrupted,
    Revalidating,
}

struct Card {
    data: NotificationCardDto,
    // Source-only key; zero on the viewer.
    lifetime: NotificationCounter,
    birth: NotificationCounter,
    expires: u64,
    action_expires: u64,
    // Only the latest revision is retained during the fixed coalescing window.
    due: Option<u64>,
}

impl Card {
    fn live(&self, now: u64) -> LiveItem {
        LiveItem {
            item_id: self.data.item_id,
            revision: self.data.revision,
            remaining_ms: (self.expires - now) as u32,
        }
    }
    fn action_remaining(&self, now: u64) -> u32 {
        if self.data.actions.is_empty() {
            0
        } else {
            self.action_expires.min(self.expires).saturating_sub(now) as u32
        }
    }
    fn matches(&self, item: &LiveItem) -> bool {
        self.data.item_id == item.item_id && self.data.revision == item.revision
    }
}

struct InvocationToken {
    action_id: NotificationId,
    item_id: NotificationId,
    revision: NotificationCounter,
    checked: bool,
}

struct Request {
    id: NotificationId,
    token: Option<InvocationToken>,
    lifetime: NotificationCounter,
    kind: NotificationActionKind,
    deadline: u64,
    result: Option<NotificationActionOutcomeDto>,
}

struct Subscription {
    scope: NotificationScope,
    prefs: NotificationPreferencesDto,
    // Preserve the local choices even if the subscriber negotiated stricter values.
    local_choices: (NotificationPreviewPolicy, bool, bool),
    writing: bool,
    phase: Phase,
    nonce: NotificationId,
    epoch: Option<NotificationId>,
    seq: NotificationCounter,
    carrier: NotificationCounter,
    deadline: u64,
    challenge: Option<(NotificationId, u64)>,
    cards: Vec<Card>,
    tombstones: Vec<NotificationId>,
    requests: Vec<Request>,
}

const MAX_FILTER_BYTES: usize = 8192;
const MAX_FILTERS: usize = 128;

// Fixed admission slots include all Vec backing stores, with headroom for
// allocator rounding and node metadata. Text and filters are compacted on entry.
const _: () = {
    let reserved = size_of::<Subscription>()
        + MAX_CARDS
            * (size_of::<Card>()
                + MAX_APP_BYTES
                + MAX_TITLE_BYTES
                + MAX_PREVIEW_BYTES
                + MAX_ACTIONS * size_of::<NotificationActionDto>())
        + MAX_RECORDS * (size_of::<Request>() + size_of::<NotificationId>())
        + MAX_FILTERS * size_of::<String>()
        + MAX_FILTER_BYTES;
    assert!(reserved + 32 * 1024 <= MAX_SUBSCRIPTION_BYTES);
    assert!(MAX_SUBSCRIPTIONS * MAX_SUBSCRIPTION_BYTES <= MAX_NODE_BYTES);
};

pub(crate) fn valid_preferences(prefs: &NotificationPreferencesDto) -> bool {
    let allowed = prefs.app_allowlist.as_deref().unwrap_or_default();
    let hidden = &prefs.hidden_app_names;
    let sources = &prefs.app_blocklist;
    if !prefs.enabled
        || sources.len() + allowed.len() + hidden.len() > MAX_FILTERS
        || hidden.iter().any(|name| name.len() > MAX_APP_BYTES)
    {
        return false;
    }
    let mut total = 0;
    sources.iter().chain(allowed).chain(hidden).all(|s| {
        if !clean(s, 256) {
            return false;
        }
        total += s.len();
        total <= MAX_FILTER_BYTES
    })
}

/// The popup budget survives subscription replacement, including an epoch change.
#[derive(Default)]
struct Popups(Vec<(NodeId, u64)>);

impl Popups {
    fn take(&mut self, peer: NodeId, now: u64) -> bool {
        self.0.retain(|(_, t)| now - *t < POPUP_WINDOW_MS);
        if self.0.len() >= MAX_SUBSCRIPTIONS * MAX_POPUPS
            || self.0.iter().filter(|(id, _)| *id == peer).count() >= MAX_POPUPS
        {
            return false;
        }
        self.0.push((peer, now));
        true
    }
}

pub struct NotificationSync {
    network: NetworkId,
    local: NodeId,
    ids: IdSource,
    now: u64,
    user: NotificationCounter,
    active: bool,
    last_scope: NotificationCounter,
    last_lifetime: NotificationCounter,
    subscriptions: Vec<Subscription>,
    popups: Popups,
}

impl NotificationSync {
    /// Supply an independent, unpredictable 32-byte secret on every cold start.
    pub fn new(network: NetworkId, local: NodeId, secret: [u8; 32]) -> Self {
        Self {
            network,
            local,
            ids: IdSource { secret, counter: 0 },
            now: 0,
            user: NotificationCounter(0),
            active: false,
            last_scope: NotificationCounter(0),
            last_lifetime: NotificationCounter(0),
            subscriptions: Vec::with_capacity(MAX_SUBSCRIPTIONS),
            popups: Popups::default(),
        }
    }

    fn clear(&mut self, out: &mut Effects) {
        for mut sub in self.subscriptions.drain(..) {
            sub.cancel(out);
        }
        self.popups.0.clear();
        self.active = false;
    }

    fn open(&mut self, scope: NotificationScope, access: NotificationAccess, out: &mut Effects) {
        let prefs = access.preferences;
        if self.subscriptions.iter().any(|s| s.scope == scope) {
            return;
        }
        if scope.user_session != self.user
            || !self.active
            || scope.generation <= self.last_scope
            || scope.peer == self.local
            || access.network != self.network
            || access.local != self.local
            || access.scope != scope
            || self.subscriptions.len() >= MAX_SUBSCRIPTIONS
            || self
                .subscriptions
                .iter()
                .any(|s| s.scope.peer == scope.peer && s.scope.direction == scope.direction)
        {
            out.push(NotificationEffect::CancelScope { scope });
            return;
        }
        self.last_scope = scope.generation;
        let nonce = self.ids.next();
        let sub = Subscription {
            scope,
            local_choices: (prefs.preview, prefs.allow_dismiss, prefs.allow_reply),
            prefs,
            writing: false,
            phase: Phase::Opening,
            nonce,
            epoch: None,
            seq: NotificationCounter(0),
            carrier: NotificationCounter(0),
            deadline: self.now.saturating_add(DISPLAY_LEASE_MS),
            challenge: None,
            cards: Vec::with_capacity(MAX_CARDS),
            tombstones: Vec::with_capacity(MAX_RECORDS),
            requests: Vec::with_capacity(MAX_RECORDS),
        };
        if scope.direction == Direction::Receive {
            sub.send(
                WireFrame::Subscribe {
                    nonce,
                    preview: sub.prefs.preview,
                    dismiss: sub.prefs.allow_dismiss,
                    reply: sub.prefs.allow_reply,
                },
                out,
            );
        }
        self.subscriptions.push(sub);
    }

    /// Stamp each queued frame under the same owner lock as step().
    pub fn write_carrier(&self, scope: NotificationScope) -> Option<NotificationCounter> {
        self.subscriptions
            .iter()
            .find(|sub| sub.scope == scope && sub.phase != Phase::Interrupted)
            .map(|sub| sub.carrier)
    }

    /// The single writer must discard stale queue entries before touching
    /// the channel. Interrupting a started write retires the subscription.
    pub fn begin_write(&mut self, scope: NotificationScope, carrier: NotificationCounter) -> bool {
        let Some(sub) = self.subscriptions.iter_mut().find(|sub| sub.scope == scope) else {
            return false;
        };
        if sub.writing || sub.phase == Phase::Interrupted || sub.carrier != carrier {
            return false;
        }
        sub.writing = true;
        true
    }

    /// Call only after the entire frame has passed to the business channel.
    /// On failure or cancellation, revoke instead. No application replay.
    pub fn finish_write(&mut self, scope: NotificationScope, carrier: NotificationCounter) -> bool {
        self.subscriptions
            .iter_mut()
            .find(|sub| sub.scope == scope && sub.carrier == carrier)
            .is_some_and(|sub| std::mem::take(&mut sub.writing))
    }

    /// Consume the final dispatch right immediately before the OS call.
    /// Mint access again from the current policy and private preferences,
    /// never from a cached opening decision. The OS still checks its handle.
    pub fn check_invocation(
        &mut self,
        now_ms: u64,
        access: Option<NotificationAccess>,
        invocation: NotificationInvocation,
    ) -> NotificationInvocationDecision {
        use NotificationInvocationDecision::*;
        self.now = self.now.max(now_ms);
        let now = self.now;
        let Some(access) = access else {
            return Denied;
        };
        let scope = access.scope;
        if !self.active
            || access.network != self.network
            || access.local != self.local
            || scope.user_session != self.user
            || scope.direction != Direction::Provide
            || scope.peer != invocation.recipient_device_id
        {
            return Denied;
        }
        let Some(sub) = self.subscriptions.iter_mut().find(|sub| {
            sub.scope == scope
                && sub.phase == Phase::Active
                && sub.epoch == Some(invocation.epoch)
                && now < sub.deadline
        }) else {
            return Stale;
        };
        let current = &access.preferences;
        if sub.local_choices != (current.preview, current.allow_dismiss, current.allow_reply)
            || current.app_allowlist != sub.prefs.app_allowlist
            || current.app_blocklist != sub.prefs.app_blocklist
            || current.hidden_app_names != sub.prefs.hidden_app_names
        {
            return Denied;
        }
        let Some(request) = sub.requests.iter_mut().find(|r| {
            r.id == invocation.request_id
                && r.lifetime == invocation.lifetime
                && r.kind == invocation.kind
                && r.result.is_none()
                && now < r.deadline
        }) else {
            return Stale;
        };
        let Some(token) = request.token.as_mut() else {
            return Stale;
        };
        if token.checked
            || token.action_id != invocation.action_id
            || token.item_id != invocation.item_id
            || token.revision != invocation.revision
        {
            return Stale;
        }
        let Some(card) = sub.cards.iter().find(|card| {
            card.lifetime == invocation.lifetime
                && card.data.item_id == invocation.item_id
                && card.data.revision == invocation.revision
                && card.due.is_none()
        }) else {
            return Stale;
        };
        let deadline = card
            .action_expires
            .min(card.expires)
            .min(sub.deadline)
            .min(request.deadline);
        match std::num::NonZeroU32::new(deadline.saturating_sub(now) as u32) {
            Some(remaining_ms) => {
                token.checked = true;
                Allowed { remaining_ms }
            }
            None => Stale,
        }
    }

    /// Drive Tick even when the network is idle. Dispatch effects in order, with
    /// a final permit/session check immediately before each external side effect.
    pub fn step(&mut self, now_ms: u64, input: NotificationInput) -> Vec<NotificationEffect> {
        use NotificationInput::*;
        self.now = self.now.max(now_ms);
        let now = self.now;
        let mut out = vec![];
        match &input {
            Activate { user_session } if *user_session > self.user => {
                self.clear(&mut out);
                self.user = *user_session;
                self.active = true;
                self.last_lifetime = NotificationCounter(0);
                return out;
            }
            Suspend { user_session, .. } if *user_session == self.user => {
                self.clear(&mut out);
                return out;
            }
            _ => {}
        }
        if let LocalRemove {
            user_session,
            lifetime,
        } = &input
            && *user_session == self.user
        {
            self.last_lifetime = self.last_lifetime.max(*lifetime);
        }
        let fresh = if let LocalPost { user_session, post } = &input
            && *user_session == self.user
        {
            let new = post.lifetime > self.last_lifetime && post.revision.0 == 1;
            self.last_lifetime = self.last_lifetime.max(post.lifetime);
            new
        } else {
            false
        };
        let mut removed = None;
        self.subscriptions.retain_mut(|sub| {
            let scope = sub.scope;
            if matches!(&input, Revoke {scope:s} if *s==scope) || now >= sub.deadline {
                sub.cancel(&mut out);
                return false;
            }
            if matches!(&input, Interrupted { scope:s } if *s == scope) {
                if !sub.interrupt(now, &mut out) {
                    sub.cancel(&mut out);
                    return false;
                }
                sub.expire(now, &mut out);
                return true;
            }
            sub.expire(now, &mut out);
            let keep = match &input {
                Reconnected {
                    scope: s,
                    generation,
                } if *s == scope => sub.reconnect(*generation, now, &mut self.ids, &mut out),
                PeerFrame { scope: s, frame } if *s == scope => {
                    frame.valid()
                        && sub.receive(
                            frame,
                            self.local,
                            now,
                            &mut self.ids,
                            &mut self.popups,
                            &mut out,
                        )
                }
                LocalPost { user_session, post }
                    if *user_session == self.user && sub.provider() =>
                {
                    sub.post(post, fresh, now, &mut self.ids, &mut out)
                }
                LocalRemove {
                    user_session,
                    lifetime,
                } if *user_session == self.user && sub.provider() => {
                    sub.remove(*lifetime, true, &mut out);
                    true
                }
                LocalIntent {
                    scope: s,
                    epoch,
                    item_id,
                    revision,
                    intent,
                    stream_permitted,
                } if *s == scope && !sub.provider() && sub.epoch == Some(*epoch) => {
                    if sub.phase != Phase::Active
                        && !matches!(intent, NotificationIntent::Act { .. })
                    {
                        return true;
                    }
                    sub.intent(
                        *item_id,
                        *revision,
                        intent,
                        *stream_permitted,
                        now,
                        &mut self.ids,
                        &mut out,
                    );
                    true
                }
                ActionOutcome {
                    scope: s,
                    epoch,
                    request_id,
                    outcome,
                } if *s == scope
                    && sub.provider()
                    && sub.epoch == Some(*epoch)
                    && sub.phase == Phase::Active =>
                {
                    let success = matches!(
                        outcome,
                        NotificationActionOutcomeDto::Dispatched
                            | NotificationActionOutcomeDto::ConfirmedRemoved
                    );
                    if !success
                        || sub.requests.iter().any(|request| {
                            request.id == *request_id
                                && request.token.as_ref().is_some_and(|t| t.checked)
                        })
                    {
                        removed = sub.complete(*request_id, *outcome, &mut out);
                    }
                    true
                }
                Tick => {
                    sub.tick(now, &mut self.ids, &mut out);
                    true
                }
                _ => true,
            };
            if !keep {
                sub.cancel(&mut out);
            }
            keep
        });
        if let Some(lifetime) = removed {
            for sub in &mut self.subscriptions {
                if sub.provider() {
                    sub.remove(lifetime, true, &mut out);
                }
            }
        }
        if let Open { scope, access } = input {
            self.open(scope, access, &mut out);
        }
        out
    }
}

impl Subscription {
    fn provider(&self) -> bool {
        self.scope.direction == Direction::Provide
    }

    fn send(&self, frame: WireFrame, out: &mut Effects) {
        out.push(NotificationEffect::Send {
            scope: self.scope,
            frame,
        });
    }
    fn host(&self, command: NotificationHostCommand, out: &mut Effects) {
        out.push(NotificationEffect::Host {
            scope: self.scope,
            command,
        });
    }
    fn clear(&self, out: &mut Effects) {
        out.push(NotificationEffect::ClearScope {
            scope: self.scope,
            epoch: self.epoch,
        });
    }
    fn cancel(&mut self, out: &mut Effects) {
        self.unknown(out);
        out.push(NotificationEffect::CancelScope { scope: self.scope });
        self.clear(out);
    }

    fn hide(&self, item_id: NotificationId, out: &mut Effects) {
        self.host(
            NotificationHostCommand::Hide {
                user_session: self.scope.user_session,
                origin_device_id: self.scope.peer,
                epoch: self.epoch.unwrap(),
                item_id,
            },
            out,
        );
    }
    fn show(&self, card: &Card, now: u64, popup: bool, out: &mut Effects) {
        let item = NotificationFeedItemDto {
            origin_device_id: self.scope.peer,
            epoch: self.epoch.unwrap(),
            card: card.data.clone(),
            remaining_ms: (card.expires - now) as u32,
            action_remaining_ms: card.action_remaining(now),
        };
        self.host(
            NotificationHostCommand::Show {
                user_session: self.scope.user_session,
                item,
                popup,
            },
            out,
        );
    }
    // The high-water mark protects evicted tombstones. Never evict a live request.
    fn reserve_record(&mut self) -> bool {
        if self.requests.len() == MAX_RECORDS {
            return false;
        }
        if self.tombstones.len() + self.requests.len() == MAX_RECORDS {
            self.tombstones.remove(0);
        }
        true
    }

    fn remember(&mut self, item_id: NotificationId) {
        if !self.reserve_record() {
            return;
        }
        self.tombstones.push(item_id);
    }

    fn expire(&mut self, now: u64, out: &mut Effects) {
        for i in (0..self.cards.len()).rev() {
            if now >= self.cards[i].expires {
                self.retire(i, out);
            } else if now >= self.cards[i].action_expires
                && self.cards[i].due.is_none()
                && !self.cards[i].data.actions.is_empty()
            {
                self.cards[i].data.actions.clear();
                if !self.provider() && self.phase == Phase::Active {
                    self.show(&self.cards[i], now, false, out);
                }
            }
        }
        for i in 0..self.requests.len() {
            if self.requests[i].deadline <= now && self.requests[i].result.is_none() {
                self.complete(
                    self.requests[i].id,
                    NotificationActionOutcomeDto::Unknown,
                    out,
                );
            }
        }
        self.requests.retain(|r| r.deadline > now);
    }

    fn retire(&mut self, index: usize, out: &mut Effects) {
        let card = self.cards.swap_remove(index);
        let item_id = card.data.item_id;
        self.remember(item_id);
        if self.phase != Phase::Active {
            return;
        }
        if !self.provider() {
            self.hide(item_id, out);
        } else if card.birth.0 != 0 {
            self.seq.0 += 1;
            self.send(
                WireFrame::Withdraw {
                    epoch: self.epoch.unwrap(),
                    seq: self.seq,
                    item_id,
                    revision: NotificationCounter(card.data.revision.0.saturating_add(1)),
                },
                out,
            );
        }
    }

    fn remove(&mut self, lifetime: NotificationCounter, confirmed: bool, out: &mut Effects) {
        if confirmed {
            for i in 0..self.requests.len() {
                let r = &self.requests[i];
                if r.lifetime == lifetime
                    && r.kind == NotificationActionKind::Dismiss
                    && r.result.is_none()
                {
                    self.complete(r.id, NotificationActionOutcomeDto::ConfirmedRemoved, out);
                }
            }
        }
        if let Some(i) = self.cards.iter().position(|c| c.lifetime == lifetime) {
            self.retire(i, out);
        }
    }

    fn post(
        &mut self,
        post: &NotificationPostDto,
        fresh: bool,
        now: u64,
        ids: &mut IdSource,
        out: &mut Effects,
    ) -> bool {
        let index = self.cards.iter().position(|c| c.lifetime == post.lifetime);
        if let Some(i) = index {
            if self.cards[i].data.revision >= post.revision {
                return true;
            }
        } else if !fresh || self.cards.len() >= MAX_CARDS {
            return true;
        }
        if self.phase != Phase::Active {
            self.remove(post.lifetime, false, out);
            return true;
        }
        let Some(post) = prepare_post(post.clone(), &self.prefs, true, true) else {
            self.remove(post.lifetime, false, out);
            return true;
        };
        let old = index.map(|i| &self.cards[i]);
        let pending = old.and_then(|c| c.due);
        if pending.is_none() && self.cards.iter().filter(|c| c.due.is_some()).count() >= MAX_PENDING
        {
            // Drop an unsent offer. Never leave a stale delivered revision actionable.
            self.remove(post.lifetime, false, out);
            return true;
        }
        let mut actions = Vec::with_capacity(MAX_ACTIONS);
        if self.prefs.allow_dismiss {
            actions.push(NotificationActionDto {
                action_id: ids.next(),
                kind: NotificationActionKind::Dismiss,
            });
        }
        if self.prefs.allow_reply && post.single_remote_input {
            actions.push(NotificationActionDto {
                action_id: ids.next(),
                kind: NotificationActionKind::Reply,
            });
        }
        let data = NotificationCardDto {
            item_id: old.map_or_else(|| ids.next(), |c| c.data.item_id),
            revision: post.revision,
            app_name: post.app_name,
            title: post.title,
            preview: post.preview,
            actions,
        };
        let card = Card {
            data,
            lifetime: post.lifetime,
            birth: old.map_or(NotificationCounter(0), |c| c.birth),
            expires: old.map_or_else(|| now.saturating_add(CARD_TTL_MS), |c| c.expires),
            action_expires: now.saturating_add(ACTION_TTL_MS),
            due: Some(pending.unwrap_or_else(|| now.saturating_add(COALESCE_MS))),
        };
        if let Some(i) = index {
            self.cards[i] = card;
        } else {
            self.cards.push(card);
        }
        true
    }

    fn tick(&mut self, now: u64, ids: &mut IdSource, out: &mut Effects) {
        if self.phase != Phase::Active {
            return;
        }
        let epoch = self.epoch.unwrap();
        if self.provider() {
            for card in &mut self.cards {
                if card.due.is_none_or(|due| now < due) {
                    continue;
                }
                card.due = None;
                if card.action_expires <= now {
                    card.data.actions.clear();
                }
                self.seq.0 += 1;
                if card.birth.0 == 0 {
                    card.birth = self.seq;
                }
                out.push(NotificationEffect::Send {
                    scope: self.scope,
                    frame: WireFrame::Upsert {
                        epoch,
                        seq: self.seq,
                        birth: card.birth,
                        remaining_ms: (card.expires - now) as u32,
                        action_remaining_ms: card.action_remaining(now),
                        card: card.data.clone(),
                    },
                });
            }
        } else if self.challenge.is_none() && self.deadline - now <= DISPLAY_LEASE_MS / 2 {
            let nonce = ids.next();
            self.challenge = Some((nonce, now));
            self.send(WireFrame::LeaseChallenge { epoch, nonce }, out);
        }
    }

    fn interrupt(&mut self, now: u64, out: &mut Effects) -> bool {
        // An in-flight write may already have handed a prefix to the
        // ordered byte stream. Never resume that frame on a replacement.
        if self.writing || self.phase == Phase::Opening {
            return false;
        }
        if self.phase == Phase::Active {
            self.deadline = now.saturating_add(RECOVERY_MS);
        }
        self.phase = Phase::Interrupted;
        self.challenge = None;
        self.cards.retain(|c| c.due.is_none());
        for c in &mut self.cards {
            c.data.actions.clear();
        }
        self.unknown(out);
        self.clear(out);
        true
    }

    fn retain_live(&mut self, items: &[LiveItem], now: u64) {
        self.cards.retain_mut(|c| {
            let Some(item) = items.iter().find(|k| c.matches(k)) else {
                return false;
            };
            c.expires = c.expires.min(now.saturating_add(item.remaining_ms.into()));
            true
        });
    }

    fn reconnect(
        &mut self,
        generation: NotificationCounter,
        now: u64,
        ids: &mut IdSource,
        out: &mut Effects,
    ) -> bool {
        if generation <= self.carrier {
            return true;
        }
        if self.phase != Phase::Interrupted {
            return false;
        }
        self.carrier = generation;
        self.phase = Phase::Revalidating;
        if !self.provider() {
            self.nonce = ids.next();
            self.challenge = Some((self.nonce, now));
            self.send(
                WireFrame::Revalidate {
                    epoch: self.epoch.unwrap(),
                    nonce: self.nonce,
                    generation,
                    known: self.cards.iter().map(|c| c.live(now)).collect(),
                },
                out,
            );
        }
        true
    }

    fn receive(
        &mut self,
        frame: &WireFrame,
        local: NodeId,
        now: u64,
        ids: &mut IdSource,
        popups: &mut Popups,
        out: &mut Effects,
    ) -> bool {
        use WireFrame::*;
        if self.phase == Phase::Interrupted {
            return true;
        }
        if self.phase == Phase::Opening {
            let epoch = match frame {
                Subscribe {
                    nonce,
                    preview,
                    dismiss,
                    reply,
                } if self.provider() => {
                    self.prefs.allow_dismiss &= *dismiss;
                    self.prefs.allow_reply &= *reply;
                    self.prefs.preview = stricter(self.prefs.preview, *preview);
                    let epoch = ids.next();
                    self.send(
                        Accepted {
                            nonce: *nonce,
                            epoch,
                            origin_device_id: local,
                        },
                        out,
                    );
                    epoch
                }
                Accepted {
                    nonce,
                    epoch,
                    origin_device_id,
                } if !self.provider()
                    && *nonce == self.nonce
                    && *origin_device_id == self.scope.peer =>
                {
                    *epoch
                }
                _ => return false,
            };
            self.epoch = Some(epoch);
            self.phase = Phase::Active;
            self.deadline = now.saturating_add(DISPLAY_LEASE_MS);
            return true;
        }
        let current = self.epoch.unwrap();
        if self.phase == Phase::Revalidating {
            match frame {
                Revalidate {
                    epoch,
                    nonce,
                    generation,
                    known,
                } if self.provider() && *epoch == current && *generation == self.carrier => {
                    self.retain_live(known, now);
                    self.send(
                        LiveSet {
                            epoch: current,
                            nonce: *nonce,
                            generation: *generation,
                            barrier: self.seq,
                            live: self.cards.iter().map(|c| c.live(now)).collect(),
                        },
                        out,
                    );
                }
                LiveSet {
                    epoch,
                    nonce,
                    generation,
                    barrier,
                    live,
                } if !self.provider()
                    && *epoch == current
                    && *nonce == self.nonce
                    && *generation == self.carrier
                    && *barrier >= self.seq =>
                {
                    let Some((_, sent)) = self.challenge.take() else {
                        return false;
                    };
                    if now - sent >= DISPLAY_LEASE_MS {
                        return false;
                    }
                    self.deadline = sent.saturating_add(DISPLAY_LEASE_MS);
                    self.seq = *barrier;
                    self.retain_live(live, now);
                    for card in &self.cards {
                        self.show(card, now, false, out);
                    }
                }
                // The old carrier's ordered tail is not a new delivery or action.
                _ => return true,
            }
            self.phase = Phase::Active;
            if self.provider() {
                self.deadline = now.saturating_add(DISPLAY_LEASE_MS);
            }
            return true;
        }
        match frame {
            LeaseChallenge { epoch, nonce } if self.provider() && *epoch == current => {
                self.deadline = now.saturating_add(DISPLAY_LEASE_MS);
                self.send(
                    LeaseRenewed {
                        epoch: *epoch,
                        nonce: *nonce,
                    },
                    out,
                );
            }
            LeaseRenewed { epoch, nonce } if !self.provider() && *epoch == current => {
                if let Some((expected, sent)) = self.challenge
                    && *nonce == expected
                {
                    self.deadline = sent.saturating_add(DISPLAY_LEASE_MS);
                    self.challenge = None;
                }
            }
            Upsert {
                epoch,
                seq,
                birth,
                remaining_ms,
                action_remaining_ms,
                card,
            } if !self.provider() && *epoch == current => {
                if *seq <= self.seq {
                    return true;
                }
                if seq.0 != self.seq.0 + 1 {
                    return false;
                }
                self.seq = *seq;
                let old = self
                    .cards
                    .iter()
                    .position(|c| c.data.item_id == card.item_id);
                let mut expires = now.saturating_add(u64::from(*remaining_ms));
                if let Some(i) = old {
                    let prior = &self.cards[i];
                    if prior.birth != *birth {
                        return false;
                    }
                    if prior.data.revision >= card.revision {
                        return true;
                    }
                    expires = expires.min(prior.expires);
                } else if birth != seq || self.tombstones.contains(&card.item_id) {
                    // Hidden, expired or unknown lifetime. Even after tombstone eviction
                    // an update cannot mint a new lifetime using an old birth sequence.
                    return true;
                }
                if !self.prefs.should_present(card) {
                    if let Some(i) = old {
                        self.retire(i, out);
                    } else {
                        self.remember(card.item_id);
                    }
                    return true;
                }
                if old.is_none() && self.cards.len() == MAX_CARDS {
                    return false;
                }
                let mut data = card.clone();
                if self.prefs.preview == NotificationPreviewPolicy::Never {
                    data.title = None;
                    data.preview = None;
                }
                data.actions.retain(|a| match a.kind {
                    NotificationActionKind::Dismiss => self.prefs.allow_dismiss,
                    NotificationActionKind::Reply => {
                        self.prefs.allow_reply
                            && self.prefs.preview != NotificationPreviewPolicy::Never
                    }
                });
                let entry = Card {
                    data,
                    lifetime: NotificationCounter(0),
                    birth: *birth,
                    expires,
                    action_expires: expires.min(now.saturating_add((*action_remaining_ms).into())),
                    due: None,
                };
                self.show(
                    &entry,
                    now,
                    old.is_none() && popups.take(self.scope.peer, now),
                    out,
                );
                if let Some(i) = old {
                    self.cards[i] = entry;
                } else {
                    self.cards.push(entry);
                }
            }
            Withdraw {
                epoch,
                seq,
                item_id,
                revision,
            } if !self.provider() && *epoch == current => {
                if *seq <= self.seq {
                    return true;
                }
                if seq.0 != self.seq.0 + 1 {
                    return false;
                }
                self.seq = *seq;
                if let Some(i) = self
                    .cards
                    .iter()
                    .position(|c| c.data.item_id == *item_id && c.data.revision <= *revision)
                {
                    self.retire(i, out);
                } else {
                    self.remember(*item_id);
                }
            }
            Act {
                epoch,
                item_id,
                revision,
                action_id,
                request_id,
                action,
            } if self.provider() && *epoch == current => {
                self.act(
                    *item_id,
                    *revision,
                    *action_id,
                    *request_id,
                    action,
                    now,
                    out,
                );
            }
            ActionResult {
                epoch,
                request_id,
                outcome,
            } if !self.provider() && *epoch == current => {
                self.complete(*request_id, *outcome, out);
            }
            _ => return false,
        }
        true
    }

    fn intent(
        &mut self,
        item_id: NotificationId,
        revision: NotificationCounter,
        intent: &NotificationIntent,
        stream_permitted: bool,
        now: u64,
        ids: &mut IdSource,
        out: &mut Effects,
    ) {
        let user_session = self.scope.user_session;
        let epoch = self.epoch.unwrap();
        let index = self
            .cards
            .iter()
            .position(|c| c.data.item_id == item_id && c.data.revision == revision);
        match intent {
            NotificationIntent::HideLocal => {
                if let Some(i) = index {
                    self.retire(i, out);
                }
            }
            NotificationIntent::Click if index.is_some() => {
                let target = NotificationClickTarget::resolve(self.scope.peer, stream_permitted);
                self.host(
                    NotificationHostCommand::Navigate {
                        user_session,
                        target,
                    },
                    out,
                );
            }
            NotificationIntent::Click => {}
            NotificationIntent::Act { action_id, action } => {
                let request_id = ids.next();
                self.host(
                    NotificationHostCommand::Pending {
                        user_session,
                        origin_device_id: self.scope.peer,
                        epoch,
                        item_id,
                        revision,
                        request_id,
                    },
                    out,
                );
                if self.phase != Phase::Active {
                    self.result(request_id, NotificationActionOutcomeDto::Unknown, out);
                    return;
                }
                let mut action = action.clone();
                if let NotificationAction::Reply { text } = &mut action {
                    if is_sensitive(text) || text.len() > MAX_REPLY_BYTES {
                        self.result(request_id, NotificationActionOutcomeDto::Denied, out);
                        return;
                    }
                    *text = sanitize_text(text, MAX_REPLY_BYTES);
                }
                if !valid_action(&action) || !self.reserve_record() {
                    self.result(request_id, NotificationActionOutcomeDto::Denied, out);
                    return;
                }
                let Some(i) = index else {
                    self.result(request_id, NotificationActionOutcomeDto::Stale, out);
                    return;
                };
                if !consume(&mut self.cards[i], *action_id, action.kind(), now) {
                    self.result(request_id, NotificationActionOutcomeDto::Stale, out);
                    return;
                }
                self.show(&self.cards[i], now, false, out);
                self.requests.push(Request {
                    id: request_id,
                    token: None,
                    lifetime: NotificationCounter(0),
                    kind: action.kind(),
                    deadline: now.saturating_add(ACTION_TTL_MS),
                    result: None,
                });
                self.send(
                    WireFrame::Act {
                        epoch,
                        item_id,
                        revision,
                        action_id: *action_id,
                        request_id,
                        action,
                    },
                    out,
                );
            }
        }
    }

    fn act(
        &mut self,
        item_id: NotificationId,
        revision: NotificationCounter,
        action_id: NotificationId,
        request_id: NotificationId,
        action: &NotificationAction,
        now: u64,
        out: &mut Effects,
    ) {
        use NotificationActionOutcomeDto::*;
        if let Some(r) = self.requests.iter().find(|r| r.id == request_id) {
            if let Some(outcome) = r.result {
                self.result(request_id, outcome, out);
            }
            return;
        }
        if !self.reserve_record() {
            self.result(request_id, Denied, out);
            return;
        }
        let kind = action.kind();
        let mut remaining_ms = 0;
        let mut request = Request {
            id: request_id,
            token: None,
            lifetime: NotificationCounter(0),
            kind,
            deadline: now.saturating_add(ACTION_TTL_MS),
            result: Some(Stale),
        };
        if let Some(card) = self
            .cards
            .iter_mut()
            .find(|c| c.data.item_id == item_id && c.data.revision == revision)
        {
            if consume(card, action_id, kind, now) {
                remaining_ms = (card.action_expires.min(card.expires) - now) as u32;
                request.lifetime = card.lifetime;
                request.token = Some(InvocationToken {
                    action_id,
                    item_id,
                    revision,
                    checked: false,
                });
                request.result = None;
            } else if card.data.actions.iter().any(|a| a.action_id == action_id) {
                request.result = Some(Denied);
            }
        }
        let lifetime = request.lifetime;
        let result = request.result;
        // Consumption and request registration precede the only Invoke effect.
        self.requests.push(request);
        if let Some(outcome) = result {
            self.result(request_id, outcome, out);
        } else {
            self.host(
                NotificationHostCommand::Invoke {
                    user_session: self.scope.user_session,
                    recipient_device_id: self.scope.peer,
                    item_id,
                    action_id,
                    remaining_ms,
                    epoch: self.epoch.unwrap(),
                    request_id,
                    lifetime,
                    revision,
                    action: action.clone(),
                },
                out,
            );
        }
    }

    fn result(
        &self,
        request_id: NotificationId,
        outcome: NotificationActionOutcomeDto,
        out: &mut Effects,
    ) {
        let epoch = self.epoch.unwrap();
        if self.provider() {
            self.send(
                WireFrame::ActionResult {
                    epoch,
                    request_id,
                    outcome,
                },
                out,
            );
        } else {
            self.host(
                NotificationHostCommand::Result {
                    user_session: self.scope.user_session,
                    origin_device_id: self.scope.peer,
                    epoch,
                    request_id,
                    outcome,
                },
                out,
            );
        }
    }

    fn complete(
        &mut self,
        id: NotificationId,
        outcome: NotificationActionOutcomeDto,
        out: &mut Effects,
    ) -> Option<NotificationCounter> {
        let r = self
            .requests
            .iter_mut()
            .find(|r| r.id == id && r.result.is_none())?;
        // OS dispatch is not confirmation that a dismissal removed the source.
        if r.kind == NotificationActionKind::Dismiss
            && outcome == NotificationActionOutcomeDto::Dispatched
        {
            return None;
        }
        let removed = outcome == NotificationActionOutcomeDto::ConfirmedRemoved
            && r.kind == NotificationActionKind::Dismiss;
        r.result = Some(outcome);
        let lifetime = r.lifetime;
        self.result(id, outcome, out);
        removed.then_some(lifetime)
    }

    fn unknown(&mut self, out: &mut Effects) {
        for i in 0..self.requests.len() {
            if self.requests[i].result.is_none() {
                self.requests[i].result = Some(NotificationActionOutcomeDto::Unknown);
                if !self.provider() {
                    self.result(
                        self.requests[i].id,
                        NotificationActionOutcomeDto::Unknown,
                        out,
                    );
                }
            }
        }
    }
}

fn consume(card: &mut Card, id: NotificationId, kind: NotificationActionKind, now: u64) -> bool {
    if card.due.is_some() || now >= card.action_expires {
        return false;
    }
    let Some(i) = card
        .data
        .actions
        .iter()
        .position(|a| a.action_id == id && a.kind == kind)
    else {
        return false;
    };
    card.data.actions.remove(i);
    true
}

fn stricter(
    a: NotificationPreviewPolicy,
    b: NotificationPreviewPolicy,
) -> NotificationPreviewPolicy {
    use NotificationPreviewPolicy::*;
    match (a, b) {
        (Never, _) | (_, Never) => Never,
        (WhenUnlocked, _) | (_, WhenUnlocked) => WhenUnlocked,
        (Always, Always) => Always,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use NotificationCounter as N;
    use NotificationEffect::{Host, Send};
    use NotificationId as Id;
    use NotificationInput::*;
    use miocube_types::{DigestId, VerifyingKeyId};

    const USER: NotificationCounter = N(1);

    fn network() -> NetworkId {
        NetworkId {
            root: VerifyingKeyId::from_bytes([1; 32]),
            genesis: DigestId::from_bytes([2; 32]),
        }
    }
    fn node(n: u8) -> NodeId {
        NodeId::from_bytes([n; 32])
    }

    fn owner(n: u8) -> NotificationSync {
        let mut sync = NotificationSync::new(network(), node(n), [n; 32]);
        sync.step(0, Activate { user_session: USER });
        sync
    }

    fn prefs() -> NotificationPreferencesDto {
        NotificationPreferencesDto {
            enabled: true,
            allow_dismiss: true,
            allow_reply: true,
            ..Default::default()
        }
    }

    fn post(n: u64) -> NotificationPostDto {
        NotificationPostDto {
            lifetime: N(n),
            revision: N(1),
            app_id: "org.chat".into(),
            app_name: "Chat".into(),
            title: Some("Alice".into()),
            preview: Some("Lunch?".into()),
            source: NotificationSourceKind::Ordinary,
            ongoing: false,
            foreground_service: false,
            clearable: true,
            private_or_hidden: false,
            sensitive: false,
            single_remote_input: true,
        }
    }

    fn open(
        sync: &mut NotificationSync,
        peer: u8,
        direction: Direction,
        generation: u64,
    ) -> (NotificationScope, Effects) {
        let scope = NotificationScope {
            peer: node(peer),
            direction,
            user_session: USER,
            generation: N(generation),
        };
        let access = NotificationAccess {
            network: network(),
            local: sync.local,
            scope,
            preferences: prefs(),
        };
        let out = sync.step(0, Open { scope, access });
        (scope, out)
    }

    fn sent(out: Effects) -> WireFrame {
        let frame = out
            .into_iter()
            .find_map(|e| match e {
                Send { frame, .. } => Some(frame),
                _ => None,
            })
            .unwrap();
        assert_eq!(WireFrame::decode(&frame.encode().unwrap()).unwrap(), frame);
        frame
    }

    fn connect(
        a: &mut NotificationSync,
        b: &mut NotificationSync,
        generation: u64,
    ) -> (NotificationScope, NotificationScope) {
        let (p, empty) = open(a, b.local.as_bytes()[0], Direction::Provide, generation);
        assert!(empty.is_empty());
        let (r, subscribe) = open(b, a.local.as_bytes()[0], Direction::Receive, 1);
        let accepted = a.step(
            0,
            PeerFrame {
                scope: p,
                frame: sent(subscribe),
            },
        );
        assert!(
            b.step(
                0,
                PeerFrame {
                    scope: r,
                    frame: sent(accepted)
                }
            )
            .is_empty()
        );
        (p, r)
    }

    fn pair() -> (
        NotificationSync,
        NotificationSync,
        NotificationScope,
        NotificationScope,
    ) {
        let (mut a, mut b) = (owner(1), owner(2));
        let (p, r) = connect(&mut a, &mut b, 1);
        (a, b, p, r)
    }

    fn local(post: NotificationPostDto) -> NotificationInput {
        LocalPost {
            user_session: USER,
            post,
        }
    }

    fn deliver(
        a: &mut NotificationSync,
        b: &mut NotificationSync,
        r: NotificationScope,
    ) -> WireFrame {
        assert!(a.step(0, local(post(1))).is_empty());
        let frame = sent(a.step(COALESCE_MS, Tick));
        assert!(matches!(
            b.step(
                COALESCE_MS,
                PeerFrame {
                    scope: r,
                    frame: frame.clone()
                }
            )
            .as_slice(),
            [Host {
                command: NotificationHostCommand::Show { popup: true, .. },
                ..
            }]
        ));
        frame
    }

    fn intent(
        b: &NotificationSync,
        r: NotificationScope,
        intent: NotificationIntent,
    ) -> NotificationInput {
        let sub = &b.subscriptions[0];
        let card = &sub.cards[0].data;
        LocalIntent {
            scope: r,
            epoch: sub.epoch.unwrap(),
            item_id: card.item_id,
            revision: card.revision,
            intent,
            stream_permitted: false,
        }
    }

    fn action(
        b: &NotificationSync,
        r: NotificationScope,
        action: NotificationAction,
    ) -> NotificationInput {
        let actions = &b.subscriptions[0].cards[0].data.actions;
        let action_id = actions
            .iter()
            .find(|a| a.kind == action.kind())
            .unwrap()
            .action_id;
        intent(b, r, NotificationIntent::Act { action_id, action })
    }

    #[test]
    fn wire_rejects_malleable_ids_numbers_shapes_and_lengths() {
        let frame = WireFrame::Withdraw {
            epoch: Id([0xab; 16]),
            seq: N(u64::MAX),
            item_id: Id([0; 16]),
            revision: N(1),
        };
        let bytes = frame.encode().unwrap();
        assert_eq!(WireFrame::decode(&bytes), Ok(frame));
        let json = std::str::from_utf8(&bytes[4..]).unwrap();
        assert!(json.contains(r#""seq":"18446744073709551615""#));
        for bad in [
            json.replace("\"version\":1", "\"version\":2"),
            json.replace("\"version\":1", "\"version\":1,\"version\":1"),
            json.replace("\"withdraw\"", "\"history\""),
            json.replace("\"seq\":", "\"extra\":0,\"seq\":"),
            json.replace("\"seq\":", "\"seq\":\"2\",\"seq\":"),
            json.replace("\"revision\":\"1\"", "\"revision\":1"),
            json.replace("\"revision\":\"1\"", "\"revision\":\"01\""),
            json.replace("\"revision\":\"1\"", "\"revision\":\"+1\""),
            json.replace("abab", "ABAB"),
            json.replace("abab", "ab"),
            "[]".into(),
            "null".into(),
        ] {
            let mut raw = (bad.len() as u32).to_be_bytes().to_vec();
            raw.extend(bad.as_bytes());
            assert_eq!(WireFrame::decode(&raw), Err(WireError::Invalid));
        }
        assert_eq!(frame_length([0; 4]), Err(WireError::Length));
        assert_eq!(frame_length(8193u32.to_be_bytes()), Err(WireError::Length));
        assert!(WireFrame::decode(&[0, 0, 0, 1, 255]).is_err());
        assert!(WireFrame::decode(&bytes[..bytes.len() - 1]).is_err());
        assert!(WireFrame::decode(&[0, 0]).is_err());
        let mut items: Vec<_> = (0..64)
            .map(|i| LiveItem {
                item_id: Id([i; 16]),
                revision: N(u64::MAX),
                remaining_ms: 300_000,
            })
            .collect();
        let live = |live| WireFrame::LiveSet {
            epoch: Id([1; 16]),
            nonce: Id([2; 16]),
            generation: N(1),
            barrier: N(64),
            live,
        };
        assert!(live(items.clone()).encode().is_ok());
        items.push(items[0].clone());
        assert!(live(items).encode().is_err());
    }

    #[test]
    fn incomplete_desktop_observations_cannot_certify_an_ordinary_post() {
        let origin = NotificationOrigin {
            source: Some(NotificationSourceKind::Ordinary),
            ongoing: Some(false),
            foreground_service: Some(false),
            clearable: Some(true),
            private_or_hidden: Some(false),
        };
        assert!(origin.eligible());
        for incomplete in [
            NotificationOrigin {
                source: None,
                ..origin
            },
            NotificationOrigin {
                private_or_hidden: None,
                ..origin
            },
            NotificationOrigin {
                clearable: None,
                ..origin
            },
        ] {
            assert!(!incomplete.eligible());
        }
    }

    #[test]
    fn ordinary_default_blocklist_wins_and_hard_exclusions_are_not_overridable() {
        let mut p = prefs();
        assert_eq!(p.preview, NotificationPreviewPolicy::WhenUnlocked);
        assert!(prepare_post(post(1), &p, true, true).is_some());
        p.app_allowlist = Some(vec!["org.chat".into()]);
        p.app_blocklist.push("org.chat".into());
        assert!(prepare_post(post(1), &p, true, true).is_none());
        p.app_blocklist.clear();
        use NotificationSourceKind::*;
        for source in [
            MioCube, Mirror, Call, Alarm, Media, Navigation, System, Unknown,
        ] {
            assert!(
                prepare_post(NotificationPostDto { source, ..post(1) }, &p, true, true).is_none()
            );
        }
        for item in [
            NotificationPostDto {
                private_or_hidden: true,
                ..post(1)
            },
            NotificationPostDto {
                clearable: false,
                ..post(1)
            },
            NotificationPostDto {
                ongoing: true,
                ..post(1)
            },
            NotificationPostDto {
                foreground_service: true,
                ..post(1)
            },
            NotificationPostDto {
                app_id: "io.miocube".into(),
                ..post(1)
            },
        ] {
            assert!(prepare_post(item, &prefs(), true, true).is_none());
        }
    }

    #[test]
    fn privacy_filter_precedes_truncation_and_debug_is_content_free() {
        use NotificationPreviewPolicy::*;
        assert_eq!(sanitize_text("\u{202e}中\n\u{2069}文!", 5), "中");
        for (preview, a, b, visible) in [
            (Always, false, false, true),
            (WhenUnlocked, true, true, true),
            (WhenUnlocked, true, false, false),
            (WhenUnlocked, false, true, false),
            (Never, true, true, false),
        ] {
            let p = NotificationPreferencesDto { preview, ..prefs() };
            let item = prepare_post(post(1), &p, a, b).unwrap();
            assert_eq!(item.title.is_some() && item.preview.is_some(), visible);
            assert_eq!(item.single_remote_input, visible);
        }
        for text in [
            "O\u{202e}T P",
            "验证碼",
            "付款请求",
            "Payment",
            "security",
            "１２３４",
            "123-456",
            "信用卡",
            "one time password",
        ] {
            let mut item = post(1);
            item.preview = Some(format!("{}{}", "中".repeat(200), text));
            let hidden = prepare_post(
                item,
                &NotificationPreferencesDto {
                    preview: Always,
                    ..prefs()
                },
                true,
                true,
            )
            .unwrap();
            assert!(
                hidden.title.is_none() && hidden.preview.is_none() && !hidden.single_remote_input
            );
        }
        let hidden = prepare_post(
            NotificationPostDto {
                sensitive: true,
                ..post(1)
            },
            &NotificationPreferencesDto {
                preview: Always,
                ..prefs()
            },
            true,
            true,
        )
        .unwrap();
        assert!(hidden.sensitive && hidden.title.is_none() && hidden.preview.is_none());
        assert!(!hidden.single_remote_input);
        assert!(!format!("{:?}", local(post(1))).contains("Alice"));
        assert!(!valid_action(&NotificationAction::Reply {
            text: "验证码 123".into()
        }));
        assert!(!valid_action(&NotificationAction::Reply {
            text: "x".repeat(1025)
        }));
    }

    #[test]
    fn ordinary_numbers_preserve_previews_and_replies() {
        for (title, body) in [
            ("MioCube E2E标题", "来自Pixel6a的真实正文Alpha123"),
            ("MioCube E2E标题", "来自Pixel6a的真实正文Alpha12"),
            ("Pixel 6a 系统更新", "下午3点15分开会，2楼会议室"),
            ("日程", "2026-12-13 12:30"),
            ("会议", "2026年12月13日"),
            ("型号", "A1234 5678B 123456789"),
            ("编号", "A123-456 / 123 456B"),
            ("版本", "12-34 / １.２.３.４"),
            ("12", "34"),
        ] {
            let item = NotificationPostDto {
                title: Some(title.into()),
                preview: Some(body.into()),
                ..post(1)
            };
            let shown = prepare_post(item, &prefs(), true, true).unwrap();
            assert!(!shown.sensitive && shown.single_remote_input);
            assert_eq!(shown.title.as_deref(), Some(title));
            assert_eq!(shown.preview.as_deref(), Some(body));
        }
    }

    #[test]
    fn otp_numbers_and_keywords_hide_both_fields_and_disable_reply() {
        for (title, body) in [
            ("Alice", "您的登录验证码是739104，请勿泄露"),
            ("Alice", "Your login code is 482 910"),
            ("Alice", "Security code: 123-456"),
            ("Alice", "Your 6-digit verification code is 884219"),
            ("Alice", "Use passcode 9912"),
            ("Alice", "739104"),
            ("Alice", "号码：4829。"),
            ("Alice", "12345678"),
            ("Alice", "123-456"),
            ("Alice", "482 910"),
            ("Alice", "1234-5678"),
            ("Alice", "2026-12-13，4829"),
            ("Alice", "one-time"),
            ("Alice", "动态码"),
            ("验证码", "482910"),
            ("OTP", "请尽快输入"),
            ("4829", "Hello"),
            ("验", "证码"),
            ("O", "Ｔ\u{200f}Ｐ"),
        ] {
            let item = NotificationPostDto {
                title: Some(title.into()),
                preview: Some(body.into()),
                ..post(1)
            };
            let hidden = prepare_post(item, &prefs(), true, true).unwrap();
            assert!(hidden.sensitive && !hidden.single_remote_input);
            assert!(hidden.title.is_none() && hidden.preview.is_none());
        }
    }

    #[test]
    fn coalescing_has_fixed_deadline_and_retirement_requires_new_lifetime() {
        let (mut a, mut b, _, r) = pair();
        a.step(0, local(post(1)));
        let mut change = post(1);
        change.revision = N(2);
        change.preview = Some("Dinner".into());
        a.step(249, local(change.clone()));
        assert!(a.step(249, Tick).is_empty());
        let frame = sent(a.step(250, Tick));
        let WireFrame::Upsert {
            card,
            remaining_ms,
            seq,
            ..
        } = &frame
        else {
            panic!()
        };
        assert_eq!((*remaining_ms, *seq, card.revision), (299750, N(1), N(2)));
        assert_eq!(card.preview.as_deref(), Some("Dinner"));
        assert!(!format!("{frame:?}").contains("Dinner"));
        b.step(
            250,
            PeerFrame {
                scope: r,
                frame: frame.clone(),
            },
        );
        assert!(
            b.step(
                251,
                PeerFrame {
                    scope: r,
                    frame: frame.clone()
                }
            )
            .is_empty()
        );
        let hide = intent(&b, r, NotificationIntent::HideLocal);
        assert!(matches!(
            b.step(252, hide).as_slice(),
            [Host {
                command: NotificationHostCommand::Hide { .. },
                ..
            }]
        ));
        change.revision = N(3);
        a.step(253, local(change));
        assert!(
            b.step(
                503,
                PeerFrame {
                    scope: r,
                    frame: sent(a.step(503, Tick))
                }
            )
            .is_empty()
        );
        let withdraw = sent(a.step(
            504,
            LocalRemove {
                user_session: USER,
                lifetime: N(1),
            },
        ));
        assert!(matches!(withdraw, WireFrame::Withdraw { .. }));
        a.step(505, local(post(1)));
        a.step(505, local(post(2)));
        let WireFrame::Upsert { card: new, .. } = sent(a.step(755, Tick)) else {
            panic!()
        };
        assert_ne!(card.item_id, new.item_id);
    }

    #[test]
    fn request_gate_never_reinvokes_even_on_new_request_id_and_result_is_correlated() {
        let (mut a, mut b, p, r) = pair();
        deliver(&mut a, &mut b, r);
        let input = action(
            &b,
            r,
            NotificationAction::Reply {
                text: "See you".into(),
            },
        );
        let mut act = sent(b.step(300, input));
        assert!(!format!("{act:?}").contains("See you"));
        let effects = a.step(
            300,
            PeerFrame {
                scope: p,
                frame: act.clone(),
            },
        );
        let [
            Host {
                command:
                    NotificationHostCommand::Invoke {
                        request_id, epoch, ..
                    },
                ..
            },
        ] = effects.as_slice()
        else {
            panic!()
        };
        assert!(
            a.step(
                301,
                PeerFrame {
                    scope: p,
                    frame: act.clone()
                }
            )
            .is_empty()
        );
        let Host { command, .. } = &effects[0] else {
            panic!()
        };
        let Some(NotificationHostEvent::CheckInvocation { invocation, .. }) =
            command.invocation_check()
        else {
            panic!()
        };
        let access = || {
            Some(NotificationAccess {
                network: network(),
                local: node(1),
                scope: p,
                preferences: prefs(),
            })
        };
        assert!(matches!(
            a.check_invocation(301, access(), invocation),
            NotificationInvocationDecision::Allowed { .. }
        ));
        assert_eq!(
            a.check_invocation(301, access(), invocation),
            NotificationInvocationDecision::Stale
        );
        let done = sent(a.step(
            302,
            ActionOutcome {
                scope: p,
                epoch: *epoch,
                request_id: *request_id,
                outcome: NotificationActionOutcomeDto::Dispatched,
            },
        ));
        assert_eq!(
            sent(a.step(
                303,
                PeerFrame {
                    scope: p,
                    frame: act.clone()
                }
            )),
            done
        );
        assert!(matches!(
            b.step(
                303,
                PeerFrame {
                    scope: r,
                    frame: done
                }
            )
            .as_slice(),
            [Host {
                command: NotificationHostCommand::Result {
                    outcome: NotificationActionOutcomeDto::Dispatched,
                    ..
                },
                ..
            }]
        ));
        if let WireFrame::Act { request_id, .. } = &mut act {
            *request_id = Id([42; 16]);
        }
        assert!(matches!(
            sent(a.step(
                304,
                PeerFrame {
                    scope: p,
                    frame: act
                }
            )),
            WireFrame::ActionResult {
                outcome: NotificationActionOutcomeDto::Stale,
                ..
            }
        ));
    }

    #[test]
    fn confirmed_dismiss_withdraws_all_views_and_never_uses_another_recipients_token() {
        let (mut a, mut b, p, r) = pair();
        let mut other = owner(3);
        let (second, _) = connect(&mut a, &mut other, 2);
        a.step(0, local(post(1)));
        let out = a.step(250, Tick);
        assert_eq!(out.len(), 2);
        b.step(
            250,
            PeerFrame {
                scope: r,
                frame: sent(out),
            },
        );
        let input = action(&b, r, NotificationAction::Dismiss);
        let frame = sent(b.step(251, input));
        let mut crossed = frame.clone();
        if let WireFrame::Act { epoch, .. } = &mut crossed {
            *epoch = a.subscriptions[1].epoch.unwrap();
        }
        assert!(matches!(
            sent(a.step(
                252,
                PeerFrame {
                    scope: second,
                    frame: crossed
                }
            )),
            WireFrame::ActionResult {
                outcome: NotificationActionOutcomeDto::Stale,
                ..
            }
        ));
        assert!(matches!(
            a.step(252, PeerFrame { scope: p, frame }).as_slice(),
            [Host {
                command: NotificationHostCommand::Invoke { .. },
                ..
            }]
        ));
        let result = a.step(
            253,
            LocalRemove {
                user_session: USER,
                lifetime: N(1),
            },
        );
        assert_eq!(
            result
                .iter()
                .filter(|e| matches!(
                    e,
                    Send {
                        frame: WireFrame::Withdraw { .. },
                        ..
                    }
                ))
                .count(),
            2
        );
        assert!(result.iter().any(|e| matches!(
            e,
            Send {
                frame: WireFrame::ActionResult {
                    outcome: NotificationActionOutcomeDto::ConfirmedRemoved,
                    ..
                },
                ..
            }
        )));
        assert!(a.subscriptions.iter().all(|s| s.cards.is_empty()));
    }

    #[test]
    fn invocation_cannot_outlive_the_revision_or_subscription() {
        for retire in 0..5 {
            let (mut a, mut b, p, r) = pair();
            deliver(&mut a, &mut b, r);
            let input = action(&b, r, NotificationAction::Dismiss);
            let frame = sent(b.step(300, input));
            let out = a.step(301, PeerFrame { scope: p, frame });
            let [Host { command, .. }] = out.as_slice() else {
                panic!()
            };
            let Some(NotificationHostEvent::CheckInvocation { invocation, .. }) =
                command.invocation_check()
            else {
                panic!()
            };
            let mut preferences = prefs();
            match retire {
                0 => {
                    a.step(302, Interrupted { scope: p });
                }
                1 => {
                    a.step(302, Revoke { scope: p });
                }
                2 => {
                    a.step(
                        302,
                        local(NotificationPostDto {
                            revision: N(2),
                            ..post(1)
                        }),
                    );
                }
                3 => preferences.allow_dismiss = false,
                _ => {}
            }
            let access = NotificationAccess {
                network: network(),
                local: node(1),
                scope: p,
                preferences,
            };
            let now = if retire == 4 {
                ACTION_TTL_MS + 301
            } else {
                303
            };
            assert!(!matches!(
                a.check_invocation(now, Some(access), invocation),
                NotificationInvocationDecision::Allowed { .. }
            ));
        }
    }

    #[test]
    fn clears_preserve_unread_terminal_feedback_within_one_session() {
        for early_read in [false, true] {
            let (mut a, mut b, _, r) = pair();
            deliver(&mut a, &mut b, r);
            let mut feed = NotificationReceipts::new(USER);
            let mut other = NotificationReceipts::new(N(2));
            let input = action(&b, r, NotificationAction::Dismiss);
            let mut commands = Vec::new();
            for effect in b.step(300, input) {
                if let Host { command, .. } = effect {
                    assert!(feed.observe(&command));
                    other.observe(&command);
                }
            }
            if early_read {
                commands.extend(feed.drain());
            }
            for effect in b.step(301, Interrupted { scope: r }) {
                match effect {
                    Host { command, .. } => {
                        assert!(feed.observe(&command));
                    }
                    NotificationEffect::ClearScope {
                        epoch: Some(epoch), ..
                    } => {
                        feed.observe(&NotificationHostCommand::ClearScope {
                            user_session: USER,
                            origin_device_id: r.peer,
                            epoch,
                        });
                    }
                    _ => panic!(),
                }
            }
            commands.extend(feed.drain());
            assert!(matches!(commands.as_slice(), [
                NotificationHostCommand::Pending { request_id: first, .. },
                NotificationHostCommand::Result { request_id: last, outcome: NotificationActionOutcomeDto::Unknown, .. }
            ] if first == last));
            assert!(feed.drain().is_empty());
            assert!(other.drain().is_empty());
        }
    }

    #[test]
    fn a_delayed_user_intent_after_interrupt_gets_feedback_without_sending() {
        let (mut a, mut b, _, r) = pair();
        deliver(&mut a, &mut b, r);
        let input = action(&b, r, NotificationAction::Dismiss);
        b.step(300, Interrupted { scope: r });
        assert!(matches!(
            b.step(301, input).as_slice(),
            [
                Host {
                    command: NotificationHostCommand::Pending { request_id: first, .. },
                    ..
                },
                Host {
                    command: NotificationHostCommand::Result {
                        request_id: last,
                        outcome: NotificationActionOutcomeDto::Unknown,
                        ..
                    },
                    ..
                }
            ] if first == last
        ));
    }

    #[test]
    fn partial_writes_retire_but_queued_and_handed_off_frames_are_not_replayed() {
        for partial in [true, false] {
            let (_, mut b, _, r) = pair();
            let old = b.write_carrier(r).unwrap();
            assert!(b.begin_write(r, old));
            if !partial {
                assert!(b.finish_write(r, old));
            }
            let result = b.step(300, Interrupted { scope: r });
            assert_eq!(
                result
                    .iter()
                    .any(|e| matches!(e, NotificationEffect::CancelScope { .. })),
                partial
            );
            assert!(!b.begin_write(r, old));
            b.step(
                301,
                Reconnected {
                    scope: r,
                    generation: N(1),
                },
            );
            assert!(!b.begin_write(r, old));
            assert_eq!(b.write_carrier(r), (!partial).then_some(N(1)));
        }
    }

    #[test]
    fn hidden_display_names_are_filtered_before_show_and_popup_budget() {
        let (mut a, mut b, _, r) = pair();
        b.subscriptions[0]
            .prefs
            .hidden_app_names
            .push("Chat".into());
        for n in 1..=4 {
            let mut item = post(n);
            item.app_id = format!("org.chat.{n}");
            if n == 4 {
                item.app_name = "Mail".into();
            }
            let now = n * 300;
            a.step(now, local(item));
            let frame = sent(a.step(now + COALESCE_MS, Tick));
            let out = b.step(now + COALESCE_MS, PeerFrame { scope: r, frame });
            if n < 4 {
                assert!(out.is_empty());
            } else {
                assert!(matches!(
                    out.as_slice(),
                    [Host {
                        command: NotificationHostCommand::Show { popup: true, .. },
                        ..
                    }]
                ));
            }
        }
        assert_eq!(a.subscriptions[0].cards.len(), 4);
        assert_eq!(b.subscriptions[0].cards.len(), 1);
    }

    #[test]
    fn break_is_an_unknown_outcome_and_revalidation_never_replays_offline_posts() {
        let (mut a, mut b, p, r) = pair();
        let old = deliver(&mut a, &mut b, r);
        let input = action(
            &b,
            r,
            NotificationAction::Reply {
                text: "Hello".into(),
            },
        );
        let tail = sent(b.step(300, input));
        let out = b.step(301, Interrupted { scope: r });
        assert!(matches!(
            out.as_slice(),
            [
                Host {
                    command: NotificationHostCommand::Result {
                        outcome: NotificationActionOutcomeDto::Unknown,
                        ..
                    },
                    ..
                },
                NotificationEffect::ClearScope { .. }
            ]
        ));
        a.step(301, Interrupted { scope: p });
        a.step(302, local(post(2)));
        let reconnect = |scope| Reconnected {
            scope,
            generation: N(1),
        };
        a.step(40_000, reconnect(p));
        assert!(
            a.step(
                40_000,
                PeerFrame {
                    scope: p,
                    frame: tail
                }
            )
            .is_empty()
        );
        let query = sent(b.step(40_000, reconnect(r)));
        assert!(
            b.step(
                40_000,
                PeerFrame {
                    scope: r,
                    frame: old
                }
            )
            .is_empty()
        );
        let answer = sent(a.step(
            40_001,
            PeerFrame {
                scope: p,
                frame: query,
            },
        ));
        let mut wrong = answer.clone();
        if let WireFrame::LiveSet { nonce, .. } = &mut wrong {
            *nonce = Id([0; 16]);
        }
        assert!(
            b.step(
                40_002,
                PeerFrame {
                    scope: r,
                    frame: wrong
                }
            )
            .is_empty()
        );
        let out = b.step(
            40_003,
            PeerFrame {
                scope: r,
                frame: answer,
            },
        );
        let [
            Host {
                command:
                    NotificationHostCommand::Show {
                        item, popup: false, ..
                    },
                ..
            },
        ] = out.as_slice()
        else {
            panic!()
        };
        assert_eq!(item.remaining_ms, 259997);
        assert!(item.card.actions.is_empty());
        a.step(
            40_004,
            local(NotificationPostDto {
                revision: N(2),
                ..post(2)
            }),
        );
        assert!(a.step(40_254, Tick).is_empty());
    }

    #[test]
    fn bounded_subscriptions_updates_cards_and_popups() {
        let (mut a, mut b, _, r) = pair();
        for n in 1..=33 {
            a.step(0, local(post(n)));
        }
        assert_eq!(a.subscriptions[0].cards.len(), MAX_PENDING);
        let mut popups = 0;
        for t in [250, 500] {
            let out = a.step(t, Tick);
            assert_eq!(out.len(), 32);
            for e in out {
                let Send { frame, .. } = e else { panic!() };
                let shown = b.step(t, PeerFrame { scope: r, frame });
                if matches!(
                    shown.as_slice(),
                    [Host {
                        command: NotificationHostCommand::Show { popup: true, .. },
                        ..
                    }]
                ) {
                    popups += 1;
                }
            }
            for n in 34..=66 {
                a.step(t, local(post(n)));
            }
        }
        assert_eq!(popups, MAX_POPUPS);
        assert_eq!(b.subscriptions[0].cards.len(), MAX_CARDS);
        assert_eq!(a.subscriptions[0].cards.len(), MAX_CARDS);
        for n in 3..=17 {
            assert!(
                open(&mut a, n, Direction::Provide, u64::from(n))
                    .1
                    .is_empty()
            );
        }
        assert_eq!(a.subscriptions.len(), MAX_SUBSCRIPTIONS);
        assert!(matches!(
            open(&mut a, 18, Direction::Provide, 18).1.as_slice(),
            [NotificationEffect::CancelScope { .. }]
        ));
        assert!(!valid_preferences(&NotificationPreferencesDto {
            app_blocklist: vec!["x".into(); 129],
            ..prefs()
        }));
    }

    #[test]
    fn sequence_survives_tombstone_eviction_and_gap_ends_subscription() {
        let (mut a, mut b, _, r) = pair();
        let old = deliver(&mut a, &mut b, r);
        let epoch = b.subscriptions[0].epoch.unwrap();
        let hide = intent(&b, r, NotificationIntent::HideLocal);
        b.step(251, hide);
        for n in 2u64..=257 {
            let frame = WireFrame::Withdraw {
                epoch,
                seq: N(n),
                item_id: Id(u128::from(n).to_be_bytes()),
                revision: N(2),
            };
            b.step(252, PeerFrame { scope: r, frame });
        }
        assert_eq!(b.subscriptions[0].tombstones.len(), MAX_RECORDS);
        assert!(
            b.step(
                253,
                PeerFrame {
                    scope: r,
                    frame: old.clone()
                }
            )
            .is_empty()
        );
        let mut update = old;
        if let WireFrame::Upsert { seq, card, .. } = &mut update {
            *seq = N(258);
            card.revision = N(2);
        }
        assert!(
            b.step(
                254,
                PeerFrame {
                    scope: r,
                    frame: update.clone()
                }
            )
            .is_empty()
        );
        if let WireFrame::Upsert { seq, .. } = &mut update {
            *seq = N(260);
        }
        assert!(matches!(
            b.step(
                255,
                PeerFrame {
                    scope: r,
                    frame: update
                }
            )
            .as_slice(),
            [
                NotificationEffect::CancelScope { .. },
                NotificationEffect::ClearScope { .. }
            ]
        ));
    }

    #[test]
    fn recovery_and_display_deadlines_are_hard_and_renewals_are_single_use() {
        let (mut a, mut b, p, r) = pair();
        deliver(&mut a, &mut b, r);
        let challenge = sent(b.step(15_000, Tick));
        assert!(b.step(15_001, Tick).is_empty());
        let frame = sent(a.step(
            15_001,
            PeerFrame {
                scope: p,
                frame: challenge,
            },
        ));
        b.step(
            15_002,
            PeerFrame {
                scope: r,
                frame: frame.clone(),
            },
        );
        b.step(44_999, PeerFrame { scope: r, frame });
        assert!(matches!(
            b.step(45_000, Tick).as_slice(),
            [
                NotificationEffect::CancelScope { .. },
                NotificationEffect::ClearScope { .. }
            ]
        ));
        a.step(16_000, Interrupted { scope: p });
        a.step(75_999, Interrupted { scope: p });
        assert!(matches!(
            a.step(76_000, Tick).as_slice(),
            [
                NotificationEffect::CancelScope { .. },
                NotificationEffect::ClearScope { .. }
            ]
        ));
    }

    #[test]
    fn action_expires_at_source_and_updates_do_not_renew_card_ttl() {
        let (mut a, mut b, p, r) = pair();
        deliver(&mut a, &mut b, r);
        let input = action(&b, r, NotificationAction::Dismiss);
        let late = sent(b.step(300, input));
        for n in 1..=19 {
            let t = n * 15_000;
            let challenge = sent(b.step(t, Tick));
            let renewed = sent(a.step(
                t,
                PeerFrame {
                    scope: p,
                    frame: challenge,
                },
            ));
            b.step(
                t,
                PeerFrame {
                    scope: r,
                    frame: renewed,
                },
            );
            if t == ACTION_TTL_MS {
                let result = sent(a.step(
                    t,
                    PeerFrame {
                        scope: p,
                        frame: late.clone(),
                    },
                ));
                assert!(matches!(
                    result,
                    WireFrame::ActionResult {
                        outcome: NotificationActionOutcomeDto::Stale,
                        ..
                    }
                ));
            }
        }
        a.step(
            299_000,
            local(NotificationPostDto {
                revision: N(2),
                ..post(1)
            }),
        );
        let update = sent(a.step(299_250, Tick));
        assert!(matches!(
            update,
            WireFrame::Upsert {
                remaining_ms: 750,
                ..
            }
        ));
        b.step(
            299_250,
            PeerFrame {
                scope: r,
                frame: update,
            },
        );
        assert!(matches!(
            sent(a.step(CARD_TTL_MS, Tick)),
            WireFrame::Withdraw { .. }
        ));
        assert!(b.step(CARD_TTL_MS, Tick).iter().any(|e| matches!(
            e,
            Host {
                command: NotificationHostCommand::Hide { .. },
                ..
            }
        )));
    }

    #[test]
    fn privacy_cut_and_unauthorized_scopes_fail_closed() {
        for reason in [
            Suspension::Locked,
            Suspension::UserChanged,
            Suspension::PermissionLost,
            Suspension::SuspendDesktopAppsForTrayExit,
            Suspension::Detached,
        ] {
            let (mut a, mut b, p, r) = pair();
            let frame = deliver(&mut a, &mut b, r);
            assert!(matches!(
                b.step(
                    251,
                    Suspend {
                        user_session: USER,
                        reason
                    }
                )
                .as_slice(),
                [
                    NotificationEffect::CancelScope { .. },
                    NotificationEffect::ClearScope { .. }
                ]
            ));
            assert!(b.subscriptions.is_empty());
            b.step(252, Activate { user_session: USER });
            assert!(!b.active);
            assert!(b.step(253, PeerFrame { scope: r, frame }).is_empty());
            assert!(matches!(
                a.step(254, Revoke { scope: p }).as_slice(),
                [
                    NotificationEffect::CancelScope { .. },
                    NotificationEffect::ClearScope { .. }
                ]
            ));
            let wrong = NotificationAccess {
                network: network(),
                local: node(1),
                scope: p,
                preferences: prefs(),
            };
            assert!(matches!(
                a.step(
                    255,
                    Open {
                        scope: NotificationScope {
                            peer: node(3),
                            generation: N(2),
                            ..p
                        },
                        access: wrong,
                    }
                )
                .as_slice(),
                [NotificationEffect::CancelScope { .. }]
            ));
        }
    }

    #[test]
    fn private_and_overlong_payloads_never_cross_the_wire() {
        let (mut a, mut b, _, r) = pair();
        let mut frame = deliver(&mut a, &mut b, r);
        let WireFrame::Upsert { card, .. } = &mut frame else {
            panic!()
        };
        card.preview = Some("OTP 987654".into());
        assert!(frame.encode().is_err());
        let WireFrame::Upsert { card, .. } = &mut frame else {
            panic!()
        };
        card.preview = Some("a".repeat(513));
        assert!(frame.encode().is_err());
        let WireFrame::Upsert { card, .. } = &mut frame else {
            panic!()
        };
        card.preview = None;
        card.actions.push(card.actions[0].clone());
        assert!(frame.encode().is_err());
        let input = action(
            &b,
            r,
            NotificationAction::Reply {
                text: "安全碼 123".into(),
            },
        );
        let denied = b.step(251, input);
        assert!(denied.iter().all(|e| !matches!(e, Send { .. })));
        assert!(denied.iter().any(|e| matches!(
            e,
            Host {
                command: NotificationHostCommand::Result {
                    outcome: NotificationActionOutcomeDto::Denied,
                    ..
                },
                ..
            }
        )));
    }

    #[test]
    fn old_action_rejected_during_merge_and_privacy_update_withdraws_immediately() {
        let (mut a, mut b, p, r) = pair();
        deliver(&mut a, &mut b, r);
        let input = action(&b, r, NotificationAction::Reply { text: "Ok".into() });
        let frame = sent(b.step(300, input));
        a.step(
            301,
            local(NotificationPostDto {
                revision: N(2),
                ..post(1)
            }),
        );
        assert!(matches!(
            sent(a.step(302, PeerFrame { scope: p, frame })),
            WireFrame::ActionResult {
                outcome: NotificationActionOutcomeDto::Stale,
                ..
            }
        ));
        assert!(matches!(
            sent(a.step(
                303,
                local(NotificationPostDto {
                    private_or_hidden: true,
                    revision: N(3),
                    ..post(1)
                })
            )),
            WireFrame::Withdraw { .. }
        ));
        assert!(a.step(600, Tick).is_empty());
    }

    #[test]
    fn full_request_table_denies_new_actions_without_evicting_unresolved_ones() {
        let (mut a, mut b, p, r) = pair();
        deliver(&mut a, &mut b, r);
        let input = action(&b, r, NotificationAction::Dismiss);
        let mut frame = sent(b.step(251, input));
        let first = a.step(
            252,
            PeerFrame {
                scope: p,
                frame: frame.clone(),
            },
        );
        assert!(matches!(
            first.as_slice(),
            [Host {
                command: NotificationHostCommand::Invoke { .. },
                ..
            }]
        ));
        for n in 1..=MAX_RECORDS {
            if let WireFrame::Act { request_id, .. } = &mut frame {
                *request_id = Id((n as u128).to_be_bytes());
            }
            let result = sent(a.step(
                253,
                PeerFrame {
                    scope: p,
                    frame: frame.clone(),
                },
            ));
            if n == MAX_RECORDS {
                assert!(matches!(
                    result,
                    WireFrame::ActionResult {
                        outcome: NotificationActionOutcomeDto::Denied,
                        ..
                    }
                ));
            }
        }
        assert_eq!(a.subscriptions[0].requests.len(), MAX_RECORDS);
        assert!(a.subscriptions[0].requests[0].result.is_none());
    }

    #[test]
    fn timeout_is_unknown_and_late_success_is_ignored() {
        let (mut a, mut b, p, r) = pair();
        deliver(&mut a, &mut b, r);
        let input = action(
            &b,
            r,
            NotificationAction::Reply {
                text: "Hello".into(),
            },
        );
        let frame = sent(b.step(300, input));
        let WireFrame::Act {
            epoch, request_id, ..
        } = frame
        else {
            panic!()
        };
        for t in [15000, 30000, 45000, 60000] {
            let frame = sent(b.step(t, Tick));
            let frame = sent(a.step(t, PeerFrame { scope: p, frame }));
            b.step(t, PeerFrame { scope: r, frame });
        }
        let out = b.step(60300, Tick);
        assert!(matches!(
            out.as_slice(),
            [Host {
                command: NotificationHostCommand::Result {
                    outcome: NotificationActionOutcomeDto::Unknown,
                    ..
                },
                ..
            }]
        ));
        assert!(
            b.step(
                60301,
                PeerFrame {
                    scope: r,
                    frame: WireFrame::ActionResult {
                        epoch,
                        request_id,
                        outcome: NotificationActionOutcomeDto::Dispatched
                    }
                }
            )
            .is_empty()
        );
    }

    #[test]
    fn no_subscription_on_forged_origin_or_stale_session() {
        let mut b = owner(2);
        let (scope, out) = open(&mut b, 1, Direction::Receive, 1);
        let WireFrame::Subscribe { nonce, .. } = sent(out) else {
            panic!()
        };
        let frame = WireFrame::Accepted {
            nonce,
            epoch: Id([3; 16]),
            origin_device_id: node(3),
        };
        assert!(matches!(
            b.step(1, PeerFrame { scope, frame }).as_slice(),
            [
                NotificationEffect::CancelScope { .. },
                NotificationEffect::ClearScope { .. }
            ]
        ));
        b.step(2, Activate { user_session: N(2) });
        assert!(matches!(
            open(&mut b, 1, Direction::Receive, 2).1.as_slice(),
            [NotificationEffect::CancelScope { .. }]
        ));
    }
}
