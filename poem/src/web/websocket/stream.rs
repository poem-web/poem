use std::{
    io::{Error as IoError, Result as IoResult},
    pin::Pin,
    task::{Context, Poll},
};

use futures_util::{Sink, SinkExt, Stream, StreamExt};

#[cfg(all(feature = "websocket-yawc", not(target_arch = "wasm32")))]
use super::yawc_backend::{frame, into_io, message};
use super::{Message, WebSocketConfig, utils::tungstenite_error_to_io_error};
use crate::Upgraded;

/// A `WebSocket` stream, which implements [`Stream<Message>`] and
/// [`Sink<Message>`].
pub struct WebSocketStream {
    inner: Inner,
}

type Tungstenite = tokio_tungstenite::WebSocketStream<Upgraded>;

enum Inner {
    #[cfg(not(all(feature = "websocket-yawc", not(target_arch = "wasm32"))))]
    Tungstenite(Tungstenite),
    #[cfg(all(feature = "websocket-yawc", not(target_arch = "wasm32")))]
    Tungstenite(Box<Tungstenite>),
    #[cfg(all(feature = "websocket-yawc", not(target_arch = "wasm32")))]
    Yawc {
        socket: Box<yawc::HttpWebSocket>,
        config: WebSocketConfig,
        read_ended: bool,
    },
}

impl WebSocketStream {
    pub(crate) fn new(inner: Tungstenite) -> Self {
        #[cfg(all(feature = "websocket-yawc", not(target_arch = "wasm32")))]
        let inner = Box::new(inner);
        Self {
            inner: Inner::Tungstenite(inner),
        }
    }

    #[cfg(all(feature = "websocket-yawc", not(target_arch = "wasm32")))]
    pub(super) fn from_yawc(socket: yawc::HttpWebSocket, config: WebSocketConfig) -> Self {
        Self {
            inner: Inner::Yawc {
                socket: Box::new(socket),
                config,
                read_ended: false,
            },
        }
    }

    /// Returns a reference to the configuration of the stream.
    pub fn get_config(&self) -> &WebSocketConfig {
        match &self.inner {
            Inner::Tungstenite(socket) => socket.get_config(),
            #[cfg(all(feature = "websocket-yawc", not(target_arch = "wasm32")))]
            Inner::Yawc { config, .. } => config,
        }
    }
}

impl Stream for WebSocketStream {
    type Item = IoResult<Message>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match &mut self.inner {
            Inner::Tungstenite(socket) => socket.poll_next_unpin(cx).map(|item| {
                item.map(|result| {
                    result
                        .map(Into::into)
                        .map_err(tungstenite_error_to_io_error)
                })
            }),
            #[cfg(all(feature = "websocket-yawc", not(target_arch = "wasm32")))]
            // yawc's Stream implementation turns every read error into EOF.
            Inner::Yawc {
                socket, read_ended, ..
            } => socket.poll_next_frame(cx).map(|result| {
                // A poll after Close lets yawc flush its automatic reply.
                // EOF without a Close is a transport error.
                let item = match result {
                    Ok(frame) => message(frame),
                    Err(yawc::WebSocketError::ConnectionClosed) if *read_ended => return None,
                    Err(err) => Err(into_io(err)),
                };
                *read_ended = item.as_ref().map_or(true, Message::is_close);
                Some(item)
            }),
        }
    }
}

impl Sink<Message> for WebSocketStream {
    type Error = IoError;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<IoResult<()>> {
        match &mut self.inner {
            Inner::Tungstenite(socket) => socket
                .poll_ready_unpin(cx)
                .map_err(tungstenite_error_to_io_error),
            #[cfg(all(feature = "websocket-yawc", not(target_arch = "wasm32")))]
            Inner::Yawc { socket, .. } => socket.poll_ready_unpin(cx).map_err(into_io),
        }
    }

    fn start_send(mut self: Pin<&mut Self>, item: Message) -> IoResult<()> {
        match &mut self.inner {
            Inner::Tungstenite(socket) => socket
                .start_send_unpin(item.into())
                .map_err(tungstenite_error_to_io_error),
            #[cfg(all(feature = "websocket-yawc", not(target_arch = "wasm32")))]
            Inner::Yawc { socket, .. } => socket.start_send_unpin(frame(item)?).map_err(into_io),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<IoResult<()>> {
        match &mut self.inner {
            Inner::Tungstenite(socket) => socket
                .poll_flush_unpin(cx)
                .map_err(tungstenite_error_to_io_error),
            #[cfg(all(feature = "websocket-yawc", not(target_arch = "wasm32")))]
            Inner::Yawc { socket, .. } => {
                // poll_ready drains pending automatic pong and close replies.
                std::task::ready!(socket.poll_ready_unpin(cx)).map_err(into_io)?;
                socket.poll_flush_unpin(cx).map_err(into_io)
            }
        }
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<IoResult<()>> {
        match &mut self.inner {
            Inner::Tungstenite(socket) => socket
                .poll_close_unpin(cx)
                .map_err(tungstenite_error_to_io_error),
            #[cfg(all(feature = "websocket-yawc", not(target_arch = "wasm32")))]
            Inner::Yawc { socket, .. } => {
                std::task::ready!(socket.poll_ready_unpin(cx)).map_err(into_io)?;
                socket.poll_close_unpin(cx).map_err(into_io)
            }
        }
    }
}
