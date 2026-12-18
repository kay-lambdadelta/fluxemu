use std::{
    collections::HashMap,
    error::Error,
    fmt::{self, Display},
    future::Future,
    pin::Pin,
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
};

use bytes::Bytes;
use futures::{Sink, SinkExt, Stream, TryStreamExt};
use rustc_hash::FxBuildHasher;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

pub const MAX_FRAME_LENGTH: usize = 32 * 1024 * 1024;
pub const MAX_HANDSHAKE_FRAME_LENGTH: usize = 64 * 1024;

#[derive(Debug, Error)]
#[error(transparent)]
pub struct TransportError(pub Box<dyn Error + Send + Sync>);

impl TransportError {
    pub fn new(error: impl Error + Send + Sync + 'static) -> Self {
        Self(Box::new(error))
    }
}

#[derive(Debug, Clone)]
pub struct FrameLimit(Arc<AtomicUsize>);

impl FrameLimit {
    pub fn new(limit: usize) -> Self {
        Self(Arc::new(AtomicUsize::new(limit)))
    }

    pub fn get(&self) -> usize {
        self.0.load(Ordering::Acquire)
    }

    pub fn set(&self, limit: usize) {
        self.0.store(limit, Ordering::Release);
    }
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum AddressError {
    #[error("Address is empty")]
    Empty,
    #[error("Address is missing a transport scheme")]
    MissingScheme,
    #[error("Unsupported transport scheme '{0}'")]
    UnsupportedScheme(String),
    #[error("Transport scheme '{0}' cannot listen for connections")]
    CannotListen(String),
    #[error("Invalid address: {0}")]
    Invalid(#[from] url::ParseError),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PeerAddress(Url);

impl PeerAddress {
    pub fn parse(input: &str) -> Result<Self, AddressError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(AddressError::Empty);
        }

        if !trimmed.contains("://") {
            return Err(AddressError::MissingScheme);
        }

        Ok(Self(Url::parse(trimmed)?))
    }

    pub fn scheme(&self) -> &str {
        self.0.scheme()
    }

    pub fn host_str(&self) -> Option<&str> {
        self.0.host_str()
    }

    pub fn port(&self) -> Option<u16> {
        self.0.port()
    }

    pub fn as_url(&self) -> &Url {
        &self.0
    }
}

impl From<Url> for PeerAddress {
    fn from(url: Url) -> Self {
        Self(url)
    }
}

impl FromStr for PeerAddress {
    type Err = AddressError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        Self::parse(input)
    }
}

impl Display for PeerAddress {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.0, formatter)
    }
}

pub trait ConnectionRead: Stream<Item = Result<Bytes, Self::Error>> + Send + 'static {
    type Error: Error + Send + Sync + 'static;
}

impl<E: Error + Send + Sync + 'static, T: Stream<Item = Result<Bytes, E>> + Send + 'static>
    ConnectionRead for T
{
    type Error = E;
}

pub trait ConnectionWrite:
    Sink<Bytes, Error = <Self as ConnectionWrite>::Error> + Send + 'static
{
    type Error: Error + Send + Sync + 'static;
}

impl<E: Error + Send + Sync + 'static, T: Sink<Bytes, Error = E> + Send + 'static> ConnectionWrite
    for T
{
    type Error = E;
}

pub trait Connection:
    ConnectionRead<Error = <Self as Connection>::Error>
    + ConnectionWrite<Error = <Self as Connection>::Error>
{
    type Error: Error + Send + Sync + 'static;
}

impl<E: Error + Send + Sync + 'static, T: ConnectionRead<Error = E> + ConnectionWrite<Error = E>>
    Connection for T
{
    type Error = E;
}

trait ErasedConnection:
    Stream<Item = Result<Bytes, TransportError>> + Sink<Bytes, Error = TransportError> + Send + 'static
{
}

impl<
    T: Stream<Item = Result<Bytes, TransportError>>
        + Sink<Bytes, Error = TransportError>
        + Send
        + 'static,
> ErasedConnection for T
{
}

pub struct BoxedConnection(Pin<Box<dyn ErasedConnection>>);

impl BoxedConnection {
    pub fn new<C: Connection>(connection: C) -> Self {
        Self(Box::pin(
            connection
                .map_err(TransportError::new)
                .sink_map_err(TransportError::new),
        ))
    }
}

impl Stream for BoxedConnection {
    type Item = Result<Bytes, TransportError>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.as_mut().poll_next(context)
    }
}

impl Sink<Bytes> for BoxedConnection {
    type Error = TransportError;

    fn poll_ready(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        self.0.as_mut().poll_ready(context)
    }

    fn start_send(mut self: Pin<&mut Self>, item: Bytes) -> Result<(), Self::Error> {
        self.0.as_mut().start_send(item)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        self.0.as_mut().poll_flush(context)
    }

    fn poll_close(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        self.0.as_mut().poll_close(context)
    }
}

pub trait Listener: Send + Sync + 'static {
    type Error: Error + Send + Sync + 'static;

    fn accept(
        &self,
        frame_limit: FrameLimit,
    ) -> impl Future<
        Output = Result<(impl Connection<Error = Self::Error>, PeerAddress), Self::Error>,
    > + Send;

    fn local_addresses(&self) -> Vec<PeerAddress>;
}

pub trait Transport: Send + Sync + 'static {
    type Error: Error + Send + Sync + 'static;
    type Listener: Listener<Error = Self::Error>;

    const NAME: &'static str;
    const SCHEMES: &'static [&'static str];
    const CAN_LISTEN: bool = true;
    const DEFAULT_BIND: &'static str;

    fn bind(
        &self,
        address: &PeerAddress,
    ) -> impl Future<Output = Result<Self::Listener, Self::Error>> + Send;

    fn connect(
        &self,
        peer: &PeerAddress,
        frame_limit: FrameLimit,
    ) -> impl Future<Output = Result<impl Connection<Error = Self::Error>, Self::Error>> + Send;
}

