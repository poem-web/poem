use std::{
    future::Future,
    io::{Error as IoError, Result as IoResult},
    pin::{Pin, pin},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use futures_util::{
    FutureExt,
    future::{BoxFuture, select},
};
use http::{Uri, uri::Scheme};
use hyper::{
    body::Incoming,
    rt::{Read, ReadBufCursor, Write},
};
use hyper_util::{
    client::legacy::{
        Client, Error as ClientError, ResponseFuture,
        connect::{CaptureConnection, Connect, Connected, Connection, capture_connection},
    },
    rt::TokioIo,
};
use rustls::{ClientConfig, RootCertStore};
use tokio::{net::TcpStream, runtime::Handle};
use tokio_rustls::{TlsConnector, client::TlsStream};
use tower_service::Service;

pub(crate) enum MaybeHttpsStream {
    TcpStream(TokioIo<TcpStream>),
    TlsStream {
        stream: Box<TokioIo<TlsStream<TcpStream>>>,
        is_http2: bool,
    },
}

impl Read for MaybeHttpsStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: ReadBufCursor<'_>,
    ) -> Poll<IoResult<()>> {
        match self.get_mut() {
            MaybeHttpsStream::TcpStream(stream) => Pin::new(stream).poll_read(cx, buf),
            MaybeHttpsStream::TlsStream { stream, .. } => Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl Write for MaybeHttpsStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, IoError>> {
        match self.get_mut() {
            MaybeHttpsStream::TcpStream(stream) => Pin::new(stream).poll_write(cx, buf),
            MaybeHttpsStream::TlsStream { stream, .. } => Pin::new(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), IoError>> {
        match self.get_mut() {
            MaybeHttpsStream::TcpStream(stream) => Pin::new(stream).poll_flush(cx),
            MaybeHttpsStream::TlsStream { stream, .. } => Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), IoError>> {
        match self.get_mut() {
            MaybeHttpsStream::TcpStream(stream) => Pin::new(stream).poll_shutdown(cx),
            MaybeHttpsStream::TlsStream { stream, .. } => Pin::new(stream).poll_shutdown(cx),
        }
    }
}

impl Connection for MaybeHttpsStream {
    fn connected(&self) -> Connected {
        match self {
            MaybeHttpsStream::TcpStream(_) => Connected::new(),
            MaybeHttpsStream::TlsStream { is_http2, .. } => {
                let mut connected = Connected::new();
                if *is_http2 {
                    connected = connected.negotiated_h2();
                }
                connected
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct HttpsConnector {
    tls_config: Option<ClientConfig>,
}

impl HttpsConnector {
    #[inline]
    pub(crate) fn new(tls_config: Option<ClientConfig>) -> Self {
        HttpsConnector { tls_config }
    }
}

impl Service<Uri> for HttpsConnector {
    type Response = MaybeHttpsStream;
    type Error = IoError;
    type Future = BoxFuture<'static, Result<MaybeHttpsStream, IoError>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        do_connect(uri, self.tls_config.clone()).boxed()
    }
}

/// How long opening a connection goes on without the call that started it, as
/// long as gRPC lets one take at least (`MIN_CONNECT_TIMEOUT` in
/// <https://github.com/grpc/grpc/blob/master/doc/connection-backoff.md>).
const MAX_CONNECT_TIME: Duration = Duration::from_secs(20);

tokio::task_local! {
    /// Set once the request being polled opens a connection.
    static CONNECTS: Arc<AtomicBool>;
}

/// Tells the request sent with [`send_request`] that it opens a connection.
#[derive(Clone)]
pub(crate) struct TrackedConnector<C>(pub(crate) C);

impl<C: Service<Uri>> Service<Uri> for TrackedConnector<C> {
    type Response = C::Response;
    type Error = C::Error;
    type Future = C::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let _ = CONNECTS.try_with(|connects| connects.store(true, Ordering::Relaxed));
        self.0.call(uri)
    }
}

/// Sends `request` with `client`, whose connector is a [`TrackedConnector`].
///
/// All the calls that need a connection wait for the first of them to open it,
/// and fail if that one is dropped, e.g. because its deadline has passed. So
/// this goes on in the background until the connection is open.
pub(crate) fn send_request<C, B>(
    client: &Client<TrackedConnector<C>, B>,
    mut request: hyper::Request<B>,
) -> SendRequest
where
    TrackedConnector<C>: Connect + Clone + Send + Sync + 'static,
    B: hyper::body::Body + Send + Unpin + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let connection = capture_connection(&mut request);
    SendRequest {
        response: Some(client.request(request)),
        connection,
        connects: Default::default(),
    }
}

pub(crate) struct SendRequest {
    /// `None` once it is ready.
    response: Option<ResponseFuture>,
    /// The connection `response` uses, once it has one.
    connection: CaptureConnection,
    connects: Arc<AtomicBool>,
}

impl Future for SendRequest {
    type Output = Result<hyper::Response<Incoming>, ClientError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = &mut *self;
        let response = this.response.as_mut().expect("polled after completion");
        let res = CONNECTS.sync_scope(this.connects.clone(), || response.poll_unpin(cx));
        if res.is_ready() {
            this.response = None;
        }
        res
    }
}

impl Drop for SendRequest {
    fn drop(&mut self) {
        let Some(response) = self.response.take() else {
            return;
        };
        if !self.connects.load(Ordering::Relaxed) || self.connection.connection_metadata().is_some()
        {
            return;
        }
        let mut connection = self.connection.clone();
        if let Ok(runtime) = Handle::try_current() {
            runtime.spawn(tokio::time::timeout(MAX_CONNECT_TIME, async move {
                // Ends as soon as the request has a connection, which resets
                // its stream.
                let connected = pin!(connection.wait_for_connection_metadata());
                select(response, connected).await;
            }));
        }
    }
}

fn default_tls_config() -> ClientConfig {
    let mut root_cert_store = RootCertStore::empty();
    root_cert_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    ClientConfig::builder()
        .with_root_certificates(root_cert_store)
        .with_no_client_auth()
}

async fn do_connect(
    uri: Uri,
    tls_config: Option<ClientConfig>,
) -> Result<MaybeHttpsStream, IoError> {
    let scheme = uri
        .scheme()
        .ok_or_else(|| IoError::other("missing scheme"))?
        .clone();
    let host = uri
        .host()
        .ok_or_else(|| IoError::other("missing host"))?
        .to_string();
    let port = uri
        .port_u16()
        .unwrap_or_else(|| if scheme == Scheme::HTTPS { 443 } else { 80 });

    if scheme == Scheme::HTTP {
        let stream = TcpStream::connect(format!("{host}:{port}")).await?;
        Ok(MaybeHttpsStream::TcpStream(TokioIo::new(stream)))
    } else if scheme == Scheme::HTTPS {
        let mut tls_config = tls_config.unwrap_or_else(default_tls_config);
        tls_config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let connector = TlsConnector::from(Arc::new(tls_config));
        let stream = TcpStream::connect(format!("{host}:{port}")).await?;
        let domain = host.try_into().map_err(IoError::other)?;
        let mut is_http2 = false;
        let stream = connector
            .connect_with(domain, stream, |conn| {
                is_http2 = conn.alpn_protocol() == Some(b"h2");
            })
            .await?;
        Ok(MaybeHttpsStream::TlsStream {
            stream: Box::new(TokioIo::new(stream)),
            is_http2,
        })
    } else {
        Err(IoError::other("invalid scheme"))
    }
}
