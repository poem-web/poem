use std::{io::Error as IoError, sync::Arc};

use bytes::Bytes;
use futures_util::StreamExt;
use http_body_util::BodyExt;
use hyper_util::{
    client::legacy::{Client, Error as ClientError},
    rt::TokioExecutor,
};
use poem::{
    Endpoint, EndpointExt, IntoEndpoint, Middleware, Request as HttpRequest,
    Response as HttpResponse,
    endpoint::{DynEndpoint, ToDynEndpoint},
    http::{
        Extensions, HeaderMap, HeaderValue, Method, StatusCode, Uri, Version,
        header::{self, InvalidHeaderValue},
        uri::InvalidUri,
    },
};
use rustls::ClientConfig as TlsClientConfig;

use crate::{
    Code, CompressionEncoding, Metadata, MethodType, Request, Response, Status, Streaming,
    codec::{Codec, check_grpc_content_type},
    compression::get_incoming_encodings,
    connector::HttpsConnector,
    encoding::{
        RequestError, call_guard, create_decode_response_body, create_encode_request_body,
        create_encode_unary_request_body, decode_single_response_message, discard_body,
    },
    transport_error::client_error,
};

pub(crate) type BoxBody = http_body_util::combinators::BoxBody<Bytes, IoError>;

/// A configuration for GRPC client
pub struct ClientConfig {
    uris: Vec<Uri>,
    origin: Option<Uri>,
    user_agent: Option<HeaderValue>,
    tls_config: Option<TlsClientConfig>,
    max_header_list_size: u32,
    max_concurrent_reset_streams: Option<usize>,
    max_local_error_reset_streams: Option<Option<usize>>,
}

