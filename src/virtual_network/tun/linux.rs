#[path = "unix_packet.rs"]
mod unix_packet;

#[path = "desktop_inventory.rs"]
mod desktop_inventory;

use std::{
    collections::BTreeSet,
    ffi::CStr,
    fs, io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    sync::{Arc, Mutex},
    task::{Poll, ready},
    time::{Duration, Instant},
};

use tokio::{
    io::{Interest, unix::AsyncFd},
    runtime::Handle,
    sync::{Mutex as AsyncMutex, watch},
    task::JoinHandle,
};

use super::{
    AppliedConfig, BoxFuture, HostInterface, HostInterfaces, TunAddressConfig, TunApplied,
    TunConfig, TunDesired, TunDriver, TunIdentity, TunRoute, bump_roaming, closed, overlay_name,
    register_fd,
};

const TUN_DEVICE: &CStr = c"/dev/net/tun";

pub(super) fn check_support() -> io::Result<()> {
    static VERIFIED: Mutex<Option<Instant>> = Mutex::new(None);
    let mut verified = VERIFIED.lock().unwrap();
    if verified.is_some_and(|at| at.elapsed() < Duration::from_secs(30)) {
        return Ok(());
    }
    verify_support()?;
    *verified = Some(Instant::now());
    Ok(())
}

fn verify_support() -> io::Result<()> {
    fs::metadata("/dev/net/tun").map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("/dev/net/tun is unavailable: {error}"),
        )
    })?;
    let status = fs::read_to_string("/proc/self/status")?;
    let caps = status
        .lines()
        .find_map(|line| line.strip_prefix("CapEff:"))
        .and_then(|hex| u64::from_str_radix(hex.trim(), 16).ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "cannot read CapEff in /proc/self/status",
            )
        })?;
    if caps & (1 << 12) == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Linux virtual networking requires effective CAP_NET_ADMIN",
        ));
    }
    Ok(())
}

pub(super) struct LinuxTun {
    shared: Arc<Shared>,
    read: AsyncMutex<()>,
    write: AsyncMutex<()>,
}

struct Shared {
    identity: TunIdentity,
    // Keep the registration and fd together, including during close when a packet
    // future may be suspended indefinitely. A poll borrows them only for the syscall.
    packet: Mutex<Option<PacketIo>>,
    control: Mutex<Control>,
    shutdown: watch::Sender<bool>,
}

struct PacketIo {
    fd: AsyncFd<OwnedFd>,
    read_buf: Vec<u8>,
}

struct Control {
    netlink: netlink::Socket,
    applied: AppliedConfig,
    lease: Option<std::os::unix::net::UnixDatagram>,
    rules: BTreeSet<netlink::Rule>,
    watcher: Option<(JoinHandle<()>, watch::Receiver<u64>)>,
}

fn acquire_lease(name: &[u8]) -> io::Result<std::os::unix::net::UnixDatagram> {
    use std::os::{
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixDatagram},
    };
    let name = SocketAddr::from_abstract_name(name)?;
    UnixDatagram::bind_addr(&name).map_err(|error| {
        if error.kind() == io::ErrorKind::AddrInUse {
            io::Error::new(
                error.kind(),
                "MioCube TUN already owned in this network namespace",
            )
        } else {
            error
        }
    })
}

pub(super) fn inventory() -> io::Result<HostInterfaces> {
    netlink::Socket::new()?.host_interfaces(0)
}

/// Test the service identity's first interface bind, without sending traffic.
pub fn probe_bind_to_ifindex(index: u32) -> io::Result<()> {
    let index = i32::try_from(index)
        .ok()
        .filter(|i| *i > 0)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a real interface index",
            )
        })?;
    let socket = std::net::UdpSocket::bind("0.0.0.0:0")?;
    let status = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_BINDTOIFINDEX,
            std::ptr::from_ref(&index).cast(),
            size_of::<i32>() as libc::socklen_t,
        )
    };
    if status < 0 {
        let err = io::Error::last_os_error();
        return Err(io::Error::new(
            err.kind(),
            format!(
                "SO_BINDTOIFINDEX on interface {index} requires kernel support and permission for a fresh socket: {err}"
            ),
        ));
    }
    Ok(())
}

fn open_device(requested_name: &str) -> io::Result<(OwnedFd, String, u32)> {
    if requested_name.is_empty()
        || requested_name.len() >= libc::IFNAMSIZ
        || requested_name.as_bytes().contains(&0)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid Linux TUN interface name",
        ));
    }
    let raw = unsafe {
        libc::open(
            TUN_DEVICE.as_ptr(),
            libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // This nonpersistent device is destroyed when the fd closes.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let try_name = |name: &str| -> io::Result<(String, u32)> {
        let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
        for (dst, src) in request.ifr_name.iter_mut().zip(name.bytes()) {
            *dst = src as libc::c_char;
        }
        request.ifr_ifru.ifru_flags =
            (libc::IFF_TUN | libc::IFF_NO_PI | libc::IFF_TUN_EXCL) as libc::c_short;
        if unsafe {
            libc::ioctl(
                fd.as_raw_fd(),
                libc::TUNSETIFF,
                std::ptr::from_mut(&mut request),
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        let index = unsafe { libc::if_nametoindex(request.ifr_name.as_ptr()) };
        if index == 0 {
            return Err(io::Error::last_os_error());
        }
        let actual = unsafe { CStr::from_ptr(request.ifr_name.as_ptr()) };
        Ok((actual.to_string_lossy().into_owned(), index))
    };
    let busy = |error: &io::Error| matches!(error.raw_os_error(), Some(libc::EBUSY | libc::EEXIST));
    let mut device = try_name(requested_name);
    if requested_name == "miocube0" && device.as_ref().is_err_and(busy) {
        for n in 1..=15 {
            device = try_name(&format!("miocube{n}"));
            if !device.as_ref().is_err_and(busy) {
                break;
            }
        }
        if device.as_ref().is_err_and(busy) {
            device = try_name("miocube%d");
        }
    }
    let (name, index) = device?;
    Ok((fd, name, index))
}

impl LinuxTun {
    pub(super) fn open(config: TunConfig) -> io::Result<Self> {
        verify_support()?;
        let runtime = Handle::try_current().map_err(io::Error::other)?;
        let lease = acquire_lease(b"miocube-vnet-tun-owner-v1")?;
        let mut netlink = netlink::Socket::new()?;
        netlink.check_policy_namespace()?;
        let (fd, name, index) = open_device(&config.interface_name)?;
        let packet = PacketIo {
            fd: register_fd(fd)?,
            // Room for a complete IPv6 packet even if the kernel reports a packet
            // larger than the configured MTU; do not silently truncate it.
            read_buf: vec![0; usize::from(u16::MAX) + 40],
        };
        let events = netlink::event_socket();
        let tun = Self {
            shared: Arc::new(Shared {
                identity: TunIdentity {
                    name,
                    index,
                    mtu: config.mtu,
                },
                packet: Mutex::new(Some(packet)),
                control: Mutex::new(Control {
                    netlink,
                    applied: AppliedConfig::default(),
                    lease: Some(lease),
                    rules: BTreeSet::new(),
                    watcher: None,
                }),
                shutdown: watch::channel(false).0,
            }),
            read: AsyncMutex::new(()),
            write: AsyncMutex::new(()),
        };
        {
            let mut control = tun.shared.control.lock().unwrap();
            control.netlink.set_link_up_and_mtu(index, config.mtu)?;
            let Control { netlink, rules, .. } = &mut *control;
            netlink.recover_rules(rules)?;
            control.watcher = Some(netlink::watch(
                &runtime,
                tun.shared.shutdown.subscribe(),
                index,
                events,
                netlink::event_socket,
            ));
        }
        Ok(tun)
    }

    fn host_interfaces(&self) -> io::Result<HostInterfaces> {
        if *self.shared.shutdown.borrow() {
            return Err(closed());
        }
        netlink::Socket::new()?.host_interfaces(self.shared.identity.index)
    }

    async fn packet_io<T>(
        &self,
        interest: Interest,
        mut operation: impl FnMut(&OwnedFd, &mut [u8]) -> io::Result<T>,
    ) -> io::Result<T> {
        // poll_read_ready / poll_write_ready each store one waker.
        let _direction = if interest.is_readable() {
            self.read.lock().await
        } else {
            self.write.lock().await
        };
        let mut shutdown = self.shared.shutdown.subscribe();
        if *shutdown.borrow() {
            return Err(closed());
        }
        tokio::select! {
            biased;
            _ = shutdown.changed() => Err(closed()),
            result = std::future::poll_fn(|cx| {
                let mut packet = self.shared.packet.lock().unwrap();
                let Some(PacketIo { fd, read_buf }) = packet.as_mut() else {
                    return Poll::Ready(Err(closed()));
                };
                loop {
                    let mut guard = if interest.is_readable() {
                        ready!(fd.poll_read_ready(cx))?
                    } else {
                        ready!(fd.poll_write_ready(cx))?
                    };
                    match guard.try_io(|inner| operation(inner.get_ref(), read_buf)) {
                        Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => continue,
                        Ok(result) => return Poll::Ready(result),
                        Err(_) => continue,
                    }
                }
            }) => result,
        }
    }
}

impl Shared {
    fn close(&self) -> io::Result<()> {
        let mut control = self.control.lock().unwrap();
        self.shutdown.send_replace(true);
        if let Some((task, _)) = control.watcher.take() {
            task.abort();
        }
        let Control {
            netlink,
            applied,
            rules,
            lease,
            ..
        } = &mut *control;
        netlink.sync_prefixes(self.identity.index, applied, rules, &BTreeSet::new())?;
        applied.replace_addresses(TunAddressConfig::default(), |addr, add| {
            netlink.change_address(self.identity.index, addr, add)
        })?;
        self.packet.lock().unwrap().take();
        lease.take();
        Ok(())
    }
}

impl TunDriver for LinuxTun {
    fn identity(&self) -> TunIdentity {
        self.shared.identity.clone()
    }

    fn is_active(&self) -> bool {
        !*self.shared.shutdown.borrow()
    }

    fn read_packet<'a>(&'a self) -> BoxFuture<'a, io::Result<Vec<u8>>> {
        Box::pin(self.packet_io(Interest::READABLE, unix_packet::read))
    }

    fn write_packet<'a>(&'a self, packet: &'a [u8]) -> BoxFuture<'a, io::Result<()>> {
        Box::pin(self.packet_io(Interest::WRITABLE, move |fd, _| {
            let count =
                unsafe { libc::write(fd.as_raw_fd(), packet.as_ptr().cast(), packet.len()) };
            if count < 0 {
                Err(io::Error::last_os_error())
            } else if count as usize != packet.len() {
                Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "short Linux TUN packet write",
                ))
            } else {
                Ok(())
            }
        }))
    }

    fn apply_config(&self, desired: TunDesired) -> BoxFuture<'_, io::Result<TunApplied>> {
        Box::pin(async move {
            let routes = super::validated_routes(&desired.routes, false)?;
            let shared = self.shared.clone();
            tokio::task::spawn_blocking(move || {
                let mut control = shared.control.lock().unwrap();
                if *shared.shutdown.borrow() {
                    return Err(closed());
                }
                let Control {
                    netlink,
                    applied,
                    rules,
                    ..
                } = &mut *control;
                let index = shared.identity.index;
                applied.replace_addresses(desired.addresses, |addr, add| {
                    netlink.change_address(index, addr, add)
                })?;
                netlink.sync_prefixes(index, applied, rules, &routes)?;
                Ok(TunApplied {
                    identity: shared.identity.clone(),
                    active: true,
                    lease_generation: None,
                })
            })
            .await
            .map_err(io::Error::other)?
        })
    }

    fn host_network_inventory(&self) -> Result<super::HostNetworkInventory, super::TunError> {
        Ok(desktop_inventory::project(self.host_interfaces()?))
    }

    fn guarantees_physical_precedence(&self) -> bool {
        true
    }

    fn subscribe_roaming(&self) -> Option<watch::Receiver<u64>> {
        let control = self.shared.control.lock().unwrap();
        // Preserve invalidations between opening the driver and attaching
        // the controller, including an immediate subscription failure.
        Some(control.watcher.as_ref()?.1.clone())
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, io::Result<()>> {
        Box::pin(async move {
            let shared = self.shared.clone();
            tokio::task::spawn_blocking(move || shared.close())
                .await
                .map_err(io::Error::other)?
        })
    }
}

