//! Where small secrets live: saved passwords, private keys and the vault key.
//!
//! They are files in the data folder, encrypted with a device key that the app
//! keeps in the platform's own secure storage (Keychain on Apple, Keystore on
//! Android, Credential Manager on Windows, the Secret Service on Linux) and
//! hands to the engine at startup. The engine never links a platform keychain
//! library directly.

pub trait SecretStore: Send + Sync {
    /// Store `value` under `key`, replacing any previous value.
    fn put(&self, key: &str, value: &[u8]) -> Result<(), SecretError>;
    /// Read the value under `key`, or `None` if there is none.
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, SecretError>;
    /// Remove the value under `key`. Removing a missing key is not an error.
    fn delete(&self, key: &str) -> Result<(), SecretError>;
    /// Every key with a value, in no particular order.
    fn list(&self) -> Result<Vec<String>, SecretError>;
}

#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("the secret store is locked; unlock the device first")]
    Locked,
    #[error("the platform refused: {0}")]
    Platform(String),
    /// The value is there but this device's key does not open it: sealed
    /// with a key that has since been replaced, or damaged.
    #[error("{0}")]
    Unreadable(String),
}

/// An in-memory store for tests and for the CLI, which has no keychain.
#[derive(Default)]
pub struct MemorySecretStore {
    inner: std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>,
}

