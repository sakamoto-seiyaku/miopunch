#![allow(dead_code)]

//! In-process network fixtures for the L2 integration suites.

use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    io,
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
};

use iroh::{
    Endpoint,
    endpoint::{RestrictedEndpoint, presets},
};
use iroh_relay::server::{RelayConfig, Server, ServerConfig};
use miopunch_native_probe::{
    forwarding::{Protocol, ServeRule},
    native_client::{ClientError, NativeClient},
    native_network::NativeNetwork,
    resources::{Resource, ResourceConfig, ResourceTable, ResourceUse},
    service_policy::{Service, ServiceRule},
};
use p2panda_core::{Hash, VerifyingKey};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    task::{JoinHandle, JoinSet},
};

#[path = "../support/relay_contact_broker.rs"]
pub mod mqtt_broker;

pub async fn grant_member_service(
    provider: &NativeClient,
    service: Service,
    peers: impl IntoIterator<Item = VerifyingKey>,
) -> Result<Hash, ClientError> {
    provider
        .set_service_rule(
            provider.status().await.node.node_id,
            service,
            None,
            ServiceRule {
                allowed: peers.into_iter().collect(),
                ..Default::default()
            },
        )
        .await
}

pub async fn allow_forward_target(
    provider: &NativeClient,
    protocol: Protocol,
    target: SocketAddr,
    peer: VerifyingKey,
) -> Result<(), ClientError> {
    let mut whitelist = provider.serve_whitelist();
    let mut rule = ServeRule::new(
        format!("{protocol:?}/{target}"),
        target.to_string(),
        target,
        protocol.into(),
    );
    rule.enabled = true;
    rule.allowed_peers.insert(peer);
    whitelist.add(rule)?;
    provider.set_serve_whitelist(whitelist).await?;
    Ok(())
}

pub async fn grant_member_forward(
    provider: &NativeClient,
    protocol: Protocol,
    target: SocketAddr,
    peer: VerifyingKey,
) -> Result<Hash, ClientError> {
    let revision = grant_member_service(provider, protocol.service(), [peer]).await?;
    allow_forward_target(provider, protocol, target, peer).await?;
    Ok(revision)
}

pub async fn bind_ipv4_loopback(node: &NativeNetwork, alpns: &[&[u8]]) -> RestrictedEndpoint {
    node.bind_endpoint_with(
        Endpoint::builder(presets::Minimal)
            .alpns(alpns.iter().map(|alpn| alpn.to_vec()).collect())
            .clear_ip_transports()
            .bind_addr((Ipv4Addr::LOCALHOST, 0))
            .unwrap(),
    )
    .await
    .unwrap()
}

pub fn local_direct_resource_config() -> ResourceConfig {
    let mut config = local_custom_resource_config(vec![], true);
    config.disabled_uses = BTreeSet::from([
        ResourceUse::Observation,
        ResourceUse::Lookup,
        ResourceUse::Signaling,
        ResourceUse::DataRelay,
    ]);
    config
}

pub async fn spawn_local_relay_config(allow_direct: bool) -> (Server, String, ResourceConfig) {
    let mut server_config = ServerConfig::default();
    server_config.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
    let server = Server::spawn(server_config)
        .await
        .expect("start loopback relay");
    let addr = server
        .http_addr()
        .expect("loopback relay has an HTTP listener");
    let url = format!("http://{addr}/");
    let mut config = local_custom_resource_config(
        vec![Resource {
            url: url.clone(),
            uses: BTreeSet::from([ResourceUse::DataRelay]),
            limitation: "loopback integration test relay".into(),
        }],
        allow_direct,
    );
    config.disabled_uses = BTreeSet::from([
        ResourceUse::Observation,
        ResourceUse::Lookup,
        ResourceUse::Signaling,
    ]);
    (server, url, config)
}

