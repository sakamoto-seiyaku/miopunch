//! Linux notification I/O. Only the interactive process opens the session bus.
//! Keep even transient system notifications generic: a server can retain history.
use crate::native_notifications::{
    MAX_NOTIFICATION_PREFERENCES, NativeNotifications, NotificationBridgeHandle, Suspension,
};
use miocube_core::notifications::{
    FDO_CREATE_CLEANUP_MS, FdoCreateReply, FdoPendingCreate, MAX_CARDS, MAX_SUBSCRIPTIONS,
    NotificationOrigin, NotificationPreferenceUpdate, NotificationSourceContinuityLost,
    NotificationSourceLifetimes, notification_preference_update, prepare_post,
    validate_notification_filters,
};
use miocube_types::{
    NodeId,
    notifications::{
        NotificationActionOutcomeDto, NotificationCapabilityState as Capability,
        NotificationCounter as Counter, NotificationDirection, NotificationHostCommand as Command,
        NotificationHostEvent as Event, NotificationHostStatus, NotificationId, NotificationIntent,
        NotificationPostDto, NotificationPreferencesDto, NotificationSourceKind,
    },
};
use std::{
    collections::{HashMap, VecDeque},
    io,
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    sync::{Notify, mpsc},
    time::{Instant, timeout},
};
use tokio_util::sync::CancellationToken;

const DBUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const FDO: &str = "org.freedesktop.Notifications";
const FDO_PATH: &str = "/org/freedesktop/Notifications";
const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const PORTAL_IFACE: &str = "org.freedesktop.portal.Notification";
const BACKEND: &str = "org.freedesktop.impl.portal.Notification";
const DEADLINE: Duration = Duration::from_secs(2);
const MAX_FRAME: usize = 128 * 1024;
const QUEUE: usize = 64;

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

fn denied() -> io::Error {
    io::ErrorKind::PermissionDenied.into()
}

fn require(condition: bool) -> io::Result<()> {
    condition.then_some(()).ok_or_else(invalid)
}

// Small, little-endian D-Bus v1 subset. Offsets are relative to the beginning
// of the enclosing message (the body always starts at an 8-byte boundary).
#[derive(Default)]
struct Body(Vec<u8>);

impl Body {
    fn align(&mut self, n: usize) {
        self.0.resize(self.0.len().next_multiple_of(n), 0);
    }

    fn uint(&mut self, value: u32) {
        self.align(4);
        self.0.extend(value.to_le_bytes());
    }

    fn string(&mut self, value: &str) {
        self.uint(value.len() as u32);
        self.0.extend(value.as_bytes());
        self.0.push(0);
    }

    fn signature(&mut self, value: &str) {
        self.0.push(value.len() as u8);
        self.0.extend(value.as_bytes());
        self.0.push(0);
    }

    fn array(&mut self, alignment: usize, write: impl FnOnce(&mut Self)) {
        self.uint(0);
        let offset = self.0.len() - 4;
        self.align(alignment);
        let start = self.0.len();
        write(self);
        let size = (self.0.len() - start) as u32;
        self.0[offset..offset + 4].copy_from_slice(&size.to_le_bytes());
    }

    fn strings(values: &[&str]) -> Self {
        let mut b = Self::default();
        for value in values {
            b.string(value);
        }
        b
    }

    fn entry(&mut self, key: &str, value: &str) {
        self.align(8);
        self.string(key);
        self.signature("s");
        self.string(value);
    }

    fn flag(&mut self, key: &str) {
        self.align(8);
        self.string(key);
        self.signature("b");
        self.uint(1);
    }

    fn method(
        self,
        serial: u32,
        dest: &str,
        path: &str,
        iface: &str,
        member: &str,
        sig: &str,
    ) -> Vec<u8> {
        let mut header = Self(vec![b'l', 1, 0, 1]);
        header.uint(self.0.len() as u32);
        header.uint(serial);
        header.array(8, |b| {
            for (field, kind, value) in [
                (1, "o", path),
                (2, "s", iface),
                (3, "s", member),
                (6, "s", dest),
                (8, "g", sig),
            ] {
                b.align(8);
                b.0.push(field);
                b.signature(kind);
                if kind == "g" {
                    b.signature(value);
                } else {
                    b.string(value);
                }
            }
        });
        header.align(8);
        header.0.extend(self.0);
        header.0
    }
}

struct Read<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Read<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn take(&mut self, len: usize) -> io::Result<&'a [u8]> {
        let end = self.pos.checked_add(len).ok_or_else(invalid)?;
        let bytes = self.bytes.get(self.pos..end).ok_or_else(invalid)?;
        self.pos = end;
        Ok(bytes)
    }

    fn align(&mut self, n: usize) -> io::Result<()> {
        require(
            self.take(self.pos.next_multiple_of(n) - self.pos)?
                .iter()
                .all(|v| *v == 0),
        )
    }

    fn uint(&mut self) -> io::Result<u32> {
        self.align(4)?;
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn string(&mut self) -> io::Result<&'a str> {
        let n = self.uint()? as usize;
        self.text(n)
    }

    fn signature(&mut self) -> io::Result<&'a str> {
        let n = self.take(1)?[0] as usize;
        self.text(n)
    }

    fn text(&mut self, n: usize) -> io::Result<&'a str> {
        let value = self.take(n)?;
        require(self.take(1)? == [0] && !value.contains(&0))?;
        std::str::from_utf8(value).map_err(|_| invalid())
    }

    fn array(&mut self, alignment: usize) -> io::Result<Self> {
        let n = self.uint()? as usize;
        self.align(alignment)?;
        let pos = self.pos;
        self.take(n)?;
        Ok(Self {
            bytes: &self.bytes[..self.pos],
            pos,
        })
    }

    fn done(&self) -> bool {
        self.pos == self.bytes.len()
    }
}

#[derive(Default)]
struct Message {
    kind: u8,
    reply: u32,
    sender: String,
    path: String,
    interface: String,
    member: String,
    error_name: String,
    sig: String,
    body: Vec<u8>,
}

impl Message {
    fn size(prefix: &[u8]) -> io::Result<usize> {
        let mut r = Read::new(prefix);
        let fixed = r.take(4)?;
        require(fixed[0] == b'l' && (1..=4).contains(&fixed[1]) && fixed[3] == 1)?;
        let body = r.uint()? as usize;
        require(r.uint()? != 0)?;
        let fields = r.uint()? as usize;
        require(fields <= 16384 && body <= MAX_FRAME)?;
        let total = 16 + fields.next_multiple_of(8) + body;
        require(total <= MAX_FRAME)?;
        Ok(total)
    }

    fn decode(bytes: &[u8]) -> io::Result<Self> {
        require(Self::size(bytes)? == bytes.len())?;
        let mut r = Read::new(bytes);
        r.take(8)?;
        r.uint()?;
        let mut msg = Self {
            kind: bytes[1],
            ..Self::default()
        };
        let mut fields = r.array(8)?;
        let mut seen = [false; 256];
        while !fields.done() {
            fields.align(8)?;
            let id = fields.take(1)?[0];
            require(!std::mem::replace(&mut seen[id as usize], true))?;
            match (id, fields.signature()?) {
                (1, "o") => msg.path = fields.string()?.into(),
                (2, "s") => msg.interface = fields.string()?.into(),
                (3, "s") => msg.member = fields.string()?.into(),
                (4, "s") => msg.error_name = fields.string()?.into(),
                (6, "s") => {
                    fields.string()?;
                }
                (5, "u") => msg.reply = fields.uint()?,
                (7, "s") => msg.sender = fields.string()?.into(),
                (8, "g") => msg.sig = fields.signature()?.into(),
                (9, "u") => require(fields.uint()? == 0)?,
                _ => return Err(invalid()),
            }
        }
        r.align(8)?;
        msg.body.extend(&bytes[r.pos..]);
        Ok(msg)
    }

    fn reader(&self, sig: &str) -> io::Result<Read<'_>> {
        require(self.sig == sig)?;
        Ok(Read::new(&self.body))
    }

    fn value(&self, sig: &str) -> io::Result<&str> {
        let mut r = self.reader(sig)?;
        let text = r.string()?;
        require(r.done())?;
        Ok(text)
    }

    fn fdo_create_reply(&self) -> Option<(NonZeroU32, FdoCreateReply)> {
        let reply = match self.kind {
            2 => {
                let mut r = self.reader("u").ok()?;
                let number = NonZeroU32::new(r.uint().ok()?)?;
                r.done().then_some(FdoCreateReply::Created(number))?
            }
            3 if self.error_name.len() <= 255
                && self.error_name.contains('.')
                && self.error_name.split('.').all(|part| {
                    part.as_bytes().first().is_some_and(|b| !b.is_ascii_digit())
                        && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                })
                && ((self.sig.is_empty() && self.body.is_empty()) || self.value("s").is_ok()) =>
            {
                FdoCreateReply::Rejected
            }
            _ => return None,
        };
        Some((NonZeroU32::new(self.reply)?, reply))
    }

    fn owner_changed(&self, name: &str) -> bool {
        self.kind == 4
            && self.sender == DBUS
            && self.path == BUS_PATH
            && self.interface == DBUS
            && self.member == "NameOwnerChanged"
            && self.sig == "sss"
            && Read::new(&self.body).string().ok() == Some(name)
    }
}

struct Bus {
    stream: UnixStream,
    unique: String,
    serial: u32,
    frame: Vec<u8>,
    filled: usize,
    write_incomplete: bool,
    pending: VecDeque<Message>,
}