impl Drop for LinuxTun {
    fn drop(&mut self) {
        if let Err(error) = self.shared.close() {
            tracing::warn!(%error, "could not fully clean up MioCube Linux TUN");
        }
    }
}

mod netlink {
    use super::*;
    use std::{collections::BTreeMap, mem::size_of};

    const HEADER_LEN: usize = 16;
    const ATTR_HEADER_LEN: usize = 4;
    const IFINFO_LEN: usize = 16;
    const IFADDR_LEN: usize = 8;
    const ROUTE_LEN: usize = 12;
    const RULE_LEN: usize = 12;
    const FRA_PRIORITY: u16 = 6;
    const FRA_SUPPRESS_PREFIXLEN: u16 = 14;
    const FRA_TABLE: u16 = 15;
    const FRA_PAD: u16 = 18;
    const FRA_PROTOCOL: u16 = 21;
    const FR_ACT_TO_TBL: u8 = 1;
    const IFA_F_NODAD: u8 = 0x02;
    const AF_INET: u8 = libc::AF_INET as u8;
    const AF_INET6: u8 = libc::AF_INET6 as u8;
    const TABLE: u32 = super::super::MIOCUBE_LINUX_ROUTE_TABLE;
    const MAIN_TABLE: u32 = libc::RT_TABLE_MAIN as u32;
    const RX_SIZE: usize = 64 * 1024;
    // Site-local allocation: 186 is RTPROT_BGP in linux/rtnetlink.h.
    const RTPROT_MIOCUBE: u8 = 242;
    const FRA_DST: u16 = 1;

    pub(super) struct Socket {
        fd: OwnedFd,
        seq: u32,
        rx: Vec<u8>,
    }

    fn format_error(message: &'static str) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, message)
    }

    fn align4(len: usize) -> usize {
        (len + 3) & !3
    }

    fn u16_at(bytes: &[u8], offset: usize) -> u16 {
        u16::from_ne_bytes(bytes[offset..offset + 2].try_into().unwrap())
    }

    fn u32_at(bytes: &[u8], offset: usize) -> u32 {
        u32::from_ne_bytes(bytes[offset..offset + 4].try_into().unwrap())
    }

    fn netlink_addr(groups: u32) -> libc::sockaddr_nl {
        let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        addr.nl_groups = groups;
        addr
    }

