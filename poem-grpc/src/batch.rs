//! Several messages in one DATA frame.

use std::{
    io::Error as IoError,
    pin::Pin,
    task::{Context, Poll},
};

use bytes::{Bytes, BytesMut};
use http_body_util::BodyExt;
use hyper::body::{Body as HttpBody, Frame};

use crate::client::BoxBody;

/// The size from which a DATA frame isn't added to, the one tonic uses.
const MAX_BATCH_SIZE: usize = 32 * 1024;

/// Joins the messages of `body` that are ready at once into one DATA frame,
/// without waiting for more.
///
/// h2 closes the connection, failing all of its calls, when it has received too
/// many DATA frames of less than 256 bytes that aren't read yet.
pub(crate) fn batch_messages(body: BoxBody) -> BoxBody {
    BodyExt::boxed(Batches {
        body,
        batch: BytesMut::new(),
        next: None,
    })
}

struct Batches {
    body: BoxBody,
    batch: BytesMut,
    /// What `body` returned after the messages in `batch`.
    next: Option<Option<Result<Frame<Bytes>, IoError>>>,
}

impl HttpBody for Batches {
    type Data = Bytes;
    type Error = IoError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, IoError>>> {
        let this = &mut *self;
        while this.next.is_none() && this.batch.len() < MAX_BATCH_SIZE {
            match Pin::new(&mut this.body).poll_frame(cx) {
                Poll::Ready(Some(Ok(frame))) => match frame.into_data() {
                    // Not worth a copy.
                    Ok(data) if data.len() >= MAX_BATCH_SIZE => {
                        this.next = Some(Some(Ok(Frame::data(data))));
                    }
                    Ok(data) => this.batch.extend_from_slice(&data),
                    Err(frame) => this.next = Some(Some(Ok(frame))),
                },
                Poll::Ready(end) => this.next = Some(end),
                Poll::Pending if this.batch.is_empty() => return Poll::Pending,
                Poll::Pending => break,
            }
        }
        if !this.batch.is_empty() {
            return Poll::Ready(Some(Ok(Frame::data(this.batch.split().freeze()))));
        }
        Poll::Ready(this.next.take().flatten())
    }
}

#[cfg(test)]
mod tests {
    use futures_util::{StreamExt, TryStreamExt, stream};
    use http_body_util::StreamBody;
    use poem::{
        Server,
        listener::{Acceptor, Listener, TcpListener},
    };
    use sync_wrapper::SyncStream;

    use super::*;
    use crate::{
        ClientConfig, Code, Request, Response, Status, Streaming,
        client::GrpcClient,
        codec::ProstCodec,
        server::GrpcServer,
        service::{ClientStreamingService, ServerStreamingService},
    };

    /// The size of a DATA frame, or how the body ends.
    #[derive(Debug, PartialEq)]
    enum Item {
        Data(usize),
        Trailers,
        Error,
        Pending,
    }

    fn body(items: Vec<Item>) -> BoxBody {
        let frames = stream::iter(items).then(|item| async move {
            match item {
                Item::Data(size) => Ok(Frame::data(Bytes::from(vec![1; size]))),
                Item::Trailers => Ok(Frame::trailers(Default::default())),
                Item::Error => Err(IoError::other("failed")),
                Item::Pending => {
                    tokio::task::yield_now().await;
                    Ok(Frame::data(Bytes::from_static(&[1])))
                }
            }
        });
        BodyExt::boxed(StreamBody::new(SyncStream::new(frames)))
    }

    #[tokio::test]
    async fn batches() {
        use Item::*;

        const MAX: usize = MAX_BATCH_SIZE;
        for (items, expected) in [
            (vec![], vec![]),
            (vec![Trailers], vec![Trailers]),
            (vec![Data(1), Data(2)], vec![Data(3)]),
            (vec![Data(1), Data(2), Trailers], vec![Data(3), Trailers]),
            (vec![Data(1), Data(2), Error], vec![Data(3), Error]),
            // Doesn't wait: the message after it is one byte.
            (vec![Data(1), Data(2), Pending], vec![Data(3), Data(1)]),
            (
                vec![Data(MAX - 1), Data(2), Data(3)],
                vec![Data(MAX + 1), Data(3)],
            ),
            (vec![Data(MAX), Data(1)], vec![Data(MAX), Data(1)]),
            (
                vec![Data(1), Data(MAX), Data(1), Trailers],
                vec![Data(1), Data(MAX), Data(1), Trailers],
            ),
        ] {
            let mut body = batch_messages(body(items));
            let mut frames = Vec::new();
            while let Some(frame) = body.frame().await {
                frames.push(match frame.map(Frame::into_data) {
                    Ok(Ok(data)) => Data(data.len()),
                    Ok(Err(_)) => Trailers,
                    Err(_) => Error,
                });
            }
            assert_eq!(frames, expected);
        }
    }

    type Codec = ProstCodec<i32, i32>;

    struct Count;

    impl ClientStreamingService<i32> for Count {
        type Response = i32;

        async fn call(&self, request: Request<Streaming<i32>>) -> Result<Response<i32>, Status> {
            let mut messages = request.into_inner();
            let mut count = 0;
            while messages.try_next().await?.is_some() {
                count += 1;
            }
            Ok(Response::new(count))
        }
    }

    impl ServerStreamingService<i32> for Count {
        type Response = i32;

        async fn call(&self, request: Request<i32>) -> Result<Response<Streaming<i32>>, Status> {
            Ok(Response::new_streaming(stream::iter(
                (0..request.into_inner()).map(Ok),
            )))
        }
    }

    /// Many small messages, more than h2 takes in frames of their own.
    #[tokio::test]
    async fn many_small_messages() {
        const COUNT: i32 = 50_000;

        let app = poem::Route::new()
            .at(
                "/upload",
                poem::endpoint::make(|req| async {
                    GrpcServer::new(Codec::default(), None, &[])
                        .client_streaming(Count, req)
                        .await
                }),
            )
            .at(
                "/download",
                poem::endpoint::make(|req| async {
                    GrpcServer::new(Codec::default(), None, &[])
                        .server_streaming(Count, req)
                        .await
                }),
            );
        let acceptor = TcpListener::bind("127.0.0.1:0")
            .into_acceptor()
            .await
            .unwrap();
        let addr = *acceptor.local_addr()[0].as_socket_addr().unwrap();
        tokio::spawn(Server::new_with_acceptor(acceptor).run(app));
        let cli = GrpcClient::new(
            ClientConfig::builder()
                .uri(format!("http://{addr}"))
                .build()
                .unwrap(),
        );

        let request = Request::new_streaming(stream::iter((0..COUNT).map(Ok)));
        let resp = cli
            .client_streaming("/upload", Codec::default(), request)
            .await;
        assert_eq!(resp.unwrap().into_inner(), COUNT);

        let messages = cli
            .server_streaming("/download", Codec::default(), Request::new(COUNT))
            .await
            .unwrap()
            .into_inner();
        // Read slowly at first, so that many of them wait.
        let count = messages
            .try_fold(0, |count, value| async move {
                assert_eq!(value, count);
                if count == 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
                Ok(count + 1)
            })
            .await;
        assert_eq!(count.unwrap(), COUNT);

        let status = Status::new(Code::Aborted);
        let request = Request::new_streaming(stream::iter([Ok(1), Err(status)]));
        let resp = cli
            .client_streaming("/upload", Codec::default(), request)
            .await;
        assert_eq!(resp.unwrap_err().code(), Code::Aborted);
    }
}