impl Bus {
    async fn connect(path: &Path, uid: u32) -> io::Result<Self> {
        let mut stream = UnixStream::connect(path).await?;
        if stream.peer_cred()?.uid() != uid {
            return Err(denied());
        }
        let auth = format!(
            "\0AUTH EXTERNAL {}\r\n",
            hex::encode(unsafe { libc::geteuid() }.to_string())
        );
        stream.write_all(auth.as_bytes()).await?;
        let mut response = Vec::new();
        while !response.ends_with(b"\r\n") {
            require(response.len() < 128)?;
            response.push(stream.read_u8().await?);
        }
        require(
            response.starts_with(b"OK ")
                && response.len() == 37
                && response[3..35].iter().all(u8::is_ascii_hexdigit),
        )?;
        stream.write_all(b"BEGIN\r\n").await?;
        let mut bus = Self {
            stream,
            unique: String::new(),
            serial: 0,
            frame: vec![0; 16],
            filled: 0,
            write_incomplete: false,
            pending: VecDeque::new(),
        };
        bus.unique = bus
            .driver("Hello", "", Body::default())
            .await?
            .value("s")?
            .into();
        require(bus.unique.starts_with(':'))?;
        Ok(bus)
    }

    // Cancellation-safe when a desktop command wins select! mid-frame.
    async fn read(&mut self) -> io::Result<Message> {
        loop {
            let n = self.stream.read(&mut self.frame[self.filled..]).await?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.filled += n;
            if self.filled != self.frame.len() {
                continue;
            }
            if self.filled == 16 {
                let total = Message::size(&self.frame)?;
                self.frame.resize(total, 0);
                if total != 16 {
                    continue;
                }
            }
            let msg = Message::decode(&self.frame)?;
            self.filled = 0;
            self.frame.truncate(16);
            return Ok(msg);
        }
    }

    async fn next(&mut self) -> io::Result<Message> {
        match self.pending.pop_front() {
            Some(m) => Ok(m),
            None => self.read().await,
        }
    }

    fn next_serial(&mut self) -> io::Result<NonZeroU32> {
        self.serial = self.serial.checked_add(1).ok_or_else(invalid)?;
        NonZeroU32::new(self.serial).ok_or_else(invalid)
    }

    async fn write_message(&mut self, mut bytes: &[u8]) -> io::Result<()> {
        // If a write is cancelled mid-frame, appending another message would
        // corrupt the stream. In particular do not append CloseNotification.
        require(!self.write_incomplete)?;
        while !bytes.is_empty() {
            let count = self.stream.write(bytes).await?;
            if count == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            bytes = &bytes[count..];
            self.write_incomplete = !bytes.is_empty();
        }
        Ok(())
    }

    async fn call(
        &mut self,
        dest: &str,
        path: &str,
        iface: &str,
        member: &str,
        sig: &str,
        body: Body,
    ) -> io::Result<Message> {
        let serial = self.next_serial()?.get();
        let bytes = body.method(serial, dest, path, iface, member, sig);
        timeout(Duration::from_millis(750), async {
            self.write_message(&bytes).await?;
            loop {
                let msg = self.read().await?;
                if matches!(msg.kind, 2 | 3) && msg.reply == serial {
                    if msg.kind == 3 {
                        return Err(io::ErrorKind::Unsupported.into());
                    }
                    require(if dest == DBUS || dest.starts_with(':') {
                        msg.sender == dest
                    } else {
                        msg.sender.starts_with(':')
                    })?;
                    return Ok(msg);
                }
                if msg.kind == 4 {
                    require(self.pending.len() < QUEUE)?;
                    self.pending.push_back(msg);
                }
            }
        })
        .await?
    }

    async fn driver(&mut self, member: &str, sig: &str, body: Body) -> io::Result<Message> {
        self.call(DBUS, BUS_PATH, DBUS, member, sig, body).await
    }

    async fn add_match(&mut self, rule: &str) -> io::Result<()> {
        self.driver("AddMatch", "s", Body::strings(&[rule])).await?;
        Ok(())
    }

    async fn watch_owner(&mut self, name: &str) -> io::Result<()> {
        self.add_match(&format!("type='signal',sender='{DBUS}',interface='{DBUS}',member='NameOwnerChanged',arg0='{name}'")).await
    }

    async fn owner(&mut self, name: &str) -> io::Result<String> {
        let owner = self
            .driver("GetNameOwner", "s", Body::strings(&[name]))
            .await?
            .value("s")?
            .to_owned();
        require(
            owner.starts_with(':')
                && owner
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b':' | b'.')),
        )?;
        Ok(owner)
    }
}

const LOGIN: &str = "org.freedesktop.login1";
const SESSION: &str = "org.freedesktop.login1.Session";

/// Server-side verification uses the *system* bus and the kernel peer PID,
/// never a session id, display variable or lock bit supplied by the GUI.
pub(crate) struct Login {
    bus: Bus,
    path: String,
    uid: u32,
    pid: u32,
}

impl Login {
    async fn lookup(bus: &mut Bus, pid: u32) -> io::Result<String> {
        let mut body = Body::default();
        body.uint(pid);
        let reply = bus
            .call(
                LOGIN,
                "/org/freedesktop/login1",
                "org.freedesktop.login1.Manager",
                "GetSessionByPID",
                "u",
                body,
            )
            .await?;
        let path = reply.value("o")?;
        require(
            path.starts_with("/org/freedesktop/login1/session/")
                && path
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_')),
        )?;
        Ok(path.into())
    }

    pub(crate) async fn verify(uid: u32, pid: u32) -> io::Result<Self> {
        timeout(DEADLINE, async {
            let mut bus = Bus::connect(Path::new("/run/dbus/system_bus_socket"), 0).await?;
            let path = Self::lookup(&mut bus, pid).await?;
            bus.watch_owner(LOGIN).await?;
            bus.add_match(&format!("type='signal',sender='{LOGIN}',path='{path}'"))
                .await?;
            let mut login = Self {
                bus,
                path,
                uid,
                pid,
            };
            login.check().await?;
            Ok(login)
        })
        .await?
    }

    async fn check(&mut self) -> io::Result<()> {
        if Self::lookup(&mut self.bus, self.pid).await? != self.path {
            return Err(denied());
        }
        for (name, kind) in [
            ("User", "(uo)"),
            ("Class", "s"),
            ("Type", "s"),
            ("Remote", "b"),
            ("Active", "b"),
            ("LockedHint", "b"),
        ] {
            let reply = self
                .bus
                .call(
                    LOGIN,
                    &self.path,
                    PROPERTIES,
                    "Get",
                    "ss",
                    Body::strings(&[SESSION, name]),
                )
                .await?;
            let mut r = reply.reader("v")?;
            require(r.signature()? == kind)?;
            let ok = match name {
                "User" => {
                    r.align(8)?;
                    let uid = r.uint()?;
                    r.string()?;
                    uid == self.uid
                }
                "Class" => matches!(r.string()?, "user" | "user-early"),
                // This gate establishes graphical presence only. It never
                // selects a notification backend or infers any capability.
                "Type" => matches!(r.string()?, "wayland" | "x11" | "mir"),
                "Active" => r.uint()? == 1,
                _ => r.uint()? == 0,
            };
            if !ok || !r.done() {
                return Err(denied());
            }
        }
        Ok(())
    }

    pub(crate) async fn revoked(&mut self) -> io::Result<()> {
        loop {
            tokio::select! {
                result = self.bus.next() => {
                    let msg = result?;
                    if msg.owner_changed(LOGIN) || (msg.path == self.path && msg.member == "Lock") {
                        return Err(denied());
                    }
                    if msg.path != self.path || msg.member != "PropertiesChanged" {
                        continue;
                    }
                    // Do not miss a quick lock/unlock between two reads.
                    let mut r = msg.reader("sa{sv}as")?;
                    if r.string()? == SESSION {
                        let mut changes = r.array(8)?;
                        if !changes.done() {
                            changes.align(8)?;
                            if matches!(changes.string()?, "LockedHint" | "Active" | "State") {
                                return Err(denied());
                            }
                        }
                    }
                }
                _ = tokio::time::sleep(Duration::from_secs(5)) => {}
            }
            timeout(DEADLINE, self.check()).await??;
        }
    }
}

fn session_socket(uid: u32, address: Option<&str>) -> io::Result<PathBuf> {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};
    let Some(address) = address else {
        return Ok(format!("/run/user/{uid}/bus").into());
    };
    let (abstract_socket, value) = address
        .split(';')
        .filter_map(|s| s.strip_prefix("unix:"))
        .flat_map(|s| s.split(','))
        .find_map(|s| {
            s.strip_prefix("path=")
                .map(|v| (false, v))
                .or_else(|| s.strip_prefix("abstract=").map(|v| (true, v)))
        })
        .ok_or_else(denied)?;
    let mut bytes = Vec::new();
    let mut iter = value.bytes();
    while let Some(b) = iter.next() {
        bytes.push(if b == b'%' {
            let mut hex = [0; 2];
            for v in &mut hex {
                *v = iter.next().ok_or_else(invalid)?;
            }
            u8::from_str_radix(std::str::from_utf8(&hex).map_err(|_| invalid())?, 16)
                .map_err(|_| invalid())?
        } else {
            b
        });
    }
    require(!bytes.is_empty() && !bytes.contains(&0))?;
    if abstract_socket {
        // Tokio uses the leading NUL to select Linux's abstract namespace.
        bytes.insert(0, 0);
    } else {
        require(bytes.starts_with(b"/"))?;
    }
    Ok(PathBuf::from(OsString::from_vec(bytes)))
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

type Key = (NodeId, NotificationId, NotificationId);

struct CopyId {
    revision: Counter,
    number: u32,
    opaque: String,
}

#[derive(Default)]
struct Copies {
    owner: String,
    ids: HashMap<Key, CopyId>,
}

impl Copies {
    fn bind(&mut self, owner: String) {
        if owner != self.owner {
            self.ids.clear();
            self.owner = owner;
        }
    }

