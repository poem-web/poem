use std::{io::Error as IoError, sync::Arc};

use bytes::Bytes;
use futures_util::TryStreamExt;
use http_body_util::BodyExt;
use hyper_util::{
    client::legacy::{Client, connect::Connect},
    rt::TokioExecutor,
};
use poem::{
    Endpoint, EndpointExt, IntoEndpoint, Middleware, Request as HttpRequest,
    Response as HttpResponse,
    endpoint::{DynEndpoint, ToDynEndpoint},
    http::{
        Extensions, HeaderValue, Method, StatusCode, Uri, Version,
        header::{self, InvalidHeaderValue},
        uri::InvalidUri,
    },
};
use rustls::ClientConfig as TlsClientConfig;

use crate::{
    Code, CompressionEncoding, Metadata, MethodType, Request, Response, Status, Streaming,
    codec::Codec,
    compression::{accept_encoding_header, get_response_encoding},
    connector::{HttpsConnector, TrackedConnector, send_request},
    encoding::{
        DEFAULT_MAX_DECODING_MESSAGE_SIZE, DEFAULT_MAX_ENCODING_MESSAGE_SIZE, RequestError,
        create_decode_response_body, create_encode_request_body, create_encode_unary_request_body,
        decode_single_response_message, discard_body,
    },
    timeout::{KnownError, call_with_deadline, deadline_from_headers, stream_with_deadline},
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
    max_decoding_message_size: usize,
    max_encoding_message_size: usize,
}

impl GrpcClient {
    #[inline]
    pub fn new(config: ClientConfig) -> Self {
        Self {
            ep: create_client_endpoint(config),
            send_compressed: None,
            accept_compressed: Arc::new([]),
            max_decoding_message_size: DEFAULT_MAX_DECODING_MESSAGE_SIZE,
            max_encoding_message_size: DEFAULT_MAX_ENCODING_MESSAGE_SIZE,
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
            max_decoding_message_size: DEFAULT_MAX_DECODING_MESSAGE_SIZE,
            max_encoding_message_size: DEFAULT_MAX_ENCODING_MESSAGE_SIZE,
        }
    }

    pub fn set_send_compressed(&mut self, encoding: CompressionEncoding) {
        self.send_compressed = Some(encoding);
    }

    pub fn set_accept_compressed(&mut self, encodings: impl Into<Arc<[CompressionEncoding]>>) {
        self.accept_compressed = encodings.into();
    }

    pub fn set_max_decoding_message_size(&mut self, limit: usize) {
        self.max_decoding_message_size = limit;
    }