trait DynListener: Send + Sync + 'static {
    fn accept(
        &self,
        frame_limit: FrameLimit,
    ) -> BoxFuture<'_, Result<(BoxedConnection, PeerAddress), TransportError>>;

    fn local_addresses(&self) -> Vec<PeerAddress>;
}

struct ErasedListener<L>(L);

impl<L: Listener> DynListener for ErasedListener<L> {
    fn accept(
        &self,
        frame_limit: FrameLimit,
    ) -> BoxFuture<'_, Result<(BoxedConnection, PeerAddress), TransportError>> {
        Box::pin(async move {
            let (connection, peer) = self
                .0
                .accept(frame_limit)
                .await
                .map_err(TransportError::new)?;

            Ok((BoxedConnection::new(connection), peer))
        })
    }

    fn local_addresses(&self) -> Vec<PeerAddress> {
        self.0.local_addresses()
    }
}

pub struct BoxedListener(Arc<dyn DynListener>);

impl BoxedListener {
    pub fn new<L: Listener>(listener: L) -> Self {
        Self(Arc::new(ErasedListener(listener)))
    }

    pub async fn accept(
        &self,
        frame_limit: FrameLimit,
    ) -> Result<(BoxedConnection, PeerAddress), TransportError> {
        self.0.accept(frame_limit).await
    }

    pub fn local_addresses(&self) -> Vec<PeerAddress> {
        self.0.local_addresses()
    }
}

impl Clone for BoxedListener {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransportInfo {
    pub name: &'static str,
    pub schemes: &'static [&'static str],
    pub can_listen: bool,
    pub default_bind: &'static str,
}

trait DynTransport: Send + Sync + 'static {
    fn info(&self) -> TransportInfo;

    fn bind(&self, address: &PeerAddress) -> BoxFuture<'_, Result<BoxedListener, TransportError>>;

    fn connect(
        &self,
        peer: &PeerAddress,
        frame_limit: FrameLimit,
    ) -> BoxFuture<'_, Result<BoxedConnection, TransportError>>;
}

struct ErasedTransport<T>(T);

impl<T: Transport> DynTransport for ErasedTransport<T> {
    fn info(&self) -> TransportInfo {
        TransportInfo {
            name: T::NAME,
            schemes: T::SCHEMES,
            can_listen: T::CAN_LISTEN,
            default_bind: T::DEFAULT_BIND,
        }
    }

    fn bind(&self, address: &PeerAddress) -> BoxFuture<'_, Result<BoxedListener, TransportError>> {
        let address = address.clone();

        Box::pin(async move {
            let listener = self.0.bind(&address).await.map_err(TransportError::new)?;

            Ok(BoxedListener::new(listener))
        })
    }

    fn connect(
        &self,
        peer: &PeerAddress,
        frame_limit: FrameLimit,
    ) -> BoxFuture<'_, Result<BoxedConnection, TransportError>> {
        let peer = peer.clone();

        Box::pin(async move {
            let connection = self
                .0
                .connect(&peer, frame_limit)
                .await
                .map_err(TransportError::new)?;

            Ok(BoxedConnection::new(connection))
        })
    }
}

#[derive(Clone, Default)]
pub struct TransportRegistry {
    transports: Vec<Arc<dyn DynTransport>>,
    by_scheme: HashMap<&'static str, Arc<dyn DynTransport>, FxBuildHasher>,
}

impl TransportRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register<T: Transport>(&mut self, transport: T) -> &mut Self {
        let transport: Arc<dyn DynTransport> = Arc::new(ErasedTransport(transport));
        self.transports.push(transport.clone());

        for &scheme in T::SCHEMES {
            self.by_scheme.insert(scheme, transport.clone());
        }

        self
    }

    pub fn with<T: Transport>(mut self, transport: T) -> Self {
        self.register(transport);

        self
    }

    pub fn is_empty(&self) -> bool {
        self.transports.is_empty()
    }

    pub fn entries(&self) -> impl Iterator<Item = TransportInfo> + '_ {
        self.transports.iter().map(|transport| transport.info())
    }

    pub fn listenable(&self) -> impl Iterator<Item = TransportInfo> + '_ {
        self.entries().filter(|info| info.can_listen)
    }

    pub fn parse_address(&self, input: &str) -> Result<PeerAddress, AddressError> {
        let address = PeerAddress::parse(input)?;

        if !self.by_scheme.contains_key(address.scheme()) {
            return Err(AddressError::UnsupportedScheme(address.scheme().to_owned()));
        }

        Ok(address)
    }

    pub async fn bind(&self, address: &PeerAddress) -> Result<BoxedListener, TransportError> {
        let transport = self.by_scheme.get(address.scheme()).ok_or_else(|| {
            TransportError::new(AddressError::UnsupportedScheme(address.scheme().to_owned()))
        })?;

        if !transport.info().can_listen {
            return Err(TransportError::new(AddressError::CannotListen(
                address.scheme().to_owned(),
            )));
        }

        transport.bind(address).await
    }

    pub async fn connect(
        &self,
        peer: &PeerAddress,
        frame_limit: FrameLimit,
    ) -> Result<BoxedConnection, TransportError> {
        let transport = self.by_scheme.get(peer.scheme()).ok_or_else(|| {
            TransportError::new(AddressError::UnsupportedScheme(peer.scheme().to_owned()))
        })?;

        transport.connect(peer, frame_limit).await
    }
}