    fn signal(&mut self, msg: &Message, user_session: Counter) -> io::Result<Option<Event>> {
        if msg.kind != 4
            || self.owner.is_empty()
            || msg.sender != self.owner
            || msg.path != FDO_PATH
            || msg.interface != FDO
        {
            return Ok(None);
        }
        match msg.member.as_str() {
            "NotificationClosed" => {
                let mut r = msg.reader("uu")?;
                let id = r.uint()?;
                let _reason = r.uint()?;
                require(r.done())?;
                // All reasons are local, including dismissal by the user.
                self.ids.retain(|_, copy| copy.number != id);
            }
            "ActionInvoked" => {
                let mut r = msg.reader("us")?;
                let id = r.uint()?;
                if r.string()? == "default"
                    && r.done()
                    && let Some((&(origin_device_id, epoch, item_id), copy)) =
                        self.ids.iter().find(|(_, v)| v.number == id && id != 0)
                {
                    return Ok(Some(Event::Intent {
                        user_session,
                        origin_device_id,
                        epoch,
                        item_id,
                        revision: copy.revision,
                        intent: NotificationIntent::Click,
                    }));
                }
            }
            _ => {}
        }
        Ok(None)
    }
}

struct PendingPopup {
    started: Instant,
    call: FdoPendingCreate<Key>,
}

impl PendingPopup {
    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn cleanup_budget(&mut self) -> u64 {
        let now = self.now_ms();
        self.call.begin_cleanup(now).saturating_sub(now)
    }
}

struct Popup {
    bus: Bus,
    copies: Copies,
    portal: bool,
    actions: bool,
    body: bool,
    pending_create: Option<PendingPopup>,
}

impl Popup {
    async fn probe(path: &Path, uid: u32, portal: bool) -> io::Result<Self> {
        let mut bus = Bus::connect(path, uid).await?;
        let name = if portal { PORTAL } else { FDO };
        bus.watch_owner(name).await?;
        let mut actions = false;
        let mut body = false;
        let reply = if portal {
            let reply = bus
                .call(
                    PORTAL,
                    PORTAL_PATH,
                    PROPERTIES,
                    "Get",
                    "ss",
                    Body::strings(&[PORTAL_IFACE, "version"]),
                )
                .await?;
            let mut r = reply.reader("v")?;
            require(r.signature()? == "u" && r.uint()? > 0 && r.done())?;
            reply
        } else {
            let reply = bus
                .call(FDO, FDO_PATH, FDO, "GetCapabilities", "", Body::default())
                .await?;
            let mut r = reply.reader("as")?;
            let mut caps = r.array(4)?;
            require(r.done())?;
            while !caps.done() {
                match caps.string()? {
                    "actions" => actions = true,
                    "body" => body = true,
                    _ => {}
                }
            }
            for member in ["NotificationClosed", "ActionInvoked"] {
                if member == "ActionInvoked" && !actions {
                    continue;
                }
                bus.add_match(&format!("type='signal',sender='{FDO}',interface='{FDO}',path='{FDO_PATH}',member='{member}'")).await?;
            }
            reply
        };
        let owner = bus.owner(name).await?;
        require(owner == reply.sender)?;
        // Ignore initial name acquisition before this probe's owner barrier.
        bus.pending.clear();
        Ok(Self {
            bus,
            copies: Copies {
                owner,
                ..Default::default()
            },
            portal,
            actions,
            body,
            pending_create: None,
        })
    }

    async fn show(
        &mut self,
        key: Key,
        revision: Counter,
        popup: bool,
        sound_enabled: bool,
        remaining: u32,
    ) -> io::Result<()> {
        let previous = self.copies.ids.get(&key);
        if remaining == 0 {
            return self.close(key).await;
        }
        if !popup && previous.is_none() {
            return Ok(());
        }
        require(previous.is_some() || self.copies.ids.len() < MAX_CARDS * MAX_SUBSCRIPTIONS)?;
        let replace = previous.map_or(0, |v| v.number);
        let opaque = previous
            .map(|v| v.opaque.clone())
            .unwrap_or_else(|| hex::encode(rand::random::<[u8; 16]>()));
        let mut b = Body::default();
        let title = "MioCube";
        let text = "收到一条通知";
        let number = if self.portal {
            // Portal does not promise a silent replacement. The generic hint
            // has not changed; update just the local binding.
            if previous.is_none() {
                b.string(&opaque);
                b.array(8, |b| {
                    b.entry("title", title);
                    b.entry("body", text);
                });
                self.copies.ids.insert(
                    key,
                    CopyId {
                        revision,
                        number: 0,
                        opaque: opaque.clone(),
                    },
                );
                self.bus
                    .call(
                        &self.copies.owner,
                        PORTAL_PATH,
                        PORTAL_IFACE,
                        "AddNotification",
                        "sa{sv}",
                        b,
                    )
                    .await?;
            }
            0
        } else {
            b.string(title);
            b.uint(replace);
            b.string("");
            b.string(&escape(if self.body {
                title
            } else {
                "MioCube · 收到一条通知"
            }));
            b.string(&escape(if self.body { text } else { "" }));
            b.array(4, |b| {
                if self.actions {
                    b.string("default");
                    b.string("打开");
                }
            });
            b.array(8, |b| {
                b.flag("transient");
                b.entry("x-miocube-origin", &opaque);
                if replace != 0 || !sound_enabled {
                    b.flag("suppress-sound");
                }
            });
            b.uint(remaining.min(8000));
            if replace == 0 {
                self.create(key, b).await?.get()
            } else {
                let reply = self
                    .bus
                    .call(
                        &self.copies.owner,
                        FDO_PATH,
                        FDO,
                        "Notify",
                        "susssasa{sv}i",
                        b,
                    )
                    .await?;
                let mut r = reply.reader("u")?;
                let id = r.uint()?;
                require(id == replace && r.done())?;
                id
            }
        };
        self.copies.ids.insert(
            key,
            CopyId {
                revision,
                number,
                opaque,
            },
        );
        Ok(())
    }

    async fn create(&mut self, key: Key, body: Body) -> io::Result<NonZeroU32> {
        require(self.pending_create.is_none())?;
        let serial = self.bus.next_serial()?;
        let owner = self.copies.owner.clone();
        let bytes = body.method(
            serial.get(),
            &owner,
            FDO_PATH,
            FDO,
            "Notify",
            "susssasa{sv}i",
        );
        // Arm before the write, using its allocated serial. Both an elapsed
        // call deadline and cancellation of this future leave the same record.
        self.pending_create = Some(PendingPopup {
            started: Instant::now(),
            call: FdoPendingCreate::new(key, owner, serial),
        });
        timeout(Duration::from_millis(750), async {
            if self
                .bus
                .pending
                .iter()
                .any(|message| message.owner_changed(FDO))
            {
                self.lose_fdo_owner();
                return Err(denied());
            }
            self.bus.write_message(&bytes).await?;
            loop {
                let message = self.bus.read().await?;
                if message.owner_changed(FDO) {
                    self.lose_fdo_owner();
                    return Err(denied());
                }
                if let Some((_, id)) = self.settle_create(&message) {
                    return Ok(id);
                }
                if self.pending_create.is_none() {
                    return Err(io::ErrorKind::Unsupported.into());
                }
                if message.kind == 4 {
                    require(self.bus.pending.len() < QUEUE)?;
                    self.bus.pending.push_back(message);
                }
            }
        })
        .await?
    }

    fn settle_create(&mut self, message: &Message) -> Option<(Key, NonZeroU32)> {
        let (serial, reply) = message.fdo_create_reply()?;
        let pending = self.pending_create.as_mut()?;
        let now = pending.now_ms();
        let result = pending.call.settle(now, &message.sender, serial, reply);
        if !pending.call.is_pending(now) {
            self.pending_create = None;
        }
        result
    }

    fn lose_fdo_owner(&mut self) {
        self.pending_create = None;
        self.copies.bind(String::new());
    }

    async fn close(&mut self, key: Key) -> io::Result<()> {
        let Some(copy) = self.copies.ids.get(&key) else {
            return Ok(());
        };
        let mut b = Body::default();
        if self.portal {
            b.string(&copy.opaque);
            self.bus
                .call(
                    &self.copies.owner,
                    PORTAL_PATH,
                    PORTAL_IFACE,
                    "RemoveNotification",
                    "s",
                    b,
                )
                .await?;
        } else {
            b.uint(copy.number);
            self.bus
                .call(
                    &self.copies.owner,
                    FDO_PATH,
                    FDO,
                    "CloseNotification",
                    "u",
                    b,
                )
                .await?;
        }
        self.copies.ids.remove(&key);
        Ok(())
    }

    async fn handle(&mut self, command: &Command) -> io::Result<()> {
        match command {
            Command::Show {
                item,
                popup,
                sound_enabled,
                ..
            } => {
                self.show(
                    (item.origin_device_id, item.epoch, item.card.item_id),
                    item.card.revision,
                    *popup,
                    *sound_enabled,
                    item.remaining_ms,
                )
                .await?
            }
            Command::Hide {
                origin_device_id,
                epoch,
                item_id,
                ..
            } => self.close((*origin_device_id, *epoch, *item_id)).await?,
            Command::ClearScope {
                origin_device_id,
                epoch,
                ..
            } => {
                let bytes = self.removals(|(peer, e, _)| peer == origin_device_id && e == epoch)?;
                timeout(
                    Duration::from_millis(FDO_CREATE_CLEANUP_MS),
                    self.bus.write_message(&bytes),
                )
                .await??;
            }
            _ => {}
        }
        Ok(())
    }

    fn removals(&mut self, matches: impl Fn(&Key) -> bool) -> io::Result<Vec<u8>> {
        // Batch teardown without waiting for one reply per card.
        let mut bytes = Vec::new();
        for (_, copy) in self.copies.ids.extract_if(|key, _| matches(key)) {
            let mut b = Body::default();
            let serial = self.bus.next_serial()?.get();
            let mut call = if self.portal {
                b.string(&copy.opaque);
                b.method(
                    serial,
                    &self.copies.owner,
                    PORTAL_PATH,
                    PORTAL_IFACE,
                    "RemoveNotification",
                    "s",
                )
            } else {
                b.uint(copy.number);
                b.method(
                    serial,
                    &self.copies.owner,
                    FDO_PATH,
                    FDO,
                    "CloseNotification",
                    "u",
                )
            };
            call[2] = 1; // NO_REPLY_EXPECTED
            bytes.extend(call);
        }
        Ok(bytes)
    }

