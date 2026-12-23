//! Bridges an async russh channel to the blocking `Transport` + `Read` pair
//! that `promptly_session::pump` expects.

use std::io::{self, Read};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use promptly_session::Transport;
use promptly_term::TermSize;
use russh::client::Msg;
use russh::ChannelMsg;
use tokio::sync::{mpsc as tmpsc, Notify};

use crate::forward::Connection;
use crate::runtime;

enum Cmd {
    Data(Vec<u8>),
    Resize(u16, u16),
    Close,
}

pub struct SshTransport {
    cmd: tmpsc::UnboundedSender<Cmd>,
    /// Closing does not wait its turn behind what was typed: a server that
    /// takes no more input would never get to it.
    closing: Arc<Notify>,
    exit: Arc<Mutex<Option<i32>>>,
    connection: Arc<Connection>,
}

/// How many packets from the server may wait for the terminal. When it
/// falls behind (`cat` of a big file), the connection stops reading and
/// the server is held back, rather than the output piling up in memory.
const QUEUED_PACKETS: usize = 64;

/// How long a server gets to take what was typed before the tab closed.
const LAST_WORDS: Duration = Duration::from_secs(1);

/// Output from the server, readable with blocking reads. Returns 0 (EOF)
/// once the channel closes. Not to be read from inside the async runtime.
pub struct SshReader {
    rx: tmpsc::Receiver<Vec<u8>>,
    pending: Vec<u8>,
    pos: usize,
}

impl SshTransport {
    pub(crate) fn start(
        connection: Arc<Connection>,
        mut read_half: russh::ChannelReadHalf,
        write_half: russh::ChannelWriteHalf<Msg>,
        // What came before the rest of `read_half`.
        early: Vec<ChannelMsg>,
    ) -> (Self, SshReader) {
        let (data_tx, data_rx) = tmpsc::channel::<Vec<u8>>(QUEUED_PACKETS);
        let (cmd_tx, mut cmd_rx) = tmpsc::unbounded_channel::<Cmd>();
        let exit = Arc::new(Mutex::new(None));

        let exit_for_reader = exit.clone();
        runtime().spawn(async move {
            let mut early = early.into_iter();
            loop {
                let next = match early.next() {
                    Some(msg) => Some(msg),
                    None => read_half.wait().await,
                };
                let Some(msg) = next else { break };
                match msg {
                    ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. } => {
                        if data_tx.send(data.to_vec()).await.is_err() {
                            break;
                        }
                    }
                    ChannelMsg::ExitStatus { exit_status } => {
                        *exit_for_reader.lock().unwrap() = Some(exit_status as i32);
                    }
                    // EOF can arrive before the exit status; only Close ends the channel.
                    ChannelMsg::Close => break,
                    _ => {}
                }
            }
            // Dropping data_tx is what makes the reader return EOF.
        });

        let conn = connection.clone();
        let closing = Arc::new(Notify::new());
        let asked_to_close = closing.clone();
        runtime().spawn(async move {
            // Ends with whether to disconnect.
            let writing = async {
                while let Some(cmd) = cmd_rx.recv().await {
                    match cmd {
                        Cmd::Data(bytes) => {
                            if write_half.data(&bytes[..]).await.is_err() {
                                // The connection has gone; its forwards go
                                // too, since no Close will come now.
                                return true;
                            }
                        }
                        Cmd::Resize(cols, rows) => {
                            let _ = write_half
                                .window_change(u32::from(cols), u32::from(rows), 0, 0)
                                .await;
                        }
                        Cmd::Close => {
                            let _ = write_half.eof().await;
                            let _ = write_half.close().await;
                            return true;
                        }
                    }
                }
                false
            };
            tokio::pin!(writing);
            let disconnect = tokio::select! {
                done = &mut writing => done,
                () = asked_to_close.notified() => {
                    tokio::time::timeout(LAST_WORDS, writing).await.unwrap_or(true)
                }
            };
            if disconnect {
                conn.disconnect().await;
            }
        });