impl ClientConfig {
    /// Create a `ClientConfig` builder
    pub fn builder() -> ClientConfigBuilder {
        ClientConfigBuilder {
            config: Ok(ClientConfig {
                uris: vec![],
                origin: None,
                user_agent: None,
                tls_config: None,
                max_header_list_size: 16384,
                max_concurrent_reset_streams: None,
                max_local_error_reset_streams: None,
            }),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ClientBuilderError {
    /// Invalid uri
    #[error("invalid uri: {0}")]
    InvalidUri(InvalidUri),

    /// Invalid origin
    #[error("invalid origin: {0}")]
    InvalidOrigin(InvalidUri),

    /// Invalid user-agent
    #[error("invalid user-agent: {0}")]
    InvalidUserAgent(InvalidHeaderValue),
}

/// A `ClientConfig` builder
pub struct ClientConfigBuilder {
    config: Result<ClientConfig, ClientBuilderError>,
}

impl ClientConfigBuilder {
    /// Add a uri as GRPC endpoint
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use poem_grpc::ClientConfig;
    /// let cfg = ClientConfig::builder()
    ///     .uri("http://server1:3000")
    ///     .uri("http://server2:3000")
    ///     .uri("http://server3:3000")
    ///     .build();
    /// ```
    pub fn uri(mut self, uri: impl TryInto<Uri, Error = InvalidUri>) -> Self {
        self.config = self.config.and_then(|mut config| {
            config
                .uris
                .push(uri.try_into().map_err(ClientBuilderError::InvalidUri)?);
            Ok(config)
        });
        self
    }

    /// Add some uris
    ///
    /// # Examples
    ///
    /// ```rust
    /// # use poem_grpc::ClientConfig;
    /// let cfg = ClientConfig::builder()
    ///     .uris([
    ///         "http://server1:3000",
    ///         "http://server2:3000",
    ///         "http://server3:3000",
    ///     ])
    ///     .build();
    /// ```
    pub fn uris<I, T>(self, uris: I) -> Self
    where
        I: IntoIterator<Item = T>,
        T: TryInto<Uri, Error = InvalidUri>,
    {
        uris.into_iter().fold(self, |acc, uri| acc.uri(uri))
    }

    /// Set `Origin` header for each requests.
    ///
    /// The header is the scheme and authority of `origin`, e.g.
    /// `http://example.com:8080`, without a path.
    pub fn origin(mut self, origin: impl TryInto<Uri, Error = InvalidUri>) -> Self {
        self.config = self.config.and_then(|mut config| {
            config.origin = Some(
                origin
                    .try_into()
                    .map_err(ClientBuilderError::InvalidOrigin)?,
            );
            Ok(config)
        });
        self
    }

    /// Set `User-Agent` header for each requests.
    pub fn user_agent(
        mut self,
        user_agent: impl TryInto<HeaderValue, Error = InvalidHeaderValue>,
    ) -> Self {
        self.config = self.config.and_then(|mut config| {
            config.user_agent = Some(
                user_agent
                    .try_into()
                    .map_err(ClientBuilderError::InvalidUserAgent)?,
            );
            Ok(config)
        });
        self
    }

    /// Set `TlsConfig` for `HTTPS` uri
    pub fn tls_config(mut self, tls_config: TlsClientConfig) -> Self {
        if let Ok(config) = &mut self.config {
            config.tls_config = Some(tls_config);
        }
        self
    }

    /// Sets the max size of received header frames.
    ///
    /// Default is `16384` bytes.
    pub fn http2_max_header_list_size(mut self, max: u32) -> Self {
        if let Ok(config) = &mut self.config {
            config.max_header_list_size = max;
        }
        self
    }

    /// Sets the maximum number of streams the client has reset that it
    /// remembers at once, to tell frames still in flight on them from protocol
    /// errors.
    ///
    /// A call cancelled before its end, e.g. by a timeout or by dropping its
    /// response stream, resets its stream. Frames the server sent before
    /// seeing the reset then arrive on a stream the client no longer
    /// remembers once more than this many are reset at once, and count
    /// toward [`http2_max_local_error_reset_streams`](Self::http2_max_local_error_reset_streams).
    /// Raise it when many calls on one client are cancelled at once.
    ///
    /// Default is the `h2` crate's, currently `8192`.
    pub fn http2_max_concurrent_reset_streams(mut self, max: usize) -> Self {
        if let Ok(config) = &mut self.config {
            config.max_concurrent_reset_streams = Some(max);
        }
        self
    }

    /// Sets the maximum number of streams the client resets because of the
    /// server's protocol errors before closing the connection with `GOAWAY`,
    /// failing every call in flight on it. `None` removes the limit.
    ///
    /// Default is the `h2` crate's, currently `1024`.
    pub fn http2_max_local_error_reset_streams(mut self, max: Option<usize>) -> Self {
        if let Ok(config) = &mut self.config {
            config.max_local_error_reset_streams = Some(max);
        }
        self
    }

    /// Consumes this builder and returns the `ClientConfig`
    pub fn build(self) -> Result<ClientConfig, ClientBuilderError> {
        self.config
    }
}

#[doc(hidden)]
#[derive(Clone)]
pub struct GrpcClient {
    ep: Arc<dyn DynEndpoint<Output = HttpResponse> + 'static>,
    send_compressed: Option<CompressionEncoding>,
    accept_compressed: Arc<[CompressionEncoding]>,
}

impl GrpcClient {
    #[inline]
    pub fn new(config: ClientConfig) -> Self {
        Self {
            ep: create_client_endpoint(config),
            send_compressed: None,
            accept_compressed: Arc::new([]),
        }
    }

    pub fn from_endpoint<T>(ep: T) -> Self
    where
        T: IntoEndpoint,
        T::Endpoint: 'static,
        <T::Endpoint as Endpoint>::Output: 'static,
    {
        // Extensions do not cross a real network boundary, so do not leak the
        // client's `MethodType` into an in-process server either. Client
        // middlewares wrap this endpoint and still see it.
        let ep = ep.into_endpoint().before(|mut req: HttpRequest| {
            let _ = req.extensions_mut().remove::<MethodType>();
            std::future::ready(Ok(req))
        });
        Self {
            ep: Arc::new(ToDynEndpoint(ep.map_to_response())),
            send_compressed: None,
            accept_compressed: Arc::new([]),
        }
    }

    pub fn set_send_compressed(&mut self, encoding: CompressionEncoding) {
        self.send_compressed = Some(encoding);
    }

    pub fn set_accept_compressed(&mut self, encodings: impl Into<Arc<[CompressionEncoding]>>) {
        self.accept_compressed = encodings.into();
    }

    pub fn with<M>(mut self, middleware: M) -> Self
    where
        M: Middleware<Arc<dyn DynEndpoint<Output = HttpResponse> + 'static>>,
        M::Output: 'static,
    {
        self.ep = Arc::new(ToDynEndpoint(
            middleware.transform(self.ep).map_to_response(),
        ));
        self
    }

    pub async fn unary<T: Codec>(
        &self,
        path: &str,
        mut codec: T,
        request: Request<T::Encode>,
    ) -> Result<Response<T::Decode>, Status> {
        let Request {
            metadata,
            message,
            extensions,
        } = request;
        let mut http_request = create_http_request::<T>(
            path,
            MethodType::Unary,
            metadata,
            extensions,
            self.send_compressed,
        );
        http_request.set_body(
            create_encode_unary_request_body(codec.encoder(), message, self.send_compressed)
                .await?,
        );

        let mut resp = self.ep.call(http_request).await.map_err(call_error)?;

        let incoming_encoding = check_response(&codec, &mut resp, &self.accept_compressed).await?;
        let body = resp.take_body();
        let message = decode_single_response_message(
            codec.decoder(),
            resp.headers(),
            body,
            incoming_encoding,
        )
        .await?;
        Ok(Response {
            metadata: Metadata {
                headers: std::mem::take(resp.headers_mut()),
            },
            message,
        })
    }

    pub async fn client_streaming<T: Codec>(
        &self,
        path: &str,
        mut codec: T,
        request: Request<Streaming<T::Encode>>,
    ) -> Result<Response<T::Decode>, Status> {
        let Request {
            metadata,
            message,
            extensions,
        } = request;
        let mut http_request = create_http_request::<T>(
            path,
            MethodType::ClientStreaming,
            metadata,
            extensions,
            self.send_compressed,
        );
        let request_error = RequestError::default();
        let (_guard, call_end) = call_guard();
        http_request.set_body(create_encode_request_body(
            codec.encoder(),
            message,
            self.send_compressed,
            request_error.clone(),
            call_end,
        ));

        let res = async {
            let mut resp = self.ep.call(http_request).await.map_err(call_error)?;

            let incoming_encoding =
                check_response(&codec, &mut resp, &self.accept_compressed).await?;
            let body = resp.take_body();
            let message = decode_single_response_message(
                codec.decoder(),
                resp.headers(),
                body,
                incoming_encoding,
            )
            .await?;
            Ok(Response {
                metadata: Metadata {
                    headers: std::mem::take(resp.headers_mut()),
                },
                message,
            })
        }
        .await;
        // The call fails because the request was cut short, not for the error
        // that caused on the way back.
        res.map_err(|status| request_error.get().unwrap_or(status))
    }

    pub async fn server_streaming<T: Codec>(
        &self,
        path: &str,
        mut codec: T,
        request: Request<T::Encode>,
    ) -> Result<Response<Streaming<T::Decode>>, Status> {
        let Request {
            metadata,
            message,
            extensions,
        } = request;
        let mut http_request = create_http_request::<T>(
            path,
            MethodType::ServerStreaming,
            metadata,
            extensions,
            self.send_compressed,
        );
        http_request.set_body(
            create_encode_unary_request_body(codec.encoder(), message, self.send_compressed)
                .await?,
        );

        let mut resp = self.ep.call(http_request).await.map_err(call_error)?;

        let incoming_encoding = check_response(&codec, &mut resp, &self.accept_compressed).await?;
        let body = resp.take_body();
        let stream =
            create_decode_response_body(codec.decoder(), resp.headers(), body, incoming_encoding)?;

        Ok(Response {
            metadata: Metadata {
                headers: std::mem::take(resp.headers_mut()),
            },
            message: stream,
        })
    }

    pub async fn bidirectional_streaming<T: Codec>(
        &self,
        path: &str,
        mut codec: T,
        request: Request<Streaming<T::Encode>>,
    ) -> Result<Response<Streaming<T::Decode>>, Status> {
        let Request {
            metadata,
            message,
            extensions,
        } = request;
        let mut http_request = create_http_request::<T>(
            path,
            MethodType::BidirectionalStreaming,
            metadata,
            extensions,
            self.send_compressed,
        );
        let request_error = RequestError::default();
        let (guard, call_end) = call_guard();
        http_request.set_body(create_encode_request_body(
            codec.encoder(),
            message,
            self.send_compressed,
            request_error.clone(),
            call_end,
        ));

        let res = async {
            let mut resp = self.ep.call(http_request).await.map_err(call_error)?;

            let incoming_encoding =
                check_response(&codec, &mut resp, &self.accept_compressed).await?;
            let body = resp.take_body();
            let stream = create_decode_response_body(
                codec.decoder(),
                resp.headers(),
                body,
                incoming_encoding,
            )?;

            Ok(Response {
                metadata: Metadata {
                    headers: std::mem::take(resp.headers_mut()),
                },
                message: stream,
            })
        }
        .await;
        // The call fails because the request was cut short, not for the error
        // that caused on the way back, also while reading the responses.
        match res {
            Ok(Response {
                metadata,
                mut message,
            }) => Ok(Response {
                metadata,
                message: Streaming::new(async_stream::stream! {
                    let mut failed = None;
                    while let Some(res) = message.next().await {
                        match res {
                            Ok(message) => yield Ok(message),
                            Err(status) => {
                                failed = Some(request_error.get().unwrap_or(status));
                                break;
                            }
                        }
                    }
                    // Here, since the caller may keep the stream.
                    drop(message);
                    drop(guard);
                    if let Some(status) = failed {
                        yield Err(status);
                    }
                }),
            }),
            Err(status) => Err(request_error.get().unwrap_or(status)),
        }
    }
}

/// Rejects a response that is not a gRPC response the client can decode, and
/// returns its message encoding otherwise. A rejected body is discarded first,
/// since dropping it unread resets the stream.
fn check_response<'a, T: Codec>(
    codec: &T,
    resp: &'a mut HttpResponse,
    accept_compressed: &[CompressionEncoding],
) -> impl Future<Output = Result<Option<CompressionEncoding>, Status>> + use<'a, T> {
    // Not in the future, which would need `T: Sync`.
    let res = check_response_headers(codec, resp.status(), resp.headers())
        .and_then(|()| get_incoming_encodings(resp.headers(), accept_compressed));
    async move {
        if res.is_err() {
            discard_body(resp.take_body()).await;
        }
        res
    }
}

/// Rejects a response that is not a gRPC one: its HTTP status is not 200, or
/// its content type is another one, as that of a proxy's login page.
fn check_response_headers<T: Codec>(
    codec: &T,
    status: StatusCode,
    headers: &HeaderMap,
) -> Result<(), Status> {
    let message = if status != StatusCode::OK {
        format!("invalid http status code: {}", status.as_u16())
    } else {
        match check_grpc_content_type(codec, headers) {
            Ok(()) => return Ok(()),
            Err(message) => message,
        }
    };
    // The HTTP status only stands for the call's status without a
    // `grpc-status`.
    match Status::from_headers(headers)? {
        Some(status) if !status.is_ok() => Err(status),
        _ => Err(Status::new(code_from_http_status(status)).with_message(message)),
    }
}

/// The status of a call whose endpoint failed: the one the gRPC spec gives an
/// HTTP/2 error, `Unavailable` if the server couldn't be reached otherwise,
/// since the call can be retried.
///
/// The errors of an in-process server or a middleware get the code their
/// response would, except the 500 that any error has by default: `Internal`.
fn call_error(err: poem::Error) -> Status {
    if let Some(status) = err
        .downcast_ref::<ClientError>()
        .and_then(|err| client_error(err))
    {
        return status;
    }
    let code = match err.status() {
        StatusCode::INTERNAL_SERVER_ERROR => Code::Internal,
        status => code_from_http_status(status),
    };
    Status::new(code).with_message(err)
}

/// The code of a response with this HTTP status and no `grpc-status`, as
/// specified in
/// <https://github.com/grpc/grpc/blob/master/doc/http-grpc-status-mapping.md>.
///
/// A 200 response that isn't a gRPC one is `Unknown` like the statuses the
/// spec doesn't list, as in grpc-go.
fn code_from_http_status(status: StatusCode) -> Code {
    match status {
        StatusCode::BAD_REQUEST => Code::Internal,
        StatusCode::UNAUTHORIZED => Code::Unauthenticated,
        StatusCode::FORBIDDEN => Code::PermissionDenied,
        StatusCode::NOT_FOUND => Code::Unimplemented,
        StatusCode::TOO_MANY_REQUESTS
        | StatusCode::BAD_GATEWAY
        | StatusCode::SERVICE_UNAVAILABLE
        | StatusCode::GATEWAY_TIMEOUT => Code::Unavailable,
        _ => Code::Unknown,
    }
}

fn create_http_request<T: Codec>(
    path: &str,
    method_type: MethodType,
    metadata: Metadata,
    extensions: Extensions,
    send_compressed: Option<CompressionEncoding>,
) -> HttpRequest {
    let mut http_request = HttpRequest::builder()
        .uri_str(path)
        .method(Method::POST)
        .version(Version::HTTP_2)
        .finish();
    *http_request.headers_mut() = metadata.headers;
    // Metadata forwarded from an incoming request may carry its length, which
    // doesn't match this body.
    http_request.headers_mut().remove(header::CONTENT_LENGTH);
    *http_request.extensions_mut() = extensions;
    http_request.extensions_mut().insert(method_type);
    http_request
        .headers_mut()
        .insert("content-type", T::CONTENT_TYPES[0].parse().unwrap());
    http_request
        .headers_mut()
        .insert(header::TE, "trailers".parse().unwrap());
    if let Some(send_compressed) = send_compressed {
        http_request.headers_mut().insert(
            "grpc-encoding",
            HeaderValue::from_str(send_compressed.as_str()).expect("BUG: invalid encoding"),
        );
    }
    http_request
}

fn make_uri(base_uri: &Uri, path: &Uri) -> Uri {
    let path = path.path_and_query().unwrap().path();
    let mut parts = base_uri.clone().into_parts();
    match parts.path_and_query {
        Some(path_and_query) => {
            let mut new_path = format!("{}{}", path_and_query.path().trim_end_matches('/'), path);
            if let Some(query) = path_and_query.query() {
                new_path.push('?');
                new_path.push_str(query);
            }
            parts.path_and_query = Some(new_path.parse().unwrap());
        }
        None => {
            parts.path_and_query = Some(path.parse().unwrap());
        }
    }
    Uri::from_parts(parts).unwrap()
}

/// The `Origin` header for `uri`: its scheme and authority, since an origin has
/// no path and `Uri`'s `Display` adds a `/` for the empty one.
fn origin_header(uri: &Uri) -> Option<HeaderValue> {
    let value = match (uri.scheme(), uri.authority()) {
        (Some(scheme), Some(authority)) => format!("{scheme}://{authority}"),
        _ => uri.to_string(),
    };
    HeaderValue::from_maybe_shared(value).ok()
}

fn create_client_endpoint(
    config: ClientConfig,
) -> Arc<dyn DynEndpoint<Output = HttpResponse> + 'static> {
    let mut config = config;
    let mut builder = Client::builder(TokioExecutor::new());
    builder
        .http2_only(true)
        .http2_max_header_list_size(config.max_header_list_size);
    if let Some(max) = config.max_concurrent_reset_streams {
        builder.http2_max_concurrent_reset_streams(max);
    }
    if let Some(max) = config.max_local_error_reset_streams {
        builder.http2_max_local_error_reset_streams(max);
    }
    let cli = builder.build(HttpsConnector::new(config.tls_config.take()));

