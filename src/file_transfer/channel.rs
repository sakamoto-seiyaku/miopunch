//! Member file operations use the same retained byte channel as TCP and terminal.
//! File records and saved receipts travel on its ordinary application direction.
use std::{
    collections::BTreeMap,
    future::Future,
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use iroh::EndpointId;
use serde::{Deserialize, Serialize};
use n0_future::time::{Instant, timeout};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::{
    business_channel::{
        self, BusinessChannel, ChannelBudget, ChannelClass, ChannelError, ChannelFailure,
        ChannelTransport, OpenBusy, OpenReceiptLost, RecoveryExpired,
    },
    channel_stream::{ChannelStream, REPLACE_CARRIER},
    data_stream::DataStream,
    forwarding::{ChannelOrigin, ChannelReady, ChannelRequest},
};

use super::{FileError, FileTransport, stop_error};

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Purpose {
    #[default]
    Transfer,
    CheckSender,
}

impl Purpose {
    fn is_transfer(&self) -> bool {
        *self == Self::Transfer
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Open {
    #[serde(flatten)]
    request: ChannelRequest,
    #[serde(default, skip_serializing_if = "Purpose::is_transfer")]
    purpose: Purpose,
}


// Keep file-specific terminal causes outside the carrier's 0..=3 codes.
const FILE_STOP: u32 = 16;
const FILE_END: u32 = FILE_STOP + 2;

pub(crate) fn member_stop_code(code: u32) -> u32 {
    FILE_STOP + code
}

pub(crate) type Carrier<T> = (T, ChannelStream, ChannelRequest);

struct Physical<T>(T);
impl<T: ChannelTransport> ChannelTransport for Physical<T> {
    fn network_interrupted(&self) -> bool {
        self.0.network_interrupted()
    }

    fn application_stop(&self, code: u64) -> bool {
        code == u64::from(FILE_END) || file_error(code).is_some()
    }
}

fn file_error(code: u64) -> Option<FileError> {
    code.checked_sub(u64::from(FILE_STOP)).and_then(stop_error)
}

fn failure(error: &ChannelFailure) -> Option<FileError> {
    if let Some(error) = error.downcast_ref::<FileError>() {
        return Some(*error);
    }
    if error.is::<OpenBusy>() {
        return Some(FileError::Busy);
    }
    let io = error
        .downcast_ref::<io::Error>()
        .or_else(|| error.downcast_ref::<OpenReceiptLost>().map(|lost| &lost.0))?;
    business_channel::peer_stop(io)
        .and_then(|code| file_error(code.into_inner()))
        .or_else(|| (io.kind() == io::ErrorKind::PermissionDenied).then_some(FileError::Rejected))
}

#[derive(Clone, Copy)]
struct End {
    error: Option<FileError>,
    interrupted: bool,
}

pub(crate) enum FileFlow<T> {
    Scoped(T),
    Member(Arc<Active<T>>),
}

pub(crate) struct Active<T> {
    current: Mutex<T>,
    id: String,
    replacements: AtomicU64,
    channel: BusinessChannel,
    ended: watch::Sender<Option<End>>,
    // Serializes replacement with local stop so a revoked transport cannot be
    // installed during the interval between a check and switching carriers.
    stopped: Mutex<Option<u32>>,
    cancel: CancellationToken,
    block_replacement: AtomicBool,
}

impl<T: Clone> Clone for FileFlow<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Scoped(transport) => Self::Scoped(transport.clone()),
            Self::Member(active) => Self::Member(active.clone()),
        }
    }
}

impl<T: FileTransport> Active<T> {
    fn new(transport: T, budget: Arc<ChannelBudget>, id: String, purpose: Purpose) -> Arc<Self> {
        let (ended, _) = watch::channel(None);
        Arc::new(Self {
            current: Mutex::new(transport),
            id,
            replacements: AtomicU64::new(0),
            channel: match purpose {
                Purpose::Transfer => BusinessChannel::file_transfer(budget),
                Purpose::CheckSender => BusinessChannel::new(budget, ChannelClass::File),
            },
            ended,
            stopped: Mutex::new(None),
            cancel: CancellationToken::new(),
            block_replacement: AtomicBool::new(false),
        })
    }

