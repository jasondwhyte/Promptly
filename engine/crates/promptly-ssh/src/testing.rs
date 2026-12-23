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