        (
            Self {
                cmd: cmd_tx,
                closing,
                exit,
                connection,
            },
            SshReader {
                rx: data_rx,
                pending: Vec::new(),
                pos: 0,
            },
        )
    }
}

impl SshTransport {
    /// The connection underneath, for forwards and the like.
    pub fn connection(&self) -> Arc<Connection> {
        self.connection.clone()
    }
}

impl Transport for SshTransport {
    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        self.cmd
            .send(Cmd::Data(data.to_vec()))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the connection is closed"))
    }

    fn resize(&mut self, size: TermSize) -> io::Result<()> {
        self.cmd
            .send(Cmd::Resize(size.cols, size.rows))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the connection is closed"))
    }

    fn exit_code(&mut self) -> Option<i32> {
        *self.exit.lock().unwrap()
    }

    fn close(&mut self) {
        let _ = self.cmd.send(Cmd::Close);
        self.closing.notify_one();
    }
}

impl Read for SshReader {
    /// Waits for output, then fills `buf` with as much as is already
    /// waiting, as a read from a local terminal does: one packet per read
    /// would let the terminal fall far behind a fast server.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut n = 0;
        while n < buf.len() {
            if self.pos >= self.pending.len() {
                let next = if n == 0 {
                    self.rx.blocking_recv()
                } else {
                    self.rx.try_recv().ok()
                };
                match next {
                    Some(chunk) => {
                        self.pending = chunk;
                        self.pos = 0;
                    }
                    None => break,
                }
            }
            let take = (buf.len() - n).min(self.pending.len() - self.pos);
            buf[n..n + take].copy_from_slice(&self.pending[self.pos..self.pos + take]);
            self.pos += take;
            n += take;
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reader(capacity: usize) -> (tmpsc::Sender<Vec<u8>>, SshReader) {
        let (tx, rx) = tmpsc::channel(capacity);
        (
            tx,
            SshReader {
                rx,
                pending: Vec::new(),
                pos: 0,
            },
        )
    }

    #[test]
    fn a_read_takes_everything_already_waiting() {
        let (tx, mut r) = reader(8);
        for chunk in [&b"one "[..], b"two ", b"three"] {
            tx.try_send(chunk.to_vec()).unwrap();
        }
        let mut buf = [0u8; 64];
        let n = r.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"one two three");

        // A small buffer takes what fits, and the rest comes next.
        tx.try_send(b"abcdef".to_vec()).unwrap();
        let mut small = [0u8; 4];
        assert_eq!(r.read(&mut small).unwrap(), 4);
        assert_eq!(&small, b"abcd");
        assert_eq!(r.read(&mut small).unwrap(), 2);
        assert_eq!(&small[..2], b"ef");

        drop(tx);
        assert_eq!(r.read(&mut buf).unwrap(), 0, "closed reads as the end");
    }

    #[test]
    fn a_terminal_that_falls_behind_holds_the_server_back() {
        let (tx, mut r) = reader(QUEUED_PACKETS);
        for _ in 0..QUEUED_PACKETS {
            tx.try_send(vec![b'x'; 16 * 1024]).unwrap();
        }
        assert!(
            tx.try_send(vec![b'x']).is_err(),
            "full: the connection waits instead of keeping more"
        );
        let mut buf = vec![0u8; 64 * 1024];
        assert_eq!(r.read(&mut buf).unwrap(), 64 * 1024);
        assert!(tx.try_send(vec![b'x']).is_ok(), "room again once read");
    }