    async fn clear(&mut self) {
        let budget = self
            .pending_create
            .as_mut()
            .map_or(FDO_CREATE_CLEANUP_MS, PendingPopup::cleanup_budget);
        let _ = timeout(Duration::from_millis(budget), async {
            if self
                .bus
                .pending
                .iter()
                .any(|message| message.owner_changed(if self.portal { PORTAL } else { FDO }))
            {
                self.lose_fdo_owner();
                return Ok(());
            }
            let known = self.removals(|_| true)?;
            self.bus.write_message(&known).await?;
            // Finish only the matching reply, never retry Notify.
            while self.pending_create.is_some() {
                let message = self.bus.next().await?;
                if message.owner_changed(FDO) {
                    self.lose_fdo_owner();
                    break;
                }
                if let Some((key, number)) = self.settle_create(&message) {
                    self.copies.ids.insert(
                        key,
                        CopyId {
                            revision: Counter(0),
                            number: number.get(),
                            opaque: String::new(),
                        },
                    );
                    let late = self.removals(|_| true)?;
                    self.bus.write_message(&late).await?;
                }
            }
            Ok::<(), io::Error>(())
        })
        .await;
        self.pending_create = None;
    }
}

impl Drop for Popup {
    fn drop(&mut self) {
        // A runtime shutdown can drop the worker before asynchronous cleanup.
        if !self.bus.write_incomplete
            && !self.copies.ids.is_empty()
            && let Ok(bytes) = self.removals(|_| true)
        {
            let _ = self.bus.stream.try_write(&bytes);
        }
    }
}

// Plasma registers /NotificationWatcher callbacks via NotificationManager.
// The ordinary org.kde.NotificationWatcher.Notify callback forwards raw client
// hints, not the original bus sender. Discovery is not attribution.
async fn watcher_available(path: &Path, uid: u32) -> io::Result<bool> {
    let mut bus = Bus::connect(path, uid).await?;
    let owner = bus.owner(FDO).await?;
    let reply = bus
        .call(
            &owner,
            FDO_PATH,
            "org.freedesktop.DBus.Introspectable",
            "Introspect",
            "",
            Body::default(),
        )
        .await?;
    let xml = reply.value("s")?;
    Ok(xml.contains("org.kde.NotificationManager") && xml.contains("RegisterWatcher"))
}

struct Monitor {
    bus: Bus,
    sender: String,
    items: Sources,
}

impl Monitor {
    async fn open(path: &Path, uid: u32) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let mut bus = Bus::connect(path, uid).await?;
        let sender = bus.owner(PORTAL).await?;
        let reply = bus
            .driver("GetConnectionUnixProcessID", "s", Body::strings(&[&sender]))
            .await?;
        let mut r = reply.reader("u")?;
        let pid = r.uint()?;
        require(r.done() && pid != 0 && pid != std::process::id())?;
        // Never accept a process merely for claiming the well-known name.
        let exe = tokio::fs::read_link(format!("/proc/{pid}/exe")).await?;
        let meta = tokio::fs::metadata(&exe).await?;
        if !matches!(
            exe.to_str(),
            Some("/usr/libexec/xdg-desktop-portal" | "/usr/lib/xdg-desktop-portal")
        ) || meta.uid() != 0
            || meta.mode() & 0o022 != 0
        {
            return Err(denied());
        }
        let mut b = Body::default();
        b.array(4, |b| {
            // Only portal -> backend calls carry a portal-assigned app id.
            for member in ["AddNotification", "RemoveNotification"] {
                b.string(&format!(
                    "type='method_call',sender='{sender}',path='{PORTAL_PATH}',interface='{BACKEND}',member='{member}'"
                ));
            }
            b.string(&format!("type='signal',sender='{DBUS}',interface='{DBUS}',member='NameOwnerChanged',arg0='{PORTAL}'"));
        });
        b.uint(0);
        bus.call(
            DBUS,
            BUS_PATH,
            "org.freedesktop.DBus.Monitoring",
            "BecomeMonitor",
            "asu",
            b,
        )
        .await?;
        let mut check = Bus::connect(path, uid).await?;
        require(check.owner(PORTAL).await? == sender)?;
        Ok(Self {
            bus,
            sender,
            items: Sources::default(),
        })
    }

    fn parse(
        &mut self,
        msg: &Message,
        copies: Option<&Popup>,
        user_session: Counter,
    ) -> io::Result<Option<Event>> {
        if msg.owner_changed(PORTAL) {
            return Err(denied());
        }
        if msg.kind != 1
            || msg.path != PORTAL_PATH
            || msg.interface != BACKEND
            || msg.sender != self.sender
            || msg.sender == self.bus.unique
        {
            return Ok(None);
        }
        let add = match msg.member.as_str() {
            "AddNotification" => true,
            "RemoveNotification" => false,
            _ => return Ok(None),
        };
        let mut r = msg.reader(if add { "ssa{sv}" } else { "ss" })?;
        let app = r.string()?;
        let id = r.string()?;
        let key = (app.to_owned(), id.to_owned());
        if !add {
            require(r.done())?;
            return Ok(self.items.remove(&key, user_session));
        }
        if !original(app, id, copies.map(|p| &p.copies)) {
            return self.items.post(key, user_session, None);
        }
        self.items.post(
            key,
            user_session,
            portal_post(app, &mut r, portal_origin()).ok(),
        )
    }
}

fn original(app: &str, id: &str, copies: Option<&Copies>) -> bool {
    app.len() <= 256
        && app.contains('.')
        && app.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        })
        && !app.to_ascii_lowercase().contains("miocube")
        && !id.is_empty()
        && id.len() <= 256
        && !copies.is_some_and(|c| c.ids.values().any(|v| v.opaque == id))
}

// The portal authenticates the app id, not whether the original was
// public, dismissible, non-ongoing or itself a mirror. A client-supplied
// category can exclude a post but cannot attest to these properties.
fn portal_origin() -> NotificationOrigin {
    NotificationOrigin::default()
}

// Fail closed for unknown hint types and privacy semantics. Never descend
// recursively into action data, images, file descriptors or markup.
fn portal_post(
    app: &str,
    r: &mut Read<'_>,
    origin: NotificationOrigin,
) -> io::Result<NotificationPostDto> {
    let mut entries = r.array(8)?;
    require(r.done())?;
    let mut title = None;
    let mut preview = None;
    let mut seen = Vec::new();
    while !entries.done() {
        entries.align(8)?;
        let key = entries.string()?;
        require(seen.len() < 16 && !seen.contains(&key))?;
        seen.push(key);
        require(entries.signature()? == "s")?;
        let value = entries.string()?;
        match key {
            "title" => title = Some(value.to_owned()),
            "body" => preview = Some(value.to_owned()),
            "priority" if matches!(value, "normal" | "low") => {}
            "category" if matches!(value, "im.received" | "email.arrived" | "message") => {}
            "default-action" => {}
            _ => return Err(denied()),
        }
    }
    require(seen.contains(&"category"))?;
    crate::native_notifications::desktop_post(
        origin,
        app.into(),
        // The portal's selector is private. Never pass it as a display name.
        "App".into(),
        title.ok_or_else(invalid)?,
        preview,
    )
    .ok_or_else(denied)
}

type SourceKey = (String, String);
#[derive(Default)]
struct Sources(NotificationSourceLifetimes<SourceKey>);

impl Sources {
    fn remove(&mut self, key: &SourceKey, user_session: Counter) -> Option<Event> {
        Some(Event::Remove {
            user_session,
            lifetime: self.0.remove(key)?,
        })
    }

    fn post(
        &mut self,
        key: SourceKey,
        user_session: Counter,
        post: Option<NotificationPostDto>,
    ) -> io::Result<Option<Event>> {
        let post = post.and_then(|post| {
            prepare_post(
                post,
                &NotificationPreferencesDto {
                    enabled: true,
                    ..Default::default()
                },
                true,
                true,
            )
        });
        // Failure means the capture generation is no longer continuous.
        // Propagate to the worker, which retires the bridge and its source keys.
        let Some(pair) = self
            .0
            .observe(key, post.is_some())
            .map_err(io::Error::other)?
        else {
            return Ok(None);
        };
        let (lifetime, revision) = (pair.lifetime, pair.revision);
        let post = post
            .map(|mut post| {
                post.lifetime = lifetime;
                post.revision = revision;
                post
            })
            .unwrap_or_else(|| NotificationPostDto {
                lifetime,
                revision,
                app_id: String::new(),
                app_name: String::new(),
                title: None,
                preview: None,
                source: NotificationSourceKind::Unknown,
                ongoing: false,
                foreground_service: false,
                clearable: false,
                private_or_hidden: true,
                sensitive: true,
                single_remote_input: false,
            });
        Ok(Some(Event::Post { user_session, post }))
    }
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Capabilities {
    pub(crate) capture: bool,
    pub(crate) popup: bool,
}

impl Capabilities {
    fn status(self) -> NotificationHostStatus {
        NotificationHostStatus {
            capture: if self.capture && portal_origin().eligible() {
                Capability::Ready
            } else {
                Capability::Unsupported
            },
            receive: Capability::Ready,
            popup: if self.popup {
                Capability::Ready
            } else {
                Capability::Unsupported
            },
            ..Default::default()
        }
    }

