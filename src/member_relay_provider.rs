//! Native MID1 forwarding coordinated over already selected member sessions.
use crate::{
    admission_gate::AdmissionGate,
    member_data_wire::Route,
    member_transport::MemberDataRelay,
    shared_member_relay::{ATTACH, MemberRelay, Outer, STREAM_SETUP, eligible_outer},
};
use iroh::{
    EndpointId,
    endpoint::{MemberConnection, MemberStream},
};
use std::{io, sync::Arc};

#[derive(Clone, Debug)]
pub(crate) struct MemberRelayProvider {
    pub(crate) transport: MemberRelay,
    forwarder: MemberDataRelay,
    resource_allowed: bool,
    admission: Arc<tokio::sync::Semaphore>,
}

impl MemberRelayProvider {
    pub(crate) fn new(gate: AdmissionGate, config: &crate::resources::ResourceConfig) -> Self {
        let enabled = config.allows_member_data_relay();
        let forwarder = MemberDataRelay::new(gate);
        forwarder.set_enabled(enabled);
        Self {
            transport: MemberRelay::new(enabled),
            forwarder,
            admission: Arc::new(tokio::sync::Semaphore::new(1)),
            resource_allowed: !config
                .disabled_uses
                .contains(&crate::resources::ResourceUse::DataRelay),
        }
    }

    pub(crate) fn set_enabled(&self, enabled: bool) {
        let enabled = enabled && self.resource_allowed;
        self.forwarder.set_enabled(enabled);
        self.transport.set_enabled(enabled);
    }

    #[cfg(feature = "member-signaling-test-hooks")]
    pub(crate) fn test_counts(&self) -> (u64, u64, u64) {
        self.forwarder.test_counts()
    }

    pub(crate) fn resource_allowed(&self) -> bool {
        self.resource_allowed
    }

    pub(crate) fn forwards_on(&self, connection: &MemberConnection) -> bool {
        self.forwarder
            .registered_route(connection.connection())
            .is_some()
    }

    pub(crate) async fn find(
        &self,
        source: &MemberConnection,
        mut stream: MemberStream,
    ) -> io::Result<()> {
        n0_future::time::timeout(STREAM_SETUP, async {
            if !self.transport.enabled() || !eligible_outer(source) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let (send, recv) = stream.streams();
            let mut peer = [0; 32];
            recv.read_exact(&mut peer).await.map_err(io::Error::other)?;
            let peer = EndpointId::from_bytes(&peer).map_err(io::Error::other)?;
            if peer == source.remote_id() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            let mut permission = self.forwarder.permission();
            if !*permission.borrow() {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            // Serialize pair reservations, not forwarding. Dropping this FIND
            // also returns its permit if a probe or ATTACH is interrupted.
            let _admission = self.admission.acquire().await.map_err(io::Error::other)?;
            let original = self.transport.outer(source.remote_id())
                .filter(|outer| outer.connection.stable_id() == source.stable_id())
                .ok_or(io::ErrorKind::NotConnected)?;
            let destination = self.transport.outer(peer).ok_or(io::ErrorKind::NotConnected)?;
            let check = || {
                if !self.transport.enabled() || [&original, &destination].iter().any(|outer| {
                    let member = &outer.connection;
                    !eligible_outer(member) || self.transport.outer(member.remote_id()).is_none_or(|current| {
                        current.connection.stable_id() != member.stable_id()
                    })
                }) {
                    return Err(io::Error::from(io::ErrorKind::NotConnected));
                }
                Ok(())
            };
            let route = tokio::select! {
                biased;
                _ = permission.changed() => return Err(io::ErrorKind::PermissionDenied.into()),
                result = async {
                    check()?;
                    self.forwarder.make_room(&self.transport, source.remote_id(), peer).await?;
                    check()?;
                    let (origin, route) = tokio::try_join!(
                        self.register(&original), self.register(&destination)
                    )?;
                    check()?;
                    if self.forwarder.registered_route(source.connection()) != Some(origin)
                        || self.forwarder.registered_route(destination.connection.connection()) != Some(route)
                    {
                        return Err(io::Error::from(io::ErrorKind::NotConnected));
                    }
                    Ok::<_, io::Error>(route)
                } => result?,
            };
            send.write_all(&route).await?;
            send.finish().map_err(io::Error::other)
        })
        .await
        .map_err(|_| io::ErrorKind::TimedOut)?
    }

    async fn register(&self, outer: &Outer) -> io::Result<Route> {
        let _position = outer.register.lock().await;
        let connection = &outer.connection;
        if !self.transport.enabled() || !eligible_outer(connection) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if let Some(route) = self.forwarder.registered_route(connection.connection()) {
            return Ok(route);
        }
        let mut stream = connection.open_relay_bi().await?;
        stream.streams().0.write_all(&[ATTACH]).await?;
        self.forwarder
            .register_member_stream(connection.connection(), stream)
            .await
    }
}