    let origin = config.origin.as_ref().and_then(origin_header);
    let config = Arc::new(config);

    Arc::new(ToDynEndpoint(poem::endpoint::make(move |request| {
        let config = config.clone();
        let origin = origin.clone();
        let cli = cli.clone();
        async move {
            let mut request: hyper::Request<BoxBody> = request.into();

            if config.uris.is_empty() {
                return Err(poem::Error::from_string(
                    "uris is empty",
                    StatusCode::INTERNAL_SERVER_ERROR,
                ));
            }

            let base_uri = if config.uris.len() == 1 {
                &config.uris[0]
            } else {
                &config.uris[fastrand::usize(0..config.uris.len())]
            };
            *request.uri_mut() = make_uri(base_uri, request.uri());

            if let Some(origin) = origin {
                request.headers_mut().insert(header::ORIGIN, origin);
            }

            if let Some(user_agent) = &config.user_agent {
                request
                    .headers_mut()
                    .insert(header::USER_AGENT, user_agent.clone());
            }

            // Failing to send the request or to read its response: the server
            // can't be reached, or the connection broke.
            let resp = cli
                .request(request)
                .await
                .map_err(|err| poem::Error::new(err, StatusCode::SERVICE_UNAVAILABLE))?;
            let (parts, body) = resp.into_parts();

            Ok::<_, poem::Error>(HttpResponse::from(hyper::Response::from_parts(
                parts,
                body.map_err(IoError::other),
            )))
        }
    })))
}

