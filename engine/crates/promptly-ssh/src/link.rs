//! One SSH connection, and the means to end it whatever the server does.
//!
//! `russh` takes a disconnect like any other message, and takes none while a
//! channel waits for the server to accept more data, or while the network
//! accepts nothing. So a server that stops reading could keep a connection
//! open for good. Every connection therefore runs over a [`CutStream`],
//! which can be made to fail from outside: that ends it at once.

use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use russh::client;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::Notify;

use crate::connect::Handler;

/// An authenticated connection to one server, for a session of its own or
/// as a jump host for the next.
#[derive(Clone)]
pub(crate) struct Link {
    pub(crate) handle: Arc<client::Handle<Handler>>,
    pub(crate) cutter: Cutter,
}

impl Link {
    /// Say goodbye and wait until the connection has ended. A server that
    /// does not listen makes this wait for ever: limit it, then cut.
    pub(crate) async fn say_goodbye(&self) {
        let _ = self
            .handle
            .disconnect(russh::Disconnect::ByApplication, "closed by user", "en")
            .await;
        self.cutter.ended().await;
    }
}

/// Cuts a [`CutStream`], and knows when it is gone.
#[derive(Clone, Default)]
pub(crate) struct Cutter(Arc<Shared>);

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    ended: Notify,
}

#[derive(Default)]
struct State {
    cut: bool,
    ended: bool,
    /// Who waits for the stream to take or give something. Reading and
    /// writing may wait in different tasks.
    reading: Option<Waker>,
    writing: Option<Waker>,
}

impl Cutter {
    /// Make every read and write fail from now on, those waiting included.
    pub(crate) fn cut(&self) {
        let waiting = {
            let mut state = self.0.state.lock().unwrap();
            state.cut = true;
            [state.reading.take(), state.writing.take()]
        };
        waiting.into_iter().flatten().for_each(Waker::wake);
    }

    /// Returns once the stream has been let go, which closes it.
    pub(crate) async fn ended(&self) {
        loop {
            // Made before the check, so an end in between still wakes it.
            let ended = self.0.ended.notified();
            if self.0.state.lock().unwrap().ended {
                return;
            }
            ended.await;
        }
    }

    /// Cut the stream when the answer is dropped, unless it is kept.
    pub(crate) fn cut_unless_kept(&self) -> CutUnlessKept {
        CutUnlessKept(Some(self.clone()))
    }

    /// Fails when the stream is cut; otherwise `cx` hears when it is.
    fn check(&self, cx: &Context<'_>, side: Side) -> io::Result<()> {
        let mut state = self.0.state.lock().unwrap();
        if state.cut {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "the connection was closed on this device",
            ));
        }
        let waker = match side {
            Side::Read => &mut state.reading,
            Side::Write => &mut state.writing,
        };
        match waker {
            Some(waker) => waker.clone_from(cx.waker()),
            None => *waker = Some(cx.waker().clone()),
        }
        Ok(())
    }
}

/// Ends a connection that was given up on half way.
pub(crate) struct CutUnlessKept(Option<Cutter>);

impl CutUnlessKept {
    pub(crate) fn keep(mut self) {
        self.0 = None;
    }
}

impl Drop for CutUnlessKept {
    fn drop(&mut self) {
        if let Some(cutter) = &self.0 {
            cutter.cut();
        }
    }
}

enum Side {
    Read,
    Write,
}

/// A stream that fails once its [`Cutter`] says so.
pub(crate) struct CutStream<S> {
    inner: S,
    cutter: Cutter,
}

impl<S> CutStream<S> {
    pub(crate) fn new(inner: S, cutter: Cutter) -> Self {
        Self { inner, cutter }
    }
}

impl<S> Drop for CutStream<S> {
    fn drop(&mut self) {
        self.cutter.0.state.lock().unwrap().ended = true;
        self.cutter.0.ended.notify_waiters();
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for CutStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.cutter.check(cx, Side::Read)?;
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for CutStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        this.cutter.check(cx, Side::Write)?;
        Pin::new(&mut this.inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.cutter.check(cx, Side::Write)?;
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.cutter.check(cx, Side::Write)?;
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn a_cut_ends_a_waiting_read_and_a_waiting_write() {
        crate::runtime().block_on(async {
            let (near, _far) = tokio::io::duplex(4);
            let cutter = Cutter::default();
            let (mut read, mut write) = tokio::io::split(CutStream::new(near, cutter.clone()));
            let reading = tokio::spawn(async move { read.read_u8().await.map(|_| ()) });
            let writing = tokio::spawn(async move { write.write_all(b"too much").await });
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(!reading.is_finished() && !writing.is_finished());

            cutter.cut();
            let both = async { (reading.await.unwrap(), writing.await.unwrap()) };
            let (read, write) = tokio::time::timeout(Duration::from_secs(5), both)
                .await
                .expect("both stop waiting");
            assert!(read.is_err() && write.is_err());
            tokio::time::timeout(Duration::from_secs(5), cutter.ended())
                .await
                .expect("the stream was let go");
        });
    }

    #[test]
    fn a_stream_left_alone_works_as_before() {
        crate::runtime().block_on(async {
            let (near, mut far) = tokio::io::duplex(64);
            let cutter = Cutter::default();
            let mut near = CutStream::new(near, cutter.clone());
            near.write_all(b"ping").await.unwrap();
            let mut buf = [0u8; 4];
            far.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"ping");
            far.write_all(b"pong").await.unwrap();
            near.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"pong");
            cutter.cut_unless_kept().keep();
            near.write_all(b"more").await.expect("kept, so not cut");
        });
    }
}
