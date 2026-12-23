//! Keeps the local store in step with the vault: configuration, the
//! background loop, secrets, and the status the app shows.
//!
//! Lives outside `api/` so the bridge generator does not see its internals.

use std::collections::HashSet;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use promptly_ssh::{
    Algorithm, ConnectError, ConnectParams, Endpoint, FileKnownHosts, HostKeyInfo, HostKeyStatus,
    KnownHosts, PublicKey, QuietPrompter, SftpBackend, SftpError,
};
use promptly_store::{Collection, SecretError, SecretStore, Store};
use promptly_term::TermSize;
use promptly_vault::backend::LocalFolder;
use promptly_vault::manifest::ManifestError;
use promptly_vault::model::{Device, Host, KnownHost};
use promptly_vault::policy::{self, Kept, KeptPlan};
use promptly_vault::{
    crypto, Backend, Dek, DeviceId, Manifest, Marker, RecoveryCode, SyncError, Vault,
};
use serde::{Deserialize, Serialize};

use crate::api::sync::{SyncAttention, SyncBackendKind, SyncDevice, SyncStatus};
use crate::frb_generated::StreamSink;

pub const META_VAULT: &str = "vault";
pub const META_SECRET_MARKERS: &str = "secret_markers";
pub const META_KNOWN_HOST_MARKER: &str = "known_hosts_applied";
/// The records kept on this device last time, with their tombstones.
pub const META_KEPT: &str = "kept_on_device";
/// The folder this device writes in the vault, once it is not the store's
/// own id: a device removed from a vault joins it again as a new one.
pub const META_DEVICE: &str = "vault_device";
pub const DEK_SECRET_ID: &str = "vault-dek";
/// The secrets saved on this device while sync was off. With no vault key
/// they could not be sealed then, so on the next join this device's copy
/// is the newer one and goes up, rather than the vault's older one coming
/// down over it.
pub const META_EDITED_OFFLINE: &str = "secrets_edited_offline";

/// Settle time after a local change before pushing.
const DEBOUNCE: Duration = Duration::from_secs(2);
/// How often to look for other devices' changes with nothing else going
/// on. A listing is one cheap call per device folder.
const PERIOD: Duration = Duration::from_secs(30);
const MAX_BACKOFF: Duration = Duration::from_secs(3600);

/// The device's known-hosts files, plus a record in the vault for every
/// key trusted here, so trusting a server once trusts it on every device.
pub struct VaultKnownHosts {
    files: FileKnownHosts,
}

impl VaultKnownHosts {
    pub fn new() -> Self {
        let files = crate::api::store::known_hosts_files();
        // A failure only means those servers are not in the vault yet; the
        // file itself still counts here, and the next sync tries again.
        if let Ok(store) = store() {
            let _ = import_user_known_hosts(&store, &files);
        }
        Self { files }
    }
}

/// When `~/.ssh/known_hosts` was last brought into the vault: each file's
/// size and modification time.
pub const META_USER_KNOWN_HOSTS: &str = "user_known_hosts_imported";

/// Bring the servers trusted in the user's own `~/.ssh/known_hosts` into
/// the vault, so they are trusted on every device: the first time, and
/// again whenever the file changes. A host the vault already trusts keeps
/// its key, as Promptly's own trust has the last word on this device too.
/// Hashed and wildcard lines, and `@revoked` ones, stay in the file only,
/// read from it as before (see [`FileKnownHosts::user_trusts`]).
fn import_user_known_hosts(store: &Store, files: &FileKnownHosts) -> Result<(), String> {
    let stamp: Vec<String> = files
        .user_files()
        .iter()
        .map(|p| match std::fs::metadata(p) {
            Ok(m) => {
                let modified = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_nanos());
                format!("{} {} {modified}", p.display(), m.len())
            }
            Err(_) => format!("{} -", p.display()),
        })
        .collect();
    let stamp = stamp.join("\n");
    if store
        .meta_get(META_USER_KNOWN_HOSTS)
        .map_err(|e| e.to_string())?
        .as_deref()
        == Some(stamp.as_str())
    {
        return Ok(());
    }
    let trusted: std::collections::BTreeSet<(String, u16)> = store
        .list(Collection::KnownHosts)
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter_map(|r| serde_json::from_str::<KnownHost>(&r.json).ok())
        .map(|k| (k.host.to_ascii_lowercase(), k.port))
        .collect();
    let mut added = false;
    for t in files.user_trusts() {
        if trusted.contains(&(t.host.clone(), t.port)) {
            continue;
        }
        let info = HostKeyInfo::from_key(&t.host, t.port, &t.key);
        let record = KnownHost {
            id: promptly_vault::model::new_id(),
            host: t.host,
            port: t.port,
            key_type: info.algorithm,
            fingerprint_sha256: info.fingerprint,
            public_key: info.public_key,
            first_seen_at: time::OffsetDateTime::now_utc(),
            first_seen_device: store.device_id().to_string(),
        };
        let json = serde_json::to_string(&record).expect("known host serialises");
        added |= store
            .put(Collection::KnownHosts, &record.id.to_string(), &json)
            .map_err(|e| e.to_string())?;
    }
    store
        .meta_set(META_USER_KNOWN_HOSTS, &stamp)
        .map_err(|e| e.to_string())?;
    if added {
        notify_change();
    }
    Ok(())
}

impl Default for VaultKnownHosts {
    fn default() -> Self {
        Self::new()
    }
}

impl KnownHosts for VaultKnownHosts {
    fn check(&self, host: &str, port: u16, key: &PublicKey) -> HostKeyStatus {
        self.files.check(host, port, key)
    }

    fn known_algorithms(&self, host: &str, port: u16) -> Vec<Algorithm> {
        self.files.known_algorithms(host, port)
    }

    fn remember(&self, host: &str, port: u16, key: &PublicKey) -> std::io::Result<()> {
        self.files.remember(host, port, key)?;
        if let Ok(store) = store() {
            let info = HostKeyInfo::from_key(host, port, key);
            let record = KnownHost {
                id: promptly_vault::model::new_id(),
                host: host.to_ascii_lowercase(),
                port,
                key_type: info.algorithm,
                fingerprint_sha256: info.fingerprint,
                public_key: info.public_key,
                first_seen_at: time::OffsetDateTime::now_utc(),
                first_seen_device: store.device_id().to_string(),
            };
            // One record per (host, port): the key trusted now replaces any
            // trusted before, on every device.
            let mut exists = false;
            for r in store.list(Collection::KnownHosts).unwrap_or_default() {
                let Ok(k) = serde_json::from_str::<KnownHost>(&r.json) else {
                    continue;
                };
                if !k.host.eq_ignore_ascii_case(&record.host) || k.port != record.port {
                    continue;
                }
                if k.public_key == record.public_key && !exists {
                    exists = true;
                } else {
                    let _ = store.delete(Collection::KnownHosts, &r.id);
                    notify_change();
                }
            }
            if !exists {
                if let Ok(json) = serde_json::to_string(&record) {
                    let _ = store.put(Collection::KnownHosts, &record.id.to_string(), &json);
                    notify_change();
                }
            }
        }
        Ok(())
    }
}

/// Keys other devices trusted land in this device's known-hosts file.
fn apply_pulled_known_hosts(store: &Store) -> Result<(), String> {
    let applied: std::collections::BTreeSet<String> = store
        .meta_get(META_KNOWN_HOST_MARKER)
        .map_err(|e| e.to_string())?
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let mut now = applied.clone();
    let files = crate::api::store::known_hosts_files();
    import_user_known_hosts(store, &files)?;
    // Normally one record per host; two devices that trusted different
    // keys at once leave two until one of them trusts again. The newest
    // trust wins, the same on every device.
    let mut newest: std::collections::BTreeMap<(String, u16), (KnownHost, bool)> =
        Default::default();
    for r in store
        .list(Collection::KnownHosts)
        .map_err(|e| e.to_string())?
    {
        let Ok(k) = serde_json::from_str::<KnownHost>(&r.json) else {
            continue;
        };
        let fresh = now.insert(r.id);
        let slot = newest.entry((k.host.to_ascii_lowercase(), k.port));
        match slot {
            std::collections::btree_map::Entry::Vacant(v) => {
                v.insert((k, fresh));
            }
            std::collections::btree_map::Entry::Occupied(mut o) => {
                let (best, any_fresh) = o.get_mut();
                *any_fresh |= fresh;
                if (k.first_seen_at, k.id) > (best.first_seen_at, best.id) {
                    *best = k;
                }
            }
        }
    }
    for (k, any_fresh) in newest.into_values() {
        if !any_fresh {
            continue;
        }
        if let Ok(key) = PublicKey::from_openssh(&k.public_key) {
            if files.check(&k.host, k.port, &key) != HostKeyStatus::Known {
                let _ = files.remember(&k.host, k.port, &key);
            }
        }
    }
    if now.len() != applied.len() {
        store
            .meta_set(
                META_KNOWN_HOST_MARKER,
                &serde_json::to_string(&now).expect("set serialises"),
            )
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// What is kept in the store's metadata once a vault is set up.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VaultConfig {
    pub kind: String,
    pub path: String,
    pub vault_id: String,
    pub device_name: String,
    #[serde(default)]
    pub recovery_hint: Option<String>,
    /// For SFTP: the saved host the vault lives on.
    #[serde(default)]
    pub host_id: Option<String>,
    /// The manifest's [`Manifest::keys_fingerprint`] when this device last
    /// unlocked it; a different one means the passphrase changed elsewhere.
    /// Missing in setups from before this was kept: the first sync fills it.
    ///
    /// [`Manifest::keys_fingerprint`]: promptly_vault::Manifest::keys_fingerprint
    #[serde(default)]
    pub manifest_keys: Option<String>,
    /// A full snapshot is still owed: the key was changed and the snapshot
    /// under the new one could not be written yet.
    #[serde(default)]
    pub snapshot_due: bool,
    /// This device made the vault and is not done enrolling in it: its
    /// record and every secret it has still have to go up.
    #[serde(default)]
    pub setup_due: bool,
}

impl VaultConfig {
    pub fn kind(&self) -> SyncBackendKind {
        match self.kind.as_str() {
            "sftp" => SyncBackendKind::Sftp,
            _ => SyncBackendKind::LocalFolder,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct Status {
    syncing: bool,
    last_sync_at: Option<String>,
    last_error: Option<String>,
    /// Set when the vault itself needs the person, not just another try.
    attention: Option<SyncAttention>,
    warnings: Vec<String>,
    /// Operations applied from other devices since the app started; the
    /// UI reloads its lists when this moves.
    changes: u32,
    /// The size of the vault's files, measured after each sync on the
    /// sync thread: listing an SFTP vault is too slow for the UI thread.
    vault_bytes: u64,
}

enum Wake {
    LocalChange,
    Now,
    /// Work out when the next run is due again, without running now (a
    /// sync the person started has just reset the backoff).
    Reschedule,
}

pub struct SyncEngine {
    status: Mutex<Status>,
    sink: Mutex<Option<StreamSink<SyncStatus>>>,
    wake: Mutex<Option<Sender<Wake>>>,
    /// One sync at a time.
    run: Mutex<()>,
    /// Failed runs in a row, for the backoff.
    failures: Mutex<u32>,
}

pub static ENGINE: LazyLock<SyncEngine> = LazyLock::new(|| SyncEngine {
    status: Mutex::new(Status::default()),
    sink: Mutex::new(None),
    wake: Mutex::new(None),
    run: Mutex::new(()),
    failures: Mutex::new(0),
});

/// How long the loop waits before its next run after `failures` failed
/// runs in a row: the usual period when all is well, otherwise ten seconds
/// doubling with each failure, up to an hour.
pub fn retry_delay(failures: u32) -> Duration {
    if failures == 0 {
        return PERIOD;
    }
    let doublings = (failures - 1).min(16);
    Duration::from_secs(10u64 << doublings).min(MAX_BACKOFF)
}

/// What a sync run that failed tells the person: the words, and whether it
/// needs them to do something about the vault.
struct Failure {
    message: String,
    attention: Option<SyncAttention>,
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self {
            message,
            attention: None,
        }
    }
}

/// The manifest check's verdict in plain words, when it needs the person.
fn manifest_failure(e: SyncError) -> Failure {
    let (attention, message) = match e {
        SyncError::NoVault => (
            SyncAttention::VaultMissing,
            "The vault folder is gone, or the settings file in it is. Nothing on this device is lost. Set the vault up again here, or disconnect this device.",
        ),
        SyncError::Manifest(ManifestError::NewerFormat(_)) => (
            SyncAttention::UpdateNeeded,
            "This vault was last changed by a newer version of Promptly. Update Promptly on this device to keep syncing. Everything here keeps working meanwhile.",
        ),
        SyncError::KeysChanged => (
            SyncAttention::PassphraseChanged,
            "The vault's passphrase or key was changed on another device. Type the vault's passphrase to keep syncing.",
        ),
        SyncError::DifferentVault => (
            SyncAttention::DifferentVault,
            "The vault folder now holds a different vault. Type that vault's passphrase to join it, or disconnect this device.",
        ),
        other => return other.to_string().into(),
    };
    Failure {
        message: message.into(),
        attention: Some(attention),
    }
}

/// The vault key for a sync run. One this device has lost, or holds but
/// cannot open (sealed with a device key that has since been replaced, or
/// damaged), needs the person: the vault's passphrase or recovery code
/// brings it back from the vault itself. Anything else, such as a file
/// that could not be read just now, is tried again as usual.
fn sync_dek() -> Result<Dek, Failure> {
    let unreadable = || {
        Failure {
        message: "This device can't read its saved copy of the vault key, so sync is paused. Nothing on this device is lost. Type the vault's passphrase, or your recovery code, to unlock it again.".into(),
        attention: Some(SyncAttention::VaultKeyUnreadable),
    }
    };
    let bytes = match secrets().get(DEK_SECRET_ID) {
        Ok(Some(bytes)) => bytes,
        Ok(None) | Err(SecretError::Unreadable(_)) => return Err(unreadable()),
        Err(e) => return Err(e.to_string().into()),
    };
    B64.decode(bytes)
        .ok()
        .and_then(|raw| Dek::from_slice(&raw))
        .ok_or_else(unreadable)
}

/// Another device removed this one: nothing it writes counts any more.
fn removed_failure() -> Failure {
    Failure {
        message: "This device was removed from the vault on another device, so it no longer syncs. Everything on it stays here and keeps working. To sync it again, disconnect it and join the vault again.".into(),
        attention: Some(SyncAttention::Removed),
    }
}

/// The folder this device writes in the vault: the store's own id, unless
/// it was removed once and joined again as a new device.
pub fn vault_device(store: &Store) -> DeviceId {
    store
        .meta_get(META_DEVICE)
        .ok()
        .flatten()
        .and_then(|s| DeviceId::parse(&s))
        .unwrap_or_else(|| store.device_id().clone())
}

/// Whether this device's record says another device removed it.
fn is_removed(store: &Store, device: &DeviceId) -> bool {
    store
        .get(Collection::Devices, &device.as_uuid().to_string())
        .ok()
        .flatten()
        .and_then(|r| serde_json::from_str::<Device>(&r.json).ok())
        .is_some_and(|d| d.is_removed())
}

/// A vault handle writing as a new device, kept from now on, for a device
/// that was removed and is joining again.
fn as_new_device<'a>(store: &Store, vault: &Vault<'a>) -> Result<Vault<'a>, String> {
    let device = DeviceId::generate();
    store
        .meta_set(META_DEVICE, device.as_str())
        .map_err(|e| e.to_string())?;
    Ok(vault.for_device(device))
}

fn saved_kept(store: &Store) -> Result<Kept, String> {
    Ok(store
        .meta_get(META_KEPT)
        .map_err(|e| e.to_string())?
        .map(|s| policy::kept_from_json(&s))
        .unwrap_or_default())
}

fn save_kept(store: &Store, kept: &Kept) -> Result<(), String> {
    store
        .meta_set(META_KEPT, &policy::kept_to_json(kept))
        .map_err(|e| e.to_string())
}

/// What a secret's bytes are: keys announce themselves.
fn secret_kind(value: &[u8]) -> &'static str {
    if value.starts_with(b"-----BEGIN") || value.starts_with(b"PuTTY-User-Key") {
        "private_key"
    } else {
        "password"
    }
}