#[cfg(test)]
mod tests {
    use std::{
        sync::atomic::{AtomicBool, Ordering},
        time::Duration,
    };

    use bytes::{BufMut, BytesMut};
    use http_body_util::StreamBody;
    use hyper::body::{Body as _, Frame};
    use poem::{
        Body, Server,
        listener::{Acceptor, Listener, TcpListener},
    };
    use prost::Message;

    use super::*;
    use crate::codec::ProstCodec;

    #[derive(Clone, PartialEq, Message)]
    struct TestMsg {
        #[prost(int32, tag = 1)]
        value: i32,
    }

    fn data_frame(value: i32) -> Bytes {
        let msg = TestMsg { value }.encode_to_vec();
        let mut buf = BytesMut::new();
        buf.put_u8(0);
        buf.put_u32(msg.len() as u32);
        buf.extend(msg);
        buf.freeze()
    }

    fn grpc_response(data: Vec<Bytes>, status: &'static str, ended: Arc<AtomicBool>) -> Body {
        let mut trailers = HeaderMap::new();
        trailers.insert("grpc-status", HeaderValue::from_static(status));
        trailers.insert("grpc-message", HeaderValue::from_static("from trailers"));
        let frames = futures_util::stream::iter(data)
            .map(|data| Ok::<_, IoError>(Frame::data(data)))
            .chain(futures_util::stream::once(async move {
                ended.store(true, Ordering::SeqCst);
                Ok(Frame::trailers(trailers))
            }));
        BodyExt::boxed(StreamBody::new(frames)).into()
    }

    /// A client whose server responds with `data`, then trailers with
    /// `grpc-status: status`, and a flag set once the trailers are read.
    fn client(data: Vec<Bytes>, status: &'static str) -> (GrpcClient, Arc<AtomicBool>) {
        let ended = Arc::new(AtomicBool::new(false));
        let cli = GrpcClient::from_endpoint(poem::endpoint::make({
            let ended = ended.clone();
            move |_req| {
                let body = grpc_response(data.clone(), status, ended.clone());
                async move {
                    HttpResponse::builder()
                        .content_type("application/grpc")
                        .body(body)
                }
            }
        }));
        (cli, ended)
    }

    async fn unary(cli: &GrpcClient) -> Result<i32, Status> {
        cli.unary(
            "/test.Test/Unary",
            ProstCodec::<TestMsg, TestMsg>::default(),
            Request::new(TestMsg { value: 1 }),
        )
        .await
        .map(|resp| resp.into_inner().value)
    }

    async fn client_streaming(cli: &GrpcClient) -> Result<i32, Status> {
        cli.client_streaming(
            "/test.Test/ClientStreaming",
            ProstCodec::<TestMsg, TestMsg>::default(),
            Request::new_streaming(futures_util::stream::iter(vec![Ok(TestMsg { value: 1 })])),
        )
        .await
        .map(|resp| resp.into_inner().value)
    }

    /// Runs a unary and a client-streaming call against a server responding
    /// with `data` and `status`, and checks that both read the trailers.
    async fn single_response_calls(
        data: Vec<Bytes>,
        status: &'static str,
    ) -> [Result<i32, Status>; 2] {
        let (cli, ended) = client(data.clone(), status);
        let unary = unary(&cli).await;
        assert!(
            ended.load(Ordering::SeqCst),
            "unary didn't read the trailers"
        );
        let (cli, ended) = client(data, status);
        let client_streaming = client_streaming(&cli).await;
        assert!(
            ended.load(Ordering::SeqCst),
            "client streaming didn't read the trailers"
        );
        [unary, client_streaming]
    }