    pub fn set_max_encoding_message_size(&mut self, limit: usize) {
        self.max_encoding_message_size = limit;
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

    // Every call is bound by the deadline its `grpc-timeout` metadata gives it
    // (see `Request::set_timeout`), counted from here: once it passes, the
    // call's future or response stream is dropped, and the call fails with
    // `DeadlineExceeded`. That resets the HTTP/2 stream, except that of a
    // streaming request whose response has begun: hyper sends the rest of it.

    pub async fn unary<T: Codec>(
        &self,
        path: &str,
        codec: T,
        request: Request<T::Encode>,
    ) -> Result<Response<T::Decode>, Status> {
        let deadline = deadline_from_headers(&request.metadata.headers)?;
        let known_error = KnownError::default();
        call_with_deadline(
            deadline,
            &known_error,
            self.call_unary(path, codec, request, &known_error),
        )
        .await
    }

    async fn call_unary<T: Codec>(
        &self,
        path: &str,
        mut codec: T,
        request: Request<T::Encode>,
        known_error: &KnownError,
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
            &self.accept_compressed,
        );
        http_request.set_body(
            create_encode_unary_request_body(
                codec.encoder(),
                message,
                self.send_compressed,
                self.max_encoding_message_size,
            )
            .await?,
        );

        let mut resp = self.ep.call(http_request).await.map_err(call_error)?;

        let incoming_encoding =
            check_response(&mut resp, &self.accept_compressed, known_error).await?;
        let body = resp.take_body();
        let message = decode_single_response_message(
            codec.decoder(),
            resp.headers(),
            body,
            incoming_encoding,
            self.max_decoding_message_size,
            known_error,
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
        codec: T,
        request: Request<Streaming<T::Encode>>,
    ) -> Result<Response<T::Decode>, Status> {
        let deadline = deadline_from_headers(&request.metadata.headers)?;
        let known_error = KnownError::default();
        call_with_deadline(
            deadline,
            &known_error,
            self.call_client_streaming(path, codec, request, &known_error),
        )
        .await
    }

    async fn call_client_streaming<T: Codec>(
        &self,
        path: &str,
        mut codec: T,
        request: Request<Streaming<T::Encode>>,
        known_error: &KnownError,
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
            &self.accept_compressed,
        );
        let request_error = RequestError::default();
        http_request.set_body(create_encode_request_body(
            codec.encoder(),
            message,
            self.send_compressed,
            self.max_encoding_message_size,
            request_error.clone(),
        ));

        let res = async {
            let mut resp = self.ep.call(http_request).await.map_err(call_error)?;

            let incoming_encoding =
                check_response(&mut resp, &self.accept_compressed, known_error).await?;
            let body = resp.take_body();
            let message = decode_single_response_message(
                codec.decoder(),
                resp.headers(),
                body,
                incoming_encoding,
                self.max_decoding_message_size,
                known_error,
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
        codec: T,
        request: Request<T::Encode>,
    ) -> Result<Response<Streaming<T::Decode>>, Status> {
        let deadline = deadline_from_headers(&request.metadata.headers)?;
        let known_error = KnownError::default();
        let mut resp = call_with_deadline(
            deadline,
            &known_error,
            self.call_server_streaming(path, codec, request, &known_error),
        )
        .await?;
        resp.message = stream_with_deadline(deadline, resp.message);
        Ok(resp)
    }

    async fn call_server_streaming<T: Codec>(
        &self,
        path: &str,
        mut codec: T,
        request: Request<T::Encode>,
        known_error: &KnownError,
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
            &self.accept_compressed,
        );
        http_request.set_body(
            create_encode_unary_request_body(
                codec.encoder(),
                message,
                self.send_compressed,
                self.max_encoding_message_size,
            )
            .await?,
        );

        let mut resp = self.ep.call(http_request).await.map_err(call_error)?;

        let incoming_encoding =
            check_response(&mut resp, &self.accept_compressed, known_error).await?;
        let body = resp.take_body();
        let stream = create_decode_response_body(
            codec.decoder(),
            resp.headers(),
            body,
            incoming_encoding,
            self.max_decoding_message_size,
        )?;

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
        codec: T,
        request: Request<Streaming<T::Encode>>,
    ) -> Result<Response<Streaming<T::Decode>>, Status> {
        let deadline = deadline_from_headers(&request.metadata.headers)?;
        let known_error = KnownError::default();
        let mut resp = call_with_deadline(
            deadline,
            &known_error,
            self.call_bidirectional_streaming(path, codec, request, &known_error),
        )
        .await?;
        resp.message = stream_with_deadline(deadline, resp.message);
        Ok(resp)
    }

    async fn call_bidirectional_streaming<T: Codec>(
        &self,
        path: &str,
        mut codec: T,
        request: Request<Streaming<T::Encode>>,
        known_error: &KnownError,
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
            &self.accept_compressed,
        );
        let request_error = RequestError::default();
        http_request.set_body(create_encode_request_body(
            codec.encoder(),
            message,
            self.send_compressed,
            self.max_encoding_message_size,
            request_error.clone(),
        ));

        let res = async {
            let mut resp = self.ep.call(http_request).await.map_err(call_error)?;

            let incoming_encoding =
                check_response(&mut resp, &self.accept_compressed, known_error).await?;
            let body = resp.take_body();
            let stream = create_decode_response_body(
                codec.decoder(),
                resp.headers(),
                body,
                incoming_encoding,
                self.max_decoding_message_size,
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
            Ok(Response { metadata, message }) => Ok(Response {
                metadata,
                message: Streaming::new(
                    message.map_err(move |status| request_error.get().unwrap_or(status)),
                ),
            }),
            Err(status) => Err(request_error.get().unwrap_or(status)),
        }
    }
}

/// Rejects a response that is not a gRPC response the client can decode, and
/// returns its message encoding otherwise. A rejected body is discarded first,
/// since dropping it unread resets the stream, with the error in `known_error`.
async fn check_response(
    resp: &mut HttpResponse,
    accept_compressed: &[CompressionEncoding],
    known_error: &KnownError,
) -> Result<Option<CompressionEncoding>, Status> {
    let res = if resp.status() != StatusCode::OK {
        // The HTTP status only stands for the call's status without a
        // `grpc-status`.
        match Status::from_headers(resp.headers()) {
            Ok(Some(status)) if !status.is_ok() => Err(status),
            Err(status) => Err(status),
            _ => Err(
                Status::new(code_from_http_status(resp.status())).with_message(format!(
                    "invalid http status code: {}",
                    resp.status().as_u16()
                )),
            ),
        }
    } else {
        get_response_encoding(resp.headers(), accept_compressed)
    };
    if let Err(status) = &res {
        *known_error.lock().unwrap() = Some(status.clone());
        discard_body(resp.take_body()).await;
    }
    res
}

/// The status of a call whose endpoint failed: `Unavailable` if it couldn't
/// reach the server, since the call can be retried, and `Internal` otherwise.
fn call_error(err: poem::Error) -> Status {
    let code = if err.status() == StatusCode::SERVICE_UNAVAILABLE {
        Code::Unavailable
    } else {
        Code::Internal
    };
    Status::new(code).with_message(err)
}

/// The code of a response with a non-200 HTTP status and no `grpc-status`, as
/// specified in
/// <https://github.com/grpc/grpc/blob/master/doc/http-grpc-status-mapping.md>.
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
    accept_compressed: &[CompressionEncoding],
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
    // Nor does its encoding: this body is encoded as the client is set to.
    http_request.headers_mut().remove("grpc-encoding");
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
    // Without it, a server can't tell which encodings it may respond in. Sent
    // even when that is none, so a server doesn't take the request's encoding
    // for one the client reads.
    http_request.headers_mut().insert(
        "grpc-accept-encoding",
        accept_encoding_header(accept_compressed),
    );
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
    let connector = HttpsConnector::new(config.tls_config.take());
    create_client_endpoint_with(config, connector)
}

