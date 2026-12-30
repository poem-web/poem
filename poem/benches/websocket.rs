//! Measure verified WebSocket echoes on a single loopback connection.

use std::{cell::Cell, net::SocketAddr, time::Instant};

use futures_util::{SinkExt, StreamExt};
use http::header::SEC_WEBSOCKET_EXTENSIONS;
use poem::{
    IntoResponse, Request, Server, handler,
    listener::{Acceptor, Listener, TcpListener},
    web::websocket::WebSocket,
};
use tokio_tungstenite::{connect_async_with_config, tungstenite::client::IntoClientRequest};
use tokio_util::io::{InspectReader, InspectWriter};
use yawc::{Frame, Options, Role};

const WARMUP: usize = 100;
const ECHOES: usize = 2000;
const ROUNDS: usize = 9;
const MODES: [&str; 3] = ["tungstenite", "yawc", "deflate"];

#[handler]
async fn echo(ws: WebSocket, req: &Request) -> impl IntoResponse {
    let ws = match req.uri().path() {
        "/yawc" => ws.yawc(),
        "/deflate" => ws.yawc_with_compression(),
        _ => ws,
    };
    ws.on_upgrade(|mut stream| async move {
        while let Some(Ok(message)) = stream.next().await {
            if message.is_close() || stream.send(message).await.is_err() {
                break;
            }
        }
    })
}

async fn sample(addr: SocketAddr, mode: &str, data: &Frame) -> (f64, usize) {
    let mut request = format!("ws://{addr}/{mode}").into_client_request().unwrap();
    request.headers_mut().insert(
        SEC_WEBSOCKET_EXTENSIONS,
        "permessage-deflate".parse().unwrap(),
    );
    let (socket, response) = connect_async_with_config(request, None, true)
        .await
        .unwrap();
    let extension = response
        .headers()
        .get(SEC_WEBSOCKET_EXTENSIONS)
        .map(|v| v.to_str().unwrap());
    assert_eq!(extension.is_some(), mode == "deflate");

    // Count WebSocket bytes in both directions, excluding HTTP and TCP overhead.
    let bytes = Cell::new(0);
    let count = |buf: &[u8]| bytes.set(bytes.get() + buf.len());
    let io = InspectWriter::new(InspectReader::new(socket.into_inner(), count), count);
    let mut client = yawc::WebSocket::from_stream_with_extensions(
        io,
        Role::Client,
        extension,
        Options::default().with_low_latency_compression(),
    )
    .unwrap();
    let mut start = Instant::now();
    for i in 0..WARMUP + ECHOES {
        if i == WARMUP {
            bytes.set(0);
            start = Instant::now();
        }
        client.send(data.clone()).await.unwrap();
        let reply = client.next_frame().await.unwrap();
        assert_eq!(reply.opcode(), data.opcode());
        assert_eq!(reply.payload(), data.payload());
    }
    (
        start.elapsed().as_secs_f64() * 1e6 / ECHOES as f64,
        bytes.get() / ECHOES,
    )
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let acceptor = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .into_acceptor()
        .await
        .unwrap();
    let addr = *acceptor.local_addr()[0].as_socket_addr().unwrap();
    let server = tokio::spawn(Server::new_with_acceptor(acceptor).run(echo));
    let mut seed = 42u32;
    let noise = (0..4096)
        .map(|_| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 24) as u8
        })
        .collect::<Vec<_>>();
    let records = (0..100)
        .map(|id| serde_json::json!({"id": id, "value": id * 31}))
        .collect::<Vec<_>>();
    for (name, data) in [
        ("64B repeated", Frame::binary(vec![b'a'; 64])),
        ("4KiB repeated", Frame::binary(vec![b'a'; 4096])),
        ("4KiB noise", Frame::binary(noise)),
        (
            "JSON text",
            Frame::text(serde_json::to_string(&records).unwrap()),
        ),
    ] {
        let mut results = [(); MODES.len()].map(|_| Vec::new());
        for round in 0..ROUNDS {
            for i in 0..MODES.len() {
                let index = (round + i) % MODES.len();
                results[index].push(sample(addr, MODES[index], &data).await);
            }
        }
        for (mode, mut samples) in MODES.into_iter().zip(results) {
            samples.sort_by(|a, b| a.0.total_cmp(&b.0));
            let (median, bytes) = samples[ROUNDS / 2];
            println!(
                "{name:15} {mode:12} {median:.2} us/echo ({:.2}..{:.2}), {bytes} bytes/echo",
                samples[0].0,
                samples[ROUNDS - 1].0
            );
        }
    }
    server.abort();
}