    fn assert_status(res: Result<i32, Status>, code: Code, message: &str) {
        let status = res.unwrap_err();
        assert_eq!(status.code(), code);
        assert_eq!(status.message(), Some(message));
    }

    fn assert_internal(res: Result<i32, Status>, message: &str) {
        assert_status(res, Code::Internal, message);
    }

    #[tokio::test]
    async fn single_response_message() {
        for res in single_response_calls(vec![data_frame(7)], "0").await {
            assert_eq!(res.unwrap(), 7);
        }
    }

    /// The status in the trailers after the message is not ignored.
    #[tokio::test]
    async fn status_from_trailers() {
        for res in single_response_calls(vec![data_frame(7)], "13").await {
            assert_internal(res, "from trailers");
        }
    }

    #[tokio::test]
    async fn too_many_response_messages() {
        let both = [data_frame(7), data_frame(8)].concat().into();
        for data in [vec![data_frame(7), data_frame(8)], vec![both]] {
            for res in single_response_calls(data, "0").await {
                assert_internal(res, "expected only one response message");
            }
        }
    }

    /// A non-OK status in the trailers takes precedence over a local error.
    #[tokio::test]
    async fn trailers_status_over_local_error() {
        let data = vec![data_frame(7), data_frame(8)];
        for res in single_response_calls(data, "13").await {
            assert_internal(res, "from trailers");
        }
    }

    #[tokio::test]
    async fn undecodable_response_message() {
        let data = vec![Bytes::from_static(&[0, 0, 0, 0, 2, 0xff, 0xff])];
        for res in single_response_calls(data, "0").await {
            assert_eq!(res.unwrap_err().code(), Code::Internal);
        }
    }

    /// A response the client can't decode is read to its end before failing.
    #[tokio::test]
    async fn rejected_response_is_read() {
        for (status, encoding) in [(StatusCode::NOT_FOUND, None), (StatusCode::OK, Some("br"))] {
            let ended = Arc::new(AtomicBool::new(false));
            let cli = GrpcClient::from_endpoint(poem::endpoint::make({
                let ended = ended.clone();
                move |_req| {
                    let body = grpc_response(vec![data_frame(7)], "0", ended.clone());
                    async move {
                        let mut resp = HttpResponse::builder()
                            .status(status)
                            .content_type("application/grpc");
                        if let Some(encoding) = encoding {
                            resp = resp.header("grpc-encoding", encoding);
                        }
                        resp.body(body)
                    }
                }
            }));
            assert!(unary(&cli).await.is_err());
            assert!(ended.load(Ordering::SeqCst));
        }
    }

    /// A client whose server responds with `status`, `headers` and `body`.
    fn mock(
        status: StatusCode,
        headers: &'static [(&'static str, &'static str)],
        body: impl Fn() -> Body + Send + Sync + 'static,
    ) -> GrpcClient {
        let body = Arc::new(body);
        GrpcClient::from_endpoint(poem::endpoint::make(move |_req| {
            let body = body();
            async move {
                let mut resp = HttpResponse::builder()
                    .status(status)
                    .content_type("application/grpc");
                for (name, value) in headers {
                    resp = resp.header(*name, *value);
                }
                resp.body(body)
            }
        }))
    }

    /// An endless body of response messages, yielding between them so a test
    /// timeout can fire.
    fn endless_body() -> Body {
        let frames = futures_util::stream::unfold((), |()| async {
            tokio::task::yield_now().await;
            Some((Ok::<_, IoError>(Frame::data(data_frame(7))), ()))
        });
        BodyExt::boxed(StreamBody::new(frames)).into()
    }

    async fn single_response_results(cli: &GrpcClient) -> [Result<i32, Status>; 2] {
        [unary(cli).await, client_streaming(cli).await]
    }

    /// The status of a trailers-only response, i.e. in the headers.
    #[tokio::test]
    async fn trailers_only_response() {
        let cli = mock(
            StatusCode::OK,
            &[("grpc-status", "5"), ("grpc-message", "from headers")],
            Body::empty,
        );
        for res in single_response_results(&cli).await {
            let status = res.unwrap_err();
            assert_eq!(status.code(), Code::NotFound);
            assert_eq!(status.message(), Some("from headers"));
        }

        let cli = mock(StatusCode::OK, &[("grpc-status", "0")], Body::empty);
        for res in single_response_results(&cli).await {
            assert_internal(res, "missing response message");
        }
    }

    /// An invalid or missing `grpc-status` is `Unknown`.
    #[tokio::test]
    async fn invalid_grpc_status() {
        for res in single_response_calls(vec![data_frame(7)], "ok").await {
            assert_status(res, Code::Unknown, "invalid grpc-status");
        }

        let cli = mock(StatusCode::OK, &[], || {
            let frames = futures_util::stream::iter([
                Ok::<_, IoError>(Frame::data(data_frame(7))),
                Ok(Frame::trailers(HeaderMap::new())),
            ]);
            BodyExt::boxed(StreamBody::new(frames)).into()
        });
        for res in single_response_results(&cli).await {
            assert_status(res, Code::Unknown, "missing grpc-status");
        }
    }

    #[tokio::test]
    async fn missing_trailers() {
        let cli = mock(StatusCode::OK, &[], || Body::from_bytes(data_frame(7)));
        for res in single_response_results(&cli).await {
            assert_internal(res, "missing trailers");
        }
    }

    #[tokio::test]
    async fn missing_response_message() {
        for res in single_response_calls(vec![], "0").await {
            assert_internal(res, "missing response message");
        }
        let partial = data_frame(7).slice(..6);
        for res in single_response_calls(vec![partial], "0").await {
            assert_eq!(res.unwrap_err().code(), Code::Internal);
        }
    }

    #[tokio::test]
    async fn message_split_across_frames() {
        let msg = data_frame(7);
        let data = vec![msg.slice(..3), msg.slice(3..6), msg.slice(6..)];
        for res in single_response_calls(data, "0").await {
            assert_eq!(res.unwrap(), 7);
        }
    }

    #[tokio::test]
    async fn unsupported_compressed_flag() {
        let data = vec![Bytes::from_static(&[2, 0, 0, 0, 0])];
        for res in single_response_calls(data, "0").await {
            assert_eq!(res.unwrap_err().code(), Code::Unimplemented);
        }
    }