impl SecretStore for MemorySecretStore {
    fn put(&self, key: &str, value: &[u8]) -> Result<(), SecretError> {
        self.inner
            .lock()
            .unwrap()
            .insert(key.to_string(), value.to_vec());
        Ok(())
    }
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, SecretError> {
        Ok(self.inner.lock().unwrap().get(key).cloned())
    }
    fn delete(&self, key: &str) -> Result<(), SecretError> {
        self.inner.lock().unwrap().remove(key);
        Ok(())
    }
    fn list(&self) -> Result<Vec<String>, SecretError> {
        Ok(self.inner.lock().unwrap().keys().cloned().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_store_round_trips() {
        let s = MemorySecretStore::default();
        assert_eq!(s.get("k").unwrap(), None);
        s.put("k", b"v").unwrap();
        assert_eq!(s.get("k").unwrap().as_deref(), Some(&b"v"[..]));
        s.delete("k").unwrap();
        s.delete("k").unwrap();
        assert_eq!(s.get("k").unwrap(), None);
    }
}

/// Secrets as files, one per id, readable only by the owner.
///
/// With a device key each file is sealed with it, bound to its id, so a copy
/// of the folder is useless without the platform's secure storage. Without
/// one (a Linux desktop with no Secret Service) the files are plain, as
/// OpenSSH keeps `~/.ssh/id_*`, and only file permissions protect them.
/// When the secure storage has a key but refuses it, the store is locked:
/// nothing is read or written, so no secret is ever saved in the clear.
pub struct FileSecretStore {
    dir: std::path::PathBuf,
    mode: Mode,
}

enum Mode {
    Plain,
    Encrypted(Dek),
    Locked,
}

impl FileSecretStore {
    /// Plain files, protected only by file permissions. Once any secret here
    /// has been encrypted, it refuses to write, so a lost key never turns
    /// into plaintext.
    pub fn new(dir: std::path::PathBuf) -> Self {
        Self {
            dir,
            mode: Mode::Plain,
        }
    }

    /// Files encrypted with `key`, the device key. Plain files left from
    /// before the key was available are sealed now.
    pub fn encrypted(dir: std::path::PathBuf, key: Dek) -> Self {
        let s = Self {
            dir,
            mode: Mode::Encrypted(key),
        };
        s.seal_plain_files();
        s
    }

    /// Refuses every read and write, for a device whose secure storage
    /// could not be opened.
    pub fn locked(dir: std::path::PathBuf) -> Self {
        Self {
            dir,
            mode: Mode::Locked,
        }
    }

    /// Whether every secret is encrypted on disk. False while any file is
    /// plain or could not be checked.
    pub fn is_encrypted(&self) -> bool {
        matches!(self.mode, Mode::Encrypted(_)) && matches!(self.scan(), Ok((p, _)) if p.is_empty())
    }

    pub fn is_locked(&self) -> bool {
        matches!(self.mode, Mode::Locked)
    }

    /// Ids whose file is plain, and whether any file is not. Any file that
    /// cannot be read fails the whole scan, so nothing is assumed about it.
    fn scan(&self) -> Result<(Vec<String>, bool), SecretError> {
        let mut plain = Vec::new();
        let mut any_other = false;
        for id in self.list()? {
            let bytes = std::fs::read(self.dir.join(&id)).map_err(|e| {
                SecretError::Platform(format!("could not check saved secret {id:?}: {e}"))
            })?;
            match stored(&bytes) {
                Stored::Plain(_) => plain.push(id),
                Stored::Sealed => any_other = true,
            }
        }
        Ok((plain, any_other))
    }

    /// Rewrite each plain file sealed. Each rewrite replaces its file in
    /// one rename, so a crash leaves it either plain or sealed, never torn;
    /// a file that fails stays plain and is tried again next start, and
    /// `is_encrypted` stays false until none is left.
    fn seal_plain_files(&self) {
        for id in self.scan().map(|(p, _)| p).unwrap_or_default() {
            if let Ok(Some(value)) = self.get(&id) {
                let _ = self.put(&id, &value);
            }
        }
    }

    /// Move the secrets in `dir` that were encrypted with a key now lost for
    /// good to a folder beside it, named `<dir>.unreadable-<time>`. Plain
    /// ones stay, since they can still be read.
    pub fn put_aside(dir: &std::path::Path) -> Result<(), SecretError> {
        let io = |e: std::io::Error| SecretError::Platform(e.to_string());
        let mut sealed = Vec::new();
        for id in Self::new(dir.into()).list()? {
            let bytes = std::fs::read(dir.join(&id)).map_err(io)?;
            if let Stored::Sealed = stored(&bytes) {
                sealed.push(id);
            }
        }
        if sealed.is_empty() {
            return Ok(());
        }
        let stamp = time::OffsetDateTime::now_utc().unix_timestamp();
        let mut aside = dir.as_os_str().to_owned();
        aside.push(format!(".unreadable-{stamp}"));
        let aside = Self::new(aside.into());
        aside.ensure_dir()?;
        for id in sealed {
            std::fs::rename(dir.join(&id), aside.dir.join(&id)).map_err(io)?;
        }
        Ok(())
    }

    fn aad(key: &str) -> Vec<u8> {
        format!("promptly-secret/{key}").into_bytes()
    }

    fn path_for(&self, key: &str) -> Result<std::path::PathBuf, SecretError> {
        let ok = !key.is_empty()
            && key.len() <= 128
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
            && !key.starts_with('.');
        if !ok {
            return Err(SecretError::Platform(format!("invalid secret id {key:?}")));
        }
        Ok(self.dir.join(key))
    }

    fn ensure_dir(&self) -> Result<(), SecretError> {
        std::fs::create_dir_all(&self.dir).map_err(|e| SecretError::Platform(e.to_string()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700));
        }
        Ok(())
    }
}

impl SecretStore for FileSecretStore {
    fn put(&self, key: &str, value: &[u8]) -> Result<(), SecretError> {
        let path = self.path_for(key)?;
        let value = match &self.mode {
            Mode::Encrypted(k) => {
                seal(k, &Self::aad(key), value).map_err(|e| SecretError::Platform(e.to_string()))?
            }
            Mode::Plain if self.scan()?.1 => return Err(SecretError::Locked),
            Mode::Plain => [PLAIN, value].concat(),
            Mode::Locked => return Err(SecretError::Locked),
        };
        self.ensure_dir()?;
        let tmp = path.with_extension("tmp");
        {
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts
                .open(&tmp)
                .map_err(|e| SecretError::Platform(e.to_string()))?;
            use std::io::Write;
            f.write_all(&value)
                .and_then(|_| f.sync_all())
                .map_err(|e| SecretError::Platform(e.to_string()))?;
        }
        std::fs::rename(&tmp, &path).map_err(|e| SecretError::Platform(e.to_string()))
    }

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, SecretError> {
        let path = self.path_for(key)?;
        if let Mode::Locked = self.mode {
            return Err(SecretError::Locked);
        }
        match std::fs::read(&path) {
            Ok(bytes) => match (&self.mode, stored(&bytes)) {
                (Mode::Locked, _) => Err(SecretError::Locked),
                // With a key: saved before the key was available, and
                // sealed at the next start.
                (Mode::Encrypted(_) | Mode::Plain, Stored::Plain(value)) => {
                    Ok(Some(value.to_vec()))
                }
                (Mode::Encrypted(k), Stored::Sealed) => {
                    open(k, &Self::aad(key), &bytes).map(Some).map_err(|_| {
                        SecretError::Unreadable(format!(
                            "saved secret {key:?} could not be decrypted with this device's key"
                        ))
                    })
                }
                (Mode::Plain, Stored::Sealed) => Err(SecretError::Locked),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(SecretError::Platform(e.to_string())),
        }
    }

    fn delete(&self, key: &str) -> Result<(), SecretError> {
        let path = self.path_for(key)?;
        if let Mode::Locked = self.mode {
            return Err(SecretError::Locked);
        }
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(SecretError::Platform(e.to_string())),
        }
    }
    fn list(&self) -> Result<Vec<String>, SecretError> {
        let read = match std::fs::read_dir(&self.dir) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(SecretError::Platform(e.to_string())),
        };
        let mut out = Vec::new();
        for entry in read {
            let entry = entry.map_err(|e| SecretError::Platform(e.to_string()))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || name.ends_with(".tmp") {
                continue;
            }
            if self.path_for(&name).is_ok() {
                out.push(name);
            }
        }
        Ok(out)
    }
}

