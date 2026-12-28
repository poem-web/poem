//! The status of a call whose HTTP/2 stream or connection failed.
//!
//! <https://github.com/grpc/grpc/blob/master/doc/PROTOCOL-HTTP2.md#errors>

use std::{error::Error as StdError, io::Error as IoError};

use h2::Reason;

use crate::{Code, Status};

/// Ends the request of a call that is over for the client, resetting the HTTP/2
/// stream with `CANCEL`: hyper takes the reason from the source.
#[derive(Debug, thiserror::Error)]
#[error("the call has ended")]
pub(crate) struct CallEnded(#[source] h2::Error);

impl CallEnded {
    pub(crate) fn new() -> Self {
        Self(Reason::CANCEL.into())
    }
}

/// The status of a call whose response couldn't be read to its end.
pub(crate) fn response_body_error(err: IoError) -> Status {
    client_error(&err).unwrap_or_else(|| Status::from_std_error(err))
}

/// The status of a call the server fails because its request couldn't be read
/// to its end.
///
/// A client gives up on a call by resetting its stream, for whatever reason,
/// or by closing the connection: both cancel the call.
pub(crate) fn request_body_error(err: IoError) -> Status {
    let Some(h2_err) = find_h2_error(&err) else {
        return Status::from_std_error(err);
    };
    let code = if h2_err.is_remote() || is_connection_error(h2_err) {
        Code::Cancelled
    } else {
        code_from_h2_error(h2_err)
    };
    status(code, &err, h2_err)
}

/// The status of a client call that failed with `err`, if that is because of
/// an HTTP/2 error.
pub(crate) fn client_error(err: &(dyn StdError + 'static)) -> Option<Status> {
    let h2_err = find_h2_error(err)?;
    let code = if is_connection_error(h2_err) {
        Code::Unavailable
    } else {
        code_from_h2_error(h2_err)
    };
    Some(status(code, err, h2_err))
}

/// hyper's message only says what it was doing, h2's says what went wrong.
fn status(code: Code, err: &dyn StdError, h2_err: &h2::Error) -> Status {
    Status::new(code).with_message(format!("{err}: {h2_err}"))
}

fn find_h2_error<'a>(err: &'a (dyn StdError + 'static)) -> Option<&'a h2::Error> {
    let mut next = Some(err);
    while let Some(err) = next {
        if let Some(err) = err.downcast_ref::<h2::Error>() {
            return Some(err);
        }
        next = match err.downcast_ref::<IoError>() {
            // Its `source` is the source of the error it wraps, not that
            // error.
            Some(err) => err.get_ref().map(|err| err as &(dyn StdError + 'static)),
            None => err.source(),
        };
    }
    None
}

/// Whether the whole connection failed, rather than a single stream. The
/// reason in a GOAWAY is about the connection, so it doesn't say anything of
/// the calls that were cut by it.
///
/// hyper reports only that reason, not the GOAWAY, to the calls that were still
/// waiting for a stream, so any reason that isn't a RST_STREAM's is one.
fn is_connection_error(err: &h2::Error) -> bool {
    err.is_io() || (err.reason().is_some() && !err.is_reset())
}

/// The code of a call whose stream was reset, as in the gRPC spec. Reasons it
/// doesn't know are `Internal`, as HTTP/2 allows (RFC 9113, section 7).
fn code_from_h2_error(err: &h2::Error) -> Code {
    match err.reason() {
        Some(Reason::REFUSED_STREAM) => Code::Unavailable,
        Some(Reason::CANCEL) => Code::Cancelled,
        Some(Reason::ENHANCE_YOUR_CALM) => Code::ResourceExhausted,
        Some(Reason::INADEQUATE_SECURITY) => Code::PermissionDenied,
        _ => Code::Internal,
    }
}

#[cfg(test)]
mod tests {
    use std::{future::Future, time::Duration};

    use bytes::Bytes;
    use futures_util::StreamExt;
    use h2::{Ping, server::Connection};
    use http_body_util::BodyExt;
    use poem::listener::{Acceptor, Listener};
    use prost::Message;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::{mpsc, oneshot},
    };

    use super::*;
    use crate::{
        ClientConfig, Request, Response, Streaming, client::GrpcClient, codec::ProstCodec,
        server::GrpcServer, service::ClientStreamingService,
    };

    #[derive(Clone, PartialEq, Message)]
    struct TestMsg {
        #[prost(int32, tag = 1)]
        value: i32,
    }

    /// `TestMsg { value: 7 }` in its frame.
    const MESSAGE: Bytes = Bytes::from_static(&[0, 0, 0, 0, 2, 8, 7]);

    const REASONS: [(Reason, Code); 14] = [
        (Reason::NO_ERROR, Code::Internal),
        (Reason::PROTOCOL_ERROR, Code::Internal),
        (Reason::INTERNAL_ERROR, Code::Internal),
        (Reason::FLOW_CONTROL_ERROR, Code::Internal),
        (Reason::SETTINGS_TIMEOUT, Code::Internal),
        (Reason::STREAM_CLOSED, Code::Internal),
        (Reason::FRAME_SIZE_ERROR, Code::Internal),
        (Reason::REFUSED_STREAM, Code::Unavailable),
        (Reason::CANCEL, Code::Cancelled),
        (Reason::COMPRESSION_ERROR, Code::Internal),
        (Reason::CONNECT_ERROR, Code::Internal),
        (Reason::ENHANCE_YOUR_CALM, Code::ResourceExhausted),
        (Reason::INADEQUATE_SECURITY, Code::PermissionDenied),
        (Reason::HTTP_1_1_REQUIRED, Code::Internal),
    ];

    /// How the server ends a call.
    #[derive(Debug, Clone, Copy)]
    enum End {
        Reset(Reason),
        Disconnect,
    }

    /// Runs `fut` while serving `conn`, which does nothing unless polled.
    async fn drive<T>(
        conn: &mut Connection<TcpStream, Bytes>,
        fut: impl Future<Output = T>,
    ) -> Option<T> {
        tokio::pin!(fut);
        loop {
            tokio::select! {
                res = &mut fut => return Some(res),
                req = conn.accept() => { req?.ok()?; }
            }
        }
    }

    /// A client whose server ends its only call with `end`, once the client
    /// has received the response's headers and a message if `respond`, and
    /// before responding otherwise.
    async fn client(end: End, respond: bool) -> GrpcClient {
        client_with_message(MESSAGE, end, respond).await
    }

    /// Like [`client`], with this message in the response.
    async fn client_with_message(message: Bytes, end: End, respond: bool) -> GrpcClient {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cli = connect(&listener);
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut conn = h2::server::handshake(stream).await.unwrap();
            let (_req, mut respond_to) = conn.accept().await.unwrap().unwrap();
            let mut body = None;
            if respond {
                let resp = http::Response::builder()
                    .header("content-type", "application/grpc")
                    .body(())
                    .unwrap();
                let mut stream = respond_to.send_response(resp, false).unwrap();
                stream.send_data(message, false).unwrap();
                body = Some(stream);
                // The client answers a ping after the frames sent before it.
                let mut ping_pong = conn.ping_pong().unwrap();
                drive(&mut conn, ping_pong.ping(Ping::opaque()))
                    .await
                    .unwrap()
                    .unwrap();
            }
            match (end, &mut body) {
                (End::Reset(reason), Some(body)) => body.send_reset(reason),
                (End::Reset(reason), None) => respond_to.send_reset(reason),
                (End::Disconnect, _) => return,
            }
            drive(&mut conn, std::future::pending::<()>()).await;
        });
        cli
    }

    fn connect(listener: &TcpListener) -> GrpcClient {
        let addr = listener.local_addr().unwrap();
        GrpcClient::new(
            ClientConfig::builder()
                .uri(format!("http://{addr}"))
                .build()
                .unwrap(),
        )
    }

    async fn unary(cli: &GrpcClient) -> Result<TestMsg, Status> {
        let codec = ProstCodec::<TestMsg, TestMsg>::default();
        cli.unary("/test.Test/Unary", codec, Request::new(TestMsg::default()))
            .await
            .map(Response::into_inner)
    }

    /// The number of messages received, and the error after them.
    async fn server_streaming(cli: &GrpcClient) -> (usize, Option<Status>) {
        let codec = ProstCodec::<TestMsg, TestMsg>::default();
        let request = Request::new(TestMsg::default());
        let mut stream = match cli
            .server_streaming("/test.Test/ServerStreaming", codec, request)
            .await
        {
            Ok(resp) => resp.into_inner(),
            Err(status) => return (0, Some(status)),
        };
        let mut messages = 0;
        while let Some(res) = stream.next().await {
            match res {
                Ok(_) => messages += 1,
                Err(status) => return (messages, Some(status)),
            }
        }
        (messages, None)
    }

    /// Both kinds of calls fail with `code` when the server ends them with
    /// `end`, whether it has started to respond or not.
    async fn assert_calls_fail(end: End, code: Code) {
        for respond in [true, false] {
            let status = unary(&client(end, respond).await).await.unwrap_err();
            assert_eq!(status.code(), code, "unary, {end:?}, {respond}");

            let (messages, status) = server_streaming(&client(end, respond).await).await;
            assert_eq!(
                messages, respond as usize,
                "server streaming, {end:?}, {respond}"
            );
            assert_eq!(
                status.unwrap().code(),
                code,
                "server streaming, {end:?}, {respond}"
            );
        }
    }

    #[tokio::test]
    async fn server_resets_stream() {
        for (reason, code) in REASONS {
            assert_calls_fail(End::Reset(reason), code).await;
        }
    }

    #[tokio::test]
    async fn server_disconnects() {
        assert_calls_fail(End::Disconnect, Code::Unavailable).await;
    }

    /// A call that has failed for its response stays failed for it: the code of
    /// a lost connection would make the client retry a call that was handled.
    #[tokio::test]
    async fn server_disconnects_after_error() {
        for message in [
            // Not a `TestMsg`
            Bytes::from_static(&[0, 0, 0, 0, 2, 0xff, 0xff]),
            // Two messages
            Bytes::from([MESSAGE, MESSAGE].concat()),
        ] {
            for end in [End::Disconnect, End::Reset(Reason::REFUSED_STREAM)] {
                let cli = client_with_message(message.clone(), end, true).await;
                let status = unary(&cli).await.unwrap_err();
                assert_eq!(status.code(), Code::Internal, "{end:?}: {status}");
            }
        }
    }

    /// The message says why the stream failed, not only that it did.
    #[tokio::test]
    async fn message_has_the_reason() {
        for respond in [true, false] {
            let cli = client(End::Reset(Reason::ENHANCE_YOUR_CALM), respond).await;
            let status = unary(&cli).await.unwrap_err();
            let reason = Reason::ENHANCE_YOUR_CALM.description();
            assert!(status.message().unwrap().contains(reason), "{status}");
        }
    }

    /// Accepts a connection with `settings`, and reads the client's frames
    /// until it has acknowledged them and sent the HEADERS of a call.
    async fn accept_call(listener: &TcpListener, settings: &[u8]) -> TcpStream {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut frame = vec![0, 0, settings.len() as u8, 4, 0, 0, 0, 0, 0];
        frame.extend_from_slice(settings);
        stream.write_all(&frame).await.unwrap();
        stream.read_exact(&mut [0; 24]).await.unwrap();
        let (mut acknowledged, mut called) = (false, false);
        while !(acknowledged && called) {
            let mut head = [0; 9];
            stream.read_exact(&mut head).await.unwrap();
            let len = u32::from_be_bytes([0, head[0], head[1], head[2]]);
            stream.read_exact(&mut vec![0; len as usize]).await.unwrap();
            acknowledged |= head[3..5] == [4, 1];
            called |= head[3] == 1;
        }
        stream
    }

    /// Sends a GOAWAY and keeps the connection open.
    async fn go_away(mut stream: TcpStream, last_stream: u8, reason: Reason) {
        let reason = u32::from(reason) as u8;
        let frame = [
            0,
            0,
            8,
            7,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            last_stream,
            0,
            0,
            0,
            reason,
        ];
        stream.write_all(&frame).await.unwrap();
        let _ = stream.read_to_end(&mut vec![]).await;
    }

    /// A call that a GOAWAY says was not processed is `Unavailable`, whatever
    /// the reason in it.
    #[tokio::test]
    async fn server_goes_away() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cli = connect(&listener);
        tokio::spawn(async move {
            let stream = accept_call(&listener, &[]).await;
            go_away(stream, 0, Reason::ENHANCE_YOUR_CALM).await;
        });
        let status = unary(&cli).await.unwrap_err();
        assert_eq!(status.code(), Code::Unavailable, "{status}");
    }

    /// So is a call that was still waiting for the server to allow another
    /// stream, for which hyper only reports the reason of the GOAWAY.
    #[tokio::test]
    async fn server_goes_away_before_queued_call() {
        for (reason, _) in REASONS {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let cli = connect(&listener);
            let first = tokio::spawn({
                let cli = cli.clone();
                async move { unary(&cli).await }
            });
            // MAX_CONCURRENT_STREAMS is 1.
            let stream = accept_call(&listener, &[0, 3, 0, 0, 0, 1]).await;
            let queued = tokio::spawn(async move { unary(&cli).await });
            // Nothing tells when it is queued. If it weren't yet, it would
            // time out below, connecting to a server that doesn't answer.
            tokio::time::sleep(Duration::from_millis(50)).await;
            let server = tokio::spawn(go_away(stream, 1, reason));
            let status = tokio::time::timeout(Duration::from_secs(10), queued)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err();
            assert_eq!(status.code(), Code::Unavailable, "{reason:?}: {status}");
            first.abort();
            server.abort();
        }
    }

    /// A client whose server answers its only call with `content_type` and
    /// `messages`, ending the response if `ok`, and then reads the request.
    /// How that ends is sent to the receiver: `None` for a clean end.
    async fn observed_client(
        content_type: &'static str,
        messages: Bytes,
        ok: bool,
    ) -> (GrpcClient, oneshot::Receiver<Option<Reason>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cli = connect(&listener);
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut conn = h2::server::handshake(stream).await.unwrap();
            let (req, mut respond_to) = conn.accept().await.unwrap().unwrap();
            let resp = http::Response::builder()
                .header("content-type", content_type)
                .body(())
                .unwrap();
            let mut stream = respond_to.send_response(resp, false).unwrap();
            stream.send_data(messages, false).unwrap();
            if ok {
                let mut trailers = http::HeaderMap::new();
                trailers.insert("grpc-status", "0".parse().unwrap());
                stream.send_trailers(trailers).unwrap();
            }
            let mut body = req.into_body();
            let end = drive(&mut conn, async move {
                loop {
                    match body.data().await {
                        Some(Ok(data)) => {
                            let _ = body.flow_control().release_capacity(data.len());
                        }
                        Some(Err(err)) => return err.reason(),
                        None => return None,
                    }
                }
            })
            .await;
            let _ = tx.send(end.unwrap());
        });
        (cli, rx)
    }

    /// A request whose messages never end: it sends one every 10 ms, or none.
    fn endless_request(sends: bool) -> Request<Streaming<TestMsg>> {
        if !sends {
            return Request::new_streaming(futures_util::stream::pending());
        }
        Request::new_streaming(futures_util::stream::repeat(()).then(|()| async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            Ok(TestMsg::default())
        }))
    }

    async fn assert_cancelled(end: oneshot::Receiver<Option<Reason>>) {
        let end = tokio::time::timeout(Duration::from_secs(5), end)
            .await
            .expect("the request goes on")
            .unwrap();
        assert_eq!(end, Some(Reason::CANCEL));
    }

    /// Once a client-streaming call has returned, the server is told not to
    /// expect more messages.
    #[tokio::test]
    async fn request_ends_with_client_streaming_call() {
        for sends in [true, false] {
            for (content_type, messages, ok, code) in [
                ("text/html", Bytes::new(), false, Code::Unknown),
                (
                    "application/grpc",
                    Bytes::from_static(&[0, 0, 0, 0, 2, 0xff, 0xff]),
                    false,
                    Code::Internal,
                ),
                // The server doesn't need the other messages.
                ("application/grpc", MESSAGE, true, Code::Ok),
            ] {
                let (cli, end) = observed_client(content_type, messages, ok).await;
                let codec = ProstCodec::<TestMsg, TestMsg>::default();
                let res = cli
                    .client_streaming("/test.Test/ClientStreaming", codec, endless_request(sends))
                    .await;
                let res_code = res.map_or_else(|status| status.code(), |_| Code::Ok);
                assert_eq!(res_code, code);
                assert_cancelled(end).await;
            }
        }
    }

    /// Once the responses of a bidirectional call have ended or are dropped,
    /// too.
    #[tokio::test]
    async fn request_ends_with_bidirectional_call() {
        for sends in [true, false] {
            for (messages, ok, keep) in [
                // Dropped
                (MESSAGE, false, false),
                // Ended, but not dropped
                (MESSAGE, true, true),
                // Failed, but not dropped
                (
                    Bytes::from_static(&[0, 0, 0, 0, 2, 8, 7, 0, 0, 0, 0, 2, 0xff, 0xff]),
                    false,
                    true,
                ),
            ] {
                let (cli, end) = observed_client("application/grpc", messages, ok).await;
                let codec = ProstCodec::<TestMsg, TestMsg>::default();
                let mut responses = cli
                    .bidirectional_streaming(
                        "/test.Test/BidirectionalStreaming",
                        codec,
                        endless_request(sends),
                    )
                    .await
                    .unwrap()
                    .into_inner();
                assert_eq!(responses.next().await.unwrap().unwrap().value, 7);
                if keep {
                    match responses.next().await {
                        None => assert!(ok),
                        Some(res) => assert_eq!(res.unwrap_err().code(), Code::Internal),
                    }
                    assert_cancelled(end).await;
                } else {
                    drop(responses);
                    assert_cancelled(end).await;
                }
            }
        }
    }

    /// A request goes on while its responses are being read.
    #[tokio::test]
    async fn request_goes_on_during_call() {
        let (cli, mut end) = observed_client("application/grpc", MESSAGE, false).await;
        let codec = ProstCodec::<TestMsg, TestMsg>::default();
        let request = Request::new_streaming(futures_util::stream::iter(0..20).then(|_| async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            Ok(TestMsg::default())
        }));
        let responses = cli
            .bidirectional_streaming("/test.Test/BidirectionalStreaming", codec, request)
            .await
            .unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(5), &mut end).await;
        assert_eq!(ended.unwrap().unwrap(), None);
        drop(responses);
    }

    /// The handler of an in-process server sees a cancelled call as well.
    #[tokio::test]
    async fn request_ends_with_in_process_call() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let cli = GrpcClient::from_endpoint(poem::endpoint::make(move |mut req: poem::Request| {
            let tx = tx.clone();
            async move {
                let mut body: crate::client::BoxBody = req.take_body().into();
                tokio::spawn(async move {
                    while let Some(frame) = body.frame().await {
                        if let Err(err) = frame {
                            let _ = tx.send(request_body_error(err).code());
                        }
                    }
                });
                poem::Response::builder().content_type("text/html").finish()
            }
        }));
        let codec = ProstCodec::<TestMsg, TestMsg>::default();
        let res = cli
            .client_streaming("/test.Test/ClientStreaming", codec, endless_request(false))
            .await;
        assert_eq!(res.unwrap_err().code(), Code::Unknown);
        let code = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
        assert_eq!(code.expect("the request goes on"), Some(Code::Cancelled));
    }

    /// Reports what its request stream yields.
    struct Observer(mpsc::UnboundedSender<Result<TestMsg, Status>>);

    impl ClientStreamingService<TestMsg> for Observer {
        type Response = TestMsg;

        async fn call(
            &self,
            request: Request<Streaming<TestMsg>>,
        ) -> Result<Response<TestMsg>, Status> {
            let mut stream = request.into_inner();
            while let Some(res) = stream.next().await {
                let _ = self.0.send(res);
            }
            Ok(Response::new(TestMsg::default()))
        }
    }

    /// The code of the error a handler reads from its request stream after
    /// the client ends the call with `end`.
    async fn server_code(end: End) -> Code {
        let acceptor = poem::listener::TcpListener::bind("127.0.0.1:0")
            .into_acceptor()
            .await
            .unwrap();
        let addr = *acceptor.local_addr()[0].as_socket_addr().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        tokio::spawn(
            poem::Server::new_with_acceptor(acceptor).run(poem::endpoint::make(move |req| {
                let service = Observer(tx.clone());
                async move {
                    GrpcServer::new(ProstCodec::<TestMsg, TestMsg>::default(), None, &[])
                        .client_streaming(service, req)
                        .await
                }
            })),
        );

        let stream = TcpStream::connect(addr).await.unwrap();
        let (mut cli, conn) = h2::client::handshake(stream).await.unwrap();
        let conn = tokio::spawn(conn);
        let req = http::Request::post(format!("http://{addr}/test.Test/ClientStreaming"))
            .header("content-type", "application/grpc")
            .body(())
            .unwrap();
        let (_resp, mut body) = cli.send_request(req, false).unwrap();
        body.send_data(MESSAGE, false).unwrap();
        assert_eq!(rx.recv().await.unwrap().unwrap().value, 7);
        match end {
            End::Reset(reason) => body.send_reset(reason),
            End::Disconnect => conn.abort(),
        }
        rx.recv().await.unwrap().unwrap_err().code()
    }

    /// Any error the client ends a request with cancels the call.
    #[tokio::test]
    async fn client_cancels() {
        for end in [
            End::Reset(Reason::CANCEL),
            End::Reset(Reason::NO_ERROR),
            End::Reset(Reason::INTERNAL_ERROR),
            End::Reset(Reason::REFUSED_STREAM),
            End::Disconnect,
        ] {
            let code = tokio::time::timeout(Duration::from_secs(10), server_code(end))
                .await
                .unwrap();
            assert_eq!(code, Code::Cancelled, "{end:?}");
        }
    }

    /// Errors that don't come from HTTP/2, e.g. from a middleware's body.
    #[test]
    fn other_errors() {
        for status in [
            response_body_error(IoError::other("failed")),
            request_body_error(IoError::other("failed")),
        ] {
            assert_eq!(status.code(), Code::Internal);
            assert_eq!(status.message(), Some("failed"));
        }
        assert!(client_error(&IoError::other("failed")).is_none());
    }
}
