use std::io;

use http::{HeaderValue, Request, header};
use yawc::{Frame, OpCode, Options, WebSocketError};

use super::{Message, WebSocketConfig};
use crate::OnUpgrade;

pub(super) enum Yawc {
    Plain,
    Deflate,
}

impl Yawc {
    pub(super) fn upgrade(
        self,
        key: HeaderValue,
        extensions: Vec<HeaderValue>,
        on_upgrade: OnUpgrade,
        config: WebSocketConfig,
    ) -> yawc::UpgradeResult {
        // yawc uses exclusive limits. Its frame limit also bounds inflation
        // of a complete, unfragmented message.
        let message = config.max_message_size.unwrap_or(usize::MAX);
        let frame = config.max_frame_size.unwrap_or(usize::MAX).min(message);
        let mut options = Options::default()
            .with_utf8()
            .with_limits(frame.saturating_add(1), message.saturating_add(1))
            .with_read_buffer_capacity(config.read_buffer_size)
            .with_write_buffer_capacity(config.write_buffer_size)
            .with_backpressure_boundary(config.write_buffer_size);
        if matches!(self, Self::Deflate) {
            options = options
                .with_low_latency_compression()
                .server_no_context_takeover()
                .client_no_context_takeover();
        }

        // Give yawc the validated handshake fields and the original upgrade.
        // Its response and codec must use the same negotiated parameters.
        let mut request = Request::builder()
            .extension(on_upgrade.fut)
            .header(header::SEC_WEBSOCKET_KEY, key)
            .header(header::SEC_WEBSOCKET_VERSION, "13");
        for value in extensions {
            request = request.header(header::SEC_WEBSOCKET_EXTENSIONS, value);
        }
        yawc::WebSocket::upgrade_with_options(request.body(())?, options)
    }
}

pub(super) fn into_io(error: WebSocketError) -> io::Error {
    match error {
        WebSocketError::IoError(err) => err,
        other => io::Error::other(other),
    }
}

pub(super) fn message(frame: Frame) -> io::Result<Message> {
    Ok(match frame.opcode() {
        OpCode::Text => Message::Text(
            String::from_utf8(frame.into_payload().into())
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?,
        ),
        OpCode::Binary => Message::Binary(frame.into_payload().into()),
        OpCode::Ping => Message::Ping(frame.into_payload().into()),
        OpCode::Pong => Message::Pong(frame.into_payload().into()),
        OpCode::Close => match frame.close_code() {
            Some(code) => Message::close_with(
                u16::from(code),
                frame.close_reason().map_err(into_io)?.unwrap_or_default(),
            ),
            None => Message::close(),
        },
        OpCode::Continuation => return Err(into_io(WebSocketError::InvalidFragment)),
    })
}

pub(super) fn frame(message: Message) -> io::Result<Frame> {
    let frame = match message {
        Message::Text(data) => Frame::text(data),
        Message::Binary(data) => Frame::binary(data),
        Message::Ping(data) => Frame::ping(data),
        Message::Pong(data) => Frame::pong(data),
        Message::Close(Some((code, reason))) => Frame::close(u16::from(code).into(), reason),
        Message::Close(None) => {
            // yawc's public constructor always inserts a status code.
            let mut frame = Frame::close(yawc::close::CloseCode::Normal, []);
            frame.payload_mut().clear();
            frame
        }
    };
    if frame.opcode().is_control() && frame.payload().len() > 125 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "WebSocket control payload exceeds 125 bytes",
        ));
    }
    Ok(frame)
}