/// Work out what stays on this device (see [`policy`]) and give the vault
/// handle that. A record going back into the vault was tombstoned there,
/// so it is written again in full, newer than the tombstone: deleted and
/// put back at once, which changes nothing here.
fn keep_on_device<'a>(
    store: &Store,
    dek: &Dek,
    vault: Vault<'a>,
) -> Result<(Vault<'a>, KeptPlan), String> {
    let previous = saved_kept(store)?;
    let plan = store.with_state(|state| policy::plan_kept(state, &previous));
    // A host or key going back takes the passwords and keys it uses along,
    // even one saved before sync was set up, which has no record yet.
    let mut back = plan.back.clone();
    for (col, id) in &plan.back {
        let used = store.with_state(|state| {
            state
                .record(*col, id)
                .map(|r| policy::secrets_used(*col, &r.visible_fields()))
                .unwrap_or_default()
        });
        for secret in used {
            let key = (Collection::Secrets, secret);
            if !plan.kept.contains_key(&key) && !back.contains(&key) {
                back.push(key);
            }
        }
    }
    for (col, id) in &back {
        match store.get(*col, id).map_err(|e| e.to_string())? {
            // Only one that was kept here last time needs writing again.
            Some(record) if plan.back.contains(&(*col, id.clone())) => {
                store.delete(*col, id).map_err(|e| e.to_string())?;
                store
                    .put(*col, id, &record.json)
                    .map_err(|e| e.to_string())?;
                if *col == Collection::Secrets {
                    mark_secret(store, id, store.newest_ts(*col, id).as_ref())?;
                }
            }
            Some(_) => {}
            // A password kept here from the start has no record yet.
            None if *col == Collection::Secrets => {
                if let Some(value) = secrets().get(id).map_err(|e| e.to_string())? {
                    put_secret_record(store, dek, id, secret_kind(&value), &value)?;
                }
            }
            None => {}
        }
    }
    let vault = vault.with_kept(plan.kept.clone());
    Ok((vault, plan))
}

fn store() -> Result<Arc<Store>, String> {
    crate::api::store::store()
}

fn secrets() -> Arc<dyn SecretStore> {
    crate::api::store::secrets()
}

pub fn config() -> Result<Option<VaultConfig>, String> {
    match store()?.meta_get(META_VAULT).map_err(|e| e.to_string())? {
        Some(json) => serde_json::from_str(&json)
            .map(Some)
            .map_err(|e| format!("the vault configuration is not valid: {e}")),
        None => Ok(None),
    }
}

fn save_config(store: &Store, config: &VaultConfig) -> Result<(), String> {
    store
        .meta_set(
            META_VAULT,
            &serde_json::to_string(config).expect("config serialises"),
        )
        .map_err(|e| e.to_string())
}

pub fn dek() -> Result<Dek, String> {
    let bytes = secrets()
        .get(DEK_SECRET_ID)
        .map_err(|e| e.to_string())?
        .ok_or("the vault key is missing from this device; set up sync again")?;
    let raw = B64
        .decode(bytes)
        .map_err(|_| "the vault key on this device is not valid")?;
    Dek::from_slice(&raw).ok_or_else(|| "the vault key on this device is not valid".to_string())
}

/// The join code another device can enrol with (VAULT.md section 11): the
/// vault, where it is here, its data key (`dek`, base64 as kept on this
/// device) and the manifest's keys when this device last looked, as JSON.
/// The QR code shows the same text. Not until this device has read the
/// manifest: without its keys, the other device could not tell whether the
/// code is still current.
pub fn join_code(config: &VaultConfig, dek: &str) -> Result<String, String> {
    let keys = config
        .manifest_keys
        .as_deref()
        .ok_or("Sync once first, so the code can say which vault key is current.")?;
    Ok(serde_json::json!({
        "v": 1,
        "vault_id": config.vault_id,
        "kind": config.kind,
        "path": config.path,
        "dek": dek,
        "keys": keys,
    })
    .to_string())
}

/// Open the vault in `backend`, whose manifest is `manifest`, to join it:
/// with the passphrase, the recovery code or a join code, whichever is
/// given (the first, if several).
pub fn open_to_join<'a>(
    backend: &'a dyn Backend,
    device: DeviceId,
    manifest: &Manifest,
    passphrase: Option<String>,
    recovery_code: Option<String>,
    join: Option<String>,
) -> Result<Vault<'a>, String> {
    if let Some(p) = passphrase {
        return Vault::open(backend, device, &p).map_err(|e| e.to_string());
    }
    if let Some(code) = recovery_code {
        let code = RecoveryCode::parse(&code).ok_or(
            "That is not a recovery code: expect eight groups of four letters and digits.",
        )?;
        return Vault::open_with_recovery(backend, device, &code).map_err(|e| e.to_string());
    }
    let Some(join) = join else {
        return Err("A passphrase, a recovery code or a join code is needed.".into());
    };
    const NOT_A_CODE: &str = "That is not a join code. On a device already in the vault, open Settings, Sync, Add another device, Show code, and copy the code as text.";
    let code: serde_json::Value = serde_json::from_str(join.trim()).map_err(|_| NOT_A_CODE)?;
    let field = |name: &str| code.get(name).and_then(serde_json::Value::as_str);
    let (Some(vault_id), Some(dek), Some(keys)) = (field("vault_id"), field("dek"), field("keys"))
    else {
        return Err(NOT_A_CODE.into());
    };
    let dek = B64
        .decode(dek)
        .ok()
        .and_then(|raw| Dek::from_slice(&raw))
        .ok_or(NOT_A_CODE)?;
    if vault_id != manifest.vault_id {
        return Err("That join code is for a different vault from the one in this folder.".into());
    }
    // A code from before a passphrase change or a new key: the key in it
    // may not open anything written since.
    if keys != manifest.keys_fingerprint() {
        return Err("That join code is out of date: the vault's passphrase or key has changed since it was shown. Show a new code on the other device.".into());
    }
    Ok(Vault::with_dek(
        backend,
        device,
        manifest.vault_id.clone(),
        dek,
    ))
}

/// One SFTP connection is kept between runs, for as long as it answers.
static SFTP_CACHE: Mutex<Option<(String, Arc<SftpBackend>)>> = Mutex::new(None);

pub fn backend_for(config: &VaultConfig) -> Result<Arc<dyn Backend>, String> {
    match config.kind() {
        SyncBackendKind::LocalFolder => Ok(Arc::new(LocalFolder::new(&config.path))),
        SyncBackendKind::Sftp => {
            let host_id = config.host_id.clone().ok_or("the SFTP setup has no host")?;
            Ok(connect_sftp(&host_id, &config.path)?)
        }
    }
}

pub fn forget_sftp() {
    *SFTP_CACHE.lock().unwrap() = None;
}

/// The saved host as connection parameters, using its stored password or
/// key, with its group's defaults and jump hosts resolved as a terminal
/// connection does. Unattended, so anything that would need a prompt is an
/// error that says what to do.
pub fn sftp_params(store: &Store, host_id: &str) -> Result<(ConnectParams, String), String> {
    let (mut request, label) = crate::host_plan::unattended_request(store, &*secrets(), host_id)?;
    let endpoint = Endpoint {
        user: request.user.clone(),
        host: request.host.clone(),
        port: request.port,
    };
    let params = crate::api::ssh::params_for(&mut request, endpoint, TermSize::default(), None);
    Ok((params, label))
}

/// Connect to the saved host over SFTP, reusing a live connection.
pub fn connect_sftp(host_id: &str, remote_dir: &str) -> Result<Arc<SftpBackend>, String> {
    let key = format!("{host_id}\n{remote_dir}");
    let kept = SFTP_CACHE.lock().unwrap().clone();
    if let Some((_, backend)) = kept.filter(|(k, _)| *k == key) {
        // It can have dropped since, as when the computer slept.
        if backend.answers() {
            return Ok(backend);
        }
    }
    let store = store()?;
    let (params, label) = sftp_params(&store, host_id)?;
    let known_hosts = Arc::new(VaultKnownHosts::new());
    let backend = SftpBackend::connect_blocking(
        &params,
        Arc::new(QuietPrompter),
        known_hosts,
        remote_dir,
    )
    .map_err(|e| match e {
        SftpError::Connect(ConnectError::HostKeyRejected { changed: false }) => {
            format!("Connect to {label} in the terminal once first, so its host key is trusted.")
        }
        SftpError::Connect(ConnectError::HostKeyRejected { changed: true }) => format!(
            "{label} showed a different host key from the one trusted before, so sync stopped. This can mean someone is intercepting the connection. Check with whoever runs the server before connecting to it in the terminal."
        ),
        SftpError::Connect(ConnectError::HostKeyRevoked) => format!(
            "{label}'s host key is marked as revoked in a known_hosts file, so sync stopped."
        ),
        SftpError::Connect(ConnectError::Cancelled)
        | SftpError::Connect(ConnectError::AuthFailed { .. }) => format!(
            "The saved login for {label} did not work. Check the password or key on the host."
        ),
        SftpError::Connect(ConnectError::KeyNeedsPassphrase) => format!(
            "The key for {label} needs its passphrase, which sync can't ask for. Connect to {label} in the terminal once, with Remember passphrase on."
        ),
        SftpError::Connect(e) => {
            let plain = e.explain();
            format!("{label}: {}. {}", plain.title, plain.hint)
        }
        other => format!("{label}: {other}"),
    })?;
    let backend = Arc::new(backend);
    *SFTP_CACHE.lock().unwrap() = Some((key, backend.clone()));
    Ok(backend)
}