use promptly_vault::crypto::{open, seal, Dek, MAGIC};

/// The start of every plain secret file, so no value, whatever its bytes,
/// is ever taken for an encrypted one or the other way round.
const PLAIN: &[u8] = b"PSECPLN1";

/// What a secret file holds, told by how it starts.
enum Stored<'a> {
    /// The value itself.
    Plain(&'a [u8]),
    /// An envelope sealed with a device key, or what is left of one.
    Sealed,
}

/// Plain files start with [`PLAIN`] and sealed ones with the envelope's
/// magic. Promptly 1.0 wrote the bare value with neither (it had no device
/// key yet), and every value it saved was text: a password, a private key,
/// a key passphrase or the vault key in base64. So a file that starts with
/// neither and is text is one of those, still plain, and is sealed at the
/// next start like any other. Anything else (empty, stopping part way
/// through the magic, or bytes that are not text, as a damaged envelope's
/// are) is taken for a sealed file that cannot be opened: never read as a
/// value, and left on disk as it is.
fn stored(bytes: &[u8]) -> Stored<'_> {
    if let Some(value) = bytes.strip_prefix(PLAIN) {
        Stored::Plain(value)
    } else if bytes.starts_with(MAGIC)
        || MAGIC.starts_with(bytes)
        || std::str::from_utf8(bytes).is_err()
    {
        Stored::Sealed
    } else {
        Stored::Plain(bytes)
    }
}

#[cfg(test)]
mod file_tests {
    use super::*;