    fn attach(&self, transport: T) -> Result<(), ChannelFailure> {
        let stopped = self.stopped.lock().unwrap();
        if let Some(code) = *stopped {
            transport.abort(code, b"file task stopped");
            return Err(file_error(u64::from(code))
                .unwrap_or(FileError::Interrupted)
                .into());
        }
        *self.current.lock().unwrap() = transport;
        self.replacements.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn stop_reason(&self) -> ChannelFailure {
        self.stopped
            .lock()
            .unwrap()
            .and_then(|code| file_error(u64::from(code)))
            .unwrap_or(FileError::Interrupted)
            .into()
    }

    fn complete(&self, outcome: Result<(), ChannelFailure>) {
        let stop = *self.stopped.lock().unwrap();
        let error = outcome
            .as_ref()
            .err()
            .and_then(failure)
            .or_else(|| stop.and_then(|code| file_error(u64::from(code))));
        self.ended.send_replace(Some(End {
            error,
            interrupted: outcome.is_err() && error.is_none(),
        }));
    }
}

impl<T: FileTransport> FileTransport for FileFlow<T> {
    fn status(&self) -> serde_json::Value {
        match self {
            Self::Scoped(transport) => transport.status(),
            Self::Member(active) => {
                let mut status = active.current.lock().unwrap().status();
                status["channel_id"] = active.id.clone().into();
                status["channel_carrier_replacements"] =
                    active.replacements.load(Ordering::Relaxed).into();
                status["channel_limit_bytes_per_direction"] = active.channel.channel_bytes().into();
                status["channel_unconfirmed_bytes"] = active.channel.unconfirmed_bytes().into();
                status
            }
        }
    }

    fn abort(&self, code: u32, reason: &[u8]) {
        match self {
            Self::Scoped(transport) => transport.abort(code, reason),
            Self::Member(active) => {
                let code = member_stop_code(code);
                let mut stopped = active.stopped.lock().unwrap();
                if stopped.is_none() {
                    *stopped = Some(code);
                    active.current.lock().unwrap().abort(code, reason);
                    active.cancel.cancel();
                }
            }
        }
    }

    fn peer_error(&self) -> Option<FileError> {
        match self {
            Self::Scoped(transport) => transport.peer_error(),
            Self::Member(active) => active.ended.borrow().and_then(|end| end.error).or_else(|| {
                active
                    .current
                    .lock()
                    .unwrap()
                    .peer_stop()
                    .and_then(file_error)
            }),
        }
    }

    async fn closed(&self) {
        match self {
            Self::Scoped(transport) => transport.closed().await,
            Self::Member(active) => {
                let mut ended = active.ended.subscribe();
                let _ = ended.wait_for(Option::is_some).await;
            }
        }
    }

    fn cut_carrier(&self, permanent: bool) {
        match self {
            Self::Scoped(transport) => transport.cut_carrier(permanent),
            Self::Member(active) => {
                if permanent {
                    active.block_replacement.store(true, Ordering::Release);
                }
                active
                    .current
                    .lock()
                    .unwrap()
                    .abort(REPLACE_CARRIER, b"file carrier cut");
            }
        }
    }

    fn finally_interrupted(&self) -> bool {
        matches!(self, Self::Member(active) if active.ended.borrow().is_some_and(|end| end.interrupted))
    }

