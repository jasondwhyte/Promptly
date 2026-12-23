//! The vault on a server you already have: a [`Backend`] over SFTP, using
//! the same connect flow as a terminal session.
//!
//! The vault's writers never overwrite, so the one subtle call, `put_new`,
//! is a write to a temporary name followed by a rename, which SFTP refuses
//! when the target exists.

use std::sync::Arc;
use std::time::Duration;

use promptly_vault::{Backend, BackendError, Entry};
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::{OpenFlags, StatusCode};
use tokio::io::AsyncWriteExt;

use crate::connect::{connect_handle, ConnectError, ConnectParams, ConnectStep, Prompter};
use crate::forward::Connection;
use crate::hostkey::{HostKeyInfo, HostKeyStatus, KnownHosts};

#[derive(Debug, thiserror::Error)]
pub enum SftpError {
    #[error("{0}")]
    Connect(#[from] ConnectError),
    #[error("the server does not offer SFTP: {0}")]
    NoSubsystem(String),
    #[error("sftp: {0}")]
    Sftp(#[from] russh_sftp::client::error::Error),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

/// A prompter for unattended connections: the host key must already be
/// trusted and the credentials must be stored. Anything else fails with a
/// message that says what to do.
pub struct QuietPrompter;

impl Prompter for QuietPrompter {
    fn progress(&self, _step: ConnectStep) {}
    fn confirm_host_key(
        &self,
        _info: HostKeyInfo,
        _status: HostKeyStatus,
    ) -> crate::connect::BoxFuture<'_, bool> {
        Box::pin(async { false })
    }
    fn ask_secret(&self, _prompt: String) -> crate::connect::BoxFuture<'_, Option<String>> {
        Box::pin(async { None })
    }
    fn ask_keyboard_interactive(
        &self,
        _name: String,
        _instructions: String,
        _prompts: Vec<crate::connect::KeyboardPrompt>,
    ) -> crate::connect::BoxFuture<'_, Option<Vec<String>>> {
        Box::pin(async { None })
    }
}

pub struct SftpBackend {
    /// Keeps the connection open for as long as the backend lives. Only
    /// tests, whose server is in memory, have none.
    _connection: Option<Connection>,
    sftp: SftpSession,
    root: String,
}

type SftpFailure = russh_sftp::client::error::Error;

fn is_status(e: &SftpFailure, code: StatusCode) -> bool {
    matches!(e, SftpFailure::Status(s) if s.status_code == code)
}

fn other(e: impl std::fmt::Display) -> BackendError {
    BackendError::Other(format!("sftp: {e}"))
}

/// Beside `full`, hidden from listings, for a file not in place yet.
fn beside(full: &str, ending: &str) -> String {
    let (dir, name) = match full.rfind('/') {
        Some(at) => full.split_at(at + 1),
        None => ("", full),
    };
    format!("{dir}.{name}.{ending}")
}

/// In the name the old vault file has while the new one takes its place:
/// `.vault.json.replaced-` and a number of its own.
const REPLACED: &str = "replaced-";

/// The file that the one called `name` stands in for, if it does.
fn stands_in_for(name: &str) -> Option<&str> {
    let (name, _) = name.strip_prefix('.')?.rsplit_once(REPLACED)?;
    name.strip_suffix('.')
}

/// Whether `path` can have such a stand-in: only the vault file is ever
/// replaced, and it alone is in no folder of its own.
fn is_replaced(path: &str) -> bool {
    !path.is_empty() && !path.contains('/')
}

impl SftpBackend {
    /// Connect and make sure `root` exists. `root` is relative to the
    /// login's home unless it starts with `/`.
    pub async fn connect(
        params: &ConnectParams,
        prompter: Arc<dyn Prompter>,
        known_hosts: Arc<dyn KnownHosts>,
        root: &str,
    ) -> Result<Self, SftpError> {
        let connection = connect_handle(params, prompter, known_hosts).await?;
        let channel = connection.open_session().await?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(|e| SftpError::NoSubsystem(e.to_string()))?;
        let sftp = SftpSession::new(channel.into_stream()).await?;
        let root = root.trim().trim_end_matches('/').to_string();
        let backend = Self {
            _connection: Some(connection),
            sftp,
            root,
        };
        backend.ensure_dir(&backend.root).await?;
        Ok(backend)
    }

