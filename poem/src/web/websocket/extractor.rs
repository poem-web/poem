use std::{borrow::Cow, future::Future};

use futures_util::{FutureExt, future::BoxFuture};
use headers::HeaderMapExt;
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};

#[cfg(all(feature = "websocket-yawc", not(target_arch = "wasm32")))]
use super::yawc_backend::Yawc;
use super::{WebSocketStream, utils::sign};
use crate::{
    Body, FromRequest, IntoResponse, OnUpgrade, Request, RequestBody, Response, Result,
    error::WebSocketError,
    http::{
        Method, StatusCode,
        header::{self, HeaderValue},
    },
};

/// An extractor that can accept websocket connections.
///
/// # Errors
///
/// - [`WebSocketError`]
pub struct WebSocket {
    key: HeaderValue,
    on_upgrade: OnUpgrade,
    protocols: Option<Box<[Cow<'static, str>]>>,
    sec_websocket_protocol: Option<HeaderValue>,
    config: Option<WebSocketConfig>,
    #[cfg(all(feature = "websocket-yawc", not(target_arch = "wasm32")))]
    yawc: Option<Yawc>,
    #[cfg(all(feature = "websocket-yawc", not(target_arch = "wasm32")))]
    extensions: Vec<HeaderValue>,
}

impl WebSocket {
    async fn internal_from_request(req: &Request) -> Result<Self, WebSocketError> {
        let is_valid_upgrade_header = req.headers().get(header::UPGRADE)
            == Some(&HeaderValue::from_static("websocket"))
            || req.headers().get(header::UPGRADE) == Some(&HeaderValue::from_static("WebSocket"));

        if req.method() != Method::GET
            || !is_valid_upgrade_header
            || req.headers().get(header::SEC_WEBSOCKET_VERSION)
                != Some(&HeaderValue::from_static("13"))
        {
            return Err(WebSocketError::InvalidProtocol);
        }

        if !matches!(
            req.headers()
                .typed_get::<headers::Connection>()
                .map(|connection| connection.contains(header::UPGRADE)),
            Some(true)
        ) {
            return Err(WebSocketError::InvalidProtocol);
        }

        let key = req
            .headers()
            .get(header::SEC_WEBSOCKET_KEY)
            .cloned()
            .ok_or(WebSocketError::InvalidProtocol)?;

        let sec_websocket_protocol = req.headers().get(header::SEC_WEBSOCKET_PROTOCOL).cloned();

        Ok(Self {
            key,
            on_upgrade: req.take_upgrade()?,
            protocols: None,
            sec_websocket_protocol,
            config: None,
            #[cfg(all(feature = "websocket-yawc", not(target_arch = "wasm32")))]
            yawc: None,
            #[cfg(all(feature = "websocket-yawc", not(target_arch = "wasm32")))]
            extensions: req
                .headers()
                .get_all(header::SEC_WEBSOCKET_EXTENSIONS)
                .iter()
                .cloned()
                .collect(),
        })
    }
}

impl<'a> FromRequest<'a> for WebSocket {
    async fn from_request(req: &'a Request, _body: &mut RequestBody) -> Result<Self> {
        Self::internal_from_request(req).await.map_err(Into::into)
    }
}

impl WebSocket {
    /// Set the known protocols.
    ///
    /// If the protocol name specified by `Sec-WebSocket-Protocol` header
    /// to match any of them, the upgrade response will include
    /// `Sec-WebSocket-Protocol` header and return the protocol name.
    ///
    /// ```
    /// use futures_util::{SinkExt, StreamExt};
    /// use poem::{IntoResponse, Route, get, handler, web::websocket::WebSocket};
    ///
    /// #[handler]
    /// async fn index(ws: WebSocket) -> impl IntoResponse {
    ///     ws.protocols(vec!["graphql-rs", "graphql-transport-ws"])
    ///         .on_upgrade(|socket| async move {
    ///             // ...
    ///         })
    /// }
    ///
    /// let app = Route::new().at("/", get(index));
    /// ```
    #[must_use]
    pub fn protocols<I>(mut self, protocols: I) -> Self
    where
        I: IntoIterator,
        I::Item: Into<Cow<'static, str>>,
    {
        self.protocols = Some(
            protocols
                .into_iter()
                .map(Into::into)
                .collect::<Vec<_>>()
                .into(),
        );
        self
    }

    /// Set the WebSocket configuration.
    pub fn config(self, config: WebSocketConfig) -> Self {
        Self {
            config: Some(config),
            ..self
        }
    }

    /// Use yawc for this connection without compression.
    ///
    /// The frame limit applies to both wire and decoded payloads. A single
    /// frame must also fit the message limit. Fragmented messages share one
    /// decoded message limit. Both limits are inclusive.
    ///
    /// Poem keeps tungstenite if the configuration accepts unmasked frames
    /// or sets a finite maximum write buffer. Only tungstenite supports
    /// these settings.
    #[cfg(all(feature = "websocket-yawc", not(target_arch = "wasm32")))]
    #[must_use]
    pub fn yawc(mut self) -> Self {
        self.yawc = Some(Yawc::Plain);
        self
    }