    /// Reading past an error stops after a limit, so an endless response
    /// can't block the call.
    #[tokio::test]
    async fn endless_response_after_error() {
        let timeout = std::time::Duration::from_secs(10);
        let cli = mock(StatusCode::OK, &[], endless_body);
        for res in tokio::time::timeout(timeout, single_response_results(&cli))
            .await
            .unwrap()
        {
            assert_internal(res, "expected only one response message");
        }

        let cli = mock(StatusCode::NOT_FOUND, &[], endless_body);
        for res in tokio::time::timeout(timeout, single_response_results(&cli))
            .await
            .unwrap()
        {
            let status = res.unwrap_err();
            assert_eq!(status.code(), Code::Unimplemented);
            assert_eq!(status.message(), Some("invalid http status code: 404"));
        }
    }

    /// A non-200 response maps to the code the gRPC spec gives its HTTP
    /// status, unless it has a `grpc-status`.
    #[tokio::test]
    async fn http_status_codes() {
        for (status, code) in [
            (StatusCode::BAD_REQUEST, Code::Internal),
            (StatusCode::UNAUTHORIZED, Code::Unauthenticated),
            (StatusCode::FORBIDDEN, Code::PermissionDenied),
            (StatusCode::NOT_FOUND, Code::Unimplemented),
            (StatusCode::TOO_MANY_REQUESTS, Code::Unavailable),
            (StatusCode::BAD_GATEWAY, Code::Unavailable),
            (StatusCode::SERVICE_UNAVAILABLE, Code::Unavailable),
            (StatusCode::GATEWAY_TIMEOUT, Code::Unavailable),
            (StatusCode::INTERNAL_SERVER_ERROR, Code::Unknown),
        ] {
            let cli = mock(status, &[], Body::empty);
            for res in single_response_results(&cli).await {
                assert_eq!(res.unwrap_err().code(), code, "{status}");
            }
        }

        // A `grpc-status` takes precedence over the HTTP status.
        let cli = mock(
            StatusCode::SERVICE_UNAVAILABLE,
            &[("grpc-status", "8"), ("grpc-message", "from headers")],
            Body::empty,
        );
        for res in single_response_results(&cli).await {
            assert_status(res, Code::ResourceExhausted, "from headers");
        }
    }

    /// A body whose stream stays open after `data`.
    fn stalled_body(data: Vec<Bytes>) -> Body {
        let frames = futures_util::stream::iter(data)
            .map(|data| Ok::<_, IoError>(Frame::data(data)))
            .chain(futures_util::stream::pending());
        BodyExt::boxed(StreamBody::new(frames)).into()
    }

    /// A client whose server responds `200 OK` with `content_type` and `body`.
    fn content_type_mock(
        content_type: Option<&'static str>,
        body: impl Fn() -> Body + Send + Sync + 'static,
    ) -> GrpcClient {
        let body = Arc::new(body);
        GrpcClient::from_endpoint(poem::endpoint::make(move |_req| {
            let body = body();
            async move {
                let resp = HttpResponse::builder();
                match content_type {
                    Some(content_type) => resp.content_type(content_type),
                    None => resp,
                }
                .body(body)
            }
        }))
    }

    /// A 200 response that isn't gRPC, such as a proxy's login page, is not
    /// read as one.
    #[tokio::test]
    async fn not_a_grpc_response() {
        for (content_type, message) in [
            (Some("text/html"), "invalid content-type: text/html"),
            (
                Some("application/json"),
                "invalid content-type: application/json",
            ),
            (
                Some("application/grpcfoo"),
                "invalid content-type: application/grpcfoo",
            ),
            (
                Some("application/grpc-web"),
                "invalid content-type: application/grpc-web",
            ),
            (None, "missing content-type"),
        ] {
            for body in ["<html>", "\0\0\0\0\0"] {
                let cli = content_type_mock(content_type, move || Body::from_string(body.into()));
                for res in single_response_results(&cli).await {
                    assert_status(res, Code::Unknown, message);
                }
            }
        }

        // A status is still the call's.
        let cli = GrpcClient::from_endpoint(poem::endpoint::make_sync(|_| {
            HttpResponse::builder()
                .content_type("text/plain")
                .header("grpc-status", "7")
                .header("grpc-message", "denied")
                .finish()
        }));
        for res in single_response_results(&cli).await {
            assert_status(res, Code::PermissionDenied, "denied");
        }
    }

    #[tokio::test]
    async fn grpc_content_types() {
        for content_type in [
            "application/grpc",
            "application/grpc+proto",
            "application/grpc+foo",
            "application/grpc;charset=utf-8",
            "application/grpc ; charset=utf-8",
            "Application/gRPC",
        ] {
            let cli = content_type_mock(Some(content_type), || {
                grpc_response(vec![data_frame(7)], "0", Default::default())
            });
            for res in single_response_results(&cli).await {
                assert_eq!(res.unwrap(), 7, "{content_type}");
            }
        }
    }

    /// Older servers send the messages of `JsonCodec` as `application/json`.
    #[cfg(feature = "json-codec")]
    #[tokio::test]
    async fn content_type_of_the_codec() {
        let cli = content_type_mock(Some("application/json"), || {
            let data = Bytes::from_static(b"\0\0\0\0\x017");
            grpc_response(vec![data], "0", Default::default())
        });
        let resp = cli
            .unary(
                "/test.Test/Unary",
                crate::codec::JsonCodec::<i32, i32>::default(),
                Request::new(1),
            )
            .await
            .unwrap();
        assert_eq!(resp.into_inner(), 7);
    }

