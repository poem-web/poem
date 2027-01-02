//! Commonly used listeners.

#[cfg(feature = "acme-base")]
#[cfg_attr(docsrs, doc(cfg(feature = "acme-base")))]
pub mod acme;
mod combined;
#[cfg(feature = "native-tls")]
mod native_tls;
#[cfg(feature = "openssl-tls")]
mod openssl_tls;
#[cfg(feature = "rustls")]
mod rustls;
mod tcp;
#[cfg(any(feature = "rustls", feature = "native-tls", feature = "openssl-tls"))]
mod tls;
#[cfg(unix)]
mod unix;

use std::{
    convert::Infallible,
    io::Error,
    pin::Pin,
    task::{Context, Poll},
};

use futures_util::{Future, FutureExt, TryFutureExt, future::BoxFuture};
use http::{Extensions, uri::Scheme};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf, Result as IoResult};

#[cfg(feature = "acme-base")]
use self::acme::{AutoCert, AutoCertListener};
#[cfg(feature = "native-tls")]
pub use self::native_tls::{NativeTlsAcceptor, NativeTlsConfig, NativeTlsListener};
#[cfg(feature = "openssl-tls")]
pub use self::openssl_tls::{OpensslTlsAcceptor, OpensslTlsConfig, OpensslTlsListener};
#[cfg(feature = "rustls")]
pub use self::rustls::{RustlsAcceptor, RustlsCertificate, RustlsConfig, RustlsListener};
#[cfg(any(feature = "rustls", feature = "native-tls", feature = "openssl-tls"))]
pub use self::tls::IntoTlsConfigStream;
#[cfg(unix)]
pub use self::unix::{UnixAcceptor, UnixListener};
pub use self::{
    combined::{Combined, CombinedStream},
    tcp::{TcpAcceptor, TcpListener},
};
use crate::web::{LocalAddr, RemoteAddr};

/// An IO type for BoxAcceptor.
pub struct BoxIo {
    reader: Box<dyn AsyncRead + Send + Unpin + 'static>,
    writer: Box<dyn AsyncWrite + Send + Unpin + 'static>,
}

impl BoxIo {
    fn new(io: impl AsyncRead + AsyncWrite + Send + Unpin + 'static) -> Self {
        let (reader, writer) = tokio::io::split(io);
        Self {
            reader: Box::new(reader),
            writer: Box::new(writer),
        }
    }
}

impl AsyncRead for BoxIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<IoResult<()>> {
        let this = &mut *self;
        Pin::new(&mut this.reader).poll_read(cx, buf)
    }
}

impl AsyncWrite for BoxIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, Error>> {
        let this = &mut *self;
        Pin::new(&mut this.writer).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        let this = &mut *self;
        Pin::new(&mut this.writer).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        let this = &mut *self;
        Pin::new(&mut this.writer).poll_shutdown(cx)
    }
}

/// A `acceptor` that can be dynamically dispatched.
pub trait DynAcceptor: Send {
    /// Returns the local address that this listener is bound to.
    fn local_addr(&self) -> Vec<LocalAddr>;

    /// Accepts a new incoming connection from this listener.
    ///
    /// Accepting a connections happens in 2 stages:
    /// 1. `fn accept` will yield once a new TCP connection is established. When
    ///    established, it returns the remote peer’s address and a continuation future.
    /// 2. the continuation future finishes establishing a TLS connections in a per-connection task
    ///    and will return the corresponding IO stream.
    #[allow(
        clippy::type_complexity,
        reason = "undesirable to introduce type alias in public api"
    )]
    fn accept(
        &mut self,
    ) -> BoxFuture<
        '_,
        IoResult<(
            LocalAddr,
            RemoteAddr,
            BoxFuture<'static, IoResult<(BoxIo, Scheme, Extensions)>>,
        )>,
    >;
}

/// A [`Acceptor`] wrapper used to implement [`DynAcceptor`].
pub struct ToDynAcceptor<A>(pub A);

impl<A: Acceptor> DynAcceptor for ToDynAcceptor<A> {
    #[inline]
    fn local_addr(&self) -> Vec<LocalAddr> {
        self.0.local_addr()
    }

    #[inline]
    fn accept(
        &mut self,
    ) -> BoxFuture<
        '_,
        IoResult<(
            LocalAddr,
            RemoteAddr,
            BoxFuture<'static, IoResult<(BoxIo, Scheme, Extensions)>>,
        )>,
    > {
        async move {
            let (local_addr, remote_addr, establish) = self.0.accept().await?;
            let establish = async move {
                let (io, scheme, extensions) = establish.await?;
                let io = BoxIo::new(io);
                Ok((io, scheme, extensions))
            }
            .boxed();
            Ok((local_addr, remote_addr, establish))
        }
        .boxed()
    }
}