    /// Use [yawc](Self::yawc) and negotiate permessage-deflate.
    ///
    /// Without a compatible offer the connection stays uncompressed.
    /// Both peers reset the compression dictionary after each message.
    /// Avoid compression when a message mixes secrets with untrusted input.
    #[cfg(all(feature = "websocket-yawc", not(target_arch = "wasm32")))]
    #[must_use]
    pub fn yawc_with_compression(mut self) -> Self {
        self.yawc = Some(Yawc::Deflate);
        self
    }

    /// Finalize upgrading the connection and call the provided `callback` with
    /// the stream.
    ///
    /// Note that the return value of this function must be returned from the
    /// handler.
    #[must_use]
    pub fn on_upgrade<F, Fut>(self, callback: F) -> WebSocketUpgraded<F>
    where
        F: FnOnce(WebSocketStream) -> Fut + Send + Sync + 'static,
        Fut: Future + Send + 'static,
    {
        WebSocketUpgraded {
            websocket: self,
            callback,
        }
    }
}

/// A response returned from `WebSocket::on_upgrade`.
pub struct WebSocketUpgraded<F> {
    websocket: WebSocket,
    callback: F,
}

type BoxWebSocketHandler =
    Box<dyn FnOnce(WebSocketStream) -> BoxFuture<'static, ()> + Send + Sync + 'static>;

/// An owned dynamically typed WebSocketUpgraded for use in cases where you
/// can’t statically type your result or need to add some indirection.
pub type BoxWebSocketUpgraded = WebSocketUpgraded<BoxWebSocketHandler>;

impl<F, Fut> WebSocketUpgraded<F>
where
    F: FnOnce(WebSocketStream) -> Fut + Send + Sync + 'static,
    Fut: Future + Send + 'static,
{
    fn upgrade(self) -> Response {
        #[cfg(all(feature = "websocket-yawc", not(target_arch = "wasm32")))]
        if let Some(yawc) = self.websocket.yawc {
            let config = self.websocket.config.unwrap_or_default();
            if !config.accept_unmasked_frames && config.max_write_buffer_size == usize::MAX {
                let Ok((response, upgrade)) = yawc.upgrade(
                    self.websocket.key,
                    self.websocket.extensions,
                    self.websocket.on_upgrade,
                    config,
                ) else {
                    return StatusCode::BAD_REQUEST.into();
                };
                tokio::spawn(async move {
                    if let Ok(socket) = upgrade.await {
                        (self.callback)(WebSocketStream::from_yawc(socket, config)).await;
                    }
                });
                let mut resp = Response::from(response.status());
                *resp.headers_mut() = response.into_parts().0.headers;
                return resp;
            }
        }

        let resp = Response::builder()
            .status(StatusCode::SWITCHING_PROTOCOLS)
            .header(header::CONNECTION, "upgrade")
            .header(header::UPGRADE, "websocket")
            .header(
                header::SEC_WEBSOCKET_ACCEPT,
                sign(self.websocket.key.as_bytes()),
            )
            .body(Body::empty());

        tokio::spawn(async move {
            let upgraded = match self.websocket.on_upgrade.await {
                Ok(upgraded) => upgraded,
                Err(_) => return,
            };

            let stream = tokio_tungstenite::WebSocketStream::from_raw_socket(
                upgraded,
                Role::Server,
                self.websocket.config,
            )
            .await;
            (self.callback)(WebSocketStream::new(stream)).await;
        });

        resp
    }

    /// Create an owned dynamically typed WebSocketUpgraded
    pub fn boxed(self) -> BoxWebSocketUpgraded {
        WebSocketUpgraded {
            websocket: self.websocket,
            callback: Box::new(|stream| (self.callback)(stream).map(|_| ()).boxed()),
        }
    }
}

impl<F, Fut> IntoResponse for WebSocketUpgraded<F>
where
    F: FnOnce(WebSocketStream) -> Fut + Send + Sync + 'static,
    Fut: Future + Send + 'static,
{
    fn into_response(self) -> Response {
        // check requested protocols
        let protocol = self
            .websocket
            .sec_websocket_protocol
            .as_ref()
            .and_then(|req_protocols| {
                let req_protocols = req_protocols.to_str().ok()?;
                let protocols = self.websocket.protocols.as_ref()?;
                req_protocols
                    .split(',')
                    .map(|req_p| req_p.trim())
                    .find(|req_p| protocols.iter().any(|p| p == req_p))
            });

        let protocol = protocol.and_then(|name| HeaderValue::from_str(name).ok());
        let mut resp = self.upgrade();
        if let Some(protocol) = protocol {
            resp.headers_mut()
                .insert(header::SEC_WEBSOCKET_PROTOCOL, protocol);
        }
        resp
    }
}