    /// A call that has failed doesn't wait forever for a server that never
    /// ends its response.
    #[tokio::test]
    async fn stalled_response_after_error() {
        let cases = [
            (
                mock(StatusCode::SERVICE_UNAVAILABLE, &[], || {
                    stalled_body(vec![])
                }),
                Code::Unavailable,
            ),
            (
                mock(StatusCode::OK, &[("grpc-encoding", "snappy")], || {
                    stalled_body(vec![data_frame(7)])
                }),
                Code::Unimplemented,
            ),
            (
                content_type_mock(Some("text/html"), || {
                    stalled_body(vec![Bytes::from_static(b"<html>")])
                }),
                Code::Unknown,
            ),
            // A message that can't be decoded
            (
                mock(StatusCode::OK, &[], || {
                    stalled_body(vec![Bytes::from_static(&[0, 0, 0, 0, 2, 0xff, 0xff])])
                }),
                Code::Internal,
            ),
        ];
        futures_util::future::join_all(cases.map(|(cli, code)| async move {
            let results =
                tokio::time::timeout(Duration::from_secs(10), single_response_results(&cli))
                    .await
                    .unwrap_or_else(|_| panic!("the call failing with {code:?} hangs"));
            for res in results {
                assert_eq!(res.unwrap_err().code(), code);
            }
        }))
        .await;
    }

    /// A call to a server that can't be reached fails with `Unavailable`.
    #[tokio::test]
    async fn unreachable_server() {
        // A port that was free a moment ago, so nothing listens on it.
        let addr = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let cli = GrpcClient::new(
            ClientConfig::builder()
                .uri(format!("http://{addr}"))
                .build()
                .unwrap(),
        );
        for res in single_response_results(&cli).await {
            assert_eq!(res.unwrap_err().code(), Code::Unavailable);
        }
    }

    /// A message, then an error, as the input of a streaming call.
    fn failing_input() -> Request<Streaming<TestMsg>> {
        Request::new_streaming(futures_util::stream::iter([
            Ok(TestMsg { value: 1 }),
            Err(Status::new(Code::Aborted).with_message("input failed")),
        ]))
    }

    /// A client whose server reads the request to its end, then responds with
    /// a message and `grpc-status: status`, and a flag set if the request
    /// ended with an error rather than cleanly.
    fn input_reading_client(status: &'static str) -> (GrpcClient, Arc<AtomicBool>) {
        let failed = Arc::new(AtomicBool::new(false));
        let cli = GrpcClient::from_endpoint(poem::endpoint::make({
            let failed = failed.clone();
            move |mut req: HttpRequest| {
                let failed = failed.clone();
                async move {
                    let mut body: BoxBody = req.take_body().into();
                    while let Some(frame) = body.frame().await {
                        if frame.is_err() {
                            failed.store(true, Ordering::SeqCst);
                            break;
                        }
                    }
                    let body = grpc_response(vec![data_frame(7)], status, Default::default());
                    HttpResponse::builder()
                        .content_type("application/grpc")
                        .body(body)
                }
            }
        }));
        (cli, failed)
    }

    fn assert_input_failed(status: Status) {
        assert_eq!(status.code(), Code::Aborted);
        assert_eq!(status.message(), Some("input failed"));
    }

    /// An error in the input of a client-streaming call ends the request with
    /// an error, not cleanly, and fails the call with it.
    #[tokio::test]
    async fn client_streaming_input_error() {
        let (cli, failed) = input_reading_client("13");
        let res = cli
            .client_streaming(
                "/test.Test/ClientStreaming",
                ProstCodec::<TestMsg, TestMsg>::default(),
                failing_input(),
            )
            .await;
        assert_input_failed(res.unwrap_err());
        assert!(failed.load(Ordering::SeqCst));
    }

    /// Over HTTP/2, the server sees the request end with an error: the client
    /// resets the stream.
    #[tokio::test]
    async fn client_streaming_input_error_over_http2() {
        let acceptor = TcpListener::bind("127.0.0.1:0")
            .into_acceptor()
            .await
            .unwrap();
        let addr = *acceptor.local_addr()[0].as_socket_addr().unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let tx = Arc::new(std::sync::Mutex::new(Some(tx)));
        tokio::spawn(
            Server::new_with_acceptor(acceptor).run(poem::endpoint::make(
                move |mut req: HttpRequest| {
                    let tx = tx.clone();
                    async move {
                        let mut body: BoxBody = req.take_body().into();
                        let mut failed = false;
                        while let Some(frame) = body.frame().await {
                            if frame.is_err() {
                                failed = true;
                                break;
                            }
                        }
                        if let Some(tx) = tx.lock().unwrap().take() {
                            let _ = tx.send(failed);
                        }
                        let body = grpc_response(vec![data_frame(7)], "0", Default::default());
                        HttpResponse::builder()
                            .content_type("application/grpc")
                            .body(body)
                    }
                },
            )),
        );

        let cli = GrpcClient::new(
            ClientConfig::builder()
                .uri(format!("http://{addr}"))
                .build()
                .unwrap(),
        );
        let res = cli
            .client_streaming(
                "/test.Test/ClientStreaming",
                ProstCodec::<TestMsg, TestMsg>::default(),
                failing_input(),
            )
            .await;
        assert_input_failed(res.unwrap_err());
        assert!(rx.await.unwrap(), "the server saw the request end cleanly");
    }

    /// Same for a bidirectional call, whose responses then fail with it.
    #[tokio::test]
    async fn bidirectional_streaming_input_error() {
        let (cli, failed) = input_reading_client("13");
        let resp = cli
            .bidirectional_streaming(
                "/test.Test/Bidirectional",
                ProstCodec::<TestMsg, TestMsg>::default(),
                failing_input(),
            )
            .await
            .unwrap();
        let mut stream = resp.into_inner();
        assert_eq!(stream.next().await.unwrap().unwrap().value, 7);
        assert_input_failed(stream.next().await.unwrap().unwrap_err());
        assert!(stream.next().await.is_none());
        assert!(failed.load(Ordering::SeqCst));
    }

    /// The request of a non-client-streaming call is a single DATA frame with
    /// END_STREAM.
    #[tokio::test]
    async fn request_ends_with_message() {
        let cli =
            GrpcClient::from_endpoint(poem::endpoint::make(|mut req: HttpRequest| async move {
                let mut body: BoxBody = req.take_body().into();
                body.frame().await.unwrap().unwrap();
                let ended = body.is_end_stream() as i32;
                let body = grpc_response(vec![data_frame(ended)], "0", Default::default());
                HttpResponse::builder()
                    .content_type("application/grpc")
                    .body(body)
            }));
        assert_eq!(unary(&cli).await.unwrap(), 1);
        let resp = cli
            .server_streaming(
                "/test.Test/ServerStreaming",
                ProstCodec::<TestMsg, TestMsg>::default(),
                Request::new(TestMsg { value: 1 }),
            )
            .await
            .unwrap();
        let values: Vec<_> = resp
            .into_inner()
            .map(|msg| msg.unwrap().value)
            .collect()
            .await;
        assert_eq!(values, [1]);
    }