/// A label for where the vault lives, for the status line.
pub fn location_for(config: &VaultConfig) -> String {
    match config.kind() {
        SyncBackendKind::LocalFolder => config.path.clone(),
        SyncBackendKind::Sftp => {
            let label = config
                .host_id
                .as_ref()
                .and_then(|id| store().ok()?.get(Collection::Hosts, id).ok().flatten())
                .and_then(|r| serde_json::from_str::<Host>(&r.json).ok())
                .map(|h| h.label)
                .unwrap_or_else(|| "a server".into());
            format!("{label} · {}", config.path)
        }
    }
}

fn put_device_record(store: &Store, device: &DeviceId, name: &str) -> Result<(), String> {
    let record = Device {
        id: device.as_uuid(),
        name: name.to_string(),
        platform: std::env::consts::OS.to_string(),
        enrolled_at: time::OffsetDateTime::now_utc(),
        last_seen_at: Some(time::OffsetDateTime::now_utc()),
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        removed_at: None,
        removed_after: None,
    };
    store
        .put(
            Collection::Devices,
            &record.id.to_string(),
            &serde_json::to_string(&record).expect("device serialises"),
        )
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Store the configuration and key after a successful create or join, and
/// enrol this device: its record, every local secret that may travel, and
/// a first sync. `keep_markers` is for the same vault under a new key:
/// everything read before stays read.
pub fn finish_setup(
    mut config: VaultConfig,
    dek: &Dek,
    vault: &Vault,
    first_snapshot: bool,
    keep_markers: bool,
) -> Result<(), String> {
    let store = store()?;
    secrets()
        .put(DEK_SECRET_ID, B64.encode(dek.0).as_bytes())
        .map_err(|e| format!("could not keep the vault key: {e}"))?;
    save_config(&store, &config)?;
    if !keep_markers {
        store.reset_sync_state().map_err(|e| e.to_string())?;
    }
    for key in [META_SECRET_MARKERS, META_KEPT] {
        store.meta_delete(key).map_err(|e| e.to_string())?;
    }
    // Removed from this vault before: join as a new device, since nothing
    // written in the old one's name counts any more.
    let mut vault = vault.clone();
    if is_removed(&store, vault.device()) {
        vault = as_new_device(&store, &vault)?;
    }
    put_device_record(&store, vault.device(), &config.device_name)?;
    {
        let _guard = ENGINE.run.lock().unwrap();
        let (mut vault, plan) = keep_on_device(&store, dek, vault)?;
        let report = store.pull(&vault).map_err(|e| e.to_string())?;
        ENGINE.status.lock().unwrap().changes += report.ops_applied as u32;
        // The vault knew of the removal when this device did not.
        if is_removed(&store, vault.device()) {
            vault = as_new_device(&store, &vault)?;
            put_device_record(&store, vault.device(), &config.device_name)?;
        }
        reconcile_secrets(&store, dek, true)?;
        apply_pulled_known_hosts(&store)?;
        store.push(&vault).map_err(|e| e.to_string())?;
        store
            .compact(&vault, first_snapshot || plan.newly_kept)
            .map_err(|e| e.to_string())?;
        save_kept(&store, &plan.kept)?;
        if config.setup_due {
            config.setup_due = false;
            config.snapshot_due = false;
            save_config(&store, &config)?;
        }
        if let Ok(bytes) = vault.total_bytes() {
            ENGINE.status.lock().unwrap().vault_bytes = bytes;
        }
    }
    {
        let mut st = ENGINE.status.lock().unwrap();
        st.last_sync_at = Some(promptly_vault::ops::now_rfc3339());
        st.last_error = None;
        st.attention = None;
    }
    *ENGINE.failures.lock().unwrap() = 0;
    ensure_loop();
    emit();
    Ok(())
}

/// Enrol this device in the vault it has just made. The vault is in its
/// folder from here on, so the recovery code must reach the person whatever
/// follows. The configuration says the setup is owed until all of it is
/// done, so one that stops part way is said on the Sync screen, and the next
/// sync finishes it. Without the vault's key, which this device could not
/// keep, the Sync screen asks for the passphrase first.
pub fn enrol_creator(config: VaultConfig, vault: &Vault) {
    let config = VaultConfig {
        snapshot_due: true,
        setup_due: true,
        ..config
    };
    let Err(mut trouble) = finish_setup(config.clone(), vault.dek(), vault, true, false) else {
        return;
    };
    // It keeps the key and the configuration first, but may have stopped at
    // those.
    if dek().is_ok_and(|kept| kept != *vault.dek()) {
        // From a vault it had earlier: it must not lock anything in this one.
        let _ = secrets().delete(DEK_SECRET_ID);
    }
    if let Err(e) = store().and_then(|store| save_config(&store, &config)) {
        trouble = format!("{trouble} ({e})");
    }
    {
        let mut st = ENGINE.status.lock().unwrap();
        st.last_error = Some(trouble);
        st.attention = None;
    }
    *ENGINE.failures.lock().unwrap() = 1;
    ensure_loop();
    emit();
}

/// After a pull: the vault's secrets onto disk, then this device's own up.
/// Those saved while sync was off keep this device's copy and go up, on the
/// join or, when the join stopped part way, on the next round. When joining,
/// or finishing the setup of a vault made here, every secret the vault lacks
/// goes up too.
fn reconcile_secrets(store: &Store, dek: &Dek, joining: bool) -> Result<(), String> {
    let edited = edited_offline(store);
    apply_pulled_secrets(store, dek, &edited)?;
    if joining || !edited.is_empty() {
        upload_local_secrets(store, dek, &edited, joining)?;
    }
    if !edited.is_empty() {
        // Only now: each is in a record, which the next push sends.
        store
            .meta_delete(META_EDITED_OFFLINE)
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Every secret this device has travels in the vault, except those of
/// hosts and keys kept on this device. Runs after a pull, so a secret the
/// vault already holds under this key is left as it is: stamping it again
/// would make this device's copy beat a newer change from another device.
/// One deleted elsewhere was removed from disk by the pull, so it does
/// not come back either. Those in `edited`, saved here while sync was off,
/// go up whatever the vault holds; without `all`, only those do. One of
/// those kept on this device that already has a record has it brought up
/// to date, which stays here like the rest of them, so the next round does
/// not bring back the copy from before.
fn upload_local_secrets(
    store: &Store,
    dek: &Dek,
    edited: &HashSet<String>,
    all: bool,
) -> Result<(), String> {
    let kept = store.with_state(policy::kept_on_device);
    for id in secrets().list().map_err(|e| e.to_string())? {
        let is_kept = kept.contains(&(Collection::Secrets, id.clone()));
        // A kept one with no record has nothing to bring back, and a new
        // record now would miss the list of what stays here, made before.
        let has_record = || {
            store
                .get(Collection::Secrets, &id)
                .map(|r| r.is_some())
                .unwrap_or(true)
        };
        if id == DEK_SECRET_ID || (is_kept && (!edited.contains(&id) || !has_record())) {
            continue;
        }
        if !all && !edited.contains(&id) {
            continue;
        }
        let in_vault = store
            .get(Collection::Secrets, &id)
            .map_err(|e| e.to_string())?
            .and_then(|r| serde_json::from_str::<serde_json::Value>(&r.json).ok())
            .and_then(|v| serde_json::from_value::<Vec<u8>>(v.get("ciphertext")?.clone()).ok())
            .is_some_and(|ct| crypto::open(dek, format!("secret/{id}").as_bytes(), &ct).is_ok());
        if in_vault && !edited.contains(&id) {
            continue;
        }
        if let Some(value) = secrets().get(&id).map_err(|e| e.to_string())? {
            put_secret_record(store, dek, &id, secret_kind(&value), &value)?;
        }
    }
    Ok(())
}

/// Encrypt a secret under the vault key and store it as a `secrets` record.
/// Whether it travels follows the host or key that uses it (see
/// [`policy`]); a record marked local only itself stays so.
pub fn put_secret_record(
    store: &Store,
    dek: &Dek,
    id: &str,
    kind: &str,
    value: &[u8],
) -> Result<(), String> {
    let aad = format!("secret/{id}");
    let ciphertext = crypto::seal(dek, aad.as_bytes(), value).map_err(|e| e.to_string())?;
    let sync = store
        .get(Collection::Secrets, id)
        .map_err(|e| e.to_string())?
        .and_then(|r| serde_json::from_str::<serde_json::Value>(&r.json).ok())
        .and_then(|v| v.get("sync")?.as_str().map(str::to_string))
        .unwrap_or_else(|| "vault".into());
    let record = serde_json::json!({
        "id": id,
        "kind": kind,
        "ciphertext": ciphertext,
        "sync": sync,
    });
    store
        .put(Collection::Secrets, id, &record.to_string())
        .map_err(|e| e.to_string())?;
    if let Some(ts) = store.newest_ts(Collection::Secrets, id) {
        mark_secret(store, id, Some(&ts))?;
    }
    Ok(())
}

fn markers(store: &Store) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    Ok(store
        .meta_get(META_SECRET_MARKERS)
        .map_err(|e| e.to_string())?
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default())
}

fn mark_secret(
    store: &Store,
    id: &str,
    ts: Option<&promptly_vault::Timestamp>,
) -> Result<(), String> {
    let mut m = markers(store)?;
    match ts {
        Some(ts) => {
            m.insert(
                id.to_string(),
                serde_json::to_value(ts).expect("timestamp serialises"),
            );
        }
        None => {
            m.remove(id);
        }
    }
    store
        .meta_set(
            META_SECRET_MARKERS,
            &serde_json::Value::Object(m).to_string(),
        )
        .map_err(|e| e.to_string())
}

/// Note a secret saved or deleted while sync is off; see [`META_EDITED_OFFLINE`].
pub fn note_edited_offline(store: &Store, id: &str) -> Result<(), String> {
    let mut edited = edited_offline(store);
    if edited.insert(id.to_string()) {
        let json = serde_json::to_string(&edited).expect("ids serialise");
        store
            .meta_set(META_EDITED_OFFLINE, &json)
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn edited_offline(store: &Store) -> HashSet<String> {
    store
        .meta_get(META_EDITED_OFFLINE)
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Bring the secret files in line with the `secrets` records: new or
/// changed ones are decrypted and written, deleted ones removed. Those in
/// `skip` are left as this device has them.
fn apply_pulled_secrets(store: &Store, dek: &Dek, skip: &HashSet<String>) -> Result<(), String> {
    let mut m = markers(store)?;
    let mut changed = false;
    let records = store.with_state(|state| {
        state
            .records()
            .filter(|(c, _, _)| *c == Collection::Secrets)
            .map(|(_, id, r)| {
                (
                    id.to_string(),
                    r.is_visible(),
                    r.visible_fields(),
                    r.newest_ts().cloned(),
                )
            })
            .collect::<Vec<_>>()
    });
    for (id, visible, fields, newest) in records {
        let Some(newest) = newest else { continue };
        if skip.contains(&id) {
            continue;
        }
        let seen = m
            .get(&id)
            .and_then(|v| serde_json::from_value::<promptly_vault::Timestamp>(v.clone()).ok());
        if seen.as_ref() == Some(&newest) {
            continue;
        }
        if visible {
            let Some(ct) = fields
                .get("ciphertext")
                .and_then(|v| serde_json::from_value::<Vec<u8>>(v.clone()).ok())
            else {
                continue;
            };
            let aad = format!("secret/{id}");
            match crypto::open(dek, aad.as_bytes(), &ct) {
                Ok(plain) => {
                    secrets().put(&id, &plain).map_err(|e| e.to_string())?;
                }
                Err(e) => {
                    ENGINE
                        .status
                        .lock()
                        .unwrap()
                        .warnings
                        .push(format!("secret {id}: {e}"));
                    continue;
                }
            }
        } else {
            secrets().delete(&id).map_err(|e| e.to_string())?;
        }
        m.insert(
            id,
            serde_json::to_value(&newest).expect("timestamp serialises"),
        );
        changed = true;
    }
    if changed {
        store
            .meta_set(
                META_SECRET_MARKERS,
                &serde_json::Value::Object(m).to_string(),
            )
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// One full round: pull, secrets, push, compact. Returns the warnings.
pub fn sync_once() -> Result<(), String> {
    let _guard = ENGINE.run.lock().unwrap();
    // Read after the lock: a key change that held it may have just saved a new one.
    let Some(config) = config()? else {
        return Err("sync is not set up".into());
    };
    {
        let mut st = ENGINE.status.lock().unwrap();
        st.syncing = true;
        st.warnings.clear();
    }
    emit();
    let result = (|| {
        let store = store()?;
        let device = vault_device(&store);
        // Removed on another device: this one's writes no longer count, so
        // it does not go near the vault at all.
        if is_removed(&store, &device) {
            return Err(removed_failure());
        }
        let dek = match sync_dek() {
            Ok(dek) => dek,
            Err(failure) => {
                // A different vault in the folder is said first: it is
                // joined only from its own card, never by unlocking this
                // device's key again.
                let elsewhere = backend_for(&config)
                    .ok()
                    .and_then(|b| Vault::read_manifest(&*b).ok())
                    .is_some_and(|m| m.vault_id != config.vault_id);
                if elsewhere {
                    return Err(manifest_failure(SyncError::DifferentVault));
                }
                return Err(failure);
            }
        };
        let backend = backend_for(&config)?;
        let vault = Vault::with_dek(&*backend, device, config.vault_id.clone(), dek.clone());
        // The manifest first, every time: writing into a folder whose vault
        // is gone, newer, or locked differently now would only do harm.
        let keys = vault
            .check_manifest(config.manifest_keys.as_deref())
            .map_err(manifest_failure)?;
        let mut config = config.clone();
        if config.manifest_keys.is_none() {
            config.manifest_keys = Some(keys);
            save_config(&store, &config)?;
        }
        let (vault, plan) = keep_on_device(&store, &dek, vault)?;
        let report = store.pull(&vault).map_err(|e| e.to_string())?;
        // Said whatever comes of the rest of this run: what was read is in
        // the store now, and the next run won't read it again.
        {
            let mut st = ENGINE.status.lock().unwrap();
            st.changes = st.changes.wrapping_add(report.ops_applied as u32);
        }
        if is_removed(&store, vault.device()) {
            return Err(removed_failure());
        }
        if config.setup_due {
            put_device_record(&store, vault.device(), &config.device_name)?;
        }
        reconcile_secrets(&store, &dek, config.setup_due)?;
        apply_pulled_known_hosts(&store)?;
        // A key change that stopped part way: lock again whatever secrets
        // are still under the old key, from this device's copies.
        if config.snapshot_due {
            reseal_secrets(&store, None, &dek)?;
        }
        store.push(&vault).map_err(|e| e.to_string())?;
        // A snapshot now when records just left the vault (it carries their
        // tombstones) or one is owed after a key change.
        let force = plan.newly_kept || config.snapshot_due;
        store.compact(&vault, force).map_err(|e| e.to_string())?;
        save_kept(&store, &plan.kept)?;
        if config.snapshot_due || config.setup_due {
            config.snapshot_due = false;
            config.setup_due = false;
            save_config(&store, &config)?;
        }
        let bytes = vault.total_bytes().ok();
        Ok::<(Vec<String>, Option<u64>), Failure>((report.warnings, bytes))
    })();
    let mut st = ENGINE.status.lock().unwrap();
    st.syncing = false;
    match &result {
        Ok((warnings, bytes)) => {
            if let Some(bytes) = bytes {
                st.vault_bytes = *bytes;
            }
            st.last_sync_at = Some(promptly_vault::ops::now_rfc3339());
            st.last_error = None;
            st.attention = None;
            st.warnings.extend(warnings.iter().cloned());
            *ENGINE.failures.lock().unwrap() = 0;
        }
        Err(e) => {
            st.last_error = Some(e.message.clone());
            st.attention = e.attention;
            let mut failures = ENGINE.failures.lock().unwrap();
            *failures = failures.saturating_add(1);
            forget_sftp();
        }
    }
    drop(st);
    emit();
    result.map(|_| ()).map_err(|e| e.message)
}

/// A sync the person asked for: it starts the backoff over, whatever
/// happened before, and the loop takes its timing from the result.
pub fn sync_now() -> Result<(), String> {
    *ENGINE.failures.lock().unwrap() = 0;
    let result = sync_once();
    wake(Wake::Reschedule);
    result
}

/// Ask the loop for a run soon, as when the app comes to the front.
pub fn sync_soon() {
    wake(Wake::Now);
}

fn wake(w: Wake) {
    if let Some(tx) = ENGINE.wake.lock().unwrap().as_ref() {
        let _ = tx.send(w);
    }
}

/// The vault this device is set up for, opened with the key it holds.
fn current_vault<'a>(
    store: &Store,
    config: &VaultConfig,
    backend: &'a dyn Backend,
) -> Result<Vault<'a>, String> {
    Ok(Vault::with_dek(
        backend,
        vault_device(store),
        config.vault_id.clone(),
        dek()?,
    ))
}

/// After the passphrase or key changed elsewhere, or the folder took a
/// different vault: unlock what is there now with its passphrase or
/// recovery code. Same vault and key: this device carries on where it was,
/// and writes a full snapshot in case its folder was lost along the way.
/// Same vault, new key: everything is encrypted again with the new key and
/// a snapshot under it replaces this device's old files; what was read
/// before stays read. Otherwise this is joining afresh, as setup would,
/// and only when `join_other_vault` says the person asked for that.
pub fn unlock_again(
    passphrase: Option<String>,
    recovery_code: Option<String>,
    join_other_vault: bool,
) -> Result<(), String> {
    let Some(mut config) = config()? else {
        return Err("sync is not set up".into());
    };
    let store = store()?;
    let backend = backend_for(&config)?;
    let device = vault_device(&store);
    let manifest = Vault::read_manifest(&*backend).map_err(|e| e.to_string())?;
    let vault = match (passphrase, recovery_code) {
        (Some(p), _) => Vault::open(&*backend, device, &p).map_err(|e| e.to_string())?,
        (None, Some(code)) => {
            let code = promptly_vault::RecoveryCode::parse(&code).ok_or(
                "That is not a recovery code: expect eight groups of four letters and digits.",
            )?;
            Vault::open_with_recovery(&*backend, device, &code).map_err(|e| e.to_string())?
        }
        (None, None) => return Err("A passphrase or a recovery code is needed.".into()),
    };
    config.manifest_keys = Some(manifest.keys_fingerprint());
    config.recovery_hint = manifest.recovery_hint().map(str::to_string);
    let same_vault = vault.vault_id() == config.vault_id;
    // Joining another vault is only ever what the person asked for, from
    // the card that said the folder holds one: unlocking again for any
    // other reason (a changed passphrase, a vault key this device cannot
    // read) stays with this vault, whatever a sync meanwhile found, and
    // nothing here or in either vault is touched.
    if !same_vault && !join_other_vault {
        return Err("The vault folder now holds a different vault, so nothing was changed. Press Sync now to see it, then join it or disconnect this device.".into());
    }
    if !same_vault || dek().ok().as_ref() != Some(vault.dek()) {
        config.vault_id = vault.vault_id().to_string();
        // A setup that never got as far as keeping the key starts over.
        let keep_markers = same_vault && !config.setup_due;
        return finish_setup(config, vault.dek(), &vault, true, keep_markers);
    }
    save_config(&store, &config)?;
    {
        let _guard = ENGINE.run.lock().unwrap();
        let dek = vault.dek().clone();
        let (vault, plan) = keep_on_device(&store, &dek, vault)?;
        // A key change here that stopped after keeping the new key: lock
        // the secrets again before the snapshot.
        if config.snapshot_due {
            reseal_secrets(&store, None, &dek)?;
        }
        store.push(&vault).map_err(|e| e.to_string())?;
        store.compact(&vault, true).map_err(|e| e.to_string())?;
        save_kept(&store, &plan.kept)?;
    }
    sync_now()
}

/// The vault folder, or its manifest, is gone: write a new manifest for the
/// same vault from the key this device holds, under `passphrase`, and a
/// full snapshot beside it, so every device can carry on. Returns the new
/// recovery code; the old one no longer opens the vault.
pub fn recreate(passphrase: &str, params: promptly_vault::KdfParams) -> Result<String, String> {
    let Some(mut config) = config()? else {
        return Err("sync is not set up".into());
    };
    let store = store()?;
    let backend = backend_for(&config)?;
    let vault = current_vault(&store, &config, &*backend)?;
    let (manifest, code) = {
        let _guard = ENGINE.run.lock().unwrap();
        // What stays on this device is settled before the manifest is
        // written, so nothing after that can stop the code being returned.
        let (vault, plan) = keep_on_device(&store, &dek()?, vault)?;
        let (manifest, code) =
            vault
                .recreate_manifest(passphrase, params)
                .map_err(|e| match e {
                    SyncError::VaultExists => {
                        "The vault is back in its folder. Sync again instead.".to_string()
                    }
                    other => other.to_string(),
                })?;
        // The new manifest is written, so from here on the code must reach
        // the person: what follows is best effort. The snapshot that brings
        // the records back stays owed until it is written, so a failure
        // here is retried, and reported, by the next sync.
        let pushed = store.push(&vault).is_ok();
        let _ = store.compact(&vault, true);
        if pushed {
            let _ = save_kept(&store, &plan.kept);
        }
        (manifest, code)
    };
    config.manifest_keys = Some(manifest.keys_fingerprint());
    config.recovery_hint = Some(code.hint());
    let _ = save_config(&store, &config);
    let _ = sync_now();
    Ok(code.as_str().to_string())
}

/// Encrypt every saved secret again under `new`, from the record (opened
/// with `old`, when there is one) or, failing that, from the copy on this
/// device. Records `new` opens already are left as they are, so this can
/// run again after stopping part way.
fn reseal_secrets(store: &Store, old: Option<&Dek>, new: &Dek) -> Result<(), String> {
    for r in store.list(Collection::Secrets).map_err(|e| e.to_string())? {
        let fields: serde_json::Value = serde_json::from_str(&r.json).map_err(|e| e.to_string())?;
        let kind = fields
            .get("kind")
            .and_then(|k| k.as_str())
            .unwrap_or("password")
            .to_string();
        let aad = format!("secret/{}", r.id);
        let ct = fields
            .get("ciphertext")
            .and_then(|v| serde_json::from_value::<Vec<u8>>(v.clone()).ok());
        let opens = |dek: &Dek| {
            ct.as_ref()
                .and_then(|ct| crypto::open(dek, aad.as_bytes(), ct).ok())
        };
        if opens(new).is_some() {
            continue;
        }
        let value = match old.and_then(opens) {
            Some(v) => Some(v),
            None => secrets().get(&r.id).map_err(|e| e.to_string())?,
        };
        match value {
            Some(v) => put_secret_record(store, new, &r.id, &kind, &v)?,
            None => ENGINE.status.lock().unwrap().warnings.push(format!(
                "secret {}: could not be read to lock it again",
                r.id
            )),
        }
    }
    Ok(())
}

/// Give the vault a new key (VAULT.md section 11), wrapped under
/// `passphrase` and a new recovery code, which is returned to show once.
/// Everything is synced first, the secrets are encrypted again, and a full
/// snapshot under the new key replaces this device's files. A device that
/// holds only the old key, a removed one included, reads nothing written
/// from now on. The other devices ask for the passphrase once.
const SAME_PASSPHRASE: &str = "Choose a passphrase the vault does not have now: whoever knows the current one could open the new key with it.";

pub fn rotate_key(passphrase: &str, params: promptly_vault::KdfParams) -> Result<String, String> {
    // Everything every device wrote, so the new snapshot leaves nothing out.
    sync_once()?;
    let Some(mut config) = config()? else {
        return Err("sync is not set up".into());
    };
    let store = store()?;
    let backend = backend_for(&config)?;
    // The passphrase it has now would hand the new key to whoever knows it.
    let current = Vault::read_manifest(&*backend).map_err(|e| e.to_string())?;
    if current.unlock(passphrase).is_ok() {
        return Err(SAME_PASSPHRASE.into());
    }
    let guard = ENGINE.run.lock().unwrap();
    let old_dek = dek()?;
    let (old, plan) = keep_on_device(&store, &old_dek, current_vault(&store, &config, &*backend)?)?;
    let known = config
        .manifest_keys
        .clone()
        .ok_or("Sync once before changing the key.")?;
    // Saved before the vault changes, so a run that stops at any point
    // after leaves the next sync, or unlock, to lock the secrets again and
    // write the snapshot. Should the key not change after all, it costs
    // only a snapshot.
    config.snapshot_due = true;
    save_config(&store, &config)?;
    let (vault, manifest, code) = old
        .rotate(&known, passphrase, params)
        .map_err(|e| match e {
            SyncError::KeysChanged => "The vault's passphrase or key was changed on another device just now. Sync, then try again.".to_string(),
            other => other.to_string(),
        })?;
    // The vault is locked with the new key from here on, so the new code
    // must reach the person whatever follows. Until the snapshot under the
    // new key is out, the next sync finishes what is left: the secrets
    // locked again from this device's copies, then the snapshot.
    let mut trouble = None;
    let mut note = |e: String| {
        trouble.get_or_insert(e);
    };
    if let Err(e) = secrets().put(DEK_SECRET_ID, B64.encode(vault.dek().0).as_bytes()) {
        // Nothing more under the old key: the next sync finds the key
        // changed and asks for the passphrase, which locks everything again.
        note(format!("The vault has a new key, but this device could not keep it ({e}). Type the passphrase on the Sync screen to unlock it again."));
    } else {
        config.manifest_keys = Some(manifest.keys_fingerprint());
        config.recovery_hint = Some(code.hint());
        if let Err(e) = save_config(&store, &config) {
            note(e);
        }
        let written = reseal_secrets(&store, Some(&old_dek), vault.dek()).and_then(|_| {
            store
                .push(&vault)
                .and_then(|_| store.compact(&vault, true))
                .map_err(|e| e.to_string())
        });
        match written {
            Ok(_) => {
                config.snapshot_due = false;
                if let Err(e) =
                    save_config(&store, &config).and_then(|_| save_kept(&store, &plan.kept))
                {
                    note(e);
                }
            }
            Err(e) => note(e),
        }
    }
    {
        let mut st = ENGINE.status.lock().unwrap();
        if trouble.is_none() {
            st.last_sync_at = Some(promptly_vault::ops::now_rfc3339());
            st.attention = None;
        }
        st.last_error = trouble;
    }
    drop(guard);
    emit();
    Ok(code.as_str().to_string())
}

/// Remove another device (VAULT.md section 11): its record is marked
/// removed, with the last of its files this device has read. Every device
/// then ignores whatever it writes after that, and it stops syncing once
/// it finds out. Its folder is tidied away by a later snapshot that holds
/// everything it had. It keeps the copy it has; [`rotate_key`] stops it
/// reading anything new.
pub fn remove_device(record_id: &str) -> Result<(), String> {
    let store = store()?;
    if config()?.is_none() {
        return Err("sync is not set up".into());
    }
    if record_id == vault_device(&store).as_uuid().to_string() {
        return Err("To remove this device, disconnect it instead.".into());
    }
    let folder = uuid::Uuid::parse_str(record_id)
        .map(|u| DeviceId::from_uuid(&u))
        .map_err(|_| "That is not one of the vault's devices.".to_string())?;
    // Everything it has written so far first: that much still counts.
    sync_once()?;
    let record = store
        .get(Collection::Devices, record_id)
        .map_err(|e| e.to_string())?
        .ok_or("That device is no longer in the vault.")?;
    let mut device: Device = serde_json::from_str(&record.json).map_err(|e| e.to_string())?;
    let after = store
        .sync_state()
        .map_err(|e| e.to_string())?
        .markers
        .get(&folder)
        .map_or(0, Marker::highest);
    device.removed_at = Some(time::OffsetDateTime::now_utc());
    device.removed_after = Some(after);
    store
        .put(
            Collection::Devices,
            record_id,
            &serde_json::to_string(&device).expect("device serialises"),
        )
        .map_err(|e| e.to_string())?;
    // Out at once, so the others stop listening to it soon. If it cannot
    // go yet, the status says so and it goes with the next sync.
    let _ = sync_once();
    Ok(())
}

/// Called after any local change to a record or secret.
pub fn notify_change() {
    wake(Wake::LocalChange);
}

/// Start the background loop if sync is set up and it is not running.
pub fn ensure_loop() {
    // Tests drive every run themselves.
    if cfg!(test) {
        return;
    }
    let mut wake = ENGINE.wake.lock().unwrap();
    if wake.is_some() {
        return;
    }
    if !matches!(config(), Ok(Some(_))) {
        return;
    }
    let (tx, rx) = mpsc::channel::<Wake>();
    *wake = Some(tx);
    std::thread::Builder::new()
        .name("promptly-sync".into())
        .spawn(move || {
            let mut next = Instant::now() + Duration::from_secs(1);
            loop {
                let timeout = next.saturating_duration_since(Instant::now());
                match rx.recv_timeout(timeout) {
                    Ok(Wake::LocalChange) => {
                        // Settle: more changes within the debounce window coalesce.
                        let settle = Instant::now() + DEBOUNCE;
                        while let Ok(_more) =
                            rx.recv_timeout(settle.saturating_duration_since(Instant::now()))
                        {
                            if settle <= Instant::now() {
                                break;
                            }
                        }
                    }
                    Ok(Wake::Now) => {}
                    Ok(Wake::Reschedule) => {
                        next = Instant::now() + retry_delay(*ENGINE.failures.lock().unwrap());
                        continue;
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
                if config().ok().flatten().is_none() {
                    // Disconnected: stop until set up again.
                    *ENGINE.wake.lock().unwrap() = None;
                    return;
                }
                // Success or failure, the count of failures in a row decides.
                let _ = sync_once();
                next = Instant::now() + retry_delay(*ENGINE.failures.lock().unwrap());
            }
        })
        .expect("spawn sync thread");
}

/// Forget the vault on this device. Records stay; the key and markers go.
/// Waits for a sync that is running to finish, so it can't write the vault
/// settings and markers back afterwards now that it no longer holds the
/// store while it reads and writes the vault.
pub fn disconnect() -> Result<(), String> {
    let _guard = ENGINE.run.lock().unwrap();
    let store = store()?;
    store.meta_delete(META_VAULT).map_err(|e| e.to_string())?;
    store
        .meta_delete(META_SECRET_MARKERS)
        .map_err(|e| e.to_string())?;
    store
        .meta_delete(META_KNOWN_HOST_MARKER)
        .map_err(|e| e.to_string())?;
    store.meta_delete(META_KEPT).map_err(|e| e.to_string())?;
    store
        .meta_delete(META_EDITED_OFFLINE)
        .map_err(|e| e.to_string())?;
    store.reset_sync_state().map_err(|e| e.to_string())?;
    secrets().delete(DEK_SECRET_ID).map_err(|e| e.to_string())?;
    forget_sftp();
    // The loop notices the missing config on its next wake.
    wake(Wake::Now);
    *ENGINE.status.lock().unwrap() = Status::default();
    *ENGINE.failures.lock().unwrap() = 0;
    emit();
    Ok(())
}

pub fn set_sink(sink: StreamSink<SyncStatus>) {
    *ENGINE.sink.lock().unwrap() = Some(sink);
    ensure_loop();
}

pub fn emit() {
    if let Ok(status) = status() {
        if let Some(sink) = ENGINE.sink.lock().unwrap().as_ref() {
            let _ = sink.add(status);
        }
    }
}

pub fn status() -> Result<SyncStatus, String> {
    let store = store()?;
    let config = config()?;
    let st = ENGINE.status.lock().unwrap().clone();
    let this = vault_device(&store).as_uuid().to_string();
    let mut devices: Vec<SyncDevice> = store
        .list(Collection::Devices)
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter_map(|r| serde_json::from_str::<Device>(&r.json).ok())
        .filter(|d| !d.is_removed())
        .map(|d| SyncDevice {
            id: d.id.to_string(),
            name: d.name,
            platform: d.platform,
            enrolled_at: d
                .enrolled_at
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_default(),
            last_seen_at: d.last_seen_at.and_then(|t| {
                t.format(&time::format_description::well_known::Rfc3339)
                    .ok()
            }),
            is_this_device: d.id.to_string() == this,
        })
        .collect();
    devices.sort_by(|a, b| {
        b.is_this_device
            .cmp(&a.is_this_device)
            .then(a.name.cmp(&b.name))
    });
    Ok(SyncStatus {
        configured: config.is_some(),
        kind: config.as_ref().map(|c| c.kind()),
        location: config.as_ref().map(location_for),
        vault_id: config.as_ref().map(|c| c.vault_id.clone()),
        device_id: this,
        device_name: config
            .as_ref()
            .map(|c| c.device_name.clone())
            .unwrap_or_default(),
        syncing: st.syncing,
        last_sync_at: st.last_sync_at,
        last_error: st.last_error,
        attention: st.attention,
        warnings: st.warnings,
        pending_ops: store.pending_count().map_err(|e| e.to_string())? as u32,
        devices,
        vault_bytes: st.vault_bytes.min(u32::MAX as u64) as u32,
        recovery_hint: config.and_then(|c| c.recovery_hint),
        changes: st.changes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::sync::{
        sync_create_local_folder, sync_join_local_folder, sync_recreate_vault, sync_unlock,
        SyncAttention,
    };
    use promptly_vault::{
        Clock, DeviceId, KdfParams, Manifest, Marker, RecoveryCode, State, SyncState,
    };
    use serde_json::json;

    #[test]
    fn retries_back_off_from_ten_seconds_to_an_hour() {
        assert_eq!(retry_delay(0), PERIOD);
        assert_eq!(retry_delay(1), Duration::from_secs(10));
        assert_eq!(retry_delay(2), Duration::from_secs(20));
        assert_eq!(retry_delay(6), Duration::from_secs(320));
        assert_eq!(retry_delay(9), Duration::from_secs(2560));
        assert_eq!(retry_delay(10), MAX_BACKOFF);
        assert_eq!(retry_delay(u32::MAX), MAX_BACKOFF);
    }

    #[test]
    fn a_join_code_opens_its_own_vault_and_nothing_else() {
        let root = std::env::temp_dir().join(format!("promptly-join-{}", uuid::Uuid::new_v4()));
        let (here, there) = (root.join("here"), root.join("there"));
        std::fs::create_dir_all(&here).unwrap();
        std::fs::create_dir_all(&there).unwrap();
        let backend = LocalFolder::new(&here);
        let (vault, _) = Vault::create(
            &backend,
            DeviceId::generate(),
            "a long passphrase",
            KdfParams::fast_for_tests(),
        )
        .unwrap();
        let manifest = Vault::read_manifest(&backend).unwrap();
        let config = VaultConfig {
            kind: "local_folder".into(),
            path: here.to_string_lossy().into_owned(),
            vault_id: vault.vault_id().to_string(),
            device_name: "laptop".into(),
            recovery_hint: None,
            host_id: None,
            manifest_keys: Some(manifest.keys_fingerprint()),
            snapshot_due: false,
            setup_due: false,
        };
        let code = join_code(&config, &B64.encode(vault.dek().0)).unwrap();
        let join = |code: &str, manifest: &Manifest| {
            open_to_join(
                &backend,
                DeviceId::generate(),
                manifest,
                None,
                None,
                Some(code.to_string()),
            )
        };

        let joined = join(&code, &manifest).unwrap();
        assert_eq!(joined.vault_id(), vault.vault_id());
        assert_eq!(joined.dek().0, vault.dek().0);
        // Pasted with stray spaces and a newline, it still reads.
        assert!(join(&format!("  {code}\n"), &manifest).is_ok());

        assert!(join("hello", &manifest)
            .err()
            .unwrap()
            .contains("not a join code"));
        let other_backend = LocalFolder::new(&there);
        Vault::create(
            &other_backend,
            DeviceId::generate(),
            "another passphrase",
            KdfParams::fast_for_tests(),
        )
        .unwrap();
        let other = Vault::read_manifest(&other_backend).unwrap();
        assert!(join(&code, &other)
            .err()
            .unwrap()
            .contains("different vault"));

        // After a passphrase change the code is out of date.
        let mut changed = manifest.clone();
        changed.change_passphrase(vault.dek(), "a newer passphrase");
        assert!(join(&code, &changed).err().unwrap().contains("out of date"));

        // A code that does not say which keys it is from can't be
        // checked, so it is not taken; nor is one shown before this
        // device knew the keys.
        let mut unchecked: serde_json::Value = serde_json::from_str(&code).unwrap();
        unchecked.as_object_mut().unwrap().remove("keys");
        assert!(join(&unchecked.to_string(), &manifest)
            .err()
            .unwrap()
            .contains("not a join code"));
        unchecked["keys"] = serde_json::Value::Null;
        assert!(join(&unchecked.to_string(), &manifest).is_err());
        let unknown = VaultConfig {
            manifest_keys: None,
            ..config.clone()
        };
        assert!(join_code(&unknown, &B64.encode(vault.dek().0))
            .unwrap_err()
            .contains("Sync once first"));

        // Nothing given at all.
        assert!(open_to_join(&backend, DeviceId::generate(), &manifest, None, None, None).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_server_vault_uses_the_passphrase_saved_with_a_locked_key() {
        // No secure storage in tests: secrets are plain files.
        let _ = crate::api::store::set_no_device_key();
        let store = Store::open_in_memory().unwrap();
        let plain = promptly_ssh::generate_key(promptly_ssh::KeyKind::Ed25519, "")
            .unwrap()
            .private_openssh;
        let locked = promptly_ssh::export_key(&plain, None, Some("open sesame")).unwrap();
        let (key_id, secret_id, pass_id, host_id) = (
            uuid::Uuid::new_v4(),
            uuid::Uuid::new_v4(),
            uuid::Uuid::new_v4(),
            uuid::Uuid::new_v4(),
        );
        secrets()
            .put(&secret_id.to_string(), locked.as_bytes())
            .unwrap();
        let identity = |passphrase: Option<uuid::Uuid>| {
            json!({
                "id": key_id, "label": "laptop", "key_type": "ed25519",
                "public_key": "ssh-ed25519 AAAA", "private_key_secret_id": secret_id,
                "passphrase_secret_id": passphrase,
            })
            .to_string()
        };
        store
            .put(Collection::Identities, &key_id.to_string(), &identity(None))
            .unwrap();
        let host = json!({
            "id": host_id, "label": "nas", "hostname": "nas.local", "username": "ops",
            "auth": {"kind": "identity", "identity_id": key_id},
        });
        store
            .put(Collection::Hosts, &host_id.to_string(), &host.to_string())
            .unwrap();

        // Without its passphrase the key cannot be used unattended.
        let err = sftp_params(&store, &host_id.to_string()).unwrap_err();
        assert!(err.contains("passphrase that is not saved"), "{err}");

        secrets().put(&pass_id.to_string(), b"open sesame").unwrap();
        store
            .put(
                Collection::Identities,
                &key_id.to_string(),
                &identity(Some(pass_id)),
            )
            .unwrap();
        let (params, label) = sftp_params(&store, &host_id.to_string()).unwrap();
        assert_eq!(label, "nas");
        match &params.auth {
            promptly_ssh::AuthMethod::Key {
                private_key,
                passphrase,
            } => {
                assert_eq!(*private_key, locked);
                assert_eq!(passphrase.as_deref(), Some("open sesame"));
            }
            other => panic!("expected a key login, got {other:?}"),
        }
        for id in [secret_id, pass_id] {
            secrets().delete(&id.to_string()).unwrap();
        }
    }

    /// Whether the vault in `folder`, opened with its recovery code as
    /// another device would, holds the secret `id`.
    fn holds_secret(folder: &std::path::Path, code: &str, id: &str) -> bool {
        let backend = LocalFolder::new(folder);
        let code = RecoveryCode::parse(code).unwrap();
        let other = DeviceId::generate();
        let vault = Vault::open_with_recovery(&backend, other.clone(), &code).unwrap();
        let mut state = promptly_vault::State::new();
        vault
            .pull(
                &mut promptly_vault::SyncState::default(),
                &mut state,
                &mut promptly_vault::Clock::new(other),
            )
            .unwrap();
        let held = state.list(Collection::Secrets);
        held.iter().any(|(found, _)| **found == *id)
    }

    /// Run by the test below, since both need the app's own store.
    fn creating_a_vault_gives_the_recovery_code_whatever_fails_after(root: &std::path::Path) {
        let id = format!("early-{}", uuid::Uuid::new_v4());
        secrets().put(&id, b"hunter2").unwrap();
        let create = |folder: &std::path::Path| {
            std::fs::create_dir_all(folder).unwrap();
            let path = folder.to_string_lossy().into_owned();
            let made = sync_create_local_folder(path, "first passphrase".into(), "Box".into())
                .expect("the vault is there, so its code has to be shown");
            assert!(
                status().unwrap().last_error.is_some(),
                "and what went wrong"
            );
            let kept = config().unwrap().expect("sync is set up");
            assert_eq!(kept.vault_id, made.vault_id);
            assert!(kept.setup_due && kept.snapshot_due);
            made
        };
        let done = || {
            assert_eq!(status().unwrap().last_error, None);
            let kept = config().unwrap().unwrap();
            assert!(!kept.setup_due && !kept.snapshot_due);
        };

        // A file where the vault keeps its devices: the vault file can be
        // written, and nothing after it.
        let folder = root.join("early");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("devices"), b"in the way").unwrap();
        let made = create(&folder);
        // Once the folder works again the next sync finishes the setup.
        std::fs::remove_file(folder.join("devices")).unwrap();
        // Not before this device's own secrets can be read, though.
        let own = crate::api::engine::data_dir().join("secrets");
        let unreadable = own.join(format!("bad-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&unreadable).unwrap();
        assert!(sync_once().is_err());
        assert!(config().unwrap().unwrap().setup_due);
        std::fs::remove_dir(&unreadable).unwrap();
        sync_once().unwrap();
        done();
        assert!(
            holds_secret(&folder, &made.recovery_code, &id),
            "a password saved before goes up too"
        );
        disconnect().unwrap();

        // The key itself can't be kept: a folder has its name.
        let in_the_way = own.join(DEK_SECRET_ID);
        std::fs::create_dir_all(in_the_way.join("x")).unwrap();
        let folder = root.join("early-key");
        let made = create(&folder);
        std::fs::remove_dir_all(&in_the_way).unwrap();
        assert!(sync_once().is_err(), "it asks for the passphrase first");
        unlock_again(Some("first passphrase".into()), None, false).unwrap();
        done();
        assert!(holds_secret(&folder, &made.recovery_code, &id));

        secrets().delete(&id).unwrap();
        disconnect().unwrap();
    }

    /// The one test here that uses the app's store, which lives for the
    /// whole process (in a folder of the tests' own): it walks through
    /// every problem in turn.
    #[test]
    fn every_sync_checks_the_manifest_and_each_problem_has_a_way_out() {
        // No secure storage in tests: the database opens without a key.
        let _ = crate::api::store::set_no_device_key();
        let root = std::env::temp_dir().join(format!("promptly-api-sync-{}", uuid::Uuid::new_v4()));
        std::env::set_var("PROMPTLY_FAST_KDF", "1");
        let folder = root.join("vault");
        std::fs::create_dir_all(&folder).unwrap();
        creating_a_vault_gives_the_recovery_code_whatever_fails_after(&root);
        let path = folder.to_string_lossy().into_owned();
        let setup =
            sync_create_local_folder(path.clone(), "first passphrase".into(), "Test box".into())
                .unwrap();
        let store = store().unwrap();
        let attention = || status().unwrap().attention;
        let failures = || *ENGINE.failures.lock().unwrap();
        let snippet = |id: &str| {
            let json = format!(r#"{{"id":"{id}","label":"{id}","command":"ls"}}"#);
            store.put(Collection::Snippets, id, &json).unwrap();
        };
        sync_once().unwrap();
        assert_eq!(attention(), None);
        assert!(config().unwrap().unwrap().manifest_keys.is_some());
        let backend = LocalFolder::new(&folder);
        let write_manifest = |json: &str| std::fs::write(folder.join("vault.json"), json).unwrap();

        // Another device changes the passphrase: nothing is written until
        // this one has the new passphrase.
        let mut manifest: Manifest = Vault::read_manifest(&backend).unwrap();
        manifest.change_passphrase(&dek().unwrap(), "second passphrase");
        write_manifest(&manifest.to_json());
        snippet("s1");
        assert!(sync_once().is_err());
        assert_eq!(attention(), Some(SyncAttention::PassphraseChanged));
        assert!(store.pending_count().unwrap() > 0, "held back");
        assert!(sync_once().is_err());
        assert_eq!(failures(), 2, "each failed run counts towards the backoff");
        let wrong = sync_unlock(Some("first passphrase".into()), None, false).unwrap_err();
        assert!(wrong.contains("wrong"), "{wrong}");
        sync_unlock(Some("second passphrase".into()), None, false).unwrap();
        assert_eq!(attention(), None);
        assert_eq!(store.pending_count().unwrap(), 0);
        assert_eq!(failures(), 0);
        assert_eq!(config().unwrap().unwrap().vault_id, setup.vault_id);

        // This device's copy of the vault key is lost, or cannot be opened:
        // the passphrase or the recovery code brings it back from the vault,
        // and what was waiting goes up.
        let saved_key = crate::api::engine::data_dir()
            .join("secrets")
            .join(DEK_SECRET_ID);
        let key_before = dek().unwrap();
        let edit = |command: &str| {
            let json = format!(r#"{{"id":"s1","label":"s1","command":"{command}"}}"#);
            store.put(Collection::Snippets, "s1", &json).unwrap();
        };
        std::fs::remove_file(&saved_key).unwrap();
        edit("ls -l");
        assert!(sync_once().is_err());
        assert_eq!(attention(), Some(SyncAttention::VaultKeyUnreadable));
        assert!(store.pending_count().unwrap() > 0, "held back");
        sync_unlock(Some("second passphrase".into()), None, false).unwrap();
        assert_eq!(attention(), None);
        assert_eq!(store.pending_count().unwrap(), 0);
        assert!(dek().unwrap() == key_before, "the same key, read again");
        std::fs::write(&saved_key, b"PSECPLN1not a key").unwrap();
        edit("ls -la");
        assert!(sync_once().is_err());
        assert_eq!(attention(), Some(SyncAttention::VaultKeyUnreadable));
        sync_unlock(None, Some(setup.recovery_code.clone()), false).unwrap();
        assert_eq!(attention(), None);
        assert_eq!(store.pending_count().unwrap(), 0);
        assert!(dek().unwrap() == key_before);
        assert_eq!(config().unwrap().unwrap().vault_id, setup.vault_id);

        // A newer Promptly changed the format.
        write_manifest(
            &manifest
                .to_json()
                .replace(r#""format": 1"#, r#""format": 2"#),
        );
        assert!(sync_once().is_err());
        assert_eq!(attention(), Some(SyncAttention::UpdateNeeded));
        write_manifest(&manifest.to_json());
        sync_now().unwrap();
        assert_eq!(attention(), None);

        // The whole vault folder is deleted. It is not quietly made again
        // without its settings file; setting it up again keeps everything.
        std::fs::remove_dir_all(&folder).unwrap();
        snippet("s2");
        assert!(sync_once().is_err());
        assert_eq!(attention(), Some(SyncAttention::VaultMissing));
        assert!(!folder.exists());
        assert!(sync_recreate_vault("short".into()).is_err());
        let again = sync_recreate_vault("third passphrase".into()).unwrap();
        assert_eq!(again.vault_id, setup.vault_id, "the same vault");
        assert_eq!(attention(), None);
        // What a brand new device reading the vault with `vault` gets.
        let listed = |vault: &Vault, col: Collection| {
            let (mut sync, mut state) = (SyncState::default(), State::new());
            let mut clock = Clock::new(DeviceId::generate());
            vault.pull(&mut sync, &mut state, &mut clock).unwrap();
            state
                .list(col)
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>()
        };
        let fresh = |vault: &Vault| listed(vault, Collection::Snippets);
        let code = RecoveryCode::parse(&again.recovery_code).unwrap();
        let joiner = Vault::open_with_recovery(&backend, DeviceId::generate(), &code).unwrap();
        assert_eq!(fresh(&joiner), ["s1", "s2"], "a new device gets everything");
        let old = RecoveryCode::parse(&setup.recovery_code).unwrap();
        assert!(Vault::open_with_recovery(&backend, DeviceId::generate(), &old).is_err());

        // Someone makes a different vault in its place.
        std::fs::remove_dir_all(&folder).unwrap();
        Vault::create(
            &backend,
            DeviceId::generate(),
            "other passphrase",
            KdfParams::fast_for_tests(),
        )
        .unwrap();

        // And this device's vault key is lost as well: the different vault
        // is what it is told about, and unlocking the key never joins it.
        fn files(dir: &std::path::Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
            let mut out = Vec::new();
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    out.extend(files(&path));
                } else {
                    out.push((path.clone(), std::fs::read(&path).unwrap()));
                }
            }
            out.sort();
            out
        }
        let kept_key = std::fs::read(&saved_key).unwrap();
        std::fs::remove_file(&saved_key).unwrap();
        edit("ls -lh");
        let pending = store.pending_count().unwrap();
        let other_before = files(&folder);
        assert!(sync_once().is_err());
        assert_eq!(attention(), Some(SyncAttention::DifferentVault));
        // Even with the different vault's card up (a sync found it while
        // the key card was being answered), unlocking the key is not a join.
        let refused = sync_unlock(Some("other passphrase".into()), None, false).unwrap_err();
        assert!(refused.contains("different vault"), "{refused}");
        assert_eq!(files(&folder), other_before, "the other vault untouched");
        assert_eq!(store.pending_count().unwrap(), pending, "nothing sent");
        assert_eq!(config().unwrap().unwrap().vault_id, setup.vault_id);
        assert!(!saved_key.exists(), "no key saved for it");
        std::fs::write(&saved_key, kept_key).unwrap();

        assert!(sync_once().is_err());
        assert_eq!(attention(), Some(SyncAttention::DifferentVault));
        sync_unlock(Some("other passphrase".into()), None, true).unwrap();
        assert_eq!(attention(), None);
        assert_ne!(config().unwrap().unwrap().vault_id, setup.vault_id);
        let other = Vault::open(&backend, DeviceId::generate(), "other passphrase").unwrap();
        assert_eq!(fresh(&other), ["s1", "s2"], "this device's records went in");

        // A host kept on this device never reaches the vault. Switched to
        // this device only, it leaves the vault but stays here; switched
        // back, it is there again in full.
        let host = |id: &str, sync: &str| {
            let json = json!({"id": id, "label": id, "hostname": "h", "sync": sync});
            store.put(Collection::Hosts, id, &json.to_string()).unwrap();
        };
        host("h1", "vault");
        host("h2", "local_only");
        sync_once().unwrap();
        assert_eq!(listed(&other, Collection::Hosts), ["h1"]);
        host("h1", "local_only");
        sync_once().unwrap();
        assert!(listed(&other, Collection::Hosts).is_empty());
        assert!(store.get(Collection::Hosts, "h1").unwrap().is_some());
        host("h1", "vault");
        sync_once().unwrap();
        assert_eq!(listed(&other, Collection::Hosts), ["h1"]);

        // A password saved here before sync was set up has no record of
        // its own; when its host goes into the vault, it goes too.
        let secret_in = |vault: &Vault, id: &str| -> Option<Vec<u8>> {
            let (mut sync, mut state) = (SyncState::default(), State::new());
            let mut clock = Clock::new(DeviceId::generate());
            vault.pull(&mut sync, &mut state, &mut clock).unwrap();
            let (_, fields) = state
                .list(Collection::Secrets)
                .into_iter()
                .find(|(i, _)| i == id)?;
            let ct: Vec<u8> = serde_json::from_value(fields.get("ciphertext")?.clone()).ok()?;
            crypto::open(vault.dek(), format!("secret/{id}").as_bytes(), &ct).ok()
        };
        let pw = "0192f3a0-0000-7000-8000-0000000000a1";
        secrets().put(pw, b"hunter2").unwrap();
        let with_password = |sync: &str| {
            let json = json!({"id": "h3", "label": "h3", "hostname": "h", "sync": sync,
                "auth": {"kind": "password", "password_secret_id": pw}});
            store
                .put(Collection::Hosts, "h3", &json.to_string())
                .unwrap();
        };
        with_password("local_only");
        sync_once().unwrap();
        assert_eq!(secret_in(&other, pw), None);
        with_password("vault");
        sync_once().unwrap();
        assert_eq!(listed(&other, Collection::Hosts), ["h1", "h3"]);
        assert_eq!(secret_in(&other, pw).as_deref(), Some(&b"hunter2"[..]));

        // Another device, a phone, joins; then this one removes it. What
        // it wrote before counts, nothing after does.
        let vault_id = config().unwrap().unwrap().vault_id;
        let other_device = |name: &str| {
            let s = Store::open(&root.join(format!("{name}.db")), None).unwrap();
            let id = s.device_id().as_uuid().to_string();
            let record = json!({"id": id, "name": name, "platform": "ios",
                "enrolled_at": "2026-01-01T00:00:00Z"});
            s.put(Collection::Devices, &id, &record.to_string())
                .unwrap();
            s
        };
        let phone = other_device("phone");
        let phone_vault = Vault::with_dek(
            &backend,
            phone.device_id().clone(),
            vault_id.clone(),
            dek().unwrap(),
        );
        let phone_id = phone.device_id().as_uuid().to_string();
        let put_snippet = |s: &Store, id: &str| {
            let json = json!({"id": id, "label": id, "command": "ls"});
            s.put(Collection::Snippets, id, &json.to_string()).unwrap();
        };
        put_snippet(&phone, "p1");
        phone.push(&phone_vault).unwrap();
        // This device can't write its own files for a moment: the run
        // fails, but what it read from the phone is here, and the lists on
        // screen are told so.
        let own = folder
            .join("devices")
            .join(vault_device(&store).to_string());
        let aside = root.join("aside");
        std::fs::rename(&own, &aside).unwrap();
        std::fs::write(&own, b"").unwrap();
        edit("ls -lt");
        let before = status().unwrap().changes;
        assert!(sync_once().is_err());
        assert!(store.get(Collection::Snippets, "p1").unwrap().is_some());
        assert!(status().unwrap().changes > before);
        std::fs::remove_file(&own).unwrap();
        std::fs::rename(&aside, &own).unwrap();
        sync_once().unwrap();
        let listed_devices = || {
            status()
                .unwrap()
                .devices
                .into_iter()
                .map(|d| d.id)
                .collect::<Vec<_>>()
        };
        assert!(listed_devices().contains(&phone_id));
        let me = vault_device(&store);
        assert!(remove_device(&me.as_uuid().to_string()).is_err());
        remove_device(&phone_id).unwrap();
        assert!(!listed_devices().contains(&phone_id));
        phone.pull(&phone_vault).unwrap();
        put_snippet(&phone, "p2");
        phone.push(&phone_vault).unwrap();
        sync_once().unwrap();
        assert!(store.get(Collection::Snippets, "p1").unwrap().is_some());
        assert!(store.get(Collection::Snippets, "p2").unwrap().is_none());

        // A laptop removes this device. It stops syncing and says why;
        // everything stays here, and joining again makes it a new device.
        let laptop = other_device("laptop");
        let laptop_vault = Vault::with_dek(
            &backend,
            laptop.device_id().clone(),
            vault_id.clone(),
            dek().unwrap(),
        );
        laptop.pull(&laptop_vault).unwrap();
        let my_id = me.as_uuid().to_string();
        let mut record: serde_json::Value = serde_json::from_str(
            &laptop
                .get(Collection::Devices, &my_id)
                .unwrap()
                .unwrap()
                .json,
        )
        .unwrap();
        record["removed_at"] = json!("2026-02-01T00:00:00Z");
        record["removed_after"] = json!(laptop
            .sync_state()
            .unwrap()
            .markers
            .get(&me)
            .map_or(0, Marker::highest));
        laptop
            .put(Collection::Devices, &my_id, &record.to_string())
            .unwrap();
        laptop.push(&laptop_vault).unwrap();
        snippet("s3");
        assert!(sync_once().is_err());
        assert_eq!(attention(), Some(SyncAttention::Removed));
        assert!(sync_once().is_err(), "it stays stopped");
        assert!(store.get(Collection::Snippets, "s3").unwrap().is_some());
        disconnect().unwrap();
        sync_join_local_folder(
            path.clone(),
            Some("other passphrase".into()),
            None,
            None,
            "Test box".into(),
        )
        .unwrap();
        assert_ne!(vault_device(&store), me);
        assert_eq!(attention(), None);
        assert_eq!(fresh(&other), ["p1", "s1", "s2", "s3"]);

        // This device gives the vault a new key: the old key and
        // passphrase open nothing new; the new ones open everything.
        let old_keys = config().unwrap().unwrap().manifest_keys.unwrap();
        assert_eq!(
            rotate_key("other passphrase", KdfParams::fast_for_tests()).unwrap_err(),
            SAME_PASSPHRASE
        );
        let code = rotate_key("fourth passphrase", KdfParams::fast_for_tests()).unwrap();
        assert_eq!(attention(), None);
        // A key change that could not write its snapshot still returns the
        // new code; this says why, should the check below ever find nothing.
        let after = status().unwrap();
        assert_eq!(after.last_error, None, "warnings: {:?}", after.warnings);
        assert!(Vault::open(&backend, DeviceId::generate(), "other passphrase").is_err());
        assert!(matches!(
            phone_vault.check_manifest(Some(&old_keys)),
            Err(SyncError::KeysChanged)
        ));
        let rotated = Vault::open(&backend, DeviceId::generate(), "fourth passphrase").unwrap();
        assert_ne!(rotated.dek(), other.dek());
        assert_eq!(fresh(&rotated), ["p1", "s1", "s2", "s3"]);
        let by_code = Vault::open_with_recovery(
            &backend,
            DeviceId::generate(),
            &RecoveryCode::parse(&code).unwrap(),
        )
        .unwrap();
        assert_eq!(by_code.dek(), rotated.dek());
        let mine = |dir: &DeviceId| backend.list(&format!("devices/{dir}")).unwrap();
        let only_snapshots = |dir: &DeviceId| mine(dir).iter().all(|e| e.name.ends_with(".snap"));
        assert!(only_snapshots(&vault_device(&store)));
        assert_eq!(secret_in(&rotated, pw).as_deref(), Some(&b"hunter2"[..]));

        // A key change that stopped before every secret was locked again:
        // the next sync finishes it, then writes the snapshot it owes.
        let stale =
            crypto::seal(other.dek(), format!("secret/{pw}").as_bytes(), b"hunter2").unwrap();
        let record = json!({"id": pw, "kind": "password", "ciphertext": stale, "sync": "vault"});
        store
            .put(Collection::Secrets, pw, &record.to_string())
            .unwrap();
        let mut owed = config().unwrap().unwrap();
        owed.snapshot_due = true;
        save_config(&store, &owed).unwrap();
        sync_once().unwrap();
        assert_eq!(secret_in(&rotated, pw).as_deref(), Some(&b"hunter2"[..]));
        assert!(!config().unwrap().unwrap().snapshot_due);

        // Then the laptop gives it another: this device asks for the
        // passphrase, and with it carries on under the newest key.
        let laptop_vault =
            Vault::open(&backend, laptop.device_id().clone(), "fourth passphrase").unwrap();
        laptop.pull(&laptop_vault).unwrap();
        let known = laptop_vault.check_manifest(None).unwrap();
        let (laptop_vault, _, _) = laptop_vault
            .rotate(&known, "fifth passphrase", KdfParams::fast_for_tests())
            .unwrap();
        laptop.compact(&laptop_vault, true).unwrap();
        snippet("s4");
        assert!(sync_once().is_err());
        assert_eq!(attention(), Some(SyncAttention::PassphraseChanged));
        sync_unlock(Some("fifth passphrase".into()), None, false).unwrap();
        assert_eq!(attention(), None);
        assert_eq!(&dek().unwrap(), laptop_vault.dek());
        assert!(only_snapshots(&vault_device(&store)));
        assert_eq!(fresh(&laptop_vault), ["p1", "s1", "s2", "s3", "s4"]);

        // A key change here that stopped after keeping the new key, before
        // its settings were saved: unlocking with the new passphrase locks
        // the secrets again and writes the snapshot.
        let before = config().unwrap().unwrap();
        let mut owed = before.clone();
        owed.snapshot_due = true;
        save_config(&store, &owed).unwrap();
        let current = Vault::with_dek(
            &backend,
            vault_device(&store),
            before.vault_id.clone(),
            dek().unwrap(),
        );
        let (newer, _, _) = current
            .rotate(
                before.manifest_keys.as_deref().unwrap(),
                "sixth passphrase",
                KdfParams::fast_for_tests(),
            )
            .unwrap();
        secrets()
            .put(DEK_SECRET_ID, B64.encode(newer.dek().0).as_bytes())
            .unwrap();
        assert!(sync_once().is_err());
        assert_eq!(attention(), Some(SyncAttention::PassphraseChanged));
        sync_unlock(Some("sixth passphrase".into()), None, false).unwrap();
        assert_eq!(attention(), None);
        let reader = Vault::open(&backend, DeviceId::generate(), "sixth passphrase").unwrap();
        assert_eq!(secret_in(&reader, pw).as_deref(), Some(&b"hunter2"[..]));
        assert!(!config().unwrap().unwrap().snapshot_due);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn servers_trusted_in_the_users_own_file_go_into_the_vault_once() {
        let _ = crate::api::store::set_no_device_key();
        assert_eq!(
            crate::api::store::known_hosts_files().user_files(),
            [crate::api::engine::data_dir().join("user_known_hosts")],
            "tests never read the real ~/.ssh/known_hosts"
        );
        let dir = std::env::temp_dir().join(format!("promptly-ukh-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let user = dir.join("user_known_hosts");
        let files = FileKnownHosts::new(vec![user.clone()], dir.join("known_hosts"));
        let store = Store::open_in_memory().unwrap();
        let key = |kind| {
            let g = promptly_ssh::generate_key(kind, "").unwrap();
            PublicKey::from_openssh(&g.public_openssh).unwrap()
        };
        let (web, db, changed) = (
            key(promptly_ssh::KeyKind::Ed25519),
            key(promptly_ssh::KeyKind::Ed25519),
            key(promptly_ssh::KeyKind::Ed25519),
        );
        let line = |k: &PublicKey| k.to_openssh().unwrap();
        let records = |store: &Store| {
            let mut v: Vec<(String, u16, String)> = store
                .list(Collection::KnownHosts)
                .unwrap()
                .into_iter()
                .map(|r| serde_json::from_str::<KnownHost>(&r.json).unwrap())
                .map(|k| (k.host, k.port, k.public_key))
                .collect();
            v.sort();
            v
        };

        // No file yet: nothing to bring in, and that is remembered too.
        import_user_known_hosts(&store, &files).unwrap();
        assert!(records(&store).is_empty());
        std::fs::write(
            &user,
            format!(
                "web.test {}\n@revoked bad.test {}\nbad.test {}\n",
                line(&web),
                line(&db),
                line(&db)
            ),
        )
        .unwrap();
        import_user_known_hosts(&store, &files).unwrap();
        assert_eq!(records(&store), [("web.test".into(), 22, line(&web))]);
        // An unchanged file is not read again, so a trust taken out of the
        // vault stays out.
        let id = store.list(Collection::KnownHosts).unwrap()[0].id.clone();
        store.delete(Collection::KnownHosts, &id).unwrap();
        import_user_known_hosts(&store, &files).unwrap();
        assert!(records(&store).is_empty());

        // The file changes: new hosts come in, but a host the vault already
        // trusts keeps its key, however its name is capitalised.
        let trusted = uuid::Uuid::now_v7().to_string();
        let record = json!({
            "id": trusted, "host": "DB.test", "port": 2222, "key_type": "ED25519",
            "fingerprint_sha256": "SHA256:x", "public_key": line(&web),
            "first_seen_at": "2026-01-01T00:00:00Z", "first_seen_device": "laptop",
        });
        store
            .put(Collection::KnownHosts, &trusted, &record.to_string())
            .unwrap();
        std::fs::write(
            &user,
            format!(
                "web.test {}\n[db.test]:2222 {}\n",
                line(&changed),
                line(&db)
            ),
        )
        .unwrap();
        import_user_known_hosts(&store, &files).unwrap();
        assert_eq!(
            records(&store),
            [
                ("DB.test".into(), 2222, line(&web)),
                ("web.test".into(), 22, line(&changed)),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn joining_uploads_only_the_secrets_the_vault_lacks_under_this_key() {
        let _ = crate::api::store::set_no_device_key();
        let store = Store::open_in_memory().unwrap();
        let dek = Dek::generate();
        let id = |name: &str| format!("{name}-{}", uuid::Uuid::new_v4());
        let (missing, current, other_key) = (id("missing"), id("current"), id("other-key"));
        for s in [&missing, &current, &other_key] {
            secrets().put(s, b"hunter2").unwrap();
        }
        // Already in the vault under this key, perhaps changed since on
        // another device: stamping it again would beat that change.
        put_secret_record(&store, &dek, &current, "password", b"newer").unwrap();
        put_secret_record(&store, &Dek::generate(), &other_key, "password", b"hunter2").unwrap();
        let before = store.newest_ts(Collection::Secrets, &current);

        upload_local_secrets(&store, &dek, &HashSet::new(), true).unwrap();

        let opens = |id: &str| {
            let r = store.get(Collection::Secrets, id).unwrap()?;
            let v: serde_json::Value = serde_json::from_str(&r.json).ok()?;
            let ct: Vec<u8> = serde_json::from_value(v.get("ciphertext")?.clone()).ok()?;
            crypto::open(&dek, format!("secret/{id}").as_bytes(), &ct).ok()
        };
        assert_eq!(opens(&missing).as_deref(), Some(&b"hunter2"[..]));
        assert_eq!(store.newest_ts(Collection::Secrets, &current), before);
        assert_eq!(opens(&current).as_deref(), Some(&b"newer"[..]));
        assert_eq!(
            opens(&other_key).as_deref(),
            Some(&b"hunter2"[..]),
            "locked again under this key"
        );
        for s in [&missing, &current, &other_key] {
            secrets().delete(s).unwrap();
        }
    }

    #[test]
    fn rejoining_keeps_a_password_saved_while_sync_was_off() {
        let _ = crate::api::store::set_no_device_key();
        let dir = std::env::temp_dir().join(format!("promptly-offline-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        // On the join itself, and on the next round after a join that
        // stopped part way, with the app restarted in between.
        for joining in [true, false] {
            let path = dir.join(format!("joining-{joining}.db"));
            let store = Store::open(&path, None).unwrap();
            let dek = Dek::generate();
            let id = |name: &str| format!("{name}-{}", uuid::Uuid::new_v4());
            let (edited, unchanged) = (id("edited"), id("unchanged"));
            // Both went up while sync was on; the vault may since hold a
            // newer copy from another device.
            put_secret_record(&store, &dek, &edited, "password", b"old").unwrap();
            put_secret_record(&store, &dek, &unchanged, "password", b"newer").unwrap();
            // Sync off: one is saved again here, the other was never touched.
            secrets().put(&edited, b"saved-while-off").unwrap();
            note_edited_offline(&store, &edited).unwrap();
            secrets().put(&unchanged, b"older").unwrap();
            // Rejoining starts with no markers, as after a disconnect.
            store.meta_delete(META_SECRET_MARKERS).unwrap();
            drop(store);
            let store = Store::open(&path, None).unwrap();

            reconcile_secrets(&store, &dek, joining).unwrap();

            let opens = |id: &str| {
                let r = store.get(Collection::Secrets, id).unwrap()?;
                let v: serde_json::Value = serde_json::from_str(&r.json).ok()?;
                let ct: Vec<u8> = serde_json::from_value(v.get("ciphertext")?.clone()).ok()?;
                crypto::open(&dek, format!("secret/{id}").as_bytes(), &ct).ok()
            };
            assert_eq!(
                secrets().get(&edited).unwrap().as_deref(),
                Some(&b"saved-while-off"[..]),
                "joining: {joining}"
            );
            assert_eq!(
                opens(&edited).as_deref(),
                Some(&b"saved-while-off"[..]),
                "goes up; joining: {joining}"
            );
            assert_eq!(
                secrets().get(&unchanged).unwrap().as_deref(),
                Some(&b"newer"[..]),
                "an untouched copy takes the vault's; joining: {joining}"
            );
            assert_eq!(opens(&unchanged).as_deref(), Some(&b"newer"[..]));
            assert!(
                edited_offline(&store).is_empty(),
                "done with; joining: {joining}"
            );
            for s in [&edited, &unchanged] {
                secrets().delete(s).unwrap();
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_password_kept_on_this_device_and_saved_while_sync_was_off_stays_here() {
        let _ = crate::api::store::set_no_device_key();
        let root = std::env::temp_dir().join(format!("promptly-kept-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let backend = LocalFolder::new(&root);
        let (vault, _) = Vault::create(
            &backend,
            DeviceId::generate(),
            "a long passphrase",
            KdfParams::fast_for_tests(),
        )
        .unwrap();
        let dek = Dek(vault.dek().0);
        let store = Store::open_in_memory().unwrap();
        let pw = format!("pw-{}", uuid::Uuid::new_v4());
        // Its record from before still says A; the host is on this device only.
        put_secret_record(&store, &dek, &pw, "password", b"A").unwrap();
        let host = json!({"id": "h", "label": "web", "hostname": "10.0.0.1",
            "sync": "local_only", "auth": {"password_secret_id": pw}});
        store
            .put(Collection::Hosts, "h", &host.to_string())
            .unwrap();
        // Saved again while sync was off, then the join.
        secrets().put(&pw, b"B").unwrap();
        note_edited_offline(&store, &pw).unwrap();
        // Another kept one, saved before there was ever a record of it.
        let fresh = format!("fresh-{}", uuid::Uuid::new_v4());
        let host2 = json!({"id": "h2", "label": "db", "hostname": "10.0.0.2",
            "sync": "local_only", "auth": {"password_secret_id": fresh}});
        store
            .put(Collection::Hosts, "h2", &host2.to_string())
            .unwrap();
        secrets().put(&fresh, b"D").unwrap();
        note_edited_offline(&store, &fresh).unwrap();
        // One that travels, to show the vault is being written.
        let shared = format!("shared-{}", uuid::Uuid::new_v4());
        secrets().put(&shared, b"C").unwrap();
        note_edited_offline(&store, &shared).unwrap();
        store.meta_delete(META_SECRET_MARKERS).unwrap();
        let (vault, plan) = keep_on_device(&store, &dek, vault).unwrap();
        reconcile_secrets(&store, &dek, true).unwrap();
        store.push(&vault).unwrap();
        save_kept(&store, &plan.kept).unwrap();
        // And the round after it.
        let (vault, _) = keep_on_device(&store, &dek, vault).unwrap();
        reconcile_secrets(&store, &dek, false).unwrap();
        store.push(&vault).unwrap();

        assert_eq!(secrets().get(&pw).unwrap().as_deref(), Some(&b"B"[..]));
        assert_eq!(secrets().get(&fresh).unwrap().as_deref(), Some(&b"D"[..]));
        let other = Store::open_in_memory().unwrap();
        let elsewhere = Vault::open(&backend, DeviceId::generate(), "a long passphrase").unwrap();
        other.pull(&elsewhere).unwrap();
        assert!(other.get(Collection::Secrets, &shared).unwrap().is_some());
        assert!(
            other.get(Collection::Secrets, &pw).unwrap().is_none(),
            "never reaches the vault"
        );
        assert!(
            other.get(Collection::Secrets, &fresh).unwrap().is_none(),
            "nor does one with no record before"
        );
        assert!(other.get(Collection::Hosts, "h").unwrap().is_none());
        for s in [&pw, &shared, &fresh] {
            secrets().delete(s).unwrap();
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_vault_store_passes_on_the_kinds_of_key_it_trusts() {
        let dir = std::env::temp_dir().join(format!("promptly-vkh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = VaultKnownHosts {
            files: FileKnownHosts::new(vec![], dir.join("known_hosts")),
        };
        let generated = promptly_ssh::generate_key(promptly_ssh::KeyKind::EcdsaP256, "").unwrap();
        let key = PublicKey::from_openssh(&generated.public_openssh).unwrap();
        // Through the file, so the test needs no store.
        store.files.remember("example.test", 22, &key).unwrap();
        assert_eq!(
            store.known_algorithms("example.test", 22),
            vec![key.algorithm()],
            "the handshake asks for the trusted ECDSA key first"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