/// Use only the supplied fixture resources, with no default relays or LAN probes.
pub fn local_custom_resource_config(
    resources: Vec<Resource>,
    allow_direct: bool,
) -> ResourceConfig {
    let mut config = ResourceConfig::with_defaults(ResourceTable {
        revision: 2,
        resources: vec![],
    });
    config.replacement = Some(resources);
    config.udp_direct_disabled = !allow_direct;
    config.tcp_direct_disabled = !allow_direct;
    config
}

pub struct LocalIrcServer {
    addr: SocketAddr,
    accept_task: JoinHandle<()>,
}

impl LocalIrcServer {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn url(&self) -> String {
        format!("irc://127.0.0.1:{}/miopunch", self.addr.port())
    }

    pub async fn spawn() -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind loopback IRC listener");
        let addr = listener.local_addr().expect("get loopback IRC address");
        let accept_task = tokio::spawn(async move {
            let clients = Arc::new(Mutex::new(BTreeMap::new()));
            let mut sessions = JoinSet::new();
            let mut next_id = 0;
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (socket, _) = accepted.expect("accept loopback IRC client");
                        let id = next_id;
                        next_id += 1;
                        let clients = Arc::clone(&clients);
                        sessions.spawn(async move {
                            let _ = serve_irc_client(socket, id, &clients).await;
                            clients.lock().unwrap().remove(&id);
                        });
                    }
                    Some(result) = sessions.join_next() => {
                        result.expect("loopback IRC client task panicked");
                    }
                }
            }
        });
        Self { addr, accept_task }
    }
}

impl Drop for LocalIrcServer {
    fn drop(&mut self) {
        // The accept task owns the JoinSet, which aborts all remaining sessions.
        self.accept_task.abort();
    }
}

const IRC_QUEUE_CAPACITY: usize = 64;

struct IrcClient {
    nick: String,
    has_user: bool,
    registered: bool,
    channels: BTreeSet<String>,
    outgoing: mpsc::Sender<String>,
}

async fn serve_irc_client(
    socket: TcpStream,
    id: usize,
    clients: &Mutex<BTreeMap<usize, IrcClient>>,
) -> io::Result<()> {
    let (reader, mut writer) = socket.into_split();
    let mut lines = BufReader::new(reader).lines();
    let (outgoing, mut messages) = mpsc::channel(IRC_QUEUE_CAPACITY);
    clients.lock().unwrap().insert(
        id,
        IrcClient {
            nick: String::new(),
            has_user: false,
            registered: false,
            channels: BTreeSet::new(),
            outgoing,
        },
    );

    loop {
        tokio::select! {
            biased;
            Some(message) = messages.recv() => writer.write_all(message.as_bytes()).await?,
            line = lines.next_line() => {
                let Some(line) = line? else { return Ok(()) };
                if !handle_irc_line(&mut clients.lock().unwrap(), id, &line) {
                    return Ok(());
                }
            }
        }
    }
}