    /// [`connect`](Self::connect) from a plain thread.
    pub fn connect_blocking(
        params: &ConnectParams,
        prompter: Arc<dyn Prompter>,
        known_hosts: Arc<dyn KnownHosts>,
        root: &str,
    ) -> Result<Self, SftpError> {
        crate::runtime().block_on(Self::connect(params, prompter, known_hosts, root))
    }

    /// Whether the server still answers on this connection. Takes a few
    /// seconds at most; not for inside the async runtime.
    pub fn answers(&self) -> bool {
        const LIMIT: Duration = Duration::from_secs(5);
        crate::runtime().block_on(async {
            matches!(
                tokio::time::timeout(LIMIT, self.sftp.canonicalize(".")).await,
                Ok(Ok(_))
            )
        })
    }

    fn full(&self, path: &str) -> String {
        let path = path.trim_matches('/');
        if path.is_empty() {
            self.root.clone()
        } else if self.root.is_empty() {
            path.to_string()
        } else {
            format!("{}/{path}", self.root)
        }
    }

    /// Write a whole file under a temporary name beside `full`, and return
    /// that name. Nothing stays behind when it fails. The name is new each
    /// time: another device can be doing the same at this moment.
    async fn write_beside(&self, full: &str, bytes: &[u8]) -> Result<String, BackendError> {
        let tmp = beside(full, &format!("tmp-{:016x}", rand::random::<u64>()));
        let mut file = self
            .sftp
            .open_with_flags(
                tmp.clone(),
                OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
            )
            .await
            .map_err(|e| other(format!("create {tmp}: {e}")))?;
        let written = match file.write_all(bytes).await {
            Ok(()) => file
                .close()
                .await
                .map_err(|e| other(format!("close {tmp}: {e}"))),
            Err(e) => Err(other(format!("write {tmp}: {e}"))),
        };
        if let Err(e) = written {
            let _ = self.sftp.remove_file(tmp).await;
            return Err(e);
        }
        Ok(tmp)
    }