impl Acceptor for dyn DynAcceptor + '_ {
    type Io = BoxIo;
    type EstablishFut = BoxFuture<'static, IoResult<(BoxIo, Scheme, Extensions)>>;

    #[inline]
    fn local_addr(&self) -> Vec<LocalAddr> {
        DynAcceptor::local_addr(self)
    }

    #[inline]
    async fn accept(&mut self) -> IoResult<(LocalAddr, RemoteAddr, Self::EstablishFut)> {
        DynAcceptor::accept(self).await
    }
}

/// Represents a acceptor type.
pub trait Acceptor: Send {
    /// IO stream type.
    type Io: AsyncRead + AsyncWrite + Send + Unpin + 'static;
    /// A future that finishes establishing an accepted connection.
    type EstablishFut: Future<Output = IoResult<(Self::Io, Scheme, Extensions)>> + Send + 'static;

    /// Returns the local address that this listener is bound to.
    fn local_addr(&self) -> Vec<LocalAddr>;

    /// Accepts a new incoming connection from this listener.
    ///
    /// Accepting a connections happens in 2 stages:
    /// 1. `fn accept` will yield once a new TCP connection is established. When
    ///    established, it returns the remote peer’s address and a continuation future.
    /// 2. the continuation future ([`Self::EstablishFut`]) finishes establishing
    ///    a TLS connections in a per-connection task and will return the corresponding IO stream.
    fn accept(
        &mut self,
    ) -> impl Future<Output = IoResult<(LocalAddr, RemoteAddr, Self::EstablishFut)>> + Send;
}

/// An owned dynamically typed Acceptor for use in cases where you can’t
/// statically type your result or need to add some indirection.
pub type BoxAcceptor = Box<dyn DynAcceptor>;

/// Extension trait for [`Acceptor`].
pub trait AcceptorExt: Acceptor {
    /// Combine two acceptors.
    #[must_use]
    fn combine<T>(self, other: T) -> Combined<Self, T>
    where
        Self: Sized,
    {
        Combined::new(self, other)
    }

    /// Wrap the acceptor in a `Box`.
    fn boxed(self) -> BoxAcceptor
    where
        Self: Sized + 'static,
    {
        Box::new(ToDynAcceptor(self))
    }

    /// Consume this acceptor and return a new TLS acceptor with [`rustls`](https://crates.io/crates/rustls).
    #[cfg(feature = "rustls")]
    #[cfg_attr(docsrs, doc(cfg(feature = "rustls")))]
    fn rustls<S>(self, config_stream: S) -> RustlsAcceptor<Self, S>
    where
        Self: Sized,
        S: futures_util::Stream<Item = RustlsConfig> + Send + Unpin + 'static,
    {
        RustlsAcceptor::new(self, config_stream)
    }

    /// Consume this acceptor and return a new TLS acceptor with [`native-tls`](https://crates.io/crates/native-tls).
    #[cfg(feature = "native-tls")]
    #[cfg_attr(docsrs, doc(cfg(feature = "native-tls")))]
    fn native_tls<S>(self, config_stream: S) -> NativeTlsAcceptor<Self, S>
    where
        Self: Sized,
        S: futures_util::Stream<Item = NativeTlsConfig> + Send + Unpin + 'static,
    {
        NativeTlsAcceptor::new(self, config_stream)
    }

    /// Consume this acceptor and return a new TLS acceptor with [`openssl-tls`](https://crates.io/crates/openssl).
    #[cfg(feature = "openssl-tls")]
    #[cfg_attr(docsrs, doc(cfg(feature = "openssl-tls")))]
    fn openssl_tls<S>(self, config_stream: S) -> OpensslTlsAcceptor<Self, S>
    where
        Self: Sized,
        S: futures_util::Stream<Item = OpensslTlsConfig> + Send + Unpin + 'static,
    {
        OpensslTlsAcceptor::new(self, config_stream)
    }
}

impl<T: Acceptor> AcceptorExt for T {}

/// Represents a listener that can be listens for incoming connections.
pub trait Listener: Send {
    /// The acceptor type.
    type Acceptor: Acceptor;

    /// Create a acceptor instance.
    fn into_acceptor(self) -> impl Future<Output = IoResult<Self::Acceptor>> + Send;

    /// Combine two listeners.
    ///
    /// You can call this function multiple times to combine more listeners.
    ///
    /// # Example
    ///
    /// ```
    /// use poem::listener::{Listener, TcpListener};
    ///
    /// let listener = TcpListener::bind("0.0.0.0:80").combine(TcpListener::bind("0.0.0.0:81"));
    /// ```
    #[must_use]
    fn combine<T>(self, other: T) -> Combined<Self, T>
    where
        Self: Sized,
    {
        Combined::new(self, other)
    }