    /// A server that lets anyone in and opens a shell, then takes no input:
    /// the first text it gets keeps it busy for good.
    fn deaf_server(window_size: u32) -> u16 {
        use russh::server::{self, Auth, ChannelOpenHandle, Msg, Session};
        use russh::{Channel, ChannelId};

        struct Deaf;
        impl server::Handler for Deaf {
            type Error = russh::Error;
            async fn auth_none(&mut self, _user: &str) -> Result<Auth, Self::Error> {
                Ok(Auth::Accept)
            }
            async fn channel_open_session(
                &mut self,
                _channel: Channel<Msg>,
                reply: ChannelOpenHandle,
                _session: &mut Session,
            ) -> Result<(), Self::Error> {
                reply.accept().await;
                Ok(())
            }
            async fn pty_request(
                &mut self,
                channel: ChannelId,
                _term: &str,
                _cols: u32,
                _rows: u32,
                _width: u32,
                _height: u32,
                _modes: &[(russh::Pty, u32)],
                session: &mut Session,
            ) -> Result<(), Self::Error> {
                session.channel_success(channel)
            }
            async fn shell_request(
                &mut self,
                channel: ChannelId,
                session: &mut Session,
            ) -> Result<(), Self::Error> {
                session.channel_success(channel)
            }
            async fn data(
                &mut self,
                _channel: ChannelId,
                _data: &[u8],
                _session: &mut Session,
            ) -> Result<(), Self::Error> {
                std::future::pending().await
            }
        }

        let key =
            russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)
                .unwrap();
        let config = Arc::new(server::Config {
            keys: vec![key],
            window_size,
            ..Default::default()
        });
        let listener = runtime()
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        runtime().spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                if let Ok(session) = server::run_stream(config.clone(), tcp, Deaf).await {
                    tokio::spawn(session);
                }
            }
        });
        port
    }

    /// Type more than the server takes, close, and see that the connection
    /// and its port forward are gone soon after.
    fn closes_without_the_server(window_size: u32, typed: usize) {
        use crate::{AuthMethod, ConnectParams, Endpoint, ForwardKind, ForwardSpec};

        let port = deaf_server(window_size);
        let endpoint = Endpoint::parse(&format!("me@127.0.0.1:{port}")).unwrap();
        let mut params = ConnectParams::new(endpoint, AuthMethod::Interactive, TermSize::default());
        params.forwards = vec![ForwardSpec {
            kind: ForwardKind::Local,
            bind_host: String::new(),
            bind_port: 0,
            target_host: "127.0.0.1".into(),
            target_port: port,
            auto: true,
        }];
        let (mut transport, _reader) = runtime()
            .block_on(crate::connect(
                params,
                Arc::new(crate::QuietPrompter),
                Arc::new(crate::testing::TrustAny),
            ))
            .unwrap();
        let connection = transport.connection();
        let forwarded = connection.forwards()[0].bound_port;
        for _ in 0..typed / (32 * 1024) {
            transport.write(&[b'x'; 32 * 1024]).unwrap();
        }
        std::thread::sleep(Duration::from_millis(200));

        transport.close();
        runtime()
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(10), connection.ended()).await
            })
            .expect("the connection ended");
        assert!(
            std::net::TcpStream::connect(("127.0.0.1", forwarded)).is_err(),
            "the forward stopped listening"
        );
    }

    #[test]
    fn a_refused_shell_is_an_error_and_a_refused_terminal_is_not() {
        use crate::{AuthMethod, ConnectError, ConnectParams, Endpoint};

        let port = crate::testing::picky_server();
        let connect = |user: &str, command: Option<&str>| {
            let endpoint = Endpoint::parse(&format!("{user}@127.0.0.1:{port}")).unwrap();
            let mut params =
                ConnectParams::new(endpoint, AuthMethod::Interactive, TermSize::default());
            params.command = command.map(Into::into);
            runtime().block_on(crate::connect(
                params,
                Arc::new(crate::QuietPrompter),
                Arc::new(crate::testing::TrustAny),
            ))
        };
        assert!(matches!(
            connect("files", None),
            Err(ConnectError::ShellRefused { command: false })
        ));
        assert!(matches!(
            connect("me", Some("refused")),
            Err(ConnectError::ShellRefused { command: true })
        ));

        let (_transport, mut reader) = connect("me", None).unwrap();
        let mut buf = [0u8; 16];
        let n = reader.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"hello");
    }

    #[test]
    fn closing_works_while_the_server_takes_no_more_input() {
        closes_without_the_server(64 * 1024, 1 << 20);
    }

    #[test]
    fn closing_works_while_the_network_takes_nothing() {
        // The server allows it all, so it is the socket that fills up.
        closes_without_the_server(1 << 30, 1 << 24);
    }
}