    pub(crate) fn apply(self, host: &NativeNotifications) {
        let status = self.status();
        host.set_capabilities(status.capture, status.receive, status.popup);
    }
}

pub(crate) struct Attachment {
    host: Arc<NativeNotifications>,
    session: Counter,
}

impl Attachment {
    pub(crate) fn new(
        host: &Arc<NativeNotifications>,
        caps: Capabilities,
    ) -> (Self, NotificationBridgeHandle) {
        caps.apply(host);
        let bridge = host.attach_bridge();
        (
            Self {
                host: host.clone(),
                session: bridge.user_session,
            },
            bridge,
        )
    }
}

impl Drop for Attachment {
    fn drop(&mut self) {
        self.host.detach_bridge(self.session, Suspension::Detached);
    }
}

/// A probe owns its bus connections. Never reuse it across user generations.
pub struct Desktop {
    login: Option<Login>,
    popup: Option<Popup>,
    authorized_monitor: Option<PathBuf>,
    monitor: Option<Monitor>,
    pub plasma_watcher: bool,
}

impl Desktop {
    fn unavailable() -> Self {
        Self {
            login: None,
            popup: None,
            authorized_monitor: None,
            monitor: None,
            plasma_watcher: false,
        }
    }

    /// Set allow_monitor only after explicit user consent to portal monitoring.
    pub async fn probe(allow_monitor: bool) -> Self {
        let uid = unsafe { libc::geteuid() };
        let Ok(login) = Login::verify(uid, std::process::id()).await else {
            return Self::unavailable();
        };
        let mut desktop = Self {
            login: Some(login),
            ..Self::unavailable()
        };
        let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").ok();
        let Ok(path) = session_socket(uid, address.as_deref()) else {
            return desktop;
        };
        let sandbox = Path::new("/.flatpak-info").exists() || std::env::var_os("SNAP").is_some();
        let prefer_portal = sandbox || std::env::var("GTK_USE_PORTAL").as_deref() == Ok("1");
        for portal in [prefer_portal, !prefer_portal] {
            if sandbox && !portal {
                break;
            }
            if let Ok(Ok(popup)) = timeout(DEADLINE, Popup::probe(&path, uid, portal)).await {
                desktop.popup = Some(popup);
                break;
            }
        }
        if !sandbox {
            desktop.plasma_watcher = matches!(
                timeout(DEADLINE, watcher_available(&path, uid)).await,
                Ok(Ok(true))
            );
            if allow_monitor
                && portal_origin().eligible()
                && matches!(
                    timeout(DEADLINE, Monitor::open(&path, uid)).await,
                    Ok(Ok(_))
                )
            {
                desktop.authorized_monitor = Some(path);
            }
        }
        desktop
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            capture: self.authorized_monitor.is_some(),
            popup: self.popup.is_some(),
        }
    }

    pub fn status(&self) -> NotificationHostStatus {
        if self.login.is_none() {
            return NotificationHostStatus::default();
        }
        self.capabilities().status()
    }

    pub async fn standalone(
        mut self,
        host: &Arc<NativeNotifications>,
        stop: CancellationToken,
    ) -> io::Result<NotificationSession> {
        static DESKTOP: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let login = self.verify_attachment().await?;
        let permit = DESKTOP
            .try_acquire()
            .map_err(|_| io::ErrorKind::AlreadyExists)?;
        let caps = self.capabilities();
        let (lease, bridge) = Attachment::new(host, caps);
        self.start(login, bridge, Transport::Local(lease, permit), stop)
    }

    pub async fn daemon(
        mut self,
        link: &crate::unix_local_api::companion::Connection,
        stop: CancellationToken,
    ) -> io::Result<NotificationSession> {
        let login = self.verify_attachment().await?;
        let (bridge, lost) = link.notifications(self.capabilities()).await?;
        self.start(login, bridge, Transport::Remote(lost), stop)
    }

    async fn verify_attachment(&mut self) -> io::Result<Login> {
        let mut login = self.login.take().ok_or_else(denied)?;
        timeout(DEADLINE, login.check()).await??;
        // Never replay events buffered while the caller held the probe.
        if let Some(path) = &self.authorized_monitor {
            self.monitor = Some(timeout(DEADLINE, Monitor::open(path, login.uid)).await??);
        }
        Ok(login)
    }

    fn start(
        mut self,
        mut login: Login,
        mut bridge: NotificationBridgeHandle,
        transport: Transport,
        stop: CancellationToken,
    ) -> io::Result<NotificationSession> {
        if stop.is_cancelled() || bridge.events.is_closed() {
            return Err(denied());
        }
        let user_session = bridge.user_session;
        let capture = self.monitor.is_some();
        let lease = DrawerLease {
            stop,
            mailbox: Arc::new(Drawer::default()),
        };
        let output = lease.clone();
        let (events, mut input) = mpsc::channel(QUEUE);
        let worker = tokio::spawn(async move {
            let closed = bridge.events.clone();
            tokio::select! {
                biased;
                _ = output.stop.cancelled() => {}
                _ = closed.closed() => {}
                _ = login.revoked() => {}
                _ = self.run(&mut bridge, &transport, &output.mailbox, &mut input) => {}
            }
            drop(output);
            drop(input);
            drop(bridge);
            drop(closed);
            drop(transport);
            if let Some(popup) = &mut self.popup {
                popup.clear().await;
            }
        });
        Ok(NotificationSession {
            user_session,
            capture,
            lease,
            events,
            worker,
        })
    }

    async fn run(
        &mut self,
        bridge: &mut NotificationBridgeHandle,
        transport: &Transport,
        output: &Drawer,
        input: &mut mpsc::Receiver<Event>,
    ) -> io::Result<()> {
        let user_session = bridge.user_session;
        let send = |event| bridge.events.try_send(event).map_err(|_| denied());
        loop {
            let event = tokio::select! {
                msg = async { self.popup.as_mut().unwrap().bus.next().await }, if self.popup.is_some() => {
                    let popup = self.popup.as_mut().unwrap();
                    match msg {
                        Ok(msg) if msg.owner_changed(if popup.portal {PORTAL} else {FDO}) => {
                            popup.copies.bind(String::new());
                            self.popup = None;
                            transport.popup_lost(self.capabilities())?;
                            None
                        }
                        Ok(msg) => popup.copies.signal(&msg, user_session)?,
                        Err(_) => {
                            self.popup = None;
                            transport.popup_lost(self.capabilities())?;
                            None
                        }
                    }
                }
                msg = async { self.monitor.as_mut().unwrap().bus.next().await }, if self.monitor.is_some() => {
                    let parsed = self.monitor.as_mut().unwrap().parse(&msg?, self.popup.as_ref(), user_session);
                    if let Err(error) = &parsed
                        && error.get_ref().is_some_and(|error| error.is::<NotificationSourceContinuityLost>())
                    {
                        tracing::warn!("Linux notification capture retired: source continuity lost");
                        self.authorized_monitor = None;
                        self.monitor = None;
                        if let Transport::Local(lease, _) = transport {
                            self.capabilities().apply(&lease.host);
                        }
                    }
                    parsed?
                }
                event = input.recv() => Some(event.ok_or_else(denied)?),
                command = bridge.commands.recv() => {
                    let command = command.ok_or_else(denied)?;
                    if command_session(&command) != user_session {
                        return Err(denied());
                    }
                    if let Command::Invoke { epoch, request_id, .. } = &command {
                        send(Event::Outcome {
                            user_session,
                            epoch: *epoch,
                            request_id: *request_id,
                            outcome: NotificationActionOutcomeDto::Unsupported,
                        })?;
                        continue;
                    }
                    if matches!(command, Command::InvocationChecked { .. }) {
                        return Err(denied());
                    }
                    // A private preference can overtake a Show already
                    // queued on the UDS. Filter before either presentation.
                    let command = output.presentation(command);
                    if let Some(popup) = &mut self.popup
                        && popup.handle(&command).await.is_err()
                    {
                        // Keep ownership across this await. If the run loop
                        // is cancelled, worker teardown uses the same deadline.
                        popup.clear().await;
                        self.popup = None;
                        transport.popup_lost(self.capabilities())?;
                    }
                    output.push(command)?;
                    None
                }
            };
            if let Some(event) = event {
                send(event)?;
            }
        }
    }
}

fn command_session(command: &Command) -> Counter {
    match command {
        Command::Show { user_session, .. }
        | Command::Hide { user_session, .. }
        | Command::ClearScope { user_session, .. }
        | Command::Invoke { user_session, .. }
        | Command::InvocationChecked { user_session, .. }
        | Command::Pending { user_session, .. }
        | Command::Result { user_session, .. }
        | Command::Navigate { user_session, .. } => *user_session,
    }
}

enum Transport {
    Local(Attachment, tokio::sync::SemaphorePermit<'static>),
    Remote(mpsc::Sender<()>),
}

impl Transport {
    fn popup_lost(&self, caps: Capabilities) -> io::Result<()> {
        match self {
            Self::Local(lease, _permit) => caps.apply(&lease.host),
            Self::Remote(lost) => lost.try_send(()).map_err(|_| denied())?,
        }
        Ok(())
    }
}

pub(crate) fn validate_event(event: &mut Event, current: Counter, capture: bool) -> io::Result<()> {
    // A daemon client cannot turn unknown origin facts into a capture
    // capability by setting its flag on the private socket.
    let capture = capture && portal_origin().eligible();
    let session = match event {
        Event::Preferences {
            user_session,
            direction,
            preferences,
            ..
        } => {
            if preferences.enabled && validate_notification_filters(preferences).is_err() {
                return Err(invalid());
            }
            if *direction == NotificationDirection::Provide {
                // A portal monitor cannot execute a source action.
                preferences.allow_reply = false;
                preferences.allow_dismiss = false;
                if !capture && preferences.enabled {
                    return Err(denied());
                }
            }
            user_session
        }
        Event::Intent { user_session, .. } => user_session,
        Event::Post { user_session, .. } | Event::Remove { user_session, .. } if capture => {
            user_session
        }
        Event::Outcome {
            user_session,
            outcome: NotificationActionOutcomeDto::Unsupported,
            ..
        } => user_session,
        _ => return Err(denied()),
    };
    if *session != current {
        return Err(denied());
    }
    Ok(())
}

#[derive(Default)]
struct DrawerState {
    commands: VecDeque<Command>,
    receive: HashMap<NodeId, NotificationPreferencesDto>,
}

impl DrawerState {
    fn presentation(&self, command: Command) -> Command {
        if let Command::Show {
            user_session, item, ..
        } = &command
            && !self
                .receive
                .get(&item.origin_device_id)
                .is_some_and(|p| p.should_present(&item.card))
        {
            return Command::Hide {
                user_session: *user_session,
                origin_device_id: item.origin_device_id,
                epoch: item.epoch,
                item_id: item.card.item_id,
            };
        }
        command
    }
}

#[derive(Default)]
struct Drawer {
    state: Mutex<DrawerState>,
    ready: Notify,
}

impl Drawer {
    fn update(&self, peer: NodeId, preferences: &NotificationPreferencesDto) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        use NotificationPreferenceUpdate::*;
        match notification_preference_update(
            preferences,
            state.receive.len(),
            state.receive.contains_key(&peer),
            MAX_NOTIFICATION_PREFERENCES,
        ) {
            Store => {
                state.receive.insert(peer, preferences.clone());
            }
            Remove => {
                state.receive.remove(&peer);
            }
            InvalidFilters(_) => return Err(invalid()),
            AtCapacity => return Err(denied()),
        }
        Ok(())
    }

