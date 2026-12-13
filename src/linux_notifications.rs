//! Linux notification I/O. Only the interactive process opens the session bus.
//! Keep even transient system notifications generic: a server can retain history.
use crate::native_notifications::{NativeNotifications, NotificationBridgeHandle, Suspension};
use miocube_core::notifications::{MAX_CARDS, MAX_SUBSCRIPTIONS, prepare_post};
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
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    sync::mpsc,
    time::timeout,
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
                (4 | 6, "s") => {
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

    async fn call(
        &mut self,
        dest: &str,
        path: &str,
        iface: &str,
        member: &str,
        sig: &str,
        body: Body,
    ) -> io::Result<Message> {
        self.serial = self.serial.checked_add(1).ok_or_else(invalid)?;
        let serial = self.serial;
        let bytes = body.method(serial, dest, path, iface, member, sig);
        timeout(Duration::from_millis(750), async {
            self.stream.write_all(&bytes).await?;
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

struct Popup {
    bus: Bus,
    copies: Copies,
    portal: bool,
    actions: bool,
    body: bool,
    pending_create: Option<Key>,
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
                if replace != 0 {
                    b.flag("suppress-sound");
                }
            });
            b.uint(remaining.min(8000));
            if replace == 0 {
                self.pending_create = Some(key);
            }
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
                .await;
            self.pending_create = None;
            let reply = reply?;
            let mut r = reply.reader("u")?;
            let id = r.uint()?;
            require(id != 0 && r.done() && (replace == 0 || replace == id))?;
            id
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
            Command::Show { item, popup, .. } => {
                self.show(
                    (item.origin_device_id, item.epoch, item.card.item_id),
                    item.card.revision,
                    *popup,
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
                let bytes = self.removals(|(peer, e, _)| peer == origin_device_id && e == epoch);
                timeout(
                    Duration::from_millis(300),
                    self.bus.stream.write_all(&bytes),
                )
                .await??;
            }
            _ => {}
        }
        Ok(())
    }

    fn removals(&mut self, matches: impl Fn(&Key) -> bool) -> Vec<u8> {
        // Batch teardown without waiting for one reply per card.
        let mut bytes = Vec::new();
        for (_, copy) in self.copies.ids.extract_if(|key, _| matches(key)) {
            let mut b = Body::default();
            self.bus.serial = self.bus.serial.wrapping_add(1);
            let mut call = if self.portal {
                b.string(&copy.opaque);
                b.method(
                    self.bus.serial,
                    &self.copies.owner,
                    PORTAL_PATH,
                    PORTAL_IFACE,
                    "RemoveNotification",
                    "s",
                )
            } else {
                b.uint(copy.number);
                b.method(
                    self.bus.serial,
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
        bytes
    }

    async fn clear(&mut self) {
        let serial = self.bus.serial;
        let bytes = self.removals(|_| true);
        let _ = timeout(
            Duration::from_millis(300),
            self.bus.stream.write_all(&bytes),
        )
        .await;
        // A logout may have cancelled Notify between write and reply. The
        // server allocates the ID; finish only that reply, never retry Notify.
        if let Some(key) = self.pending_create.take() {
            let _ = timeout(Duration::from_millis(300), async {
                loop {
                    let msg = self.bus.next().await?;
                    if msg.owner_changed(FDO) || msg.kind == 3 && msg.reply == serial {
                        return Err(denied());
                    }
                    if msg.kind == 2 && msg.reply == serial && msg.sender == self.copies.owner {
                        let mut r = msg.reader("u")?;
                        let number = r.uint()?;
                        require(number != 0 && r.done())?;
                        self.copies.ids.insert(
                            key,
                            CopyId {
                                revision: Counter(0),
                                number,
                                opaque: String::new(),
                            },
                        );
                        let bytes = self.removals(|_| true);
                        return self.bus.stream.write_all(&bytes).await;
                    }
                }
            })
            .await;
        }
    }
}

impl Drop for Popup {
    fn drop(&mut self) {
        // A runtime shutdown can drop the worker before asynchronous cleanup.
        if !self.copies.ids.is_empty() {
            let bytes = self.removals(|_| true);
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
        if !original(app, id, copies.map(|p| &p.copies)) {
            return Ok(None);
        }
        let key = (app.to_owned(), id.to_owned());
        if !add {
            require(r.done())?;
            return Ok(self.items.remove(key, user_session));
        }
        self.items
            .post(key, user_session, portal_post(app, &mut r).ok())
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

// Fail closed for unknown hint types and privacy semantics. Never descend
// recursively into action data, images, file descriptors or markup.
fn portal_post(app: &str, r: &mut Read<'_>) -> io::Result<NotificationPostDto> {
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
    require(title.is_some())?;
    Ok(NotificationPostDto {
        lifetime: Counter(0),
        revision: Counter(0),
        app_id: app.into(),
        // The portal's selector is private. Never pass it as a display name.
        app_name: "App".into(),
        title,
        preview,
        source: NotificationSourceKind::Ordinary,
        ongoing: false,
        foreground_service: false,
        clearable: true,
        private_or_hidden: false,
        sensitive: false,
        single_remote_input: false,
    })
}

type SourceKey = (String, String);
#[derive(Default)]
struct Sources {
    next: u64,
    live: HashMap<SourceKey, (Counter, Counter)>,
}

impl Sources {
    fn remove(&mut self, key: SourceKey, user_session: Counter) -> Option<Event> {
        let (lifetime, _) = self.live.remove(&key)?;
        Some(Event::Remove {
            user_session,
            lifetime,
        })
    }

    fn post(
        &mut self,
        key: SourceKey,
        user_session: Counter,
        post: Option<NotificationPostDto>,
    ) -> io::Result<Option<Event>> {
        let (lifetime, revision) = if let Some((lifetime, revision)) = self.live.get_mut(&key) {
            revision.0 = revision.0.checked_add(1).ok_or_else(invalid)?;
            (*lifetime, *revision)
        } else {
            if post.is_none() || self.live.len() >= MAX_CARDS {
                return Ok(None);
            }
            self.next = self.next.checked_add(1).ok_or_else(invalid)?;
            let pair = (Counter(self.next), Counter(1));
            self.live.insert(key, pair);
            pair
        };
        let post = post
            .and_then(|mut post| {
                post.lifetime = lifetime;
                post.revision = revision;
                prepare_post(
                    post,
                    &NotificationPreferencesDto {
                        enabled: true,
                        ..Default::default()
                    },
                    true,
                    true,
                )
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
            capture: if self.capture {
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
        let (output, commands) = mpsc::channel(QUEUE);
        let (events, mut input) = mpsc::channel(QUEUE);
        let shutdown = stop.clone();
        let worker = tokio::spawn(async move {
            let closed = bridge.events.clone();
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => {}
                _ = closed.closed() => {}
                _ = login.revoked() => {}
                _ = self.run(&mut bridge,&transport,&output,&mut input) => {}
            }
            shutdown.cancel();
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
            commands,
            events,
            stop,
            worker,
        })
    }

    async fn run(
        &mut self,
        bridge: &mut NotificationBridgeHandle,
        transport: &Transport,
        output: &mpsc::Sender<Command>,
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
                    self.monitor.as_mut().unwrap().parse(&msg?, self.popup.as_ref(), user_session)?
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
                    if let Some(popup) = &mut self.popup
                        && popup.handle(&command).await.is_err()
                    {
                        popup.clear().await;
                        self.popup = None;
                        transport.popup_lost(self.capabilities())?;
                    }
                    output.try_send(command).map_err(|_| denied())?;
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
    let session = match event {
        Event::Preferences {
            user_session,
            direction,
            preferences,
            ..
        } => {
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

/// One private drawer feed. On None immediately clear the drawer. No command
/// or user action may be carried forward into the next generation.
pub struct NotificationSession {
    pub user_session: Counter,
    capture: bool,
    commands: mpsc::Receiver<Command>,
    events: mpsc::Sender<Event>,
    stop: CancellationToken,
    worker: tokio::task::JoinHandle<()>,
}

impl NotificationSession {
    pub fn is_active(&self) -> bool {
        !self.stop.is_cancelled() && !self.events.is_closed()
    }

    pub async fn recv(&mut self) -> Option<Command> {
        tokio::select! {
            biased;
            _ = self.stop.cancelled() => None,
            cmd = self.commands.recv() => cmd,
        }
    }

    pub fn submit(&self, mut event: Event) -> io::Result<()> {
        if !self.is_active() || !matches!(event, Event::Preferences { .. } | Event::Intent { .. }) {
            return Err(denied());
        }
        validate_event(&mut event, self.user_session, self.capture)?;
        self.events.try_send(event).map_err(|_| {
            self.stop.cancel();
            io::ErrorKind::BrokenPipe.into()
        })
    }

    pub async fn shutdown(mut self) {
        self.stop.cancel();
        let _ = (&mut self.worker).await;
    }
}

impl Drop for NotificationSession {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_method_roundtrip_and_rejected_frames() {
        let mut b = Body::strings(&["org.example.chat", "42"]);
        b.array(8, |b| {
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
        let post = portal_post(app, &mut r).unwrap();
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

    #[tokio::test]
    async fn notify_reuses_server_id_and_withdraw_closes_it() {
        fn endpoint(stream: UnixStream) -> Bus {
            Bus {
                stream,
                unique: ":1.31".into(),
                serial: 0,
                frame: vec![0; 16],
                filled: 0,
                pending: VecDeque::new(),
            }
        }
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
        let desktop = async {
            popup.show(key(), Counter(1), true, 5000).await.unwrap();
            popup.show(key(), Counter(2), false, 4000).await.unwrap();
            assert_eq!(popup.copies.ids[&key()].number, 42);
            popup.close(key()).await.unwrap();
            assert!(popup.copies.ids.is_empty());
        };
        let peer = async {
            for serial in 1..=3 {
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
                    assert_eq!(r.uint().unwrap(), if serial == 1 { 0 } else { 42 });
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
                    reply.uint(42);
                } else {
                    assert_eq!(msg.member, "CloseNotification");
                    assert_eq!(msg.reader("u").unwrap().uint().unwrap(), 42);
                }
                service.stream.write_all(&reply.0).await.unwrap();
            }
        };
        timeout(DEADLINE, async {
            tokio::join!(desktop, peer);
        })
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
        let post = portal_post("org.chat", &mut Read::new(&b.0)).unwrap();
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
        let filtered = src.post(key.clone(), session, None).unwrap();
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
            src.remove(key.clone(), session),
            Some(Event::Remove {
                user_session: session,
                lifetime: Counter(1)
            })
        );
        assert_eq!(src.remove(key.clone(), session), None);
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
            capture: false,
        }
        .status();
        assert_eq!(display.capture, Capability::Unsupported);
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
