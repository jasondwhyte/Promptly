//! Pieces several tests share.

use std::sync::mpsc;

use russh::keys::{Algorithm, PublicKey};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::hostkey::{HostKeyStatus, KnownHosts};

/// Trusts whatever key it is shown.
pub(crate) struct TrustAny;

impl KnownHosts for TrustAny {
    fn check(&self, _host: &str, _port: u16, _key: &PublicKey) -> HostKeyStatus {
        HostKeyStatus::Known
    }
    fn remember(&self, _: &str, _: u16, _: &PublicKey) -> std::io::Result<()> {
        Ok(())
    }
    fn known_algorithms(&self, _: &str, _: u16) -> Vec<Algorithm> {
        Vec::new()
    }
}

/// Passes connections on to `port`, and says when the client hangs up.
/// Returns the port to connect to instead.
pub(crate) fn relay(port: u16) -> (u16, mpsc::Receiver<()>) {
    let (tx, hung_up) = mpsc::channel();
    let listener = crate::runtime()
        .block_on(TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let here = listener.local_addr().unwrap().port();
    crate::runtime().spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let tx = tx.clone();
            tokio::spawn(async move {
                let server = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
                let (mut from_client, mut to_client) = client.into_split();
                let (mut from_server, mut to_server) = server.into_split();
                tokio::spawn(async move {
                    let _ = tokio::io::copy(&mut from_server, &mut to_client).await;
                });
                let mut buf = vec![0u8; 16 * 1024];
                while let Ok(n @ 1..) = from_client.read(&mut buf).await {
                    let _ = to_server.write_all(&buf[..n]).await;
                }
                let _ = tx.send(());
            });
        }
    });
    (here, hung_up)
}

/// A server that lets anyone in and has no terminal to give. It opens a
/// shell, which greets, for anyone but the user "files"; and runs any
/// command but "refused": "flood" prints 3 MB of numbered lines.
pub(crate) fn picky_server() -> u16 {
    use russh::server::{self, Auth, ChannelOpenHandle, Msg, Session};
    use russh::{Channel, ChannelId, Pty};

    #[derive(Default)]
    struct Picky {
        user: String,
    }
    impl server::Handler for Picky {
        type Error = russh::Error;
        async fn auth_none(&mut self, user: &str) -> Result<Auth, Self::Error> {
            self.user = user.into();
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
            _modes: &[(Pty, u32)],
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            session.channel_failure(channel)
        }
        async fn shell_request(
            &mut self,
            channel: ChannelId,
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            if self.user == "files" {
                return session.channel_failure(channel);
            }
            session.channel_success(channel)?;
            session.data(channel, &b"hello"[..])
        }
        async fn exec_request(
            &mut self,
            channel: ChannelId,
            data: &[u8],
            session: &mut Session,
        ) -> Result<(), Self::Error> {
            if data == b"refused" {
                return session.channel_failure(channel);
            }
            session.channel_success(channel)?;
            if data == b"flood" {
                let lines: String = (0..3 << 16).map(|i| format!("line {i:010}\n")).collect();
                session.data(channel, lines.into_bytes())?;
            }
            session.exit_status_request(channel, 0)?;
            session.close(channel)
        }
    }

    let key = russh::keys::PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
    let config = std::sync::Arc::new(server::Config {
        keys: vec![key],
        ..Default::default()
    });
    let listener = crate::runtime()
        .block_on(TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    crate::runtime().spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            if let Ok(session) = server::run_stream(config.clone(), tcp, Picky::default()).await {
                tokio::spawn(session);
            }
        }
    });
    port
}