    fn presentation(&self, command: Command) -> Command {
        self.state.lock().unwrap().presentation(command)
    }

    fn push(&self, command: Command) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        state.commands.retain(|pending| {
            let Command::Show { item, .. } = pending else {
                return true;
            };
            match &command {
                Command::ClearScope {
                    origin_device_id,
                    epoch,
                    ..
                } => (item.origin_device_id, item.epoch) != (*origin_device_id, *epoch),
                Command::Hide {
                    origin_device_id,
                    epoch,
                    item_id,
                    ..
                } => {
                    (item.origin_device_id, item.epoch, item.card.item_id)
                        != (*origin_device_id, *epoch, *item_id)
                }
                _ => true,
            }
        });
        if state.commands.len() == QUEUE {
            return Err(denied());
        }
        state.commands.push_back(command);
        self.ready.notify_one();
        Ok(())
    }

    fn pop(&self) -> Option<Command> {
        let mut state = self.state.lock().unwrap();
        let command = state.commands.pop_front()?;
        Some(state.presentation(command))
    }

    fn drain(&self) -> Vec<Command> {
        let mut state = self.state.lock().unwrap();
        std::mem::take(&mut state.commands)
            .into_iter()
            .map(|command| state.presentation(command))
            .collect()
    }
}

// Both the session and its worker have a lease. Dropping either end
// retires the drawer, including when a runtime drops the unpolled worker.
#[derive(Clone)]
struct DrawerLease {
    stop: CancellationToken,
    mailbox: Arc<Drawer>,
}

impl DrawerLease {
    fn retire(&self) {
        self.stop.cancel();
        *self.mailbox.state.lock().unwrap() = DrawerState::default();
    }
}

impl Drop for DrawerLease {
    fn drop(&mut self) {
        self.retire();
    }
}

/// One private drawer feed. On None immediately clear the drawer. No command
/// or user action may be carried forward into the next generation.
pub struct NotificationSession {
    pub user_session: Counter,
    capture: bool,
    lease: DrawerLease,
    events: mpsc::Sender<Event>,
    worker: tokio::task::JoinHandle<()>,
}

impl NotificationSession {
    pub fn is_active(&self) -> bool {
        !self.lease.stop.is_cancelled() && !self.events.is_closed()
    }

    pub async fn recv(&mut self) -> Option<Command> {
        loop {
            let ready = self.lease.mailbox.ready.notified();
            if !self.is_active() {
                return None;
            }
            if let Some(command) = self.lease.mailbox.pop() {
                return self.is_active().then_some(command);
            }
            tokio::select! {
                biased;
                _ = self.lease.stop.cancelled() => return None,
                _ = ready => {}
            }
        }
    }

    pub fn submit(&self, mut event: Event) -> io::Result<()> {
        if !self.is_active() || !matches!(event, Event::Preferences { .. } | Event::Intent { .. }) {
            return Err(denied());
        }
        validate_event(&mut event, self.user_session, self.capture)?;
        let permit = self.events.try_reserve().map_err(|_| {
            self.lease.retire();
            io::ErrorKind::BrokenPipe
        })?;
        if let Event::Preferences {
            peer,
            direction: NotificationDirection::Receive,
            preferences,
            ..
        } = &event
        {
            self.lease.mailbox.update(*peer, preferences)?;
        }
        permit.send(event);
        Ok(())
    }

    pub async fn shutdown(mut self) {
        self.lease.retire();
        let _ = (&mut self.worker).await;
    }
}

/// One mailbox per graphical workspace. The UI and worker share this
/// owner; neither needs a relay task or a second set of command queues.
pub struct NotificationMailbox<T> {
    state: Mutex<Mount<T>>,
}

struct Mount<T> {
    monitor: bool,
    owner: Weak<T>,
    pending: Option<Weak<()>>,
    session: Option<NotificationSession>,
}

/// Single-use handoff across an asynchronous desktop probe and attachment.
pub struct NotificationMount(Arc<()>);

impl<T> Mount<T> {
    fn retire(&mut self) {
        self.pending = None;
        if let Some(session) = &self.session {
            session.lease.retire();
        }
    }

    fn current(&self, owner: &Arc<T>) -> Option<&NotificationSession> {
        self.session
            .as_ref()
            .filter(|s| self.owner.ptr_eq(&Arc::downgrade(owner)) && s.is_active())
    }

    fn matches(&self, mount: &NotificationMount) -> bool {
        self.owner.strong_count() > 0
            && self
                .pending
                .as_ref()
                .is_some_and(|p| p.ptr_eq(&Arc::downgrade(&mount.0)))
    }
}

impl<T> NotificationMailbox<T> {
    pub const fn new() -> Self {
        Self {
            state: Mutex::new(Mount {
                monitor: false,
                owner: Weak::new(),
                pending: None,
                session: None,
            }),
        }
    }

    pub fn monitoring(&self) -> bool {
        self.state.lock().unwrap().monitor
    }

    pub fn set_monitoring(&self, monitor: bool) {
        let mut state = self.state.lock().unwrap();
        if state.monitor != monitor {
            state.monitor = monitor;
            state.retire();
        }
    }

    pub fn retire(&self, owner: &Arc<T>) {
        let mut state = self.state.lock().unwrap();
        if state.owner.ptr_eq(&Arc::downgrade(owner)) {
            state.retire();
        }
    }

    async fn reserve(&self, owner: &Arc<T>) -> Option<(NotificationMount, bool)> {
        let mount = NotificationMount(Arc::new(()));
        let (old, monitor) = {
            let mut state = self.state.lock().unwrap();
            if state.current(owner).is_some()
                || state.owner.ptr_eq(&Arc::downgrade(owner))
                    && state.pending.as_ref().and_then(Weak::upgrade).is_some()
            {
                return None;
            }
            state.retire();
            state.owner = Arc::downgrade(owner);
            state.pending = Some(Arc::downgrade(&mount.0));
            (state.session.take(), state.monitor)
        };
        if let Some(old) = old {
            old.shutdown().await;
        }
        self.state
            .lock()
            .unwrap()
            .matches(&mount)
            .then_some((mount, monitor))
    }

    pub async fn probe(&self, owner: &Arc<T>) -> Option<(Desktop, NotificationMount)> {
        let (mount, monitor) = self.reserve(owner).await?;
        let desktop = Desktop::probe(monitor).await;
        self.state
            .lock()
            .unwrap()
            .matches(&mount)
            .then_some((desktop, mount))
    }

    pub fn attach(&self, mount: NotificationMount, session: NotificationSession) -> bool {
        let mut state = self.state.lock().unwrap();
        if !state.matches(&mount) || !session.is_active() {
            return false;
        }
        state.pending = None;
        state.session = Some(session);
        true
    }

    pub fn read(&self, owner: &Arc<T>) -> Option<(Counter, Vec<Command>)> {
        let state = self.state.lock().unwrap();
        let session = state.current(owner)?;
        let commands = session.lease.mailbox.drain();
        session
            .is_active()
            .then_some((session.user_session, commands))
    }

    pub fn submit(&self, owner: &Arc<T>, event: Event) -> io::Result<()> {
        let state = self.state.lock().unwrap();
        state.current(owner).ok_or_else(denied)?.submit(event)
    }
}