fn handle_irc_line(clients: &mut BTreeMap<usize, IrcClient>, id: usize, line: &str) -> bool {
    let (command, args) = split_irc_arg(line);
    let (param, rest) = split_irc_arg(args);
    let client = clients.get_mut(&id).expect("IRC session is tracked");
    // Never hold the shared client map across an await or block healthy
    // sessions on a slow recipient. Fail a session if its own reply cannot fit.
    match command.to_ascii_uppercase().as_str() {
        "CAP" if param.eq_ignore_ascii_case("LS") => {
            return client
                .outgoing
                .try_send(":loopback CAP * LS :\r\n".into())
                .is_ok();
        }
        "NICK" | "USER" if !param.is_empty() => {
            if command.eq_ignore_ascii_case("NICK") {
                client.nick = param.to_owned();
            } else {
                client.has_user = true;
            }
            if !client.registered && client.has_user && !client.nick.is_empty() {
                client.registered = true;
                let nick = &client.nick;
                // The native IRC client requires an ISUPPORT line to qualify the route.
                if client
                    .outgoing
                    .try_send(format!(
                        ":loopback 001 {nick} :Welcome\r\n\
                     :loopback 005 {nick} CHANTYPES=#& :are supported by this server\r\n"
                    ))
                    .is_err()
                {
                    return false;
                }
            }
        }
        "PING" if !args.is_empty() => {
            return client
                .outgoing
                .try_send(format!(":loopback PONG loopback {args}\r\n"))
                .is_ok();
        }
        "JOIN" if client.registered => {
            let nick = &client.nick;
            for channel in param.split(',').filter(|channel| is_irc_channel(channel)) {
                client.channels.insert(irc_fold(channel));
                if client
                    .outgoing
                    .try_send(format!(
                        ":{nick}!u@localhost JOIN {channel}\r\n\
                     :loopback 366 {nick} {channel} :End of /NAMES list.\r\n"
                    ))
                    .is_err()
                {
                    return false;
                }
            }
        }
        "PART" if client.registered => {
            for channel in param.split(',') {
                client.channels.remove(&irc_fold(channel));
            }
        }
        "PRIVMSG" if client.registered && !param.is_empty() && !rest.is_empty() => {
            let payload = rest.strip_prefix(':').unwrap_or(rest);
            let message = format!(
                ":{}!u@localhost PRIVMSG {param} :{payload}\r\n",
                client.nick
            );
            let target = irc_fold(param);
            let channel = is_irc_channel(param);
            for (&peer_id, peer) in clients.iter() {
                if peer_id == id || !peer.registered {
                    continue;
                }
                let matches_target = if channel {
                    peer.channels.contains(&target)
                } else {
                    irc_fold(&peer.nick) == target
                };
                if matches_target {
                    let _ = peer.outgoing.try_send(message.clone());
                }
            }
        }
        "QUIT" => return false,
        // PASS and unsupported commands need no reply in the fixture.
        _ => {}
    }
    true
}

fn split_irc_arg(line: &str) -> (&str, &str) {
    let line = line.trim_start_matches(' ');
    let (arg, rest) = line.split_once(' ').unwrap_or((line, ""));
    (arg, rest.trim_start_matches(' '))
}

fn is_irc_channel(target: &str) -> bool {
    target.starts_with(['#', '&'])
}

fn irc_fold(name: &str) -> String {
    name.chars()
        .map(|ch| match ch {
            '[' => '{',
            ']' => '}',
            '\\' => '|',
            _ => ch.to_ascii_lowercase(),
        })
        .collect()
}

pub fn run_with_large_stack<F, Fut, T>(name: &str, fut_fn: F) -> T
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = T> + 'static,
    T: Send + 'static,
{
    const STACK_SIZE: usize = 8 * 1024 * 1024;
    std::thread::Builder::new()
        .name(name.to_owned())
        .stack_size(STACK_SIZE)
        .spawn(move || {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_stack_size(STACK_SIZE)
                .enable_all()
                .build()
                .expect("build integration test runtime")
                .block_on(fut_fn())
        })
        .expect("spawn large-stack integration test thread")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_irc_client_reply_queue_stops_at_capacity() {
        let (outgoing, mut messages) = mpsc::channel(IRC_QUEUE_CAPACITY);
        let mut clients = BTreeMap::from([(
            0,
            IrcClient {
                nick: String::new(),
                has_user: false,
                registered: false,
                channels: BTreeSet::new(),
                outgoing,
            },
        )]);
        for _ in 0..IRC_QUEUE_CAPACITY {
            assert!(handle_irc_line(&mut clients, 0, "PING :ready"));
        }
        assert!(!handle_irc_line(&mut clients, 0, "PING :overflow"));
        assert_eq!(
            messages.try_recv().unwrap(),
            ":loopback PONG loopback :ready\r\n"
        );
        assert!(handle_irc_line(&mut clients, 0, "PING :after-drain"));
    }
}
