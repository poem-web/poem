#![cfg(all(feature = "websocket", feature = "server"))]

use std::net::Ipv4Addr;

use futures_util::{SinkExt, StreamExt};
use http::header::{HeaderValue, SEC_WEBSOCKET_EXTENSIONS, SEC_WEBSOCKET_PROTOCOL};
use poem::{
    FromRequest, Server,
    endpoint::make,
    listener::{Acceptor, Listener, TcpListener},
    web::websocket::{Message, WebSocket, WebSocketStream},
};
use tokio::{net::TcpStream, sync::mpsc};
use tokio_tungstenite::{
    client_async,
    tungstenite::{Message as ClientMessage, client::IntoClientRequest},
};

const DEFLATE: &str = "permessage-deflate";

async fn connect(
    configure: fn(WebSocket) -> WebSocket,
    offers: &[&str],
) -> (
    WebSocketStream,
    tokio_tungstenite::WebSocketStream<TcpStream>,
    Option<HeaderValue>,
) {
    let (tx, mut rx) = mpsc::channel(1);
    let endpoint = make(move |req| {
        let tx = tx.clone();
        async move {
            let ws = WebSocket::from_request_without_body(&req).await.unwrap();
            configure(ws)
                .protocols(["echo"])
                .on_upgrade(move |stream| async move {
                    tx.send(stream).await.unwrap();
                })
                .boxed()
        }
    });
    let acceptor = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .into_acceptor()
        .await
        .unwrap();
    let addr = *acceptor.local_addr()[0].as_socket_addr().unwrap();
    let server = tokio::spawn(Server::new_with_acceptor(acceptor).run(endpoint));
    let mut request = format!("ws://{addr}").into_client_request().unwrap();
    request
        .headers_mut()
        .insert(SEC_WEBSOCKET_PROTOCOL, "other, echo".parse().unwrap());
    for offer in offers {
        request
            .headers_mut()
            .append(SEC_WEBSOCKET_EXTENSIONS, offer.parse().unwrap());
    }
    let (client, response) = client_async(request, TcpStream::connect(addr).await.unwrap())
        .await
        .unwrap();
    assert_eq!(response.headers()[SEC_WEBSOCKET_PROTOCOL], "echo");
    let stream = rx.recv().await.unwrap();
    server.abort();
    (
        stream,
        client,
        response.headers().get(SEC_WEBSOCKET_EXTENSIONS).cloned(),
    )
}

async fn plain(configure: fn(WebSocket) -> WebSocket, offers: &[&str]) {
    let (mut stream, mut client, extension) = connect(configure, offers).await;
    assert_eq!(extension, None);
    client.send(ClientMessage::text("hello")).await.unwrap();
    assert_eq!(
        stream.next().await.unwrap().unwrap(),
        Message::text("hello")
    );
    stream.send(Message::binary([0, 255])).await.unwrap();
    assert_eq!(
        client.next().await.unwrap().unwrap(),
        ClientMessage::binary(vec![0, 255])
    );
}

#[tokio::test]
async fn default_ignores_compression_offer() {
    plain(|ws| ws, &[DEFLATE]).await;
}

#[cfg(all(feature = "websocket-yawc", not(target_arch = "wasm32")))]
mod yawc_backend {
    use poem::web::websocket::{CloseCode, WebSocketConfig};
    use tokio::io::AsyncWriteExt;
    use yawc::{Frame, OpCode, Options, Role};

    use super::*;

    #[tokio::test]
    async fn fallback() {
        plain(WebSocket::yawc, &[DEFLATE]).await;
        for offers in [
            &[][..],
            &["permessage-deflate; server_max_window_bits=8"],
            &["permessage-deflate; client_max_window_bits; client_max_window_bits"],
            &["permessage-deflate; unknown"],
        ] {
            plain(WebSocket::yawc_with_compression, offers).await;
        }
        plain(
            |ws| {
                ws.yawc_with_compression()
                    .config(WebSocketConfig::default().accept_unmasked_frames(true))
            },
            &[DEFLATE],
        )
        .await;
        plain(
            |ws| {
                ws.config(WebSocketConfig::default().max_write_buffer_size(256 * 1024))
                    .yawc_with_compression()
            },
            &[DEFLATE],
        )
        .await;
    }

    #[tokio::test]
    async fn compressed_frames() {
        let (mut stream, client, extension) = connect(
            WebSocket::yawc_with_compression,
            &[
                "other, permessage-deflate; server_max_window_bits=8",
                "permessage-deflate; client_max_window_bits",
            ],
        )
        .await;
        let extension = extension.unwrap();
        let extension = extension.to_str().unwrap();
        assert!(extension.starts_with(DEFLATE));
        assert!(extension.contains("server_no_context_takeover"));
        assert!(extension.contains("client_no_context_takeover"));

        let mut io = client.into_inner();
        // Raw DEFLATE of "Hello", fragmented with a zero mask and RSV1 on
        // the first frame only. This input is independent of yawc's encoder.
        io.write_all(&[
            0x41, 0x83, 0, 0, 0, 0, 0xf2, 0x48, 0xcd, 0x80, 0x84, 0, 0, 0, 0, 0xc9, 0xc9, 0x07, 0,
        ])
        .await
        .unwrap();
        let hello = stream.next().await.unwrap().unwrap();
        assert_eq!(hello, Message::text("Hello"));
        stream.send(hello).await.unwrap();
        let mut first = [0];
        assert_eq!(io.peek(&mut first).await.unwrap(), 1);
        assert_eq!(first, [0xc1]);

        let mut client = yawc::WebSocket::from_stream_with_extensions(
            io,
            Role::Client,
            Some(extension),
            Options::default().with_low_latency_compression(),
        )
        .unwrap();
        assert_eq!(client.next_frame().await.unwrap().payload(), "Hello");
        let binary = vec![255; 4096];
        client.send(Frame::binary(binary.clone())).await.unwrap();
        let message = stream.next().await.unwrap().unwrap();
        assert_eq!(message, Message::binary(binary.clone()));
        stream.send(message).await.unwrap();
        let reply = client.next_frame().await.unwrap();
        assert_eq!(reply.opcode(), OpCode::Binary);
        assert_eq!(reply.payload(), &binary);
    }