    /// Consume this listener and return a new TLS listener with [`rustls`](https://crates.io/crates/rustls).
    #[cfg(feature = "rustls")]
    #[cfg_attr(docsrs, doc(cfg(feature = "rustls")))]
    #[must_use]
    fn rustls<S: IntoTlsConfigStream<RustlsConfig>>(
        self,
        config_stream: S,
    ) -> RustlsListener<Self, S>
    where
        Self: Sized,
    {
        RustlsListener::new(self, config_stream)
    }

    /// Consume this listener and return a new TLS listener with [`native-tls`](https://crates.io/crates/native-tls).
    #[cfg(feature = "native-tls")]
    #[cfg_attr(docsrs, doc(cfg(feature = "native-tls")))]
    #[must_use]
    fn native_tls<S: IntoTlsConfigStream<NativeTlsConfig>>(
        self,
        config_stream: S,
    ) -> NativeTlsListener<Self, S>
    where
        Self: Sized,
    {
        NativeTlsListener::new(self, config_stream)
    }

    /// Consume this listener and return a new TLS listener with [`openssl-tls`](https://crates.io/crates/openssl).
    #[cfg(feature = "openssl-tls")]
    #[cfg_attr(docsrs, doc(cfg(feature = "openssl-tls")))]
    #[must_use]
    fn openssl_tls<S: IntoTlsConfigStream<OpensslTlsConfig>>(
        self,
        config_stream: S,
    ) -> OpensslTlsListener<Self, S>
    where
        Self: Sized,
    {
        OpensslTlsListener::new(self, config_stream)
    }

    /// Consume this listener and return a new ACME listener.
    ///
    /// # Example
    ///
    /// ```
    /// use poem::listener::{
    ///     Listener, TcpListener,
    ///     acme::{AutoCert, LETS_ENCRYPT_PRODUCTION},
    /// };
    ///
    /// let listener = TcpListener::bind("0.0.0.0:443").acme(
    ///     AutoCert::builder()
    ///         .directory_url(LETS_ENCRYPT_PRODUCTION)
    ///         .domain("poem.rs")
    ///         .build()
    ///         .unwrap(),
    /// );
    /// ```
    #[cfg(feature = "acme-base")]
    #[cfg_attr(docsrs, doc(cfg(feature = "acme-base")))]
    #[must_use]
    fn acme(self, auto_cert: AutoCert) -> AutoCertListener<Self>
    where
        Self: Sized,
    {
        AutoCertListener::new(self, auto_cert)
    }

    /// Wrap the listener in a `Box`.
    fn boxed(self) -> BoxListener
    where
        Self: Sized + 'static,
    {
        BoxListener::new(self)
    }
}

impl Listener for Infallible {
    type Acceptor = Infallible;

    async fn into_acceptor(self) -> IoResult<Self::Acceptor> {
        unreachable!()
    }
}

impl<T: Listener + Sized> Listener for Box<T> {
    type Acceptor = T::Acceptor;

    async fn into_acceptor(self) -> IoResult<Self::Acceptor> {
        (*self).into_acceptor().await
    }
}

impl<T: Acceptor + ?Sized> Acceptor for Box<T> {
    type Io = T::Io;
    type EstablishFut = T::EstablishFut;

    fn local_addr(&self) -> Vec<LocalAddr> {
        self.as_ref().local_addr()
    }

    async fn accept(&mut self) -> IoResult<(LocalAddr, RemoteAddr, Self::EstablishFut)> {
        self.as_mut().accept().await
    }
}

impl Acceptor for Infallible {
    type Io = BoxIo;
    type EstablishFut = std::future::Ready<IoResult<(Self::Io, Scheme, Extensions)>>;

    fn local_addr(&self) -> Vec<LocalAddr> {
        vec![]
    }

    async fn accept(&mut self) -> IoResult<(LocalAddr, RemoteAddr, Self::EstablishFut)> {
        unreachable!()
    }
}

/// An owned dynamically typed Listener for use in cases where you can’t
/// statically type your result or need to add some indirection.
pub struct BoxListener(BoxFuture<'static, IoResult<BoxAcceptor>>);

impl BoxListener {
    fn new<T: Listener + 'static>(listener: T) -> Self {
        BoxListener(listener.into_acceptor().map_ok(AcceptorExt::boxed).boxed())
    }
}

impl Listener for BoxListener {
    type Acceptor = BoxAcceptor;

    async fn into_acceptor(self) -> IoResult<Self::Acceptor> {
        self.0.await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn combined_listener() {
        let a = TcpListener::bind("127.0.0.1:0");
        let b = TcpListener::bind("127.0.0.1:0");
        let _ = a.combine(b);
    }

    #[tokio::test]
    async fn combined_acceptor() {
        let a = TcpListener::bind("127.0.0.1:0")
            .into_acceptor()
            .await
            .unwrap();

        let b = TcpListener::bind("127.0.0.1:0")
            .into_acceptor()
            .await
            .unwrap();

        let _ = a.combine(b);
    }
}
