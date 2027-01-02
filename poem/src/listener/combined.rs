use std::{
    pin::Pin,
    task::{Context, Poll, ready},
};

use futures_util::future::Either;
use http::{Extensions, uri::Scheme};
use pin_project_lite::pin_project;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf, Result as IoResult};

use crate::{
    listener::{Acceptor, Listener},
    web::{LocalAddr, RemoteAddr},
};

/// Listener for the [`Listener::combine`](crate::listener::Listener::combine)
/// and [`AcceptorExt::combine`](crate::listener::AcceptorExt::combine) method.
pub struct Combined<A, B> {
    a: A,
    b: B,
}

impl<A, B> Combined<A, B> {
    pub(crate) fn new(a: A, b: B) -> Self {
        Combined { a, b }
    }
}

impl<A: Listener, B: Listener> Listener for Combined<A, B> {
    type Acceptor = Combined<A::Acceptor, B::Acceptor>;

    async fn into_acceptor(self) -> IoResult<Self::Acceptor> {
        Ok(Combined {
            a: self.a.into_acceptor().await?,
            b: self.b.into_acceptor().await?,
        })
    }
}

impl<A: Acceptor, B: Acceptor> Acceptor for Combined<A, B> {
    type Io = CombinedStream<A::Io, B::Io>;
    type EstablishFut = CombinedEstablishFuture<A::EstablishFut, B::EstablishFut>;

    fn local_addr(&self) -> Vec<LocalAddr> {
        self.a
            .local_addr()
            .into_iter()
            .chain(self.b.local_addr())
            .collect()
    }

    async fn accept(&mut self) -> IoResult<(LocalAddr, RemoteAddr, Self::EstablishFut)> {
        tokio::select! {
            res = self.a.accept() => {
                let (local_addr, remote_addr, establish) = res?;
                let establish = CombinedEstablishFuture {
                    inner: Either::Left(establish)
                };
                Ok((local_addr, remote_addr, establish))
            }
            res = self.b.accept() => {
                let (local_addr, remote_addr, establish) = res?;
                let establish = CombinedEstablishFuture {
                    inner: Either::Right(establish)
                };
                Ok((local_addr, remote_addr, establish))
            }
        }
    }
}

pin_project! {
    pub struct CombinedEstablishFuture<A, B> {
        #[pin]
        inner: Either<A, B>
    }
}

impl<
    A: Future<Output = IoResult<(IoA, Scheme, Extensions)>>,
    B: Future<Output = IoResult<(IoB, Scheme, Extensions)>>,
    IoA,
    IoB,
> Future for CombinedEstablishFuture<A, B>
{
    type Output = IoResult<(CombinedStream<IoA, IoB>, Scheme, Extensions)>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.project().inner.as_pin_mut() {
            Either::Left(inner) => {
                Poll::Ready(ready!(inner.poll(cx)).map(|(stream, scheme, extensions)| {
                    (CombinedStream::A(stream), scheme, extensions)
                }))
            }
            Either::Right(inner) => {
                Poll::Ready(ready!(inner.poll(cx)).map(|(stream, scheme, extensions)| {
                    (CombinedStream::B(stream), scheme, extensions)
                }))
            }
        }
    }
}

/// A IO stream for CombinedAcceptor.
pub enum CombinedStream<A, B> {
    #[allow(missing_docs)]
    A(A),
    #[allow(missing_docs)]
    B(B),
}

impl<A, B> AsyncRead for CombinedStream<A, B>
where
    A: AsyncRead + Send + Unpin + 'static,
    B: AsyncRead + Send + Unpin + 'static,
{
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<IoResult<()>> {
        let this = &mut *self;
        match this {
            CombinedStream::A(a) => Pin::new(a).poll_read(cx, buf),
            CombinedStream::B(b) => Pin::new(b).poll_read(cx, buf),
        }
    }
}

impl<A, B> AsyncWrite for CombinedStream<A, B>
where
    A: AsyncWrite + Send + Unpin + 'static,
    B: AsyncWrite + Send + Unpin + 'static,
{
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<IoResult<usize>> {
        let this = &mut *self;
        match this {
            CombinedStream::A(a) => Pin::new(a).poll_write(cx, buf),
            CombinedStream::B(b) => Pin::new(b).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<IoResult<()>> {
        let this = &mut *self;
        match this {
            CombinedStream::A(a) => Pin::new(a).poll_flush(cx),
            CombinedStream::B(b) => Pin::new(b).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<IoResult<()>> {
        let this = &mut *self;
        match this {
            CombinedStream::A(a) => Pin::new(a).poll_shutdown(cx),
            CombinedStream::B(b) => Pin::new(b).poll_shutdown(cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
    };

    use super::*;
    use crate::listener::TcpListener;

    #[tokio::test]
    async fn combined() {
        let listener =
            TcpListener::bind("127.0.0.1:3001").combine(TcpListener::bind("127.0.0.1:3002"));
        let mut acceptor = listener.into_acceptor().await.unwrap();

        tokio::spawn(async move {
            let mut stream = TcpStream::connect("127.0.0.1:3001").await.unwrap();
            stream.write_i32(10).await.unwrap();

            let mut stream = TcpStream::connect("127.0.0.1:3002").await.unwrap();
            stream.write_i32(20).await.unwrap();
        });

        let (_, _, establish) = acceptor.accept().await.unwrap();
        let (mut stream, _, _) = establish.await.unwrap();
        assert_eq!(stream.read_i32().await.unwrap(), 10);

        let (_, _, establish) = acceptor.accept().await.unwrap();
        let (mut stream, _, _) = establish.await.unwrap();
        assert_eq!(stream.read_i32().await.unwrap(), 20);
    }
}