    #[tokio::test]
    async fn limits_and_protocol_errors_reach_the_stream() {
        fn limited(ws: WebSocket) -> WebSocket {
            ws.yawc_with_compression().config(
                WebSocketConfig::default()
                    .max_frame_size(Some(64))
                    .max_message_size(Some(80)),
            )
        }
        let (mut stream, mut client, _) = connect(limited, &[]).await;
        assert_eq!(stream.get_config().max_frame_size, Some(64));
        client
            .send(ClientMessage::binary(vec![0; 64]))
            .await
            .unwrap();
        assert_eq!(
            stream.next().await.unwrap().unwrap(),
            Message::binary(vec![0; 64])
        );
        client
            .send(ClientMessage::binary(vec![0; 65]))
            .await
            .unwrap();
        assert!(stream.next().await.unwrap().is_err());

        // A message limit below the frame limit must also stop inflation
        // of a single frame. These two streams expand to 64 and 65 bytes.
        let (mut stream, mut client, extension) = connect(
            |ws| {
                ws.config(WebSocketConfig::default().max_message_size(Some(64)))
                    .yawc_with_compression()
            },
            &[DEFLATE],
        )
        .await;
        assert!(extension.is_some());
        client
            .get_mut()
            .write_all(&[
                0xc2, 0x86, 0, 0, 0, 0, 0x4a, 0x4c, 0xa4, 0x0c, 0, 0, 0xc2, 0x86, 0, 0, 0, 0, 0x4a,
                0x4c, 0xa4, 0x10, 0, 0,
            ])
            .await
            .unwrap();
        assert_eq!(
            stream.next().await.unwrap().unwrap(),
            Message::binary(vec![b'a'; 64])
        );
        assert!(stream.next().await.unwrap().is_err());

        // Invalid UTF-8 and unmasked data must both fail the connection.
        for bytes in [&[0x81, 0x81, 0, 0, 0, 0, 0xff][..], &[0x82, 1, 1]] {
            let (mut stream, mut client, extension) = connect(limited, &[DEFLATE]).await;
            assert!(extension.is_some());
            client.get_mut().write_all(bytes).await.unwrap();
            assert!(stream.next().await.unwrap().is_err());
            assert!(stream.next().await.is_none());
        }

        let (mut stream, client, extension) = connect(limited, &[DEFLATE]).await;
        let mut client = yawc::WebSocket::from_stream_with_extensions(
            client.into_inner(),
            Role::Client,
            Some(extension.unwrap().to_str().unwrap()),
            Options::default()
                .with_low_latency_compression()
                .with_max_fragment_size(40),
        )
        .unwrap();
        for len in [80, 81] {
            client.send(Frame::binary(vec![1; len])).await.unwrap();
            let result = stream.next().await.unwrap();
            if len == 80 {
                assert_eq!(result.unwrap(), Message::binary(vec![1; len]));
            } else {
                assert!(result.is_err());
            }
        }
    }

    #[tokio::test]
    async fn unnegotiated_compression_and_abrupt_eof_are_errors() {
        let (mut stream, mut client, _) = connect(WebSocket::yawc_with_compression, &[]).await;
        // A compressed frame is invalid after fallback to plain WebSocket.
        client
            .get_mut()
            .write_all(&[0xc2, 0x81, 0, 0, 0, 0, 0])
            .await
            .unwrap();
        assert!(stream.next().await.unwrap().is_err());
        assert!(stream.next().await.is_none());

        let (mut stream, client, _) = connect(WebSocket::yawc, &[]).await;
        drop(client);
        assert!(stream.next().await.unwrap().is_err());
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn control_frames() {
        let (mut stream, mut client, _) = connect(WebSocket::yawc, &[]).await;
        client
            .send(ClientMessage::Ping("abc".into()))
            .await
            .unwrap();
        assert_eq!(stream.next().await.unwrap().unwrap(), Message::ping(b"abc"));
        stream.flush().await.unwrap();
        assert_eq!(
            client.next().await.unwrap().unwrap(),
            ClientMessage::Pong("abc".into())
        );
        stream.send(Message::ping(b"ok")).await.unwrap();
        assert_eq!(
            client.next().await.unwrap().unwrap(),
            ClientMessage::Ping("ok".into())
        );
        client.flush().await.unwrap();
        assert_eq!(stream.next().await.unwrap().unwrap(), Message::pong(b"ok"));
        let close = Message::close_with(CloseCode::Reserved(4001), "bye");
        client.send(close.clone().into()).await.unwrap();
        assert_eq!(stream.next().await.unwrap().unwrap(), close);
        stream.close().await.unwrap();
        assert_eq!(
            client.next().await.unwrap().unwrap(),
            ClientMessage::from(close)
        );
        assert!(stream.next().await.is_none());

        let (mut stream, mut client, _) = connect(WebSocket::yawc, &[]).await;
        stream.send(Message::close()).await.unwrap();
        assert_eq!(
            client.next().await.unwrap().unwrap(),
            ClientMessage::Close(None)
        );
    }
}