    /// The old vault files set aside for `name`, in the vault's own folder,
    /// the last one written first.
    async fn set_aside(&self, name: &str) -> Result<Vec<String>, SftpFailure> {
        let read = match self.sftp.read_dir(self.root.clone()).await {
            Ok(read) => read,
            Err(e) if is_status(&e, StatusCode::NoSuchFile) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut found: Vec<(Option<u32>, String)> = read
            .filter(|e| stands_in_for(&e.file_name()) == Some(name))
            .map(|e| (e.metadata().mtime, self.full(&e.file_name())))
            .collect();
        found.sort_by(|a, b| b.cmp(a));
        Ok(found.into_iter().map(|(_, path)| path).collect())
    }

    /// A file's content, or `None` if it isn't there.
    async fn read(&self, full: &str) -> Result<Option<Vec<u8>>, BackendError> {
        match self.sftp.read(full).await {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if is_status(&e, StatusCode::NoSuchFile) => Ok(None),
            Err(e) => Err(other(e)),
        }
    }

    /// Whether a file has this content. A rename whose answer was lost may
    /// have worked, and this tells.
    async fn holds(&self, full: &str, bytes: &[u8]) -> bool {
        matches!(self.read(full).await, Ok(Some(now)) if now == bytes)
    }

    async fn in_place(&self, full: &str) -> bool {
        self.sftp.try_exists(full).await.unwrap_or(false)
    }

    /// Whatever can't be removed stays behind.
    async fn remove_all(&self, files: Vec<String>) {
        for file in files {
            let _ = self.sftp.remove_file(file).await;
        }
    }

    /// Create a folder and its parents; existing ones are fine.
    async fn ensure_dir(&self, path: &str) -> Result<(), SftpError> {
        if path.is_empty() {
            return Ok(());
        }
        let mut built = String::new();
        for part in path.split('/') {
            if part.is_empty() {
                if built.is_empty() {
                    built.push('/');
                }
                continue;
            }
            if !built.is_empty() && !built.ends_with('/') {
                built.push('/');
            }
            built.push_str(part);
            match self.sftp.create_dir(built.clone()).await {
                Ok(()) => {}
                Err(e) if self.sftp.try_exists(built.clone()).await.unwrap_or(false) => {
                    let _ = e;
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
}

impl Backend for SftpBackend {
    fn list(&self, dir: &str) -> Result<Vec<Entry>, BackendError> {
        let full = self.full(dir);
        crate::runtime().block_on(async {
            match self.sftp.read_dir(full).await {
                Ok(read) => {
                    let mut out: Vec<Entry> = Vec::new();
                    let mut old: Vec<(Option<u32>, Entry)> = Vec::new();
                    for e in read {
                        let m = e.metadata();
                        let mut entry = Entry {
                            name: e.file_name(),
                            size: m.size.unwrap_or(0),
                            is_dir: m.is_dir(),
                        };
                        if !entry.name.starts_with('.') {
                            out.push(entry);
                        } else if let Some(name) =
                            stands_in_for(&entry.name).filter(|_| dir.trim_matches('/').is_empty())
                        {
                            entry.name = name.to_string();
                            old.push((m.mtime, entry));
                        }
                    }
                    // Listed under its real name while that is missing, as
                    // reading it works too.
                    old.sort_by_key(|(written, _)| std::cmp::Reverse(*written));
                    for (_, entry) in old {
                        if out.iter().all(|e| e.name != entry.name) {
                            out.push(entry);
                        }
                    }
                    out.sort_by(|a, b| a.name.cmp(&b.name));
                    Ok(out)
                }
                Err(e) if is_status(&e, StatusCode::NoSuchFile) => Ok(Vec::new()),
                Err(e) => Err(other(e)),
            }
        })
    }

    fn get(&self, path: &str) -> Result<Vec<u8>, BackendError> {
        let full = self.full(path);
        let not_found = || BackendError::NotFound(path.to_string());
        crate::runtime().block_on(async {
            if !is_replaced(path) {
                return self.read(&full).await?.ok_or_else(not_found);
            }
            // The old vault file when the new one is not in its place, then
            // the new one again, in case it got there in between.
            let mut none_aside = false;
            for _ in 0..5 {
                if let Some(bytes) = self.read(&full).await? {
                    return Ok(bytes);
                }
                if none_aside {
                    return Err(not_found());
                }
                let aside = self.set_aside(path).await.map_err(other)?;
                none_aside = aside.is_empty();
                for old in aside {
                    if let Some(bytes) = self.read(&old).await? {
                        return Ok(bytes);
                    }
                }
            }
            Err(other(format!("{path} is being replaced; try again")))
        })
    }

    fn put_new(&self, path: &str, bytes: &[u8]) -> Result<(), BackendError> {
        let full = self.full(path);
        crate::runtime().block_on(async {
            if let Some((parent, _)) = full.rsplit_once('/') {
                self.ensure_dir(parent)
                    .await
                    .map_err(|e| other(format!("mkdir {parent}: {e}")))?;
            }
            if self.sftp.try_exists(full.clone()).await.map_err(other)?
                || is_replaced(path) && !self.set_aside(path).await.map_err(other)?.is_empty()
            {
                return Err(BackendError::AlreadyExists(path.to_string()));
            }
            let tmp = self.write_beside(&full, bytes).await?;
            // SFTP's rename refuses to replace an existing file, which is
            // exactly the "create new" we need.
            match self.sftp.rename(tmp.clone(), full.clone()).await {
                Ok(()) => Ok(()),
                Err(e) => {
                    let _ = self.sftp.remove_file(tmp).await;
                    if self.sftp.try_exists(full).await.unwrap_or(false) {
                        Err(BackendError::AlreadyExists(path.to_string()))
                    } else {
                        Err(other(e))
                    }
                }
            }
        })
    }

    /// The new file is written whole beside the old one first, so a full
    /// disk or a lost connection leaves the old one as it was. OpenSSH has a
    /// rename that then puts it in place at once. Most other servers won't
    /// rename over a file, so there the old one steps aside for the moment
    /// that takes. It keeps a name that `get` and `list` know: if this stops
    /// right there, every device goes on with the old file.
    ///
    /// Another device can be doing the same at this moment. So that a vault
    /// file is left whatever happens, one that was set aside is deleted only
    /// by who knows of a later one: a file that was in place after it.
    fn replace(&self, path: &str, bytes: &[u8]) -> Result<(), BackendError> {
        let full = self.full(path);
        if !is_replaced(path) {
            return Err(BackendError::Other(format!("{path} is never replaced")));
        }
        crate::runtime().block_on(async {
            // Whatever is in place from here on is later than these.
            let mut outdated = self.set_aside(path).await.map_err(other)?;
            let tmp = self.write_beside(&full, bytes).await?;
            let mut placed = self.sftp.posix_rename(&tmp, &full).await;
            if matches!(placed, Ok(false) | Err(SftpFailure::Status(_))) {
                placed = self.sftp.rename(&tmp, &full).await.map(|()| true);
            }
            if let Err(SftpFailure::Status(_)) = placed {
                // Cleared first, so that no reader takes one of them for the
                // one set aside now.
                if self.in_place(&full).await {
                    self.remove_all(std::mem::take(&mut outdated)).await;
                }
                let old = beside(&full, &format!("{REPLACED}{:016x}", rand::random::<u64>()));
                // This fails when another device has just set it aside. Then
                // the new one can go straight in.
                let _ = self.sftp.rename(full.clone(), old.clone()).await;
                if let Err(e) = self.sftp.rename(tmp.clone(), full.clone()).await {
                    let back = self.sftp.rename(old.clone(), full.clone()).await;
                    if back.is_err() && self.in_place(&full).await {
                        self.remove_all(vec![old.clone()]).await;
                    }
                    self.remove_all(vec![tmp]).await;
                    if !self.holds(&full, bytes).await {
                        return Err(other(format!("replace {full}: {e}")));
                    }
                }
                outdated.push(old);
            } else if let Err(e) = placed {
                // No answer, so the new one may be in place already. It must
                // not step aside as if it were the old one.
                if !self.holds(&full, bytes).await {
                    self.remove_all(vec![tmp]).await;
                    return Err(other(format!("replace {full}: {e}")));
                }
            }
            self.remove_all(outdated).await;
            Ok(())
        })
    }

    fn delete(&self, path: &str) -> Result<(), BackendError> {
        let full = self.full(path);
        crate::runtime().block_on(async {
            if is_replaced(path) {
                self.remove_all(self.set_aside(path).await.map_err(other)?)
                    .await;
            }
            match self.sftp.remove_file(full.clone()).await {
                Ok(()) => Ok(()),
                Err(e) if is_status(&e, StatusCode::NoSuchFile) => Ok(()),
                Err(e) => match self.sftp.remove_dir(full).await {
                    Ok(()) => Ok(()),
                    Err(e2) if is_status(&e2, StatusCode::NoSuchFile) => Ok(()),
                    Err(_) => Err(other(e)),
                },
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connect::AuthMethod;
    use crate::endpoint::Endpoint;
    use crate::files::fake_server::FakeServer;
    use promptly_term::TermSize;
    use promptly_vault::{KdfParams, Vault};
    use std::sync::Mutex;

    /// A known-hosts store that trusts whatever it is shown, for tests.
    struct Trusting(Mutex<Vec<String>>);
    impl KnownHosts for Trusting {
        fn check(&self, _host: &str, _port: u16, _key: &russh::keys::PublicKey) -> HostKeyStatus {
            HostKeyStatus::Known
        }
        fn remember(
            &self,
            host: &str,
            _port: u16,
            _key: &russh::keys::PublicKey,
        ) -> std::io::Result<()> {
            self.0.lock().unwrap().push(host.to_string());
            Ok(())
        }
        fn known_algorithms(&self, _: &str, _: u16) -> Vec<russh::keys::Algorithm> {
            Vec::new()
        }
    }

    fn test_params() -> Option<ConnectParams> {
        let spec = std::env::var("PROMPTLY_TEST_SSH").ok()?;
        let (creds, hostport) = spec.split_once('@')?;
        let (user, pass) = creds.split_once(':')?;
        let endpoint = Endpoint::parse(&format!("{user}@{hostport}")).ok()?;
        Some(ConnectParams::new(
            endpoint,
            AuthMethod::Password {
                password: Some(pass.to_string()),
            },
            TermSize::default(),
        ))
    }

    /// A device's connection to a server in memory.
    fn device(server: &FakeServer) -> SftpBackend {
        SftpBackend {
            _connection: None,
            sftp: crate::runtime().block_on(server.session()),
            root: "/vault".into(),
        }
    }

    fn vault_server() -> FakeServer {
        let server = FakeServer::new(1000, &[1000]);
        server.folder("/vault", 1000, 1000);
        device(&server).put_new("vault.json", b"old").unwrap();
        server
    }

    #[test]
    fn replacing_the_vault_file_keeps_the_old_one_until_the_new_one_is_there() {
        let server = vault_server();
        let b = device(&server);
        b.replace("vault.json", b"new").unwrap();
        assert_eq!(b.get("vault.json").unwrap(), b"new");
        assert_eq!(server.paths(), ["/vault", "/vault/vault.json"]);

        // A full disk: the write fails and nothing else has changed.
        server.0.lock().unwrap().full = true;
        assert!(b.replace("vault.json", b"newer").is_err());
        assert_eq!(b.get("vault.json").unwrap(), b"new");
        assert_eq!(server.paths(), ["/vault", "/vault/vault.json"]);
    }

    #[test]
    fn two_devices_never_write_to_one_temporary_file() {
        let server = vault_server();
        let (one, other) = (device(&server), device(&server));
        crate::runtime().block_on(async {
            let first = one
                .write_beside("/vault/vault.json", b"the longer one")
                .await
                .unwrap();
            let second = other
                .write_beside("/vault/vault.json", b"short")
                .await
                .unwrap();
            assert_ne!(first, second);
            assert_eq!(one.sftp.read(first).await.unwrap(), b"the longer one");
            assert_eq!(one.sftp.read(second).await.unwrap(), b"short");
        });
    }

    #[test]
    fn a_connection_lost_at_any_point_of_the_swap_leaves_a_vault_file() {
        let mut stood_in = false;
        for steps in 0..10 {
            let server = vault_server();
            server.0.lock().unwrap().changes_left = Some(steps);
            let result = device(&server).replace("vault.json", b"new");
            server.0.lock().unwrap().changes_left = None;

            let b = device(&server);
            let now = b.get("vault.json").expect("never none");
            assert!(now == b"old" || now == b"new", "after {steps} steps");
            assert!(result.is_err() || now == b"new", "after {steps} steps");
            stood_in |= !server.paths().contains(&"/vault/vault.json".to_string());
            let listed = b.list("").unwrap();
            assert_eq!(listed.len(), 1, "after {steps} steps: {listed:?}");
            assert_eq!(listed[0].name, "vault.json");
            assert!(matches!(
                b.put_new("vault.json", b"another vault"),
                Err(BackendError::AlreadyExists(_))
            ));

            // The next change goes through, and tidies up.
            b.replace("vault.json", b"newest").unwrap();
            assert_eq!(b.get("vault.json").unwrap(), b"newest");
            assert!(
                server.paths().iter().all(|p| !p.contains(REPLACED)),
                "{:?}",
                server.paths()
            );
        }
        assert!(stood_in, "one of them stopped with the old file aside");
    }

    /// The vault file, or one that stands in for it.
    fn a_vault_file(path: &String) -> bool {
        path == "/vault/vault.json" || path.starts_with("/vault/.vault.json.replaced-")
    }

    #[test]
    fn two_devices_replacing_it_at_once_always_leave_a_vault_file() {
        use crate::files::fake_server::Turns;
        // Every order in which their renames and removals can come, also
        // beside a file left by a change that never finished.
        // On a server that renames over a file, and on one that doesn't.
        for order in 0..1usize << 10 {
            let server = vault_server();
            server.0.lock().unwrap().renames_over = order >> 9 == 1;
            if order & 1 == 1 {
                server.file("/vault/.vault.json.replaced-0", "older", 1000, 1000, 0o644);
            }
            let turns = Turns::new((1..9).map(|bit| order >> bit & 1));
            let results = std::thread::scope(|s| {
                [(0, "first"), (1, "second")]
                    .map(|(who, text)| {
                        let (server, turns) = (server.taking_turns(who, &turns), turns.clone());
                        s.spawn(move || {
                            let result = device(&server).replace("vault.json", text.as_bytes());
                            turns.done(who);
                            (result.is_ok(), text)
                        })
                    })
                    .map(|device| device.join().unwrap())
            });

            let history = std::mem::take(&mut server.0.lock().unwrap().history);
            for (step, paths) in history.iter().enumerate() {
                assert!(
                    paths.iter().any(a_vault_file),
                    "{order:b}, {step}: {history:#?}"
                );
            }
            assert_eq!(server.paths(), ["/vault", "/vault/vault.json"]);
            let (now, ..) = server.at("/vault/vault.json");
            assert!(
                results.contains(&(true, now.as_str())),
                "{order:b}: {now}, {results:?}"
            );
        }
    }

    #[test]
    fn the_last_vault_file_set_aside_is_the_one_that_counts() {
        let server = vault_server();
        server.file("/vault/.vault.json.replaced-2", "older", 1000, 1000, 0o644);
        server.file("/vault/.vault.json.replaced-1", "newer", 1000, 1000, 0o644);
        let b = device(&server);
        assert_eq!(b.get("vault.json").unwrap(), b"old", "the one in place");
        server.0.lock().unwrap().nodes.remove("/vault/vault.json");
        assert_eq!(b.get("vault.json").unwrap(), b"newer");
        assert_eq!(b.list("").unwrap().len(), 1);
        b.replace("vault.json", b"newest").unwrap();
        assert_eq!(server.paths(), ["/vault", "/vault/vault.json"]);
        assert_eq!(b.get("vault.json").unwrap(), b"newest");
    }

    #[test]
    fn a_server_that_renames_over_a_file_is_never_without_one() {
        for steps in 0..5 {
            let server = vault_server();
            {
                let mut disk = server.0.lock().unwrap();
                disk.renames_over = true;
                disk.changes_left = Some(steps);
            }
            let result = device(&server).replace("vault.json", b"new");
            let (now, ..) = server.at("/vault/vault.json");
            assert_eq!(now, if result.is_ok() { "new" } else { "old" });
            assert_eq!(result.is_ok(), steps >= 3, "after {steps} steps");
        }
    }

    #[test]
    fn a_vault_file_in_place_counts_and_stays_when_the_answer_is_lost() {
        // The connection for changes is lost too, at any point after it.
        for steps in 3..10 {
            let server = vault_server();
            {
                let mut disk = server.0.lock().unwrap();
                disk.renames_over = true;
                disk.loses_answer = true;
                disk.changes_left = Some(steps);
            }
            let result = device(&server).replace("vault.json", b"new");
            assert!(result.is_ok(), "after {steps} steps: {result:?}");
            assert_eq!(server.at("/vault/vault.json").0, "new");
            assert_eq!(server.paths(), ["/vault", "/vault/vault.json"]);
            let history = std::mem::take(&mut server.0.lock().unwrap().history);
            let there = |paths: &Vec<String>| paths.contains(&"/vault/vault.json".into());
            assert!(history.iter().all(there), "after {steps}: {history:?}");
        }
    }

    #[test]
    fn a_vault_file_stays_as_it_was_when_the_request_is_lost() {
        let server = vault_server();
        {
            let mut disk = server.0.lock().unwrap();
            disk.renames_over = true;
            disk.loses_request = true;
        }
        assert!(device(&server).replace("vault.json", b"new").is_err());
        assert_eq!(server.at("/vault/vault.json").0, "old");
        assert_eq!(server.paths(), ["/vault", "/vault/vault.json"]);
    }

    #[test]
    fn a_deleted_vault_file_stays_gone() {
        let server = vault_server();
        server.file("/vault/.vault.json.replaced-1", "older", 1000, 1000, 0o644);
        let b = device(&server);
        b.delete("vault.json").unwrap();
        assert!(matches!(
            b.get("vault.json"),
            Err(BackendError::NotFound(_))
        ));
        assert!(b.list("").unwrap().is_empty());
    }

    /// A server with SFTP that knows no more than where it is. Returns its
    /// port, and what ends it with every connection to it.
    fn small_server() -> (u16, tokio::sync::watch::Sender<bool>) {
        use russh::server::{self, Auth, ChannelOpenHandle, Msg, Session};
        use russh::{Channel, ChannelId};
        use russh_sftp::protocol::{File, Name, Version};

        struct Sftp;
        impl russh_sftp::server::Handler for Sftp {
            type Error = StatusCode;
            fn unimplemented(&self) -> StatusCode {
                StatusCode::OpUnsupported
            }
            async fn init(
                &mut self,
                _version: u32,
                _extensions: std::collections::HashMap<String, String>,
            ) -> Result<Version, StatusCode> {
                Ok(Version::new())
            }
            async fn realpath(&mut self, id: u32, _path: String) -> Result<Name, StatusCode> {
                Ok(Name {
                    id,
                    files: vec![File::dummy("/home/me")],
                })
            }
        }

        #[derive(Default)]
        struct Login(Option<Channel<Msg>>);
        impl server::Handler for Login {
            type Error = russh::Error;
            async fn auth_none(&mut self, _user: &str) -> Result<Auth, Self::Error> {
                Ok(Auth::Accept)
            }
            async fn channel_open_session(
                &mut self,
                channel: Channel<Msg>,
                reply: ChannelOpenHandle,
                _session: &mut Session,
            ) -> Result<(), Self::Error> {
                self.0 = Some(channel);
                reply.accept().await;
                Ok(())
            }
            async fn subsystem_request(
                &mut self,
                id: ChannelId,
                _name: &str,
                session: &mut Session,
            ) -> Result<(), Self::Error> {
                session.channel_success(id)?;
                if let Some(channel) = self.0.take() {
                    russh_sftp::server::run(channel.into_stream(), Sftp).await;
                }
                Ok(())
            }
        }

        let key =
            russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)
                .unwrap();
        let config = Arc::new(server::Config {
            keys: vec![key],
            ..Default::default()
        });
        let listener = crate::runtime()
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let (end, ended) = tokio::sync::watch::channel(false);
        crate::runtime().spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let Ok(session) = server::run_stream(config.clone(), tcp, Login::default()).await
                else {
                    continue;
                };
                let server = session.handle();
                let mut ended = ended.clone();
                tokio::spawn(async move {
                    let _ = ended.changed().await;
                    let by = russh::Disconnect::ByApplication;
                    let _ = server.disconnect(by, "bye".into(), String::new()).await;
                });
                tokio::spawn(session);
            }
        });
        (port, end)
    }

    #[test]
    fn a_connection_that_dropped_is_known_to_have() {
        let (port, end) = small_server();
        let endpoint = Endpoint::parse(&format!("me@127.0.0.1:{port}")).unwrap();
        let params = ConnectParams::new(endpoint, AuthMethod::Interactive, TermSize::default());
        let backend = SftpBackend::connect_blocking(
            &params,
            Arc::new(QuietPrompter),
            Arc::new(Trusting(Mutex::new(Vec::new()))),
            "",
        )
        .unwrap();
        assert!(backend.answers());
        assert!(backend.answers(), "asking changes nothing");
        end.send(true).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert!(!backend.answers());
    }

    #[test]
    fn sftp_backend_behaves_and_carries_a_vault() {
        let Some(params) = test_params() else {
            eprintln!("PROMPTLY_TEST_SSH not set; skipping");
            return;
        };
        let root = format!("promptly-sftp-test-{}", std::process::id());
        let b = SftpBackend::connect_blocking(
            &params,
            Arc::new(QuietPrompter),
            Arc::new(Trusting(Mutex::new(Vec::new()))),
            &root,
        )
        .expect("connect over sftp");

        assert!(b.list("").unwrap().is_empty());
        assert!(b.list("devices/nothing").unwrap().is_empty());
        b.put_new("vault.json", b"{}").unwrap();
        b.put_new("devices/aa/000001.seg", b"one").unwrap();
        b.put_new("devices/aa/000002.seg", b"two").unwrap();
        assert!(matches!(
            b.put_new("devices/aa/000001.seg", b"again"),
            Err(BackendError::AlreadyExists(_))
        ));
        assert_eq!(b.get("devices/aa/000001.seg").unwrap(), b"one");
        assert!(matches!(
            b.get("devices/aa/000009.seg"),
            Err(BackendError::NotFound(_))
        ));
        let root_entries = b.list("").unwrap();
        assert_eq!(
            root_entries
                .iter()
                .map(|e| (e.name.as_str(), e.is_dir))
                .collect::<Vec<_>>(),
            [("devices", true), ("vault.json", false)]
        );
        let aa = b.list("devices/aa").unwrap();
        assert_eq!(aa.len(), 2, "{aa:?}");
        assert_eq!(aa[1].size, 3);
        b.delete("devices/aa/000001.seg").unwrap();
        b.delete("devices/aa/000001.seg").unwrap();
        assert_eq!(b.list("devices/aa").unwrap().len(), 1);
        b.replace("vault.json", b"{\"new\":1}").unwrap();
        assert_eq!(b.get("vault.json").unwrap(), b"{\"new\":1}");
        assert_eq!(b.list("").unwrap().len(), 2);
        b.delete("devices/aa/000002.seg").unwrap();
        b.delete("devices/aa").unwrap();
        b.delete("devices").unwrap();
        b.delete("vault.json").unwrap();
        assert!(b.list("").unwrap().is_empty(), "{:?}", b.list(""));

        // A vault over it: create, push, and read back through a second connection.
        let device = promptly_vault::DeviceId::generate();
        let (vault, _code) =
            Vault::create(&b, device.clone(), "pw", KdfParams::fast_for_tests()).unwrap();
        let mut sync = promptly_vault::SyncState::default();
        let op = promptly_vault::Op::Put {
            col: promptly_vault::model::Collection::Hosts,
            id: "h1".into(),
            ts: promptly_vault::Timestamp(1, device.clone()),
            at: String::new(),
            fields: [("label".to_string(), serde_json::json!("web-1"))]
                .into_iter()
                .collect(),
        };
        vault.push(&mut sync, &[op]).unwrap();

        let b2 = SftpBackend::connect_blocking(
            &params,
            Arc::new(QuietPrompter),
            Arc::new(Trusting(Mutex::new(Vec::new()))),
            &root,
        )
        .unwrap();
        let other = promptly_vault::DeviceId::generate();
        let v2 = Vault::open(&b2, other.clone(), "pw").unwrap();
        let mut state = promptly_vault::State::new();
        let mut clock = promptly_vault::Clock::new(other);
        let mut sync2 = promptly_vault::SyncState::default();
        let report = v2.pull(&mut sync2, &mut state, &mut clock).unwrap();
        assert_eq!(report.files_applied, 1);
        assert_eq!(
            state.list(promptly_vault::model::Collection::Hosts)[0].1["label"],
            "web-1"
        );

        // Tidy up on the server.
        for d in b.list("devices").unwrap() {
            for f in b.list(&format!("devices/{}", d.name)).unwrap() {
                b.delete(&format!("devices/{}/{}", d.name, f.name)).unwrap();
            }
            b.delete(&format!("devices/{}", d.name)).unwrap();
        }
        b.delete("devices").unwrap();
        b.delete("vault.json").unwrap();
        b.delete("").unwrap();
    }
}