    fn member_file(&self) -> bool {
        matches!(self, Self::Member(_))
    }
}

/// The two halves of the application record stream keep their identities while
/// this task replaces carriers. Only the reserved control stream carries Open.
pub(crate) async fn open<T, F, Reconnect>(
    (mut transport, mut stream, mut request): Carrier<T>,
    budget: Arc<ChannelBudget>,
    deadline: Instant,
    purpose: Purpose,
    mut reconnect: Reconnect,
) -> Result<(FileFlow<T>, DataStream), FileError>
where
    T: FileTransport + ChannelTransport,
    F: Future<Output = Result<Carrier<T>, ChannelFailure>> + Locality + 'static,
    Reconnect: FnMut(Instant, ChannelRequest) -> F + Locality + 'static,
{
    let pair = loop {
        match stream.open_file(&Open { request: request.clone(), purpose }, Some(deadline)).await {
            Ok(pair) => break pair,
            Err(error) if error.is::<OpenReceiptLost>() && failure(&error).is_none() => {
                (transport, stream, request) = reconnect(deadline, request)
                    .await
                    .map_err(|error| failure(&error).unwrap_or(FileError::Interrupted))?;
            }
            Err(error) => return Err(failure(&error).unwrap_or(FileError::Interrupted)),
        }
    };
    let active = Active::new(transport.clone(), budget, request.id.clone(), purpose);
    let (application, read, write) = DataStream::local(crate::data_stream::CHUNK_BYTES);
    let runner = active.clone();
    spawn(async move {
        let active = runner;
        let mut pair = pair;
        let network = async {
            loop {
                match active
                    .channel
                    .carry(pair, &Physical(transport.clone()))
                    .await
                {
                    Ok(()) => return Ok(()),
                    Err(ChannelError::Business(error)) => return Err(error.into()),
                    Err(ChannelError::RecoveryExpired) => return Err(RecoveryExpired.into()),
                    Err(ChannelError::NetworkInterrupted) => {}
                }
                let at = active.channel.begin_recovery();
                if active.block_replacement.load(Ordering::Acquire) {
                    n0_future::time::sleep(remaining(at)).await;
                    return Err(RecoveryExpired.into());
                }
                loop {
                    let result = timeout(remaining(at), reconnect(at, request))
                        .await
                        .map_err(|_| RecoveryExpired)?;
                    let (next, incoming, next_request) = match result {
                        Ok(next) => next,
                        Err(error) if failure(&error).is_some() => return Err(error),
                        Err(_) => return Err(RecoveryExpired.into()),
                    };
                    request = next_request;
                    match incoming.open_file(&Open { request: request.clone(), purpose }, Some(at)).await {
                        Ok(incoming) => {
                            active.attach(next.clone())?;
                            (transport, pair) = (next, incoming);
                            break;
                        }
                        Err(error) if failure(&error).is_some() => return Err(error),
                        Err(error) if error.is::<OpenReceiptLost>() => continue,
                        Err(_) => return Err(RecoveryExpired.into()),
                    }
                }
            }
        };
        let outcome = tokio::select! {
            outcome = active.channel.run(read, write, network) => outcome,
            _ = active.cancel.cancelled() => Err(active.stop_reason()),
        };
        active.complete(outcome);
    });
    Ok((FileFlow::Member(active), application))
}

fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) trait Locality: Send {}
#[cfg(not(target_arch = "wasm32"))]
impl<T: Send> Locality for T {}
#[cfg(target_arch = "wasm32")]
pub(crate) trait Locality {}
#[cfg(target_arch = "wasm32")]
impl<T> Locality for T {}

#[cfg(not(target_arch = "wasm32"))]
fn spawn(task: impl Future<Output = ()> + Send + 'static) {
    tokio::spawn(task);
}

#[cfg(target_arch = "wasm32")]
fn spawn(task: impl Future<Output = ()> + 'static) {
    wasm_bindgen_futures::spawn_local(task);
}

type Key = (EndpointId, String);
type Incoming<T> = (T, ChannelStream);

pub(crate) struct FileChannels<T>(Mutex<BTreeMap<Key, Attachment<T>>>);

impl<T> Default for FileChannels<T> {
    fn default() -> Self {
        Self(Mutex::new(BTreeMap::new()))
    }
}

struct Attachment<T> {
    purpose: Purpose,
    origin: ChannelOrigin,
    generation: u64,
    replacements: mpsc::Sender<Incoming<T>>,
    active: Arc<Active<T>>,
}

struct Registration<T> {
    channels: Arc<FileChannels<T>>,
    key: Key,
}

impl<T> Drop for Registration<T> {
    fn drop(&mut self) {
        self.channels.0.lock().unwrap().remove(&self.key);
    }
}

impl<T: FileTransport + ChannelTransport> FileChannels<T> {
    pub(crate) fn stop_receivers(&self, reason: FileError, denied: impl Fn(EndpointId, Purpose) -> bool) {
        let receivers = self.0.lock().unwrap();
        for ((peer, _), attachment) in receivers.iter() {
            if denied(*peer, attachment.purpose) {
                FileFlow::Member(attachment.active.clone())
                    .abort(super::stop_code(reason), b"file receive stopped");
            }
        }
    }

