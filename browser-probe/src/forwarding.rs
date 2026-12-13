//! Bounded browser access to a Native provider; no host socket/listener claims.
use super::member_services::ServiceConnection as Connection;
use super::*;
use crate::forwarding::{self, Exchange, Protocol};
use futures_util::FutureExt;
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub(super) struct BrowserForwarding {
    next: Cell<u64>,
    closed: Cell<bool>,
    active: RefCell<BTreeMap<u64, (CancellationToken, Option<Connection>)>>,
    joined: Notify,
}
struct ExchangeOwner {
    runtime: Rc<BrowserForwarding>,
    id: u64,
    cancel: CancellationToken,
}
impl ExchangeOwner {
    fn attach(&self, connection: &Connection) {
        self.runtime
            .active
            .borrow_mut()
            .get_mut(&self.id)
            .expect("live exchange owner")
            .1 = Some(connection.clone());
    }

    async fn member_tcp(
        &self,
        host: &BrowserNetwork,
        dialer: &super::member_services::ServiceDialer,
        address: EndpointAddr,
        target: std::net::SocketAddr,
        (connection, stream, request): (
            Connection,
            crate::channel_stream::ChannelStream,
            forwarding::ChannelRequest,
        ),
        payload: &[u8],
        expected: usize,
    ) -> Result<Vec<u8>, crate::business_channel::ChannelFailure> {
        use crate::business_channel::{BusinessChannel, ChannelClass};
        let channel = BusinessChannel::new(host.channel_budget.clone(), ChannelClass::Forwarding);
        let address = &address;
        let network = channel.carry_tcp(
            target,
            forwarding::TcpMode::Exchange,
            connection,
            stream,
            request,
            |at, previous| async move {
                let (next, stream, request) = dialer
                    .reconnect_tcp(address, at, &self.cancel, &previous)
                    .await?;
                self.attach(&next);
                Ok((next, stream, request))
            },
        );
        channel.exchange_tcp(payload, expected, network).await
    }
}

impl Drop for ExchangeOwner {
    fn drop(&mut self) {
        if let Some((_, Some(connection))) = self.runtime.active.borrow_mut().remove(&self.id) {
            connection.close(0u32.into(), b"browser forwarding exchange ended");
        }
        self.runtime.joined.notify_waiters();
    }
}
impl BrowserForwarding {
    fn claim(self: &Rc<Self>) -> Result<ExchangeOwner, JsValue> {
        if self.closed.get() || self.active.borrow().len() >= 4 {
            return Err(error("forward exchange unavailable or busy"));
        }
        let id = self
            .next
            .get()
            .checked_add(1)
            .ok_or_else(|| error("forward identifier exhausted"))?;
        self.next.set(id);
        let cancel = CancellationToken::new();
        self.active.borrow_mut().insert(id, (cancel.clone(), None));
        Ok(ExchangeOwner {
            runtime: self.clone(),
            id,
            cancel,
        })
    }
    fn cancel(&self) {
        for (cancel, connection) in self.active.borrow().values() {
            cancel.cancel();
            if let Some(connection) = connection {
                connection.close(0u32.into(), b"browser forward stopped");
            }
        }
    }
    pub async fn stop(&self) {
        self.cancel();
        while !self.active.borrow().is_empty() {
            let joined = self.joined.notified();
            if self.active.borrow().is_empty() {
                break;
            }
            joined.await;
        }
    }
    pub async fn close(&self) {
        self.closed.set(true);
        self.stop().await;
    }
}
impl Drop for BrowserForwarding {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[wasm_bindgen]
impl BrowserNetwork {
    pub fn forwarding_status(&self) -> String {
        serde_json::json!({"native_listener":false,"provider":false,"bounded_exchange":true,
            "channel_buffers":self.channel_budget.status(),
            "max_exchange_bytes":forwarding::MAX_EXCHANGE,"max_exchanges":4,"active_exchanges":self.forwarding.active.borrow().len(),
            "available":!self.forwarding.closed.get()}).to_string()
    }
    pub async fn stop_forwarding(&self) {
        self.forwarding.stop().await;
    }
    /// One bounded TCP request/response or one UDP datagram. This never binds
    /// a native host port for other applications and never offers a provider.
    pub async fn forward_exchange(
        &self,
        peer: String,
        protocol: String,
        target: String,
        payload: Vec<u8>,
        response_bytes: Option<u32>,
    ) -> Result<Vec<u8>, JsValue> {
        self.require_device_ready()?;
        self.check_store().await?;
        let protocol: Protocol =
            serde_json::from_value(serde_json::Value::String(protocol)).map_err(error)?;
        let operation = match (protocol, response_bytes) {
            (Protocol::Tcp, Some(n)) => Exchange::Tcp {
                response_bytes: n as usize,
            },
            (Protocol::Udp, None) => Exchange::Udp,
            _ => return Err(error("response_bytes is required only for TCP")),
        };
        operation.validate(&payload).map_err(error)?;
        let target = target.parse().map_err(error)?;
        let peer = peer.parse().map_err(error)?;
        let owner = self.forwarding.claim()?;
        let work = async {
            let connection = if let Exchange::Tcp { response_bytes } = operation {
                let address = self.service_target_address(peer)?;
                let dialer = self.service_dialer();
                let (connection, pair) = dialer
                    .tcp_channel(
                        address.clone(),
                        n0_future::time::Instant::now() + self.caller_budget,
                        owner.cancel.clone(),
                        None,
                    )
                    .await
                    .map_err(|failure| match failure {
                        crate::connection_coordinator::ContactDialFailure::Unavailable(cause)
                        | crate::connection_coordinator::ContactDialFailure::Terminal(cause) => {
                            error(cause)
                        }
                    })?;
                owner.attach(&connection);
                if let Some((stream, request)) = pair {
                    return owner
                        .member_tcp(
                            self,
                            &dialer,
                            address,
                            target,
                            (connection, stream, request),
                            &payload,
                            response_bytes,
                        )
                        .await
                        .map_err(error);
                }
                connection
            } else {
                let connection = self.connect_service(peer, protocol.alpn()).await?;
                owner.attach(&connection);
                connection
            };
            let stream = connection.stream(true).await.map_err(error)?;
            forwarding::exchange(stream, target, &payload, operation)
                .await
                .map_err(error)
        }
        .fuse();
        let stop = owner.cancel.cancelled().fuse();
        futures_util::pin_mut!(work, stop);
        futures_util::select_biased! {
            _ = stop => Err(error("forward stopped")),
            result = work => result,
        }
    }
}