    #[test]
    fn file_store_round_trips_with_owner_only_permissions() {
        let dir = std::env::temp_dir().join(format!("promptly-secrets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s = FileSecretStore::new(dir.clone());
        assert_eq!(s.get("k1").unwrap(), None);
        s.put("k1", b"hello").unwrap();
        assert_eq!(s.get("k1").unwrap().as_deref(), Some(&b"hello"[..]));
        s.put("k1", b"replaced").unwrap();
        assert_eq!(s.get("k1").unwrap().as_deref(), Some(&b"replaced"[..]));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("k1"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
            let dmode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(dmode, 0o700);
        }
        s.delete("k1").unwrap();
        s.delete("k1").unwrap();
        assert_eq!(s.get("k1").unwrap(), None);
        assert!(s.get("../etc/passwd").is_err(), "ids are never paths");
        assert!(s.put(".hidden", b"x").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn encrypted_store_seals_each_file_to_its_id() {
        let dir = std::env::temp_dir().join(format!("promptly-secrets-enc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let key = Dek::generate();
        let s = FileSecretStore::encrypted(dir.clone(), key.clone());
        assert!(s.is_encrypted());
        s.put("pw", b"hunter2").unwrap();
        let raw = std::fs::read(dir.join("pw")).unwrap();
        assert!(raw.starts_with(promptly_vault::crypto::MAGIC));
        assert!(
            !raw.windows(7).any(|w| w == b"hunter2"),
            "no plaintext on disk"
        );
        assert_eq!(s.get("pw").unwrap().as_deref(), Some(&b"hunter2"[..]));
        assert_eq!(s.list().unwrap(), vec!["pw".to_string()]);

        // A file moved to another id does not open.
        std::fs::copy(dir.join("pw"), dir.join("other")).unwrap();
        assert!(s.get("other").is_err());
        // Nor does it open with another key, or with no key at all.
        assert!(FileSecretStore::encrypted(dir.clone(), Dek::generate())
            .get("pw")
            .is_err());
        assert!(FileSecretStore::new(dir.clone()).get("pw").is_err());

        // Once anything is sealed, the plain store will not write.
        assert!(matches!(
            FileSecretStore::new(dir.clone()).put("pw", b"leak"),
            Err(SecretError::Locked)
        ));
        assert_eq!(s.get("pw").unwrap().as_deref(), Some(&b"hunter2"[..]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plain_secrets_are_sealed_once_a_key_is_available() {
        let dir = std::env::temp_dir().join(format!("promptly-secrets-up-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let plain = FileSecretStore::new(dir.clone());
        plain.put("pw", b"hunter2").unwrap();
        plain.put("vault-dek", &[7u8; 32]).unwrap();
        assert!(!plain.is_encrypted());

        let key = Dek::generate();
        let s = FileSecretStore::encrypted(dir.clone(), key.clone());
        assert!(s.is_encrypted(), "every file sealed at open");
        for id in ["pw", "vault-dek"] {
            assert!(std::fs::read(dir.join(id))
                .unwrap()
                .starts_with(promptly_vault::crypto::MAGIC));
        }
        // And after a restart they read back.
        let again = FileSecretStore::encrypted(dir.clone(), key);
        assert_eq!(again.get("pw").unwrap().as_deref(), Some(&b"hunter2"[..]));
        assert_eq!(
            again.get("vault-dek").unwrap().as_deref(),
            Some(&[7u8; 32][..])
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn secrets_saved_by_promptly_1_0_read_back_and_are_sealed() {
        let dir = std::env::temp_dir().join(format!("promptly-secrets-v10-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // As 1.0 wrote them: the bare value, no marker.
        let dek = b"N3qxv5yXQm3m0Zr8c1n2b3v4c5x6z7a8s9d0f1g2h3j=";
        std::fs::write(dir.join("vault-dek"), dek).unwrap();
        std::fs::write(dir.join("pw"), b"hunter2").unwrap();

        // Read as they are where there is no secure storage.
        let plain = FileSecretStore::new(dir.clone());
        assert_eq!(plain.get("vault-dek").unwrap().as_deref(), Some(&dek[..]));
        assert!(!plain.is_encrypted());
        plain.put("other", b"x").unwrap();

        // With a device key they are sealed at open and read back after.
        let key = Dek::generate();
        let s = FileSecretStore::encrypted(dir.clone(), key.clone());
        assert!(s.is_encrypted(), "every file sealed at open");
        for id in ["vault-dek", "pw", "other"] {
            assert!(std::fs::read(dir.join(id)).unwrap().starts_with(MAGIC));
        }
        let again = FileSecretStore::encrypted(dir.clone(), key.clone());
        assert_eq!(again.get("vault-dek").unwrap().as_deref(), Some(&dek[..]));
        assert_eq!(again.get("pw").unwrap().as_deref(), Some(&b"hunter2"[..]));

        // A sealed file cut short, even to nothing, or one whose start was
        // lost, is damaged: never a value, and never rewritten.
        let mut headless = seal(&key, b"x", b"hunter2").unwrap();
        headless.drain(..4);
        for cut in [&b""[..], &b"PV"[..], &MAGIC[..], &headless[..]] {
            std::fs::write(dir.join("pw"), cut).unwrap();
            assert!(matches!(again.get("pw"), Err(SecretError::Unreadable(_))));
            assert!(matches!(
                FileSecretStore::new(dir.clone()).get("pw"),
                Err(SecretError::Locked)
            ));
            drop(FileSecretStore::encrypted(dir.clone(), key.clone()));
            assert_eq!(std::fs::read(dir.join("pw")).unwrap(), cut, "left as it is");
        }
        // A 1.0 value that happens to start like an envelope stays an
        // unreadable file, untouched, rather than be guessed at.
        std::fs::write(dir.join("pw"), b"PVLT-looking password").unwrap();
        assert!(again.get("pw").is_err());
        drop(FileSecretStore::encrypted(dir.clone(), key.clone()));
        assert_eq!(
            std::fs::read(dir.join("pw")).unwrap(),
            b"PVLT-looking password"
        );
        // And one sealed with another key says so, as its own error.
        FileSecretStore::encrypted(dir.clone(), Dek::generate())
            .put("pw", b"hunter2")
            .unwrap();
        assert!(matches!(again.get("pw"), Err(SecretError::Unreadable(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_plain_value_that_looks_like_ciphertext_stays_plain() {
        let dir =
            std::env::temp_dir().join(format!("promptly-secrets-pvlt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let plain = FileSecretStore::new(dir.clone());
        plain.put("pw", b"PVLT-example").unwrap();
        assert_eq!(
            plain.get("pw").unwrap().as_deref(),
            Some(&b"PVLT-example"[..])
        );
        plain.put("pw", b"PVLT-changed").unwrap();

        let key = Dek::generate();
        let s = FileSecretStore::encrypted(dir.clone(), key.clone());
        assert!(s.is_encrypted());
        assert_eq!(s.get("pw").unwrap().as_deref(), Some(&b"PVLT-changed"[..]));

        // A tampered envelope is an error, never read as plaintext.
        let mut raw = std::fs::read(dir.join("pw")).unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 1;
        std::fs::write(dir.join("pw"), &raw).unwrap();
        assert!(FileSecretStore::encrypted(dir.clone(), key)
            .get("pw")
            .is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unreadable_file_is_never_taken_as_safe() {
        let dir =
            std::env::temp_dir().join(format!("promptly-secrets-unread-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        FileSecretStore::new(dir.clone())
            .put("pw", b"hunter2")
            .unwrap();
        // A directory where a file should be cannot be read as one, even by root.
        std::fs::create_dir(dir.join("odd")).unwrap();
        let key = Dek::generate();
        let s = FileSecretStore::encrypted(dir.clone(), key.clone());
        assert!(!s.is_encrypted(), "the scan could not finish");
        assert!(FileSecretStore::new(dir.clone()).put("new", b"x").is_err());

        // Once it can be read, the next start finishes the job.
        std::fs::remove_dir(dir.join("odd")).unwrap();
        let s = FileSecretStore::encrypted(dir.clone(), key);
        assert!(s.is_encrypted());
        assert_eq!(s.get("pw").unwrap().as_deref(), Some(&b"hunter2"[..]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_locked_store_reads_and_writes_nothing() {
        let dir =
            std::env::temp_dir().join(format!("promptly-secrets-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        FileSecretStore::encrypted(dir.clone(), Dek::generate())
            .put("pw", b"hunter2")
            .unwrap();
        let before = std::fs::read(dir.join("pw")).unwrap();
        let s = FileSecretStore::locked(dir.clone());
        assert!(s.is_locked() && !s.is_encrypted());
        assert!(matches!(s.get("pw"), Err(SecretError::Locked)));
        assert!(matches!(s.put("pw", b"leak"), Err(SecretError::Locked)));
        assert!(matches!(s.put("new", b"leak"), Err(SecretError::Locked)));
        assert!(matches!(s.delete("pw"), Err(SecretError::Locked)));
        assert_eq!(
            std::fs::read(dir.join("pw")).unwrap(),
            before,
            "ciphertext untouched"
        );
        assert!(!dir.join("new").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