fn create_client_endpoint_with<C>(
    config: ClientConfig,
    connector: C,
) -> Arc<dyn DynEndpoint<Output = HttpResponse> + 'static>
where
    TrackedConnector<C>: Connect + Clone + Send + Sync + 'static,
{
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
    let cli = builder.build(TrackedConnector(connector));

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
            let resp = send_request(&cli, request)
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
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        task::{Context, Poll},
        time::{Duration, Instant},
    };

    use bytes::{BufMut, BytesMut};
    use futures_util::StreamExt;
    use http_body_util::StreamBody;
    use hyper::body::{Body as _, Frame};
    use poem::{
        Body, Server,
        http::HeaderMap,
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
    async fn invalid_compressed_flag() {
        let data = vec![Bytes::from_static(&[2, 0, 0, 0, 0])];
        for res in single_response_calls(data, "0").await {
            assert_internal(res, "invalid compressed flag: 2");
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

    fn ok_response() -> Body {
        grpc_response(vec![data_frame(7)], "0", Default::default())
    }

    /// The encoding of a request is the client's, whatever that of the request
    /// whose metadata it forwards.
    #[tokio::test]
    async fn forwarded_request_encoding() {
        let encoding = Arc::new(std::sync::Mutex::new(None));
        let cli = GrpcClient::from_endpoint(poem::endpoint::make_sync({
            let encoding = encoding.clone();
            move |req: HttpRequest| {
                *encoding.lock().unwrap() = Some(req.headers().get("grpc-encoding").cloned());
                HttpResponse::builder()
                    .content_type("application/grpc")
                    .header("grpc-status", "0")
                    .finish()
            }
        }));
        let mut request = Request::new(TestMsg::default());
        request.metadata_mut().insert("grpc-encoding", "gzip");
        let _ = cli
            .unary(
                "/test.Test/Unary",
                ProstCodec::<TestMsg, TestMsg>::default(),
                request,
            )
            .await;
        assert_eq!(encoding.lock().unwrap().take(), Some(None));
    }

    /// A response in an encoding the client doesn't accept fails with
    /// `Internal`, naming the encoding and the accepted ones.
    #[tokio::test]
    async fn unsupported_response_encoding() {
        let cli = mock(StatusCode::OK, &[("grpc-encoding", "snappy")], ok_response);
        for res in single_response_results(&cli).await {
            assert_internal(res, "unsupported encoding `snappy`, supported: identity");
        }
    }

    /// `identity` is the name of no compression.
    #[tokio::test]
    async fn identity_response_encoding() {
        let cli = mock(
            StatusCode::OK,
            &[("grpc-encoding", "identity")],
            ok_response,
        );
        for res in single_response_results(&cli).await {
            assert_eq!(res.unwrap(), 7);
        }
    }

    /// A message with the Compressed-Flag set in a response without a
    /// `grpc-encoding` fails with `Internal`.
    #[tokio::test]
    async fn compressed_flag_without_encoding() {
        let mut data = data_frame(7).to_vec();
        data[0] = 1;
        for res in single_response_calls(vec![data.into()], "0").await {
            assert_internal(res, "compressed message without a grpc-encoding");
        }
    }

    /// The `grpc-accept-encoding` header of the requests of `cli`.
    async fn sent_accept_encoding(configure: impl FnOnce(&mut GrpcClient)) -> [Option<String>; 2] {
        let sent = Arc::new(std::sync::Mutex::new(vec![]));
        let mut cli = GrpcClient::from_endpoint(poem::endpoint::make({
            let sent = sent.clone();
            move |req: HttpRequest| {
                let value = req.header("grpc-accept-encoding").map(str::to_string);
                sent.lock().unwrap().push(value);
                async move {
                    HttpResponse::builder()
                        .content_type("application/grpc")
                        .body(ok_response())
                }
            }
        }));
        configure(&mut cli);
        for res in single_response_results(&cli).await {
            assert_eq!(res.unwrap(), 7);
        }
        let sent = std::mem::take(&mut *sent.lock().unwrap());
        sent.try_into().unwrap()
    }

    /// A client tells the server which encodings it accepts, so the server
    /// can respond in one of them.
    #[tokio::test]
    async fn accept_encoding_header() {
        let identity = Some("identity".to_string());
        assert_eq!(
            sent_accept_encoding(|_| ()).await,
            [identity.clone(), identity]
        );

        #[cfg(all(feature = "gzip", feature = "zstd"))]
        {
            let sent = sent_accept_encoding(|cli| {
                cli.set_accept_compressed([CompressionEncoding::GZIP, CompressionEncoding::ZSTD]);
            })
            .await;
            let expected = Some("identity, gzip, zstd".to_string());
            assert_eq!(sent, [expected.clone(), expected]);
        }
    }

    /// A client whose server responds `7` after `delay`, then, when
    /// streaming, with `7` again after every `delay`, and the `grpc-timeout`
    /// headers it received.
    fn slow_client(
        delay: std::time::Duration,
    ) -> (GrpcClient, Arc<std::sync::Mutex<Vec<Option<String>>>>) {
        let timeouts = Arc::new(std::sync::Mutex::new(vec![]));
        let cli = GrpcClient::from_endpoint(poem::endpoint::make({
            let timeouts = timeouts.clone();
            move |req: HttpRequest| {
                let timeout = req.header("grpc-timeout").map(str::to_string);
                timeouts.lock().unwrap().push(timeout);
                let streaming = req.uri().path().ends_with("ServerStreaming");
                async move {
                    tokio::time::sleep(delay).await;
                    let body = if streaming {
                        let frames = futures_util::stream::unfold((), move |()| async move {
                            tokio::time::sleep(delay).await;
                            Some((Ok::<_, IoError>(Frame::data(data_frame(7))), ()))
                        });
                        BodyExt::boxed(StreamBody::new(frames)).into()
                    } else {
                        ok_response()
                    };
                    HttpResponse::builder()
                        .content_type("application/grpc")
                        .body(body)
                }
            }
        }));
        (cli, timeouts)
    }

    fn request_with_timeout(timeout: std::time::Duration) -> Request<TestMsg> {
        let mut request = Request::new(TestMsg { value: 1 });
        request.set_timeout(timeout);
        request
    }

    const MILLIS: fn(u64) -> std::time::Duration = std::time::Duration::from_millis;

    /// A call that takes longer than its timeout fails with
    /// `DeadlineExceeded` when it expires, and one that doesn't is not
    /// affected. The timeout is sent to the server.
    #[tokio::test(start_paused = true)]
    async fn call_timeout() {
        let codec = ProstCodec::<TestMsg, TestMsg>::default;
        let (cli, timeouts) = slow_client(MILLIS(200));

        let start = tokio::time::Instant::now();
        let status = cli
            .unary(
                "/test.Test/Unary",
                codec(),
                request_with_timeout(MILLIS(150)),
            )
            .await
            .unwrap_err();
        assert_eq!(status.code(), Code::DeadlineExceeded);
        assert_eq!(status.message(), Some("deadline exceeded"));
        assert_eq!(start.elapsed(), MILLIS(150));

        let mut request =
            Request::new_streaming(futures_util::stream::iter(vec![Ok(TestMsg { value: 1 })]));
        request.set_timeout(MILLIS(150));
        let start = tokio::time::Instant::now();
        let status = cli
            .client_streaming("/test.Test/ClientStreaming", codec(), request)
            .await
            .unwrap_err();
        assert_eq!(status.code(), Code::DeadlineExceeded);
        assert_eq!(start.elapsed(), MILLIS(150));

        let resp = cli
            .unary(
                "/test.Test/Unary",
                codec(),
                request_with_timeout(MILLIS(250)),
            )
            .await;
        assert_eq!(resp.unwrap().into_inner().value, 7);

        // No timeout, no header.
        assert_eq!(unary(&cli).await.unwrap(), 7);

        let timeouts: Vec<_> = timeouts.lock().unwrap().clone();
        assert_eq!(
            timeouts,
            [
                Some("150000u".to_string()),
                Some("150000u".to_string()),
                Some("250000u".to_string()),
                None
            ]
        );
    }

    /// The timeout of a call with a streaming response runs until the
    /// stream's end: the messages received by then are followed by
    /// `DeadlineExceeded`.
    #[tokio::test(start_paused = true)]
    async fn streaming_call_timeout() {
        let codec = ProstCodec::<TestMsg, TestMsg>::default;
        let (cli, _) = slow_client(MILLIS(100));

        // Expires before the response starts.
        let res = cli
            .server_streaming(
                "/test.Test/ServerStreaming",
                codec(),
                request_with_timeout(MILLIS(50)),
            )
            .await;
        assert_eq!(res.err().unwrap().code(), Code::DeadlineExceeded);

        // Expires in the middle of it.
        let start = tokio::time::Instant::now();
        let mut stream = cli
            .server_streaming(
                "/test.Test/ServerStreaming",
                codec(),
                request_with_timeout(MILLIS(350)),
            )
            .await
            .unwrap()
            .into_inner();
        assert_eq!(stream.next().await.unwrap().unwrap().value, 7);
        assert_eq!(stream.next().await.unwrap().unwrap().value, 7);
        let status = stream.next().await.unwrap().unwrap_err();
        assert_eq!(status.code(), Code::DeadlineExceeded);
        assert_eq!(start.elapsed(), MILLIS(350));
        assert!(stream.next().await.is_none());

        let mut request =
            Request::new_streaming(futures_util::stream::iter(vec![Ok(TestMsg { value: 1 })]));
        request.set_timeout(MILLIS(50));
        let res = cli
            .bidirectional_streaming("/test.Test/BidirectionalStreaming", codec(), request)
            .await;
        assert_eq!(res.err().unwrap().code(), Code::DeadlineExceeded);
    }

    /// `grpc-timeout` set as metadata is a timeout too, and a malformed one
    /// fails the call before it is sent.
    #[tokio::test(start_paused = true)]
    async fn timeout_from_metadata() {
        let codec = ProstCodec::<TestMsg, TestMsg>::default;
        let (cli, timeouts) = slow_client(MILLIS(200));

        let mut request = Request::new(TestMsg { value: 1 });
        request.metadata_mut().insert("grpc-timeout", "100m");
        let status = cli
            .unary("/test.Test/Unary", codec(), request)
            .await
            .unwrap_err();
        assert_eq!(status.code(), Code::DeadlineExceeded);

        let mut request = Request::new(TestMsg { value: 1 });
        request.metadata_mut().insert("grpc-timeout", "100ms");
        let status = cli
            .unary("/test.Test/Unary", codec(), request)
            .await
            .unwrap_err();
        assert_eq!(status.code(), Code::Internal);
        assert_eq!(status.message(), Some("malformed grpc-timeout: 100ms"));

        assert_eq!(*timeouts.lock().unwrap(), [Some("100m".to_string())]);
    }

    /// Connects like [`HttpsConnector`], after `delay`.
    #[derive(Clone)]
    struct SlowConnector {
        delay: Duration,
        attempts: Arc<AtomicUsize>,
    }

    impl tower_service::Service<Uri> for SlowConnector {
        type Response = <HttpsConnector as tower_service::Service<Uri>>::Response;
        type Error = IoError;
        type Future = futures_util::future::BoxFuture<'static, Result<Self::Response, IoError>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), IoError>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, uri: Uri) -> Self::Future {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            let delay = self.delay;
            Box::pin(async move {
                tokio::time::sleep(delay).await;
                HttpsConnector::new(None).call(uri).await
            })
        }
    }

    /// A client that takes `delay` to connect to a server that answers every
    /// call with a message, and the number of its connection attempts.
    async fn slow_to_connect(delay: Duration) -> (GrpcClient, Arc<AtomicUsize>) {
        let acceptor = TcpListener::bind("127.0.0.1:0")
            .into_acceptor()
            .await
            .unwrap();
        let addr = *acceptor.local_addr()[0].as_socket_addr().unwrap();
        tokio::spawn(
            Server::new_with_acceptor(acceptor).run(poem::endpoint::make(|_| async {
                HttpResponse::builder()
                    .content_type("application/grpc")
                    .body(grpc_response(vec![data_frame(7)], "0", Default::default()))
            })),
        );
        let attempts = Arc::new(AtomicUsize::new(0));
        let connector = SlowConnector {
            delay,
            attempts: attempts.clone(),
        };
        let config = ClientConfig::builder()
            .uri(format!("http://{addr}"))
            .build()
            .unwrap();
        let mut cli = GrpcClient::from_endpoint(poem::endpoint::make_sync(|_| ()));
        cli.ep = create_client_endpoint_with(config, connector);
        (cli, attempts)
    }

    async fn call_with_timeout(cli: &GrpcClient, millis: u64) -> Result<i32, Status> {
        let mut request = Request::new(TestMsg { value: 1 });
        request.set_timeout(Duration::from_millis(millis));
        cli.unary(
            "/test.Test/Unary",
            ProstCodec::<TestMsg, TestMsg>::default(),
            request,
        )
        .await
        .map(|resp| resp.into_inner().value)
    }

    /// A call that runs out of time while it opens the connection doesn't fail
    /// the others that wait for it.
    #[tokio::test]
    async fn expired_call_leaves_connection_to_others() {
        let (cli, attempts) = slow_to_connect(Duration::from_millis(300)).await;
        let (short, long) =
            tokio::join!(call_with_timeout(&cli, 50), call_with_timeout(&cli, 30_000));
        assert_eq!(short.unwrap_err().code(), Code::DeadlineExceeded);
        assert_eq!(long.unwrap(), 7);
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    /// Calls whose timeout is shorter than it takes to connect get a
    /// connection in the end.
    #[tokio::test]
    async fn short_calls_connect_in_the_end() {
        let (cli, attempts) = slow_to_connect(Duration::from_millis(300)).await;
        let start = Instant::now();
        while let Err(status) = call_with_timeout(&cli, 100).await {
            assert_eq!(status.code(), Code::DeadlineExceeded);
            assert!(start.elapsed() < Duration::from_secs(10), "never connects");
        }
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    /// The error of a call is known before the rest of its response is read:
    /// a deadline that passes in the meantime doesn't replace it.
    #[tokio::test]
    async fn known_error_outlives_deadline() {
        let stalled = |data: Vec<Bytes>| {
            let frames = futures_util::stream::iter(data)
                .map(|data| Ok::<_, IoError>(Frame::data(data)))
                .chain(futures_util::stream::pending());
            Body::from(BodyExt::boxed(StreamBody::new(
                sync_wrapper::SyncStream::new(frames),
            )))
        };
        for (status, encoding, data, code) in [
            (404, "identity", vec![], Code::Unimplemented),
            (200, "gzip", vec![data_frame(7)], Code::Internal),
            (
                200,
                "identity",
                vec![Bytes::from_static(&[0, 0, 0, 0, 2, 0xff, 0xff])],
                Code::Internal,
            ),
        ] {
            let cli = GrpcClient::from_endpoint(poem::endpoint::make_sync(move |_| {
                HttpResponse::builder()
                    .status(StatusCode::from_u16(status).unwrap())
                    .content_type("application/grpc")
                    .header("grpc-encoding", encoding)
                    .body(stalled(data.clone()))
            }));
            let start = Instant::now();
            let err = call_with_timeout(&cli, 200).await.unwrap_err();
            assert_eq!(err.code(), code, "{err:?}");
            assert!(start.elapsed() < Duration::from_secs(10));
        }
    }
}