    pub(crate) async fn serve(
        self: &Arc<Self>,
        peer: EndpointId,
        origin: ChannelOrigin,
        transport: T,
        mut stream: ChannelStream,
        budget: Arc<ChannelBudget>,
        authorize: impl Fn(Purpose, bool) -> Result<(), FileError>,
        application: impl AsyncFnOnce(Purpose, FileFlow<T>, DataStream),
    ) {
        let Ok(Open { request, purpose }) = stream.control.read_control::<Open>().await else {
            return;
        };
        if stream.attempt.matches(&request).is_err() {
            let _ = stream.finish_open(ChannelReady::Rejected).await;
            return;
        }
        if let Err(reason) = authorize(purpose, request.resume) {
            stream.fence.abort(member_stop_code(super::stop_code(reason)));
            return;
        }
        let key = (peer, request.id.clone());
        match self.reserve(&key, origin, &request, purpose, &transport, budget) {
            Ok(Accept::Replace(slot)) => {
                slot.send((transport, stream));
            }
            Ok(Accept::New(active, mut replacements)) => {
                let _registration = Registration {
                    channels: self.clone(),
                    key,
                };
                let (records, read, write) = DataStream::local(crate::data_stream::CHUNK_BYTES);
                let drive = async {
                    let (mut transport, mut stream) = (transport, stream);
                    let network = async {
                        loop {
                            match active
                                .channel
                                .accept_carrier(stream, &Physical(transport.clone()), async {
                                    Ok(())
                                })
                                .await
                            {
                                Ok(()) => return Ok(()),
                                Err(ChannelError::Business(error)) => return Err(error.into()),
                                Err(ChannelError::RecoveryExpired) => {
                                    return Err(RecoveryExpired.into());
                                }
                                Err(ChannelError::NetworkInterrupted) => {}
                            }
                            let at = active.channel.begin_recovery();
                            let (next, pair) = timeout(remaining(at), replacements.recv())
                                .await
                                .map_err(|_| RecoveryExpired)?
                                .ok_or(RecoveryExpired)?;
                            active.attach(next.clone())?;
                            (transport, stream) = (next, pair);
                        }
                    };
                    let outcome = tokio::select! {
                        outcome = active.channel.run(read, write, network) => outcome,
                        _ = active.cancel.cancelled() => Err(active.stop_reason()),
                    };
                    active.complete(outcome);
                };
                // The application owns the sink until writes and final save have
                // settled, even if the network ends during a storage operation.
                let work = application(purpose, FileFlow::Member(active.clone()), records);
                let _ = tokio::join!(work, drive);
            }
            Err(ready) => {
                let _ = stream.finish_open(ready).await;
            }
        }
    }

    fn reserve(
        &self,
        key: &Key,
        actual: ChannelOrigin,
        request: &ChannelRequest,
        purpose: Purpose,
        transport: &T,
        budget: Arc<ChannelBudget>,
    ) -> Result<Accept<T>, ChannelReady> {
        let mut channels = self.0.lock().unwrap();
        if let Some(attachment) = channels.get_mut(key) {
            if attachment.origin != request.origin || attachment.purpose != purpose {
                return Err(ChannelReady::Rejected);
            }
            if !request.resume
                || request.generation <= attachment.generation
                || attachment.active.block_replacement.load(Ordering::Acquire)
            {
                return Err(ChannelReady::Connected { attached: false });
            }
            let slot = attachment
                .replacements
                .clone()
                .try_reserve_owned()
                .map_err(|error| match error {
                    mpsc::error::TrySendError::Full(_) => {
                        ChannelReady::Connected { attached: false }
                    }
                    mpsc::error::TrySendError::Closed(_) => ChannelReady::Ended,
                })?;
            attachment.generation = request.generation;
            return Ok(Accept::Replace(slot));
        }
        if request.resume || actual != request.origin {
            return Err(ChannelReady::OpenOutcomeUnknown);
        }
        if channels.len() >= 16 {
            return Err(ChannelReady::Busy);
        }
        let (replacements, incoming) = mpsc::channel(1);
        let active = Active::new(transport.clone(), budget, request.id.clone(), purpose);
        channels.insert(
            key.clone(),
            Attachment {
                purpose,
                origin: actual,
                generation: request.generation,
                replacements,
                active: active.clone(),
            },
        );
        Ok(Accept::New(active, incoming))
    }
}

enum Accept<T> {
    Replace(mpsc::OwnedPermit<Incoming<T>>),
    New(Arc<Active<T>>, mpsc::Receiver<Incoming<T>>),
}