    /// The request of a non-client-streaming call is compressed when
    /// configured.
    #[cfg(feature = "gzip")]
    #[tokio::test]
    async fn compressed_request() {
        let mut cli =
            GrpcClient::from_endpoint(poem::endpoint::make(|mut req: HttpRequest| async move {
                let flag = req.take_body().into_bytes().await.unwrap()[0] as i32;
                let body = grpc_response(vec![data_frame(flag)], "0", Default::default());
                HttpResponse::builder()
                    .content_type("application/grpc")
                    .body(body)
            }));
        cli.set_send_compressed(CompressionEncoding::GZIP);
        assert_eq!(unary(&cli).await.unwrap(), 1);
        let resp = cli
            .server_streaming(
                "/test.Test/ServerStreaming",
                ProstCodec::<TestMsg, TestMsg>::default(),
                Request::new(TestMsg { value: 1 }),
            )
            .await
            .unwrap();
        let values: Vec<_> = resp
            .into_inner()
            .map(|msg| msg.unwrap().value)
            .collect()
            .await;
        assert_eq!(values, [1]);
    }

    /// The headers a client sends over a connection: the configured
    /// `User-Agent` and `Origin`, and the body's own `Content-Length` rather
    /// than one forwarded in the metadata.
    #[tokio::test]
    async fn request_headers() {
        let acceptor = TcpListener::bind("127.0.0.1:0")
            .into_acceptor()
            .await
            .unwrap();
        let addr = *acceptor.local_addr()[0].as_socket_addr().unwrap();
        tokio::spawn(
            Server::new_with_acceptor(acceptor).run(poem::endpoint::make(
                |req: HttpRequest| async move {
                    let header = |name| {
                        req.header(name)
                            .map_or("-".to_string(), ToString::to_string)
                    };
                    let value = format!(
                        "{} {} {}",
                        header(header::USER_AGENT),
                        header(header::ORIGIN),
                        header(header::CONTENT_LENGTH),
                    );
                    let mut trailers = HeaderMap::new();
                    trailers.insert("grpc-status", HeaderValue::from_static("0"));
                    let frames = futures_util::stream::iter([
                        Ok::<_, IoError>(Frame::data(data_frame(0))),
                        Ok(Frame::trailers(trailers)),
                    ]);
                    HttpResponse::builder()
                        .content_type("application/grpc")
                        .header("x-headers", value)
                        .body(Body::from(BodyExt::boxed(StreamBody::new(frames))))
                },
            )),
        );

        let cli = GrpcClient::new(
            ClientConfig::builder()
                .uri(format!("http://{addr}"))
                .origin("http://origin.example:8080/path")
                .user_agent("poem-test/1.0")
                .build()
                .unwrap(),
        );
        let mut req = Request::new(TestMsg { value: 1 });
        req.metadata_mut().insert("content-length", "9999");
        let resp = cli
            .unary(
                "/test.Test/Unary",
                ProstCodec::<TestMsg, TestMsg>::default(),
                req,
            )
            .await
            .unwrap();
        let content_length = data_frame(1).len();
        assert_eq!(
            resp.metadata().get("x-headers"),
            Some(format!("poem-test/1.0 http://origin.example:8080 {content_length}").as_str())
        );
    }

    /// An error of the endpoint has the code its response would have.
    #[tokio::test]
    async fn endpoint_error() {
        for (status, code) in [
            (400, Code::Internal),
            (401, Code::Unauthenticated),
            (403, Code::PermissionDenied),
            (404, Code::Unimplemented),
            (413, Code::Unknown),
            (500, Code::Internal),
            (503, Code::Unavailable),
        ] {
            let status = StatusCode::from_u16(status).unwrap();
            let cli = GrpcClient::from_endpoint(poem::endpoint::make(move |_| async move {
                Err::<(), _>(poem::Error::from_string("failed", status))
            }));
            let err = cli
                .unary(
                    "/test.Test/Unary",
                    ProstCodec::<TestMsg, TestMsg>::default(),
                    Request::new(TestMsg { value: 1 }),
                )
                .await
                .unwrap_err();
            assert_eq!(err.code(), code, "{status}");
            assert_eq!(err.message(), Some("failed"));
        }

        // The service isn't on the router.
        let cli = GrpcClient::from_endpoint(crate::RouteGrpc::new());
        let codec = ProstCodec::<TestMsg, TestMsg>::default();
        let request = Request::new(TestMsg { value: 1 });
        let err = cli.unary("/no.Such/Unary", codec, request).await;
        assert_eq!(err.unwrap_err().code(), Code::Unimplemented);
    }

    /// A bidirectional call that fails lets go of the response at once, even if
    /// the caller keeps the stream.
    #[tokio::test]
    async fn failed_bidirectional_call_drops_response() {
        let dropped = Arc::new(());
        let body = dropped.clone();
        let cli = GrpcClient::from_endpoint(poem::endpoint::make_sync(move |_| {
            let body = body.clone();
            let frames =
                futures_util::stream::iter([Bytes::from_static(&[0, 0, 0, 0, 2, 255, 255])])
                    .chain(futures_util::stream::pending())
                    .map(move |data| {
                        let _ = &body;
                        Ok::<_, IoError>(Frame::data(data))
                    });
            HttpResponse::builder()
                .content_type("application/grpc")
                .body(Body::from(BodyExt::boxed(StreamBody::new(
                    sync_wrapper::SyncStream::new(frames),
                ))))
        }));
        let mut responses = cli
            .bidirectional_streaming(
                "/test.Test/BidirectionalStreaming",
                ProstCodec::<TestMsg, TestMsg>::default(),
                Request::new_streaming(futures_util::stream::pending()),
            )
            .await
            .unwrap()
            .into_inner();
        assert_eq!(Arc::strong_count(&dropped), 3);
        let status = responses.next().await.unwrap().unwrap_err();
        assert_eq!(status.code(), Code::Internal);
        assert_eq!(Arc::strong_count(&dropped), 2);
        assert!(responses.next().await.is_none());
    }
}