    fn bind(groups: u32, flags: i32) -> io::Result<OwnedFd> {
        let raw = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC | flags,
                libc::NETLINK_ROUTE,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let addr = netlink_addr(groups);
        let result = unsafe {
            libc::bind(
                raw,
                std::ptr::from_ref(&addr).cast(),
                size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            )
        };
        if result < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(fd)
        }
    }

    // Return only kernel datagrams. MSG_TRUNC reports the actual datagram size.
    fn recv_kernel<'a>(fd: &OwnedFd, buf: &'a mut [u8]) -> io::Result<&'a [u8]> {
        loop {
            let mut source = netlink_addr(0);
            let mut addr_len = size_of::<libc::sockaddr_nl>() as libc::socklen_t;
            let count = unsafe {
                libc::recvfrom(
                    fd.as_raw_fd(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    libc::MSG_TRUNC,
                    std::ptr::from_mut(&mut source).cast(),
                    &mut addr_len,
                )
            };
            if count < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            if addr_len as usize != size_of::<libc::sockaddr_nl>()
                || source.nl_family != libc::AF_NETLINK as libc::sa_family_t
                || source.nl_pid != 0
            {
                continue;
            }
            if count == 0 || count as usize > buf.len() {
                return Err(format_error("empty or truncated Netlink datagram"));
            }
            return Ok(&buf[..count as usize]);
        }
    }

    struct Message(Vec<u8>);

    impl Message {
        fn new(kind: u16, flags: i32, payload: &[u8]) -> Self {
            let mut bytes = vec![0; HEADER_LEN];
            bytes[4..6].copy_from_slice(&kind.to_ne_bytes());
            bytes[6..8].copy_from_slice(&((flags | libc::NLM_F_REQUEST) as u16).to_ne_bytes());
            bytes.extend_from_slice(payload);
            Self(bytes)
        }

        fn attr(&mut self, kind: u16, value: &[u8]) {
            let len = ATTR_HEADER_LEN + value.len();
            self.0.extend_from_slice(&(len as u16).to_ne_bytes());
            self.0.extend_from_slice(&kind.to_ne_bytes());
            self.0.extend_from_slice(value);
            self.0.resize(self.0.len() + align4(len) - len, 0);
        }

        fn attr_u32(&mut self, kind: u16, value: u32) {
            self.attr(kind, &value.to_ne_bytes());
        }

        fn encode(&mut self, seq: u32) -> &[u8] {
            let len = self.0.len() as u32;
            self.0[..4].copy_from_slice(&len.to_ne_bytes());
            self.0[8..12].copy_from_slice(&seq.to_ne_bytes());
            &self.0
        }
    }

    fn take_frame<'a>(bytes: &mut &'a [u8], len: usize, header_len: usize) -> io::Result<&'a [u8]> {
        if len < header_len
            || len > bytes.len()
            || (len != bytes.len() && align4(len) > bytes.len())
        {
            return Err(format_error("invalid Netlink frame length"));
        }
        let (frame, remaining) = bytes.split_at(align4(len).min(bytes.len()));
        *bytes = remaining;
        Ok(&frame[..len])
    }

    struct Frame<'a> {
        kind: u16,
        flags: u16,
        seq: u32,
        payload: &'a [u8],
    }

    fn next_message<'a>(bytes: &mut &'a [u8]) -> io::Result<Option<Frame<'a>>> {
        if bytes.is_empty() {
            return Ok(None);
        }
        if bytes.len() < HEADER_LEN {
            return Err(format_error("short Netlink message header"));
        }
        let len = u32_at(bytes, 0) as usize;
        let frame = take_frame(bytes, len, HEADER_LEN)?;
        Ok(Some(Frame {
            kind: u16_at(frame, 4),
            flags: u16_at(frame, 6),
            seq: u32_at(frame, 8),
            payload: &frame[HEADER_LEN..],
        }))
    }

    fn next_attr<'a>(bytes: &mut &'a [u8]) -> io::Result<Option<(u16, &'a [u8])>> {
        if bytes.is_empty() {
            return Ok(None);
        }
        if bytes.len() < ATTR_HEADER_LEN {
            return Err(format_error("short Netlink attribute header"));
        }
        let len = usize::from(u16_at(bytes, 0));
        let attr = take_frame(bytes, len, ATTR_HEADER_LEN)?;
        Ok(Some((u16_at(attr, 2) & 0x3fff, &attr[ATTR_HEADER_LEN..])))
    }

    fn status(payload: &[u8]) -> io::Result<()> {
        let bytes = payload
            .get(..4)
            .ok_or_else(|| format_error("short Netlink status"))?;
        let error = i32::from_ne_bytes(bytes.try_into().unwrap());
        match error {
            0 => Ok(()),
            i32::MIN | 1..=i32::MAX => Err(format_error("invalid Netlink status")),
            _ => Err(io::Error::from_raw_os_error(-error)),
        }
    }

    fn ack(payload: &[u8], seq: u32) -> io::Result<()> {
        if payload.len() < 4 + HEADER_LEN || u32_at(payload, 12) != seq {
            return Err(format_error("invalid Netlink acknowledgement"));
        }
        status(payload)
    }

    fn deleted(result: io::Result<()>) -> io::Result<()> {
        match result {
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::ENOENT | libc::ESRCH | libc::ENODEV | libc::EADDRNOTAVAIL)
                ) =>
            {
                Ok(())
            }
            result => result,
        }
    }

    impl Socket {
        pub(super) fn new() -> io::Result<Self> {
            let fd = bind(0, 0)?;
            let timeout = libc::timeval {
                tv_sec: 2,
                tv_usec: 0,
            };
            for option in [libc::SO_RCVTIMEO, libc::SO_SNDTIMEO] {
                if unsafe {
                    libc::setsockopt(
                        fd.as_raw_fd(),
                        libc::SOL_SOCKET,
                        option,
                        std::ptr::from_ref(&timeout).cast(),
                        size_of::<libc::timeval>() as libc::socklen_t,
                    )
                } < 0
                {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(Self {
                fd,
                seq: 0,
                rx: vec![0; RX_SIZE],
            })
        }

        fn exchange(
            &mut self,
            mut message: Message,
            dump: bool,
            mut visit: impl FnMut(Frame<'_>) -> io::Result<()>,
        ) -> io::Result<()> {
            self.seq = self.seq.wrapping_add(1).max(1);
            let bytes = message.encode(self.seq);
            let kernel = netlink_addr(0);
            loop {
                let sent = unsafe {
                    libc::sendto(
                        self.fd.as_raw_fd(),
                        bytes.as_ptr().cast(),
                        bytes.len(),
                        0,
                        std::ptr::from_ref(&kernel).cast(),
                        size_of::<libc::sockaddr_nl>() as libc::socklen_t,
                    )
                };
                if sent >= 0 {
                    if sent as usize != bytes.len() {
                        return Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "short Netlink datagram write",
                        ));
                    }
                    break;
                }
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
            let mut interrupted = false;
            loop {
                let mut bytes = recv_kernel(&self.fd, &mut self.rx).map_err(|error| {
                    if error.kind() == io::ErrorKind::WouldBlock {
                        io::Error::new(
                            io::ErrorKind::TimedOut,
                            "timed out waiting for Netlink response",
                        )
                    } else {
                        error
                    }
                })?;
                while let Some(frame) = next_message(&mut bytes)? {
                    if frame.seq != self.seq {
                        continue;
                    }
                    interrupted |= frame.flags & libc::NLM_F_DUMP_INTR as u16 != 0;
                    match i32::from(frame.kind) {
                        libc::NLMSG_ERROR => {
                            ack(frame.payload, self.seq)?;
                            if !dump {
                                return Ok(());
                            }
                        }
                        libc::NLMSG_DONE if dump => {
                            if !frame.payload.is_empty() {
                                status(frame.payload)?;
                            }
                            if interrupted {
                                return Err(io::Error::new(
                                    io::ErrorKind::Interrupted,
                                    "Netlink dump changed during enumeration",
                                ));
                            }
                            return Ok(());
                        }
                        libc::NLMSG_OVERRUN => {
                            return Err(io::Error::new(
                                io::ErrorKind::Interrupted,
                                "Netlink response overrun",
                            ));
                        }
                        _ if dump => visit(frame)?,
                        _ => {}
                    }
                }
            }
        }

        fn request(&mut self, message: Message) -> io::Result<()> {
            self.exchange(message, false, |_| Ok(()))
        }

        pub(super) fn set_link_up_and_mtu(&mut self, index: u32, mtu: u16) -> io::Result<()> {
            let mut payload = [0; IFINFO_LEN];
            payload[4..8].copy_from_slice(&index.to_ne_bytes());
            for offset in [8, 12] {
                payload[offset..offset + 4].copy_from_slice(&(libc::IFF_UP as u32).to_ne_bytes());
            }
            let mut msg = Message::new(libc::RTM_NEWLINK, libc::NLM_F_ACK, &payload);
            msg.attr_u32(libc::IFLA_MTU, u32::from(mtu));
            self.request(msg)
        }

        pub(super) fn change_address(
            &mut self,
            index: u32,
            addr: IpAddr,
            add: bool,
        ) -> io::Result<()> {
            let mut payload = [0; IFADDR_LEN];
            payload[4..8].copy_from_slice(&index.to_ne_bytes());
            let (kind, flags) = if add {
                (
                    libc::RTM_NEWADDR,
                    libc::NLM_F_ACK | libc::NLM_F_CREATE | libc::NLM_F_EXCL,
                )
            } else {
                (libc::RTM_DELADDR, libc::NLM_F_ACK)
            };
            let message = match addr {
                IpAddr::V4(addr) => {
                    payload[..2].copy_from_slice(&[AF_INET, 32]);
                    let mut message = Message::new(kind, flags, &payload);
                    message.attr(libc::IFA_LOCAL, &addr.octets());
                    message.attr(libc::IFA_ADDRESS, &addr.octets());
                    message
                }
                IpAddr::V6(addr) => {
                    payload[..3].copy_from_slice(&[AF_INET6, 128, IFA_F_NODAD]);
                    let mut message = Message::new(kind, flags, &payload);
                    message.attr(libc::IFA_ADDRESS, &addr.octets());
                    message
                }
            };
            let result = self.request(message);
            if add { result } else { deleted(result) }
        }

        pub(super) fn check_policy_namespace(&mut self) -> io::Result<()> {
            // A nonpersistent TUN loses its routes with the fd. A nonempty
            // private table at startup therefore cannot safely be used.
            for family in [AF_INET, AF_INET6] {
                let mut request = [0; ROUTE_LEN];
                request[0] = family;
                self.exchange(
                    Message::new(libc::RTM_GETROUTE, libc::NLM_F_DUMP, &request),
                    true,
                    |frame| {
                        if frame.kind != libc::RTM_NEWROUTE {
                            return Ok(());
                        }
                        let mut attrs = frame
                            .payload
                            .get(ROUTE_LEN..)
                            .ok_or_else(|| format_error("short Netlink route record"))?;
                        let mut table = u32::from(frame.payload[4]);
                        while let Some((kind, value)) = next_attr(&mut attrs)? {
                            if kind == libc::RTA_TABLE && value.len() == 4 {
                                table = u32_at(value, 0);
                            }
                        }
                        if table == TABLE {
                            return Err(io::Error::new(
                                io::ErrorKind::AlreadyExists,
                                format!("MioCube route table {TABLE} already contains routes"),
                            ));
                        }
                        Ok(())
                    },
                )?;
                for entry in self.dump_rules(family)? {
                    if entry.len == 0
                        && matches!(
                            entry.priority,
                            Some(
                                super::super::MIOCUBE_LINUX_RPDB_MAIN_SUPPRESS_PRIO
                                    | super::super::MIOCUBE_LINUX_RPDB_TABLE_PRIO
                            )
                        )
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            "unscoped RPDB rule occupies a MioCube priority; refusing to claim it",
                        ));
                    }
                }
            }
            Ok(())
        }

        // A dead process loses its abstract socket and TUN routes, but rules survive.
        pub(super) fn recover_rules(&mut self, installed: &mut BTreeSet<Rule>) -> io::Result<()> {
            for family in [AF_INET, AF_INET6] {
                for entry in self.dump_rules(family)? {
                    if let Some(destination) = entry.dst {
                        for main in [false, true] {
                            let rule = Rule {
                                family,
                                main,
                                destination,
                                len: entry.len,
                            };
                            if rule.len != 0 && entry.is_exact(rule) {
                                installed.insert(rule);
                            }
                        }
                    }
                }
            }
            self.sync_prefixes(
                0,
                &mut AppliedConfig::default(),
                installed,
                &BTreeSet::new(),
            )
        }

        pub(super) fn sync_prefixes(
            &mut self,
            index: u32,
            applied: &mut AppliedConfig,
            rules: &mut BTreeSet<Rule>,
            desired: &BTreeSet<TunRoute>,
        ) -> io::Result<()> {
            // A concurrent edit can invalidate even a completed dump. Replan
            // once from fresh images and the writes already acknowledged.
            match self.sync_image(index, applied, rules, desired) {
                Err(error)
                    if error.kind() == io::ErrorKind::Interrupted
                        || matches!(
                            error.raw_os_error(),
                            Some(libc::ENOENT | libc::ESRCH | libc::EEXIST)
                        ) =>
                {
                    self.sync_image(index, applied, rules, desired)
                }
                result => result,
            }
        }

        fn sync_image(
            &mut self,
            index: u32,
            applied: &mut AppliedConfig,
            rules: &mut BTreeSet<Rule>,
            desired: &BTreeSet<TunRoute>,
        ) -> io::Result<()> {
            let keep: BTreeSet<_> = desired
                .iter()
                .flat_map(|p| [Rule::new(p, true), Rule::new(p, false)])
                .collect();
            let remove: Vec<_> = rules.difference(&keep).copied().collect();
            let families: BTreeSet<_> = keep.iter().chain(&remove).map(|r| r.family).collect();
            let mut before = RuleImage::default();
            for family in families {
                before.extend(self.dump_rules(family)?);
            }
            // An interrupted dump or a conflicting selector invalidates the
            // whole image. Never retain a snapshot across apply/close retries.
            for &rule in &keep {
                before.check_slot(rule)?;
            }
            let mut changed = BTreeSet::new();
            for &rule in &remove {
                let count = before.count(rule);
                if count != 0 {
                    // RTM_DELRULE treats omitted selectors as wildcards.
                    before.check_slot(rule)?;
                    for _ in 0..count {
                        self.request(rule.message(false))?;
                    }
                    changed.insert(rule.family);
                }
                // Keep cleanup responsibility until absence is verified.
            }
            for prefix in applied
                .routes
                .difference(desired)
                .cloned()
                .collect::<Vec<_>>()
            {
                self.change_route(index, &prefix, false)?;
                changed.insert(Rule::new(&prefix, false).family);
                applied.routes.remove(&prefix);
            }
            for prefix in desired {
                if !applied.routes.contains(prefix) {
                    self.change_route(index, prefix, true)?;
                    changed.insert(Rule::new(prefix, false).family);
                    applied.routes.insert(prefix.clone());
                }
                for main in [true, false] {
                    let rule = Rule::new(prefix, main);
                    if before.count(rule) == 0 {
                        self.request(rule.message(true))?;
                        changed.insert(rule.family);
                    }
                    // Account immediately, even if the next request fails.
                    rules.insert(rule);
                }
            }
            for family in changed {
                let mut after = RuleImage::default();
                after.extend(self.dump_rules(family)?);
                for &rule in keep.iter().filter(|rule| rule.family == family) {
                    after.check_slot(rule)?;
                    if after.count(rule) == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            "kernel did not return MioCube FRA_PROTOCOL and destination",
                        ));
                    }
                }
                if remove
                    .iter()
                    .any(|r| r.family == family && after.count(*r) != 0)
                {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "MioCube RPDB selectors changed during removal",
                    ));
                }
            }
            rules.retain(|rule| keep.contains(rule));
            Ok(())
        }

        fn dump_rules(&mut self, family: u8) -> io::Result<Vec<RuleEntry>> {
            let mut request = [0; RULE_LEN];
            request[0] = family;
            let mut rules = Vec::new();
            self.exchange(
                Message::new(libc::RTM_GETRULE, libc::NLM_F_DUMP, &request),
                true,
                |frame| {
                    if frame.kind == libc::RTM_NEWRULE {
                        rules.push(RuleEntry::parse(frame.payload)?);
                    }
                    Ok(())
                },
            )?;
            Ok(rules)
        }

        pub(super) fn change_route(
            &mut self,
            index: u32,
            route: &TunRoute,
            add: bool,
        ) -> io::Result<()> {
            let result = self.request(route_message(index, route, add));
            if add { result } else { deleted(result) }
        }

        pub(super) fn host_interfaces(&mut self, exclude: u32) -> io::Result<HostInterfaces> {
            let mut links = HostInterfaces::new();
            self.exchange(
                Message::new(libc::RTM_GETLINK, libc::NLM_F_DUMP, &[0; IFINFO_LEN]),
                true,
                |frame| {
                    if frame.kind != libc::RTM_NEWLINK {
                        return Ok(());
                    }
                    let payload = frame.payload;
                    let mut attrs = payload
                        .get(IFINFO_LEN..)
                        .ok_or_else(|| format_error("short Netlink link record"))?;
                    let index = u32_at(payload, 4);
                    let flags = u32_at(payload, 8);
                    if index == exclude {
                        return Ok(());
                    }
                    let mut vpn_kind = false;
                    let mut uncertain_kind = false;
                    while let Some((kind, value)) = next_attr(&mut attrs)? {
                        if kind & 0x3fff == libc::IFLA_LINKINFO {
                            (vpn_kind, uncertain_kind) = classify_link_info(value)?;
                        }
                        if kind == libc::IFLA_IFNAME {
                            let name = CStr::from_bytes_until_nul(value)
                                .map_err(|_| format_error("invalid Netlink interface name"))?
                                .to_string_lossy();
                            if !name.starts_with("miocube") {
                                links.insert(
                                    u64::from(index),
                                    HostInterface {
                                        overlay: overlay_name(&name),
                                        name: name.into_owned(),
                                        index,
                                        up: flags & libc::IFF_UP as u32 != 0,
                                        loopback: flags & libc::IFF_LOOPBACK as u32 != 0,
                                        ..HostInterface::default()
                                    },
                                );
                            }
                        }
                    }
                    if let Some(link) = links.get_mut(&u64::from(index)) {
                        link.overlay |= vpn_kind;
                        link.uncertain_kind = uncertain_kind;
                    }
                    Ok(())
                },
            )?;
            self.exchange(
                Message::new(libc::RTM_GETADDR, libc::NLM_F_DUMP, &[0; IFADDR_LEN]),
                true,
                |frame| {
                    if frame.kind != libc::RTM_NEWADDR {
                        return Ok(());
                    }
                    let payload = frame.payload;
                    let mut attrs = payload
                        .get(IFADDR_LEN..)
                        .ok_or_else(|| format_error("short Netlink address record"))?;
                    let index = u64::from(u32_at(payload, 4));
                    let Some(link) = links.get_mut(&index) else {
                        return Ok(());
                    };
                    let (mut local, mut address) = (None, None);
                    while let Some((kind, value)) = next_attr(&mut attrs)? {
                        match kind {
                            libc::IFA_LOCAL => local = parse_ip(payload[0], value)?,
                            libc::IFA_ADDRESS => address = parse_ip(payload[0], value)?,
                            _ => {}
                        }
                    }
                    if let Some(ip) = local.or(address).filter(|ip| !ip.is_unspecified()) {
                        link.addresses.push((ip, payload[1]));
                    }
                    Ok(())
                },
            )?;
            self.collect_routes(&mut links)?;
            Ok(links)
        }

        fn collect_routes(&mut self, links: &mut HostInterfaces) -> io::Result<()> {
            let mut by_nexthop = Vec::new();
            for family in [AF_INET, AF_INET6] {
                let mut request = [0; ROUTE_LEN];
                request[0] = family;
                self.exchange(
                    Message::new(libc::RTM_GETROUTE, libc::NLM_F_DUMP, &request),
                    true,
                    |frame| {
                        if frame.kind != libc::RTM_NEWROUTE {
                            return Ok(());
                        }
                        let payload = frame.payload;
                        let mut attrs = payload
                            .get(ROUTE_LEN..)
                            .ok_or_else(|| format_error("short Netlink route record"))?;
                        let len = payload[1];
                        if payload[0] != family || len == 0 || payload[7] != libc::RTN_UNICAST {
                            return Ok(());
                        }
                        let mut table = u32::from(payload[4]);
                        let mut network = None;
                        let mut outputs = Vec::new();
                        let mut nexthop = None;
                        let mut metric = 0;
                        let mut gateway = false;
                        while let Some((kind, value)) = next_attr(&mut attrs)? {
                            match kind {
                                libc::RTA_PRIORITY if value.len() == 4 => metric = u32_at(value, 0),
                                libc::RTA_GATEWAY | RTA_VIA => gateway = true,
                                libc::RTA_TABLE if value.len() == 4 => table = u32_at(value, 0),
                                libc::RTA_DST => network = parse_ip(family, value)?,
                                libc::RTA_OIF if value.len() == 4 => {
                                    outputs.push((u32_at(value, 0), false))
                                }
                                libc::RTA_MULTIPATH => multipath_outputs(value, &mut outputs)?,
                                RTA_NH_ID if value.len() == 4 => nexthop = Some(u32_at(value, 0)),
                                _ => {}
                            }
                        }
                        if table != TABLE
                            && let Some(ip) = network
                        {
                            if let Some(id) = nexthop {
                                by_nexthop.push((
                                    id,
                                    super::super::HostRoute {
                                        ip,
                                        len,
                                        on_link: false,
                                        metric,
                                    },
                                ));
                            }
                            for (index, via) in outputs {
                                if let Some(link) = links.get_mut(&u64::from(index)) {
                                    link.routes.push(super::super::HostRoute {
                                        ip,
                                        len,
                                        on_link: !gateway && !via,
                                        metric,
                                    });
                                }
                            }
                        }
                        Ok(())
                    },
                )?;
            }
            if !by_nexthop.is_empty() {
                let nexthops = self.dump_nexthops()?;
                for (id, prefix) in by_nexthop {
                    let mut pending = vec![id];
                    let mut visited = BTreeSet::new();
                    while let Some(id) = pending.pop() {
                        if !visited.insert(id) {
                            continue;
                        }
                        match nexthops.get(&id) {
                            Some(Nexthop::Device(index, on_link)) => {
                                if let Some(link) = links.get_mut(&u64::from(*index)) {
                                    link.routes.push(super::super::HostRoute {
                                        on_link: *on_link,
                                        ..prefix
                                    });
                                }
                            }
                            Some(Nexthop::Group(members)) => {
                                pending.extend(members.iter().copied())
                            }
                            None => {}
                        }
                    }
                }
            }
            Ok(())
        }

        fn dump_nexthops(&mut self) -> io::Result<BTreeMap<u32, Nexthop>> {
            let mut nexthops = BTreeMap::new();
            self.exchange(
                Message::new(RTM_GETNEXTHOP, libc::NLM_F_DUMP, &[0; 8]),
                true,
                |frame| {
                    if frame.kind != RTM_NEWNEXTHOP {
                        return Ok(());
                    }
                    let mut attrs = frame
                        .payload
                        .get(8..)
                        .ok_or_else(|| format_error("short Netlink nexthop record"))?;
                    let (mut id, mut nexthop) = (None, None);
                    let mut on_link = true;
                    while let Some((kind, value)) = next_attr(&mut attrs)? {
                        match kind {
                            NHA_ID if value.len() == 4 => id = Some(u32_at(value, 0)),
                            NHA_GATEWAY => on_link = false,
                            NHA_OIF if value.len() == 4 => {
                                nexthop = Some(Nexthop::Device(u32_at(value, 0), true))
                            }
                            NHA_GROUP if value.len() % 8 == 0 => {
                                nexthop = Some(Nexthop::Group(
                                    value
                                        .chunks_exact(8)
                                        .map(|member| u32_at(member, 0))
                                        .collect(),
                                ));
                            }
                            _ => {}
                        }
                    }
                    if let (Some(id), Some(mut nexthop)) = (id, nexthop) {
                        if let Nexthop::Device(_, direct) = &mut nexthop {
                            *direct = on_link;
                        }
                        nexthops.insert(id, nexthop);
                    }
                    Ok(())
                },
            )?;
            Ok(nexthops)
        }
    }

    // Linux UAPI values not yet exposed by libc.
    const RTA_VIA: u16 = 18;
    const RTA_NH_ID: u16 = 30;
    const RTM_NEWNEXTHOP: u16 = 104;
    const RTM_DELNEXTHOP: u16 = 105;
    const RTM_GETNEXTHOP: u16 = 106;
    const NHA_ID: u16 = 1;
    const NHA_GROUP: u16 = 2;
    const NHA_OIF: u16 = 5;

    const NHA_GATEWAY: u16 = 6;
    enum Nexthop {
        Device(u32, bool),
        Group(Vec<u32>),
    }

    fn multipath_outputs(mut bytes: &[u8], outputs: &mut Vec<(u32, bool)>) -> io::Result<()> {
        while !bytes.is_empty() {
            if bytes.len() < 8 {
                return Err(format_error("short Netlink multipath nexthop"));
            }
            let len = usize::from(u16_at(bytes, 0));
            let hop = take_frame(&mut bytes, len, 8)?;
            let mut attrs = &hop[8..];
            let mut via = false;
            while let Some((kind, _)) = next_attr(&mut attrs)? {
                via |= matches!(kind, libc::RTA_GATEWAY | RTA_VIA);
            }
            outputs.push((u32_at(hop, 4), via));
        }
        Ok(())
    }

    fn classify_link_info(mut attrs: &[u8]) -> io::Result<(bool, bool)> {
        let (mut driver, mut data) = (&[][..], &[][..]);
        while let Some((kind, value)) = next_attr(&mut attrs)? {
            match kind & 0x3fff {
                libc::IFLA_INFO_KIND => {
                    driver = CStr::from_bytes_until_nul(value)
                        .map_err(|_| format_error("invalid link kind"))?
                        .to_bytes()
                }
                libc::IFLA_INFO_DATA => data = value,
                _ => {}
            }
        }
        // INFO_DATA is driver-specific: attribute 3 is IFLA_TUN_TYPE only for tun.
        if driver == b"tun" {
            while let Some((kind, value)) = next_attr(&mut data)? {
                if kind & 0x3fff == 3 && !matches!(value, [1] | [2]) {
                    return Ok((false, true)); // unknown TUN type: retain for conflict checks
                }
            }
        }
        let overlay = matches!(
            driver,
            b"tun"
                | b"tap"
                | b"wireguard"
                | b"vti"
                | b"vti6"
                | b"xfrm"
                | b"ipip"
                | b"ip6tnl"
                | b"gre"
                | b"gretap"
                | b"sit"
        );
        Ok((
            overlay,
            !overlay
                && !matches!(
                    driver,
                    b"vlan" | b"bridge" | b"bond" | b"team" | b"macvlan" | b"ipvlan" | b"veth"
                ),
        ))
    }

    fn parse_ip(family: u8, value: &[u8]) -> io::Result<Option<IpAddr>> {
        match family {
            AF_INET => Ok(Some(
                Ipv4Addr::from(
                    <[u8; 4]>::try_from(value)
                        .map_err(|_| format_error("invalid Netlink IPv4 address"))?,
                )
                .into(),
            )),
            AF_INET6 => Ok(Some(
                Ipv6Addr::from(
                    <[u8; 16]>::try_from(value)
                        .map_err(|_| format_error("invalid Netlink IPv6 address"))?,
                )
                .into(),
            )),
            _ => Ok(None),
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    pub(super) struct Rule {
        family: u8,
        main: bool, // false sorts first during withdrawal
        destination: IpAddr,
        len: u8,
    }

    #[derive(Default)]
    struct RuleImage {
        exact: BTreeMap<Rule, usize>,
        foreign: BTreeSet<Rule>,
        global: BTreeSet<(u8, u32)>,
    }

    impl RuleImage {
        fn extend(&mut self, entries: Vec<RuleEntry>) {
            for entry in entries {
                let Some(priority) = entry.priority else {
                    continue;
                };
                if entry.len == 0 {
                    self.global.insert((entry.family, priority));
                    continue;
                }
                let Some(destination) = entry.dst else {
                    continue;
                };
                let rule = Rule {
                    family: entry.family,
                    main: priority == super::super::MIOCUBE_LINUX_RPDB_MAIN_SUPPRESS_PRIO,
                    destination,
                    len: entry.len,
                };
                if entry.is_exact(rule) {
                    *self.exact.entry(rule).or_default() += 1;
                } else if entry.same_slot(rule) {
                    self.foreign.insert(rule);
                }
            }
        }

        fn count(&self, rule: Rule) -> usize {
            self.exact.get(&rule).copied().unwrap_or_default()
        }

        fn check_slot(&self, rule: Rule) -> io::Result<()> {
            if self.foreign.contains(&rule) || self.global.contains(&(rule.family, rule.priority()))
            {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "foreign RPDB rule at priority {} for {}/{}",
                        rule.priority(),
                        rule.destination,
                        rule.len
                    ),
                ));
            }
            Ok(())
        }
    }

    struct RuleEntry {
        family: u8,
        action: u8,
        priority: Option<u32>,
        table: u32,
        suppress_prefix: Option<u32>,
        dst: Option<IpAddr>,
        len: u8,
        protocol: u8,
        other_selectors: bool,
    }

    impl RuleEntry {
        fn parse(payload: &[u8]) -> io::Result<Self> {
            let mut attrs = payload
                .get(RULE_LEN..)
                .ok_or_else(|| format_error("short Netlink rule record"))?;
            let mut entry = Self {
                family: payload[0],
                action: payload[7],
                priority: None,
                table: u32::from(payload[4]),
                suppress_prefix: None,
                dst: None,
                len: payload[1],
                protocol: 0,
                other_selectors: payload[2..4] != [0; 2] || u32_at(payload, 8) != 0,
            };
            while let Some((kind, value)) = next_attr(&mut attrs)? {
                match (kind, value.len()) {
                    (FRA_TABLE, 4) => entry.table = u32_at(value, 0),
                    (FRA_PRIORITY, 4) => entry.priority = Some(u32_at(value, 0)),
                    (FRA_SUPPRESS_PREFIXLEN, 4) => {
                        let prefix = u32_at(value, 0);
                        entry.suppress_prefix = (prefix != u32::MAX).then_some(prefix);
                    }
                    (FRA_DST, _) => entry.dst = parse_ip(entry.family, value)?,
                    (FRA_PROTOCOL, 1) => entry.protocol = value[0],
                    (FRA_PAD, 0) => {}
                    _ => entry.other_selectors = true,
                }
            }
            Ok(entry)
        }

        fn same_slot(&self, rule: Rule) -> bool {
            self.family == rule.family
                && (self.len == 0 || (self.len == rule.len && self.dst == Some(rule.destination)))
                && self.priority == Some(rule.priority())
        }

        fn is_exact(&self, rule: Rule) -> bool {
            self.same_slot(rule)
                && self.protocol == RTPROT_MIOCUBE
                && self.dst == Some(rule.destination)
                && self.len == rule.len
                && self.action == FR_ACT_TO_TBL
                && self.table == rule.table()
                && !self.other_selectors
                && self.suppress_prefix == rule.main.then_some(0)
        }
    }

    impl Rule {
        fn new(route: &TunRoute, main: bool) -> Self {
            match route {
                TunRoute::V4(p) => Self {
                    family: AF_INET,
                    main,
                    destination: p.addr().into(),
                    len: p.prefix_len(),
                },
                TunRoute::V6(p) => Self {
                    family: AF_INET6,
                    main,
                    destination: p.addr().into(),
                    len: p.prefix_len(),
                },
            }
        }

        fn table(&self) -> u32 {
            if self.main { MAIN_TABLE } else { TABLE }
        }

        fn priority(&self) -> u32 {
            if self.main {
                super::super::MIOCUBE_LINUX_RPDB_MAIN_SUPPRESS_PRIO
            } else {
                super::super::MIOCUBE_LINUX_RPDB_TABLE_PRIO
            }
        }

        fn message(&self, add: bool) -> Message {
            let table = self.table();
            let mut payload = [0; RULE_LEN];
            payload[0] = self.family;
            payload[1] = self.len;
            payload[4] = u8::try_from(table).unwrap_or(0);
            payload[7] = FR_ACT_TO_TBL;
            let (kind, flags) = if add {
                (
                    libc::RTM_NEWRULE,
                    libc::NLM_F_ACK | libc::NLM_F_CREATE | libc::NLM_F_EXCL,
                )
            } else {
                (libc::RTM_DELRULE, libc::NLM_F_ACK)
            };
            let mut message = Message::new(kind, flags, &payload);
            message.attr(FRA_PROTOCOL, &[RTPROT_MIOCUBE]);
            match self.destination {
                IpAddr::V4(ip) => message.attr(FRA_DST, &ip.octets()),
                IpAddr::V6(ip) => message.attr(FRA_DST, &ip.octets()),
            };
            message.attr_u32(FRA_TABLE, table);
            message.attr_u32(FRA_PRIORITY, self.priority());
            if self.main {
                message.attr_u32(FRA_SUPPRESS_PREFIXLEN, 0);
            }
            message
        }
    }

    fn route_message(index: u32, route: &TunRoute, add: bool) -> Message {
        let (family, prefix, destination) = match route {
            TunRoute::V4(cidr) => (AF_INET, cidr.prefix_len(), IpAddr::V4(cidr.addr())),
            TunRoute::V6(cidr) => (AF_INET6, cidr.prefix_len(), IpAddr::V6(cidr.addr())),
        };
        let mut payload = [0; ROUTE_LEN];
        payload[0] = family;
        payload[1] = prefix;
        payload[4] = u8::try_from(TABLE).unwrap_or(libc::RT_TABLE_UNSPEC);
        payload[5] = RTPROT_MIOCUBE;
        payload[6] = libc::RT_SCOPE_LINK;
        payload[7] = libc::RTN_UNICAST;
        let (kind, flags) = if add {
            (
                libc::RTM_NEWROUTE,
                libc::NLM_F_ACK | libc::NLM_F_CREATE | libc::NLM_F_EXCL,
            )
        } else {
            (libc::RTM_DELROUTE, libc::NLM_F_ACK)
        };
        let mut message = Message::new(kind, flags, &payload);
        if prefix != 0 {
            match destination {
                IpAddr::V4(addr) => message.attr(libc::RTA_DST, &addr.octets()),
                IpAddr::V6(addr) => message.attr(libc::RTA_DST, &addr.octets()),
            }
        }
        message.attr_u32(libc::RTA_OIF, index);
        message.attr_u32(libc::RTA_TABLE, TABLE);
        message
    }

    pub(super) fn event_socket() -> io::Result<AsyncFd<OwnedFd>> {
        let groups = libc::RTMGRP_IPV4_IFADDR
            | libc::RTMGRP_IPV4_ROUTE
            | libc::RTMGRP_IPV6_IFADDR
            | libc::RTMGRP_IPV6_ROUTE
            | libc::RTMGRP_LINK;
        let fd = bind(groups as u32, libc::SOCK_NONBLOCK)?;
        let group = libc::RTNLGRP_NEXTHOP;
        if unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_NETLINK,
                libc::NETLINK_ADD_MEMBERSHIP,
                std::ptr::from_ref(&group).cast(),
                std::mem::size_of_val(&group) as libc::socklen_t,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        register_fd(fd)
    }

    fn roaming_event(mut bytes: &[u8], exclude: u32) -> io::Result<bool> {
        while let Some(frame) = next_message(&mut bytes)? {
            let payload = frame.payload;
            match frame.kind {
                RTM_NEWNEXTHOP | RTM_DELNEXTHOP => return Ok(true),
                libc::RTM_NEWLINK | libc::RTM_DELLINK if payload.len() >= IFINFO_LEN => {
                    let mut attrs = &payload[IFINFO_LEN..];
                    let mut virtual_link = u32_at(payload, 4) == exclude;
                    while let Some((kind, value)) = next_attr(&mut attrs)? {
                        virtual_link |= kind == libc::IFLA_IFNAME && value.starts_with(b"miocube");
                    }
                    if !virtual_link {
                        return Ok(true);
                    }
                }
                libc::RTM_NEWADDR | libc::RTM_DELADDR if payload.len() >= IFADDR_LEN => {
                    if u32_at(payload, 4) != exclude {
                        return Ok(true);
                    }
                }
                libc::RTM_NEWROUTE | libc::RTM_DELROUTE if payload.len() >= ROUTE_LEN => {
                    let mut table = u32::from(payload[4]);
                    let mut output = None;
                    let mut attrs = &payload[ROUTE_LEN..];
                    while let Some((kind, value)) = next_attr(&mut attrs)? {
                        if value.len() == 4 {
                            if kind == libc::RTA_TABLE {
                                table = u32_at(value, 0);
                            } else if kind == libc::RTA_OIF {
                                output = Some(u32_at(value, 0));
                            }
                        }
                    }
                    if table != TABLE && output != Some(exclude) {
                        return Ok(true);
                    }
                }
                kind if i32::from(kind) == libc::NLMSG_OVERRUN => return Ok(true),
                _ => {}
            }
        }
        Ok(false)
    }

    pub(super) trait EventReader: Send + 'static {
        fn next(
            &mut self,
            exclude: u32,
            buf: &mut [u8],
        ) -> impl Future<Output = io::Result<bool>> + Send;
    }

    impl EventReader for AsyncFd<OwnedFd> {
        async fn next(&mut self, exclude: u32, buf: &mut [u8]) -> io::Result<bool> {
            loop {
                let mut ready = self.readable().await?;
                if let Ok(result) = ready.try_io(|inner| {
                    let data = recv_kernel(inner.get_ref(), buf)?;
                    roaming_event(data, exclude)
                }) {
                    return result;
                }
            }
        }
    }

    // The subscription belongs to the lease, not to an individual Netlink
    // socket. Only the inventory probe can tell us what changed during a gap.
    pub(super) fn watch<E: EventReader>(
        runtime: &Handle,
        shutdown: watch::Receiver<bool>,
        exclude: u32,
        initial: io::Result<E>,
        mut reopen: impl FnMut() -> io::Result<E> + Send + 'static,
    ) -> (JoinHandle<()>, watch::Receiver<u64>) {
        const MIN_DELAY: Duration = Duration::from_millis(100);
        const MAX_DELAY: Duration = Duration::from_secs(30);
        let (roaming, rx) = watch::channel(0);
        let task = runtime.spawn(async move {
            let mut socket = initial;
            let mut buf = vec![0; RX_SIZE];
            let mut delay = MIN_DELAY;
            let resample = || {
                // Serialize wakeups with Shared::close, even on a busy reader.
                let closed = shutdown.borrow();
                if !*closed {
                    bump_roaming(&roaming);
                }
            };
            loop {
                let error = match socket {
                    Ok(mut reader) => loop {
                        if *shutdown.borrow() {
                            return;
                        }
                        match reader.next(exclude, &mut buf).await {
                            Ok(changed) => {
                                delay = MIN_DELAY;
                                if changed {
                                    resample();
                                }
                            }
                            Err(error)
                                if error.raw_os_error() == Some(libc::ENOBUFS)
                                    || error.kind() == io::ErrorKind::InvalidData =>
                            {
                                resample();
                                tokio::time::sleep(delay).await;
                                delay = (delay * 2).min(MAX_DELAY);
                            }
                            Err(error) => break error,
                        }
                    },
                    Err(error) => error,
                };
                resample();
                tracing::warn!(%error, ?delay, "reopening MioCube Netlink roaming subscription");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(MAX_DELAY);
                let closed = shutdown.borrow();
                if *closed {
                    return;
                }
                socket = reopen();
                // Subscribe first, then sample: no blind spot between the
                // recovery snapshot and the next independent event.
                if socket.is_ok() {
                    bump_roaming(&roaming);
                }
            }
        });
        (task, rx)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        use tokio::{sync::mpsc, time::timeout};

        struct Events(mpsc::UnboundedReceiver<io::Result<bool>>);

        impl EventReader for Events {
            async fn next(&mut self, exclude: u32, _: &mut [u8]) -> io::Result<bool> {
                assert_eq!(exclude, 42);
                self.0.recv().await.unwrap_or_else(|| Err(closed()))
            }
        }

        fn watched_driver(
            reopen: impl FnMut() -> io::Result<Events> + Send + 'static,
        ) -> (LinuxTun, mpsc::UnboundedSender<io::Result<bool>>) {
            let (events, rx) = mpsc::unbounded_channel();
            let shutdown = watch::channel(false).0;
            let watcher = watch(
                &Handle::current(),
                shutdown.subscribe(),
                42,
                Ok(Events(rx)),
                reopen,
            );
            let tun = LinuxTun {
                shared: Arc::new(Shared {
                    identity: TunIdentity {
                        name: "test".into(),
                        index: 42,
                        mtu: 1280,
                    },
                    packet: Mutex::new(None),
                    control: Mutex::new(Control {
                        netlink: Socket::new().unwrap(),
                        applied: AppliedConfig::default(),
                        lease: None,
                        rules: BTreeSet::new(),
                        watcher: Some(watcher),
                    }),
                    shutdown,
                }),
                read: AsyncMutex::new(()),
                write: AsyncMutex::new(()),
            };
            (tun, events)
        }

        async fn changed(rx: &mut watch::Receiver<u64>) {
            timeout(Duration::from_secs(3), rx.changed())
                .await
                .unwrap()
                .unwrap();
        }

        #[tokio::test]
        async fn roaming_recovers_on_the_same_subscription_and_resamples_the_pin() {
            use crate::virtual_network::{
                ApprovedExit, Hash, HostOffers, SubnetExit, VirtualNetworkPool, VnProto,
                lan_forward::{ipv4_packet, udp_segment},
                tun::PhysicalSubnetInfo,
            };
            use std::collections::BTreeMap;

            let (later, rx) = mpsc::unbounded_channel();
            let mut attempts = [Err(io::Error::other("busy")), Ok(Events(rx))].into_iter();
            let (tun, events) = watched_driver(move || attempts.next().unwrap());
            let mut roaming = tun.subscribe_roaming().unwrap();
            let pool = VirtualNetworkPool {
                ipv4: "100.64.0.0/10".parse().unwrap(),
                ipv6_ula: "fd12:3456:789a::/48".parse().unwrap(),
            };
            let mut exit = SubnetExit::new(pool, mpsc::channel(1).0);
            let lan = PhysicalSubnetInfo {
                cidr: "198.18.0.0/24".parse().unwrap(),
                interface_name: "test-lan".into(),
                interface_index: 7,
                local_ip: Ipv4Addr::new(198, 18, 0, 20),
                on_link: true,
                metric: 10,
            };
            let interfaces = Arc::new(Mutex::new(vec![lan.clone().into()]));
            exit.use_memory(interfaces.clone(), true);
            let id = Hash::digest(b"office");
            let offers = HostOffers::from([(
                id,
                ApprovedExit {
                    route_id: "office".into(),
                    site_id: 7,
                    prefix: lan.cidr,
                },
            )]);
            let provider = exit.provider();
            let pins = BTreeMap::from([(
                id.to_hex(),
                provider.publication_pin(lan.cidr, None).unwrap(),
            )]);
            let sample = |exit: &mut SubnetExit| {
                exit.reconcile(pool, provider.probe(&offers, &pins));
                exit.ready(id)
            };
            assert!(sample(&mut exit));
            let socket = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .unwrap();
            let port = socket.local_addr().unwrap().port();
            let dst = Ipv4Addr::new(198, 18, 0, 10);
            let peer = p2panda_core::SigningKey::generate().verifying_key();
            let packet = ipv4_packet(
                Ipv4Addr::new(100, 64, 0, 5),
                dst,
                VnProto::Udp,
                udp_segment((12345, port), b"live"),
            );
            let send = |exit: &mut SubnetExit| {
                exit.forward(id, peer, (dst, VnProto::Udp, Some(port)), None, &packet)
            };
            send(&mut exit).unwrap();
            let mut buf = [0; 8];
            let (len, _) = timeout(Duration::from_secs(2), socket.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&buf[..len], b"live");
            for error in [
                io::Error::from_raw_os_error(libc::ENOBUFS),
                format_error("bad frame"),
            ] {
                events.send(Err(error)).unwrap();
                changed(&mut roaming).await;
                assert!(!events.is_closed());
            }
            events.send(Err(io::Error::other("terminal"))).unwrap();
            changed(&mut roaming).await;
            assert!(events.is_closed());
            assert!(sample(&mut exit)); // monitoring loss is not an empty inventory
            assert_eq!(exit.active_flow_count(), 1);
            interfaces.lock().unwrap()[0].physical.local_ip = Ipv4Addr::new(198, 18, 0, 21);
            changed(&mut roaming).await; // failed reopen still triggers a sample
            assert!(!sample(&mut exit));
            assert_eq!(exit.active_flow_count(), 0);
            assert_eq!(
                send(&mut exit).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            interfaces.lock().unwrap()[0].physical = lan;
            changed(&mut roaming).await; // subscribed again before sampling
            assert!(sample(&mut exit));
            later.send(Ok(true)).unwrap();
            changed(&mut roaming).await;
            assert!(tun.is_active());
            tun.close().await.unwrap();
            timeout(Duration::from_secs(1), later.closed())
                .await
                .unwrap();
            assert!(roaming.changed().await.is_err());
        }

        #[tokio::test]
        async fn close_during_backoff_stops_replacement_and_wakeups() {
            let (opened, mut attempts) = mpsc::unbounded_channel();
            let (tun, events) = watched_driver(move || {
                opened.send(()).unwrap();
                Err(io::Error::other("busy"))
            });
            let mut roaming = tun.subscribe_roaming().unwrap();
            events.send(Err(io::Error::other("lost"))).unwrap();
            changed(&mut roaming).await;
            tun.close().await.unwrap();
            assert!(!tun.is_active());
            assert!(
                timeout(Duration::from_secs(1), roaming.changed())
                    .await
                    .unwrap()
                    .is_err()
            );
            assert_eq!(attempts.recv().await, None);
        }

        #[test]
        fn netns_lease_stays_exclusive_until_drop() {
            let name = format!("miocube-vnet-test-{}", std::process::id());
            let lease = acquire_lease(name.as_bytes()).unwrap();
            assert_eq!(
                acquire_lease(name.as_bytes()).unwrap_err().kind(),
                io::ErrorKind::AddrInUse
            );
            drop(lease);
            acquire_lease(name.as_bytes()).unwrap();
        }

        #[test]
        fn nexthop_changes_resample_inventory() {
            for kind in [RTM_NEWNEXTHOP, RTM_DELNEXTHOP] {
                assert!(roaming_event(Message::new(kind, 0, &[0; 8]).encode(0), 42).unwrap());
            }
        }

        #[test]
        fn link_kind_overrides_an_ordinary_interface_name() {
            for name in [b"wireguard\0".as_slice(), b"tun\0", b"xfrm\0"] {
                let mut info = Message::new(0, 0, &[]);
                info.attr(libc::IFLA_INFO_KIND, name);
                assert_eq!(
                    classify_link_info(&info.0[HEADER_LEN..]).unwrap(),
                    (true, false)
                );
            }
        }

        #[test]
        fn ownership_requires_destination_protocol_and_exact_selectors() {
            for prefix in [
                TunRoute::V4("192.0.2.9/32".parse().unwrap()),
                TunRoute::V6("fd00::/96".parse().unwrap()),
            ] {
                for main in [true, false] {
                    let rule = Rule::new(&prefix, main);
                    let parse = |mut message: Message| {
                        let mut bytes = message.encode(1);
                        RuleEntry::parse(next_message(&mut bytes).unwrap().unwrap().payload)
                            .unwrap()
                    };
                    let owned = parse(rule.message(true));
                    assert!(owned.is_exact(rule));
                    assert!(parse(rule.message(false)).is_exact(rule));
                    for protocol in [0, 186] {
                        let foreign = RuleEntry {
                            protocol,
                            ..parse(rule.message(true))
                        };
                        assert!(foreign.same_slot(rule) && !foreign.is_exact(rule));
                    }
                    let mut marked = rule.message(true);
                    marked.attr_u32(10, 64); // FRA_FWMARK
                    assert!(!parse(marked).is_exact(rule));
                    let global = RuleEntry {
                        len: 0,
                        dst: None,
                        ..owned
                    };
                    assert!(global.same_slot(rule) && !global.is_exact(rule));
                    let mut image = RuleImage::default();
                    image.extend(vec![parse(rule.message(true)), parse(rule.message(true))]);
                    assert_eq!(image.count(rule), 2);
                    assert!(image.check_slot(rule).is_ok());
                    image.extend(vec![global]);
                    assert!(image.check_slot(rule).is_err());
                    assert!(image.check_slot(Rule::new(&prefix, !main)).is_ok());
                }
            }
        }

        #[test]
        fn attributes_align_and_reject_bad_lengths() {
            let mut msg = Message::new(123, 0, &[]);
            msg.attr(8, &[1, 2, 3]);
            msg.attr_u32(9, 5200);
            let mut bytes = msg.encode(42);
            assert_eq!(bytes.len(), 32);
            assert_eq!(bytes[23], 0);
            let frame = next_message(&mut bytes).unwrap().unwrap();
            assert_eq!(frame.seq, 42);
            assert!(next_message(&mut bytes).unwrap().is_none());
            let mut attrs = frame.payload;
            assert_eq!(next_attr(&mut attrs).unwrap(), Some((8, &[1, 2, 3][..])));
            assert_eq!(
                next_attr(&mut attrs).unwrap(),
                Some((9, &5200u32.to_ne_bytes()[..]))
            );
            assert!(next_attr(&mut attrs).unwrap().is_none());
            assert!(next_attr(&mut &frame.payload[..6]).is_err());
            assert!(next_attr(&mut &[3, 0, 0, 0][..]).is_err());
        }

        #[test]
        fn message_iterator_honors_alignment_and_ack_errno() {
            let mut first = Message::new(90, 0, &[7]);
            let mut data = first.encode(3).to_vec();
            data.resize(align4(data.len()), 0);
            let mut second = Message::new(91, 0, &[]);
            data.extend_from_slice(second.encode(4));
            let mut frames = data.as_slice();
            assert_eq!(next_message(&mut frames).unwrap().unwrap().payload, &[7]);
            assert_eq!(next_message(&mut frames).unwrap().unwrap().seq, 4);
            assert!(next_message(&mut frames).unwrap().is_none());
            assert!(next_message(&mut &data[..16]).is_err());

            let mut payload = (-libc::EPERM).to_ne_bytes().to_vec();
            payload.extend_from_slice(second.encode(4));
            assert_eq!(
                ack(&payload, 4).unwrap_err().raw_os_error(),
                Some(libc::EPERM)
            );
            assert_eq!(
                ack(&payload, 3).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }

        #[test]
        fn rpdb_and_route_frames_encode_extended_table_and_main_suppression() {
            for prefix in [
                TunRoute::V4("192.0.2.9/32".parse().unwrap()),
                TunRoute::V6("fd00::/96".parse().unwrap()),
            ] {
                for main in [true, false] {
                    let rule = Rule::new(&prefix, main);
                    let mut msg = rule.message(true);
                    let mut bytes = msg.encode(1);
                    let entry =
                        RuleEntry::parse(next_message(&mut bytes).unwrap().unwrap().payload)
                            .unwrap();
                    assert_eq!(entry.table, if main { 254 } else { 5200 });
                    assert_eq!(entry.priority, Some(if main { 5200 } else { 5210 }));
                    assert_eq!(entry.suppress_prefix, main.then_some(0));
                    assert_eq!(entry.dst, Some(rule.destination));
                    assert_eq!(entry.len, rule.len);
                    assert_eq!(entry.protocol, RTPROT_MIOCUBE);
                }
            }
            let route = TunRoute::V6("fd00:1:2:4601:0:1::/96".parse().unwrap());
            let mut msg = route_message(12, &route, true);
            let mut bytes = msg.encode(2);
            let frame = next_message(&mut bytes).unwrap().unwrap();
            assert_eq!(frame.payload[..2], [AF_INET6, 96]);
            assert_eq!(frame.payload[4], 0);
            let mut attrs = &frame.payload[ROUTE_LEN..];
            assert_eq!(next_attr(&mut attrs).unwrap().unwrap().0, libc::RTA_DST);
            assert_eq!(
                next_attr(&mut attrs).unwrap(),
                Some((libc::RTA_OIF, &12u32.to_ne_bytes()[..]))
            );
            assert_eq!(
                next_attr(&mut attrs).unwrap(),
                Some((15, &5200u32.to_ne_bytes()[..]))
            );
            assert!(!roaming_event(msg.encode(2), 12).unwrap());
        }
    }
}