impl<T> Default for NotificationMailbox<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ordinary() -> NotificationOrigin {
        NotificationOrigin {
            source: Some(NotificationSourceKind::Ordinary),
            ongoing: Some(false),
            foreground_service: Some(false),
            clearable: Some(true),
            private_or_hidden: Some(false),
        }
    }

    #[test]
    fn bounded_method_roundtrip_and_rejected_frames() {
        let mut b = Body::strings(&["org.example.chat", "42"]);
        b.array(8, |b| {
            b.entry("category", "message");
            b.entry("title", "问候");
            b.entry("body", "<demo>");
        });
        let bytes = b.method(
            7,
            ":1.12",
            PORTAL_PATH,
            BACKEND,
            "AddNotification",
            "ssa{sv}",
        );
        let msg = Message::decode(&bytes).unwrap();
        assert_eq!(msg.path, PORTAL_PATH);
        assert_eq!(msg.interface, BACKEND);
        assert_eq!(msg.member, "AddNotification");
        let mut r = msg.reader("ssa{sv}").unwrap();
        let app = r.string().unwrap();
        assert_eq!(r.string().unwrap(), "42");
        let post = portal_post(app, &mut r, ordinary()).unwrap();
        assert_eq!(post.title.as_deref(), Some("问候"));
        assert_eq!(post.preview.as_deref(), Some("<demo>"));
        assert_eq!(escape("<a&\"'>"), "&lt;a&amp;&quot;&apos;&gt;");
        for n in 0..bytes.len() {
            assert!(Message::decode(&bytes[..n]).is_err());
        }
        let mut oversized = bytes;
        oversized[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(Message::decode(&oversized).is_err());
    }

    fn key() -> Key {
        (
            NodeId::from_bytes([1; 32]),
            NotificationId([2; 16]),
            NotificationId([3; 16]),
        )
    }

    fn copies() -> Copies {
        let mut copies = Copies::default();
        copies.bind(":1.45".into());
        copies.ids.insert(
            key(),
            CopyId {
                revision: Counter(7),
                number: 42,
                opaque: "marker".into(),
            },
        );
        copies
    }

    fn endpoint(stream: UnixStream) -> Bus {
        Bus {
            stream,
            unique: ":1.31".into(),
            serial: 0,
            frame: vec![0; 16],
            filled: 0,
            write_incomplete: false,
            pending: VecDeque::new(),
        }
    }

    #[tokio::test]
    async fn notify_reuses_server_id_and_closes_even_a_late_creation_on_retirement() {
        let (client, server) = UnixStream::pair().unwrap();
        let mut service = endpoint(server);
        let mut popup = Popup {
            bus: endpoint(client),
            copies: Copies {
                owner: ":1.45".into(),
                ..Default::default()
            },
            portal: false,
            actions: true,
            body: true,
            pending_create: None,
        };
        let inflight = Notify::new();
        let retired = Notify::new();
        let desktop = async {
            popup.show(key(), Counter(1), true, true, 5000).await.unwrap();
            popup.show(key(), Counter(2), false, true, 4000).await.unwrap();
            assert_eq!(popup.copies.ids[&key()].number, 42);
            popup.close(key()).await.unwrap();
            assert!(popup.copies.ids.is_empty());

            tokio::select! {
                _ = inflight.notified() => {}
                _ = popup.show(key(), Counter(3), true, false, 5000) => panic!("early reply"),
            }
            assert!(popup.pending_create.is_some());
            retired.notify_one();
            popup.clear().await;
            assert!(popup.pending_create.is_none() && popup.copies.ids.is_empty());
        };
        let peer = async {
            for serial in 1..=4 {
                let msg = service.next().await.unwrap();
                let mut reply = Body(vec![b'l', 2, 0, 1]);
                let notify = serial != 3;
                reply.uint(if notify { 4 } else { 0 });
                reply.uint(serial);
                reply.array(8, |b| {
                    b.0.push(5);
                    b.signature("u");
                    b.uint(serial);
                    b.align(8);
                    b.0.push(7);
                    b.signature("s");
                    b.string(":1.45");
                    if notify {
                        b.align(8);
                        b.0.push(8);
                        b.signature("g");
                        b.signature("u");
                    }
                });
                reply.align(8);
                if notify {
                    assert_eq!(msg.member, "Notify");
                    let mut r = msg.reader("susssasa{sv}i").unwrap();
                    assert_eq!(r.string().unwrap(), "MioCube");
                    assert_eq!(r.uint().unwrap(), if serial == 2 { 42 } else { 0 });
                    assert_eq!(r.string().unwrap(), "");
                    assert_eq!(r.string().unwrap(), "MioCube");
                    assert_eq!(r.string().unwrap(), "收到一条通知");
                    let mut actions = r.array(4).unwrap();
                    assert_eq!(actions.string().unwrap(), "default");
                    let mut hints = r.array(8).unwrap();
                    assert_eq!(hints.string().unwrap(), "transient");
                    assert_eq!(hints.signature().unwrap(), "b");
                    assert_eq!(hints.uint().unwrap(), 1);
                    hints.align(8).unwrap();
                    assert_eq!(hints.string().unwrap(), "x-miocube-origin");
                    assert_eq!(hints.signature().unwrap(), "s");
                    assert_eq!(hints.string().unwrap().len(), 32);
                    if serial == 4 {
                        hints.align(8).unwrap();
                        assert_eq!(hints.string().unwrap(), "suppress-sound");
                        assert_eq!(hints.signature().unwrap(), "b");
                        assert_eq!(hints.uint().unwrap(), 1);
                    }
                    if serial == 4 {
                        inflight.notify_one();
                        retired.notified().await;
                        reply.uint(73);
                    } else {
                        reply.uint(42);
                    }
                } else {
                    assert_eq!(msg.member, "CloseNotification");
                    assert_eq!(msg.reader("u").unwrap().uint().unwrap(), 42);
                }
                service.stream.write_all(&reply.0).await.unwrap();
            }
            let close = service.next().await.unwrap();
            assert_eq!(close.member, "CloseNotification");
            assert_eq!(close.reader("u").unwrap().uint().unwrap(), 73);
        };
        timeout(DEADLINE, async {
            tokio::join!(desktop, peer);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn notify_timeout_keeps_the_exact_call_until_late_cleanup() {
        let (client, server) = UnixStream::pair().unwrap();
        let mut service = endpoint(server);
        let mut popup = Popup {
            bus: endpoint(client),
            copies: Copies {
                owner: ":1.45".into(),
                ..Default::default()
            },
            portal: false,
            actions: false,
            body: true,
            pending_create: None,
        };
        popup.bus.serial = 6;
        let timed_out = Notify::new();
        let desktop = async {
            let error = popup
                .show(key(), Counter(1), true, true, 5000)
                .await
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            assert!(popup.pending_create.is_some());
            timed_out.notify_one();
            popup.clear().await;
            popup.clear().await;
            assert!(popup.copies.ids.is_empty() && popup.pending_create.is_none());
            drop(popup);
        };
        let peer = async {
            let request = service.next().await.unwrap();
            assert_eq!(request.member, "Notify");
            timed_out.notified().await;
            for (sender, serial, id) in [
                (":1.44", 7, 42),
                (":1.45", 6, 42),
                (":1.45", 7, 0),
                (":1.45", 7, 73),
            ] {
                let mut reply = Body(vec![b'l', 2, 0, 1]);
                reply.uint(4);
                reply.uint(1);
                reply.array(8, |b| {
                    b.0.push(5);
                    b.signature("u");
                    b.uint(serial);
                    b.align(8);
                    b.0.push(7);
                    b.signature("s");
                    b.string(sender);
                    b.align(8);
                    b.0.push(8);
                    b.signature("g");
                    b.signature("u");
                });
                reply.align(8);
                reply.uint(id);
                service.stream.write_all(&reply.0).await.unwrap();
            }
            let close = service.next().await.unwrap();
            assert_eq!(close.member, "CloseNotification");
            let mut r = close.reader("u").unwrap();
            assert_eq!(r.uint().unwrap(), 73);
            assert!(r.done());
            assert_eq!(
                service.next().await.err().unwrap().kind(),
                io::ErrorKind::UnexpectedEof
            );
        };
        timeout(DEADLINE, async { tokio::join!(desktop, peer) })
            .await
            .unwrap();
    }

    #[test]
    fn owner_scoped_click_and_all_close_reasons_are_local() {
        let mut copies = copies();
        let mut b = Body::default();
        b.uint(42);
        b.string("default");
        let mut msg = Message {
            kind: 4,
            sender: ":1.44".into(),
            path: FDO_PATH.into(),
            interface: FDO.into(),
            member: "ActionInvoked".into(),
            sig: "us".into(),
            body: b.0,
            ..Default::default()
        };
        assert_eq!(copies.signal(&msg, Counter(1)).unwrap(), None);
        msg.sender = ":1.45".into();
        assert!(matches!(
            copies.signal(&msg, Counter(1)).unwrap(),
            Some(Event::Intent {
                intent: NotificationIntent::Click,
                revision: Counter(7),
                ..
            })
        ));
        copies.bind(":1.45".into());
        assert_eq!(copies.ids.len(), 1);
        for reason in 1..=4 {
            let mut local = self::copies();
            let mut b = Body::default();
            b.uint(42);
            b.uint(reason);
            msg.body = b.0;
            msg.sig = "uu".into();
            msg.member = "NotificationClosed".into();
            assert_eq!(local.signal(&msg, Counter(1)).unwrap(), None);
            assert!(local.ids.is_empty());
        }
        copies.bind(":1.46".into());
        assert!(copies.ids.is_empty());
    }

    #[test]
    fn capture_rejects_mirrors_unknown_identity_and_unsupported_updates() {
        let copies = copies();
        for (app, id) in [
            ("", "a"),
            ("org.example.MioCube", "a"),
            ("org.chat", "marker"),
        ] {
            assert!(!original(app, id, Some(&copies)));
        }
        assert!(original("org.chat", "fresh", Some(&copies)));
        let mut b = Body::default();
        b.array(8, |b| b.entry("title", "new"));
        assert!(portal_post("org.chat", &mut Read::new(&b.0), ordinary()).is_err());
        let mut b = Body::default();
        b.array(8, |b| {
            b.entry("title", "new");
            b.entry("category", "im.received");
        });
        let parse = |origin| portal_post("org.chat", &mut Read::new(&b.0), origin);
        assert!(parse(portal_origin()).is_err());
        assert!(
            parse(NotificationOrigin {
                source: Some(NotificationSourceKind::Mirror),
                ..ordinary()
            })
            .is_err()
        );
        let post = parse(ordinary()).unwrap();
        let mut src = Sources::default();
        let key = ("org.chat".to_owned(), "fresh".to_owned());
        let session = Counter(4);
        let first = src.post(key.clone(), session, Some(post.clone())).unwrap();
        assert!(matches!(
            first,
            Some(Event::Post {
                post: NotificationPostDto {
                    lifetime: Counter(1),
                    revision: Counter(1),
                    ..
                },
                ..
            })
        ));
        let private = parse(NotificationOrigin {
            private_or_hidden: Some(true),
            ..ordinary()
        });
        assert!(private.is_err());
        let filtered = src.post(key.clone(), session, private.ok()).unwrap();
        assert!(matches!(
            filtered,
            Some(Event::Post {
                post: NotificationPostDto {
                    lifetime: Counter(1),
                    revision: Counter(2),
                    source: NotificationSourceKind::Unknown,
                    title: None,
                    ..
                },
                ..
            })
        ));
        assert_eq!(
            src.remove(&key, session),
            Some(Event::Remove {
                user_session: session,
                lifetime: Counter(1)
            })
        );
        assert_eq!(src.remove(&key, session), None);
        let next = src.post(key, session, Some(post)).unwrap();
        assert!(matches!(
            next,
            Some(Event::Post {
                post: NotificationPostDto {
                    lifetime: Counter(2),
                    revision: Counter(1),
                    ..
                },
                ..
            })
        ));
    }

    #[test]
    fn sources_outlive_card_budget_and_never_reuse_keys_after_continuity_loss() {
        use miocube_core::notifications::MAX_SOURCE_LIFETIMES;

        let mut source = Sources::default();
        let session = Counter(1);
        let new_key = |n: usize| ("org.chat".into(), n.to_string());
        let ordinary = crate::native_notifications::desktop_post(
            ordinary(),
            "org.chat".into(),
            "Chat".into(),
            "Message".into(),
            None,
        )
        .unwrap();
        let post = |source: &mut Sources, n, eligible| {
            source.post(
                new_key(n),
                session,
                if eligible {
                    Some(ordinary.clone())
                } else {
                    None
                },
            )
        };
        for n in 0..MAX_SOURCE_LIFETIMES {
            assert!(matches!(
                post(&mut source, n, true).unwrap(),
                Some(Event::Post { post, .. })
                    if post.lifetime == Counter(n as u64 + 1) && post.revision == Counter(1)
            ));
        }
        assert!(matches!(
            post(&mut source, MAX_CARDS, false).unwrap(),
            Some(Event::Post { post, .. })
                if post.lifetime == Counter(MAX_CARDS as u64 + 1)
                    && post.revision == Counter(2) && post.title.is_none()
        ));
        assert!(source.remove(&new_key(0), session).is_some());
        assert!(matches!(
            post(&mut source, 0, true).unwrap(),
            Some(Event::Post { post, .. }) if post.lifetime == Counter(MAX_SOURCE_LIFETIMES as u64 + 1)
        ));
        assert!(post(&mut source, MAX_SOURCE_LIFETIMES, true).is_err());
        assert!(post(&mut source, 0, true).is_err());
    }

    #[test]
    fn invalid_or_excess_drawer_choices_leave_presentation_unchanged() {
        let drawer = Drawer::default();
        let enabled = NotificationPreferencesDto {
            enabled: true,
            ..Default::default()
        };
        for n in 1..=MAX_NOTIFICATION_PREFERENCES {
            let peer = NodeId::from_bytes([n as u8; 32]);
            drawer.update(peer, &enabled).unwrap();
        }
        let other = NodeId::from_bytes([99; 32]);
        assert!(drawer.update(other, &enabled).is_err());
        let bad = NotificationPreferencesDto {
            hidden_app_names: vec!["A\u{200b}pp".into()],
            ..enabled.clone()
        };
        assert!(drawer.update(key().0, &bad).is_err());
        assert_eq!(drawer.presentation(show(key().0, 1)), show(key().0, 1));
        drawer
            .update(key().0, &NotificationPreferencesDto::default())
            .unwrap();
        drawer.update(other, &enabled).unwrap();
        assert_eq!(drawer.presentation(show(other, 1)), show(other, 1));
    }

    fn show(peer: NodeId, id: u8) -> Command {
        use miocube_types::notifications::{NotificationCardDto, NotificationFeedItemDto};
        Command::Show {
            user_session: Counter(1),
            popup: true,
            sound_enabled: true,
            item: NotificationFeedItemDto {
                origin_device_id: peer,
                epoch: key().1,
                remaining_ms: 5000,
                action_remaining_ms: 0,
                card: NotificationCardDto {
                    item_id: NotificationId([id; 16]),
                    revision: Counter(1),
                    app_name: "App".into(),
                    title: None,
                    preview: None,
                    actions: vec![],
                },
            },
        }
    }

    #[tokio::test]
    async fn a_local_name_choice_filters_both_presentations_only_for_its_origin() {
        let drawer = Drawer::default();
        let other = NodeId::from_bytes([7; 32]);
        let mut preferences = NotificationPreferencesDto {
            enabled: true,
            ..Default::default()
        };
        drawer.update(key().0, &preferences).unwrap();
        drawer.update(other, &preferences).unwrap();
        drawer.push(show(key().0, 1)).unwrap();
        preferences.hidden_app_names.push("App".into());
        drawer.update(key().0, &preferences).unwrap();
        assert!(matches!(drawer.pop(), Some(Command::Hide { .. })));
        let (client, _server) = UnixStream::pair().unwrap();
        let mut popup = Popup {
            bus: endpoint(client),
            copies: Copies::default(),
            portal: false,
            actions: true,
            body: true,
            pending_create: None,
        };
        for id in [1, 2] {
            let hidden = drawer.presentation(show(key().0, id));
            assert!(matches!(hidden, Command::Hide { .. }));
            popup.handle(&hidden).await.unwrap();
        }
        assert_eq!(popup.bus.serial, 0);
        assert_eq!(drawer.presentation(show(other, 1)), show(other, 1));
    }

    #[tokio::test]
    async fn mailbox_fences_rebinds_and_clears_while_the_drawer_sleeps() {
        use crate::native_client::NativeClient;
        use crate::resources::{ResourceConfig, ResourceTable};
        static DESKTOP: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let temp = tempfile::tempdir().unwrap();
        let client = NativeClient::create_with_resources(
            temp.path().join("node"),
            std::net::Ipv4Addr::LOCALHOST,
            ResourceConfig::with_defaults(ResourceTable {
                revision: 2,
                resources: Vec::new(),
            }),
        )
        .await
        .unwrap();
        let mailbox = NotificationMailbox::new();
        let owner = Arc::new(());
        let other = Arc::new(());
        for local in [true, false] {
            let (mount, _) = mailbox.reserve(&owner).await.unwrap();
            let (stream, mut login_peer) = UnixStream::pair().unwrap();
            let login = Login {
                bus: endpoint(stream),
                path: "/session".into(),
                pid: 1,
                uid: 1001,
            };
            let desktop = Desktop::unavailable();
            let (lost, _popup) = mpsc::channel(1);
            let (events, incoming) = mpsc::channel(1);
            let (out, commands) = mpsc::channel(1);
            let (transport, bridge) = if local {
                let (lease, bridge) =
                    Attachment::new(client.notifications(), desktop.capabilities());
                (
                    Transport::Local(lease, DESKTOP.try_acquire().unwrap()),
                    bridge,
                )
            } else {
                (
                    Transport::Remote(lost),
                    NotificationBridgeHandle {
                        user_session: Counter(1),
                        events,
                        commands,
                    },
                )
            };
            let user_session = bridge.user_session;
            let stop = CancellationToken::new();
            let session = desktop
                .start(login, bridge, transport, stop.clone())
                .unwrap();
            let drawer = session.lease.mailbox.clone();
            assert!(mailbox.attach(mount, session));
            assert!(mailbox.reserve(&owner).await.is_none());
            assert!(mailbox.read(&other).is_none());
            mailbox.retire(&other);
            assert!(!stop.is_cancelled());
            mailbox
                .submit(
                    &owner,
                    Event::Preferences {
                        user_session,
                        peer: key().0,
                        direction: NotificationDirection::Receive,
                        preferences: NotificationPreferencesDto {
                            enabled: true,
                            ..Default::default()
                        },
                    },
                )
                .unwrap();
            if local {
                let mut command = show(key().0, 1);
                if let Command::Show {
                    user_session: user, ..
                } = &mut command
                {
                    *user = user_session;
                }
                drawer.push(command).unwrap();
            } else {
                out.send(show(key().0, 1)).await.unwrap();
            }
            timeout(DEADLINE, drawer.ready.notified()).await.unwrap();
            if local {
                let mut lock = Body::default().method(1, ":1.31", "/session", SESSION, "Lock", "");
                lock[1] = 4;
                login_peer.write_all(&lock).await.unwrap();
            } else {
                drop(incoming);
            }
            timeout(DEADLINE, stop.cancelled()).await.unwrap();
            assert!(mailbox.read(&owner).is_none());
            let (stale, _) = mailbox.reserve(&other).await.unwrap();
            assert!(drawer.pop().is_none());
            assert_eq!(DESKTOP.available_permits(), 1);
            mailbox.set_monitoring(true);
            mailbox.set_monitoring(false);
            assert!(!mailbox.state.lock().unwrap().matches(&stale));
        }
        client.close().await.unwrap();
    }

    #[test]
    fn no_login_and_no_session_bus_are_distinct() {
        let status = Desktop::unavailable().status();
        assert_eq!(status.popup, Capability::Unsupported);
        assert_eq!(status.capture, Capability::Unsupported);
        assert_eq!(status.receive, Capability::Unsupported);
        let drawer = Capabilities {
            popup: false,
            capture: false,
        }
        .status();
        assert_eq!(drawer.receive, Capability::Ready);
        assert_eq!(drawer.popup, Capability::Unsupported);
        let display = Capabilities {
            popup: true,
            capture: true,
        }
        .status();
        assert_eq!(display.capture, Capability::Unsupported);
        let mut claim = Event::Preferences {
            user_session: Counter(1),
            peer: key().0,
            direction: NotificationDirection::Provide,
            preferences: NotificationPreferencesDto {
                enabled: true,
                ..Default::default()
            },
        };
        assert!(validate_event(&mut claim, Counter(1), true).is_err());
        assert_eq!(
            session_socket(1001, None).unwrap(),
            Path::new("/run/user/1001/bus")
        );
        assert_eq!(
            session_socket(1001, Some("unix:path=/run/user/1001/a%20b,guid=dead")).unwrap(),
            Path::new("/run/user/1001/a b")
        );
        assert!(session_socket(1001, Some("tcp:host=localhost")).is_err());
    }
}
