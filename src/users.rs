//! Stateless per-user apps (spike, carry#2): users, app catalog, configure, status, rm, exec.
//!
//! Layout under the repo prefix. Each user is its own namespace, so deleting a user (or one
//! app account) is a prefix delete that takes the whole history with it:
//!
//! ```text
//! users/<id>/key                      per-user data key, wrapped by the master key, bound to <id>
//! users/<id>/refs/u-<id>/HEAD         the user's own state; the user exists iff it exists
//! users/<id>/manifests/..             (the user state's manifest)
//! users/<id>/apps/<app>/<account>/    one namespace per app account:
//!     refs/<app>.<account>/HEAD|lease, manifests/<id>, blobs/<ab>/<id>
//! ```
//!
//! Nothing survives locally between commands: exec restores into a fresh 0700 dir,
//! runs the tool, writes back only what changed, and wipes the dir on every path.
use crate::catalog::{self, App, Configure};
use crate::crypto::{
    escrow_key_id, parse_escrow_public, Cipher, DataKey, EscrowSeal, EscrowSecret, MasterKey,
    WrappedKey,
};
use crate::ctx;
use crate::error::{CarryError, Result};
use crate::model::{Entry, EntryKind, Head, Manifest, FORMAT_VERSION, INLINE_MAX};
use crate::repo::{Lease, Repo, RepoConfig};
use crate::settings::Settings;
use crate::store::Store;
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const USER_KEY: &str = "key";
/// Versions kept per credential state (prune on write). Override: CARRY_CRED_KEEP (1..=10).
pub const DEFAULT_KEEP: usize = 2;
const LEASE_TTL_SECS: i64 = 15;
const LEASE_RENEW: Duration = Duration::from_secs(5);

/// Env the child may inherit from the caller. Everything else is dropped: carry's own
/// secrets, the bucket's AWS credentials, and any token env (GH_TOKEN, ...) that would
/// override the per-user config dir.
const ENV_ALLOW: &[&str] = &[
    "PATH",
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    "TERM",
    "COLORTERM",
    "NO_COLOR",
    "TZ",
    "USER",
    "LOGNAME",
    "SHELL",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UserKeyRecord {
    format: u32,
    user: String,
    cipher: String,
    wrapped_keys: Vec<WrappedKey>,
    /// The user key sealed to each escrow recipient (X25519) in the repo config at create time,
    /// bound to the user id. Only the escrow private key opens these; master keys do not.
    /// (Round-2 records carried an `escrow` seal under the repo key; it is ignored.)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    escrow_seals: Vec<EscrowSeal>,
    created_at: chrono::DateTime<chrono::Utc>,
}

// ---------- names ----------

fn check_name(kind: &str, v: &str) -> Result<()> {
    let ok = !v.is_empty()
        && v.len() <= 64
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && v.chars().next().is_some_and(|c| c.is_ascii_alphanumeric());
    if ok {
        Ok(())
    } else {
        Err(CarryError::Usage(format!(
            "invalid {kind} '{v}' (letters, digits, '-', '_'; at most 64)"
        )))
    }
}

fn user_state(id: &str) -> String {
    format!("u-{id}")
}

/// `app[@account]`, account defaults to "default".
pub fn parse_app(spec: &str) -> Result<(&'static App, String)> {
    let (name, account) = match spec.split_once('@') {
        Some((n, a)) => (n, a.to_string()),
        None => (spec, "default".to_string()),
    };
    let app = catalog::get(name).ok_or_else(|| {
        CarryError::Usage(format!(
            "unknown app '{name}' (known: {})",
            catalog::names().join(", ")
        ))
    })?;
    check_name("account", &account)?;
    Ok((app, account))
}

fn keep_versions() -> Result<usize> {
    match std::env::var("CARRY_CRED_KEEP") {
        Ok(v) if !v.is_empty() => match v.trim().parse::<usize>() {
            Ok(n) if (1..=10).contains(&n) => Ok(n),
            _ => Err(CarryError::Usage(format!(
                "CARRY_CRED_KEEP must be 1..=10, got '{v}'"
            ))),
        },
        _ => Ok(DEFAULT_KEEP),
    }
}

// ---------- opening ----------

fn master_key(s: &Settings) -> Result<MasterKey> {
    let k = s.master_key.as_deref().ok_or_else(|| {
        CarryError::BadKey(
            "per-user state needs a master key: set CARRY_KEY or CARRY_KEY_FILE".into(),
        )
    })?;
    MasterKey::from_base64(k)
}

fn require_encrypted(main: &Repo) -> Result<()> {
    if main.is_encrypted() {
        Ok(())
    } else {
        Err(CarryError::Usage(
            "per-user state needs an encrypted repository (it holds credentials)".into(),
        ))
    }
}

/// An open user: its namespace, readable with its own data key.
pub struct UserCtx {
    pub repo: Repo,
}

fn user_prefix(id: &str) -> String {
    format!("users/{id}")
}

/// A new user's key record: the key wrapped by the master key, and sealed under the
/// repo key for the escrow keys.
fn key_record(main: &Repo, mk: &MasterKey, id: &str, dk: &DataKey) -> Result<UserKeyRecord> {
    let mut escrow_seals = vec![];
    for r in main.verified_escrow()? {
        escrow_seals.push(dk.seal_to(&parse_escrow_public(&r.public_key)?, id)?);
    }
    Ok(UserKeyRecord {
        format: FORMAT_VERSION,
        user: id.to_string(),
        cipher: "xchacha20poly1305+zstd".into(),
        wrapped_keys: vec![dk.wrap_bound(mk, id)],
        escrow_seals,
        created_at: chrono::Utc::now(),
    })
}

fn parse_record(id: &str, raw: &[u8]) -> Result<UserKeyRecord> {
    let rec: UserKeyRecord = serde_json::from_slice(raw)
        .map_err(|e| CarryError::Invalid(format!("user key record: {e}")))?;
    if rec.user != id {
        return Err(CarryError::BadKey(format!(
            "key record under users/{id} names another user"
        )));
    }
    Ok(rec)
}

/// Open a user with an escrow private key alone (no master key).
fn unwrap_user_escrow(
    store: &Store,
    config: &RepoConfig,
    sk: &EscrowSecret,
    id: &str,
    raw: &[u8],
) -> Result<Repo> {
    let rec = parse_record(id, raw)?;
    let dk = DataKey::open_escrow(&rec.escrow_seals, sk, id)?;
    Ok(Repo::with_cipher(
        store.scoped(&user_prefix(id)),
        config.clone(),
        Cipher::Encrypted(dk),
    ))
}

async fn unwrap_user(main: &Repo, mk: &MasterKey, id: &str, raw: &[u8]) -> Result<Repo> {
    let rec = parse_record(id, raw)?;
    if !rec.wrapped_keys.iter().any(|w| w.kid == mk.key_id()) {
        return Err(CarryError::BadKey(
            "master key does not match this user's key record (an escrow key opens it only through CARRY_ESCROW_KEY)".into(),
        ));
    }
    let dk = DataKey::unwrap_bound(&rec.wrapped_keys, mk, id)?;
    Ok(Repo::with_cipher(
        main.store.scoped(&user_prefix(id)),
        main.config.clone(),
        Cipher::Encrypted(dk),
    ))
}

/// Open an existing user. NotFound unless both the key record and the user state exist.
pub async fn open_user(s: &Settings, id: &str) -> Result<UserCtx> {
    check_name("user id", id)?;
    if let (None, Some(ek)) = (&s.master_key, &s.escrow_key) {
        return open_user_escrow(s, &EscrowSecret::from_base64(ek)?, id).await;
    }
    let mk = master_key(s)?;
    let main = ctx::open_repo(s).await?;
    require_encrypted(&main)?;
    let raw = main
        .store
        .scoped(&user_prefix(id))
        .get_opt(USER_KEY)
        .await?
        .ok_or_else(|| CarryError::NotFound(format!("user '{id}'")))?;
    let repo = unwrap_user(&main, &mk, id, &raw).await?;
    if repo.read_head(&user_state(id)).await?.is_none() {
        return Err(CarryError::NotFound(format!("user '{id}'")));
    }
    Ok(UserCtx { repo })
}

/// Escrow-only open: read the repo config without unwrapping it (no master key), then open
/// the user's seal. Read-only: the CLI refuses writes without a master key.
async fn open_user_escrow(s: &Settings, sk: &EscrowSecret, id: &str) -> Result<UserCtx> {
    let store = ctx::store_from(s)?;
    let raw = store
        .get_opt(crate::repo::CONFIG_KEY)
        .await?
        .ok_or_else(|| CarryError::NotFound("repository config (not initialised)".into()))?;
    let config: RepoConfig = serde_json::from_slice(&raw)
        .map_err(|e| CarryError::Invalid(format!("repository config: {e}")))?;
    if !config.encrypted {
        return Err(CarryError::Usage(
            "per-user state needs an encrypted repository (it holds credentials)".into(),
        ));
    }
    let rec = store
        .scoped(&user_prefix(id))
        .get_opt(USER_KEY)
        .await?
        .ok_or_else(|| CarryError::NotFound(format!("user '{id}'")))?;
    let repo = unwrap_user_escrow(&store, &config, sk, id, &rec)?;
    if repo.read_head(&user_state(id)).await?.is_none() {
        return Err(CarryError::NotFound(format!("user '{id}'")));
    }
    Ok(UserCtx { repo })
}

// ---------- escrow recipients ----------

/// Make an escrow key pair. The private key is written to `out` (0600, never overwritten)
/// and never printed; the result holds the public key only.
pub fn escrow_keygen(out: &Path) -> Result<Value> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt;
    let sk = EscrowSecret::generate();
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(out)
        .map_err(|e| CarryError::Usage(format!("{}: {e}", out.display())))?;
    f.write_all(format!("{}\n", sk.to_base64()).as_bytes())
        .map_err(|e| CarryError::Internal(anyhow::anyhow!(e)))?;
    let pk = sk.public();
    Ok(json!({
        "key_id": escrow_key_id(&pk),
        "public_key": B64.encode(pk),
        "private_key_file": out.display().to_string(),
    }))
}

pub async fn escrow_add(s: &Settings, public_key: &str) -> Result<Value> {
    let pk = parse_escrow_public(public_key)?;
    master_key(s)?;
    let main = ctx::open_repo(s).await?;
    require_encrypted(&main)?;
    let added = main.add_escrow(pk).await?;
    Ok(json!({"key_id": escrow_key_id(&pk), "added": added}))
}

pub async fn escrow_ls(s: &Settings) -> Result<Value> {
    master_key(s)?;
    let main = ctx::open_repo(s).await?;
    require_encrypted(&main)?;
    let list = main.verified_escrow()?;
    Ok(json!({"recipients": list}))
}

// ---------- users ----------

pub async fn user_create(s: &Settings, id: &str) -> Result<Value> {
    check_name("user id", id)?;
    let mk = master_key(s)?;
    let main = ctx::open_repo_for_write(s).await?;
    require_encrypted(&main)?;
    let store = main.store.scoped(&user_prefix(id));
    let mut repo = None;
    for _ in 0..3 {
        if let Some(raw) = store.get_opt(USER_KEY).await? {
            repo = Some(unwrap_user(&main, &mk, id, &raw).await?);
            break;
        }
        let dk = DataKey::generate();
        let rec = key_record(&main, &mk, id, &dk)?;
        let body = serde_json::to_vec_pretty(&rec)
            .map_err(|e| CarryError::Internal(anyhow::anyhow!(e)))?;
        if store.put_if_absent(USER_KEY, Bytes::from(body)).await? {
            repo = Some(Repo::with_cipher(
                store.clone(),
                main.config.clone(),
                Cipher::Encrypted(dk),
            ));
            break;
        }
    }
    let repo =
        repo.ok_or_else(|| CarryError::Conflict(format!("user '{id}' created concurrently")))?;
    let state = user_state(id);
    let created = if repo.read_head(&state).await?.is_some() {
        false
    } else {
        let mut m = ctx::empty_manifest(ctx::make_op("user_create", vec![id.to_string()]));
        m.seq = 1;
        match repo.commit(&state, None, &m).await {
            Ok(_) => true,
            Err(CarryError::Conflict(_)) => false,
            Err(e) => return Err(e),
        }
    };
    Ok(json!({"user": id, "created": created}))
}

pub async fn user_ls(s: &Settings) -> Result<Value> {
    master_key(s)?;
    let main = ctx::open_repo(s).await?;
    require_encrypted(&main)?;
    let mut users = Vec::new();
    for id in main.store.list_dirs("users").await? {
        if check_name("user id", &id).is_err() {
            continue;
        }
        let head = format!("{}/refs/{}/HEAD", user_prefix(&id), user_state(&id));
        if main.store.exists(&head).await? {
            users.push(id);
        }
    }
    Ok(json!({ "users": users }))
}

/// Delete every object under a store prefix; `first` goes first (the key record, so a
/// partial failure leaves only ciphertext nobody can open). Returns the number deleted.
/// Delete everything under `store`: `first` first (the user key, so a racing write-back
/// finds the user gone), then every object but the given leases (still held, so no
/// write-back lands meanwhile), then the leases, then every old version and delete marker.
async fn purge(
    store: &Store,
    first: Option<&str>,
    leases: Vec<(LeaseGuard, String)>,
) -> Result<usize> {
    if store.prefix().trim_matches('/').is_empty() {
        return Err(CarryError::Internal(anyhow::anyhow!(
            "refusing to purge an empty prefix"
        )));
    }
    let keep: std::collections::BTreeSet<String> = leases.iter().map(|(_, k)| k.clone()).collect();
    let mut n = 0;
    if let Some(k) = first {
        if store.exists(k).await? {
            store.delete(k).await?;
            n += 1;
        }
    }
    for _ in 0..3 {
        let keys: Vec<String> = store
            .list("")
            .await?
            .into_iter()
            .filter(|k| !keep.contains(k))
            .collect();
        if keys.is_empty() {
            break;
        }
        for k in keys {
            store.delete(&k).await?;
            n += 1;
        }
    }
    let left = store.list("").await?.len();
    if left > keep.len() {
        return Err(CarryError::Conflict(format!(
            "{} objects reappeared during delete (a concurrent writer?)",
            left - keep.len()
        )));
    }
    // On a versioned bucket a delete only adds a delete marker: remove every old version
    // too, while the leases are still held, so nobody writes meanwhile.
    let lease_keys: Vec<String> = keep.into_iter().collect();
    n += store
        .purge_versions_in("", &lease_keys, false)
        .await?
        .unwrap_or(0);
    // Last, the leases: stop renewing, delete each, then its old versions. A writer that
    // takes the lease right after keeps its live version.
    for (g, k) in leases {
        g.abandon().await;
        if store.exists(&k).await? {
            store.delete(&k).await?;
            n += 1;
        }
        n += store.purge_versions_in(&k, &[], true).await?.unwrap_or(0);
    }
    Ok(n)
}

pub async fn user_rm(s: &Settings, id: &str) -> Result<Value> {
    check_name("user id", id)?;
    let mk = master_key(s)?;
    let main = ctx::open_repo(s).await?;
    require_encrypted(&main)?;
    let store = main.store.scoped(&user_prefix(id));
    // Only someone holding the master key may delete: the key record must open.
    let mut held: Vec<(LeaseGuard, Account)> = Vec::new();
    match store.get_opt(USER_KEY).await? {
        Some(raw) => {
            let uc = UserCtx {
                repo: unwrap_user(&main, &mk, id, &raw).await?,
            };
            // Hold every account's lease, so no write-back lands while the user is deleted
            // (a write-back that starts later finds the key gone and writes nothing).
            for a in accounts_of(&uc).await? {
                match LeaseGuard::acquire(&a.repo, &a.state, timeout(s)).await {
                    Ok(g) => held.push((g, a)),
                    Err(e) => {
                        for (g, _) in held {
                            g.release().await;
                        }
                        return Err(e);
                    }
                }
            }
        }
        None if store.list("").await?.is_empty() => {
            return Err(CarryError::NotFound(format!("user '{id}'")))
        }
        None => {} // half-deleted user: finish the purge
    }
    let leases = held
        .into_iter()
        .map(|(g, a)| {
            let k = format!("apps/{}/{}/refs/{}/lease", a.app.name, a.name, a.state);
            (g, k)
        })
        .collect();
    let deleted = purge(&store, Some(USER_KEY), leases).await?;
    Ok(json!({"user": id, "deleted": deleted}))
}

// ---------- app accounts ----------

pub struct Account {
    pub app: &'static App,
    pub name: String,
    pub repo: Repo,
    pub state: String,
    /// The user's namespace, to check the user still exists before writing.
    user_store: Store,
}

fn account(uc: &UserCtx, app: &'static App, name: &str) -> Account {
    Account {
        app,
        name: name.to_string(),
        repo: uc.repo.scoped(&format!("apps/{}/{name}", app.name)),
        state: format!("{}.{name}", app.name),
        user_store: uc.repo.store.clone(),
    }
}

impl Account {
    /// Called under the account lease before any write: a user deleted meanwhile
    /// (`user rm` holds every lease, then deletes the key first) gets nothing written.
    async fn ensure_user(&self) -> Result<()> {
        if self.user_store.exists(USER_KEY).await? {
            Ok(())
        } else {
            Err(CarryError::NotFound(
                "the user was deleted during this run; nothing written".into(),
            ))
        }
    }
    fn label(&self) -> String {
        format!("{}@{}", self.app.name, self.name)
    }
    fn not_configured(&self) -> CarryError {
        CarryError::NotFound(format!("{} is not configured for this user", self.label()))
    }
}

async fn accounts_of(uc: &UserCtx) -> Result<Vec<Account>> {
    let mut out = Vec::new();
    for app_name in uc.repo.store.list_dirs("apps").await? {
        let Some(app) = catalog::get(&app_name) else {
            continue;
        };
        for acct in uc.repo.store.list_dirs(&format!("apps/{app_name}")).await? {
            if check_name("account", &acct).is_ok() {
                out.push(account(uc, app, &acct));
            }
        }
    }
    Ok(out)
}

pub async fn app_ls(s: &Settings, id: &str) -> Result<Value> {
    let uc = open_user(s, id).await?;
    let mut apps = Vec::new();
    for a in accounts_of(&uc).await? {
        if let Some((h, _)) = a.repo.read_head(&a.state).await? {
            apps.push(json!({"app": a.app.name, "account": a.name, "version": h.seq}));
        }
    }
    let cat: Vec<Value> = catalog::APPS
        .iter()
        .map(|a| {
            json!({
                "app": a.name,
                "tool": a.tool,
                "browser_login": a.login.is_some() && !a.login_domains.is_empty(),
                "revoke": a.revoke.is_some(),
                "rotates": a.rotates,
            })
        })
        .collect();
    Ok(json!({"user": id, "apps": apps, "catalog": cat}))
}

// ---------- leases ----------

fn holder_id() -> String {
    let host = std::env::var("HOSTNAME").unwrap_or_else(|_| "carry".into());
    format!(
        "{host}-{}-{}",
        std::process::id(),
        hex::encode(rand::random::<[u8; 8]>())
    )
}

/// A held account lease, renewed in the background until released.
pub(crate) struct LeaseGuard {
    repo: Repo,
    lease: Arc<tokio::sync::Mutex<Lease>>,
    lost: Arc<AtomicBool>,
    renew: tokio::task::JoinHandle<()>,
}

impl LeaseGuard {
    /// Wait (bounded by the command timeout) for the account lease.
    async fn acquire(repo: &Repo, state: &str, timeout: Duration) -> Result<LeaseGuard> {
        let holder = holder_id();
        let deadline = Instant::now() + timeout;
        let mut attempt = 0u32;
        let lease = loop {
            match repo
                .acquire_lease(state, &holder, Some(LEASE_TTL_SECS))
                .await
            {
                Ok(l) => break l,
                Err(CarryError::Conflict(m)) => {
                    if Instant::now() >= deadline {
                        return Err(CarryError::Conflict(m));
                    }
                    let cap = (20u64 << attempt.min(5)).min(500);
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(10 + rand::random::<u64>() % cap))
                        .await;
                }
                Err(e) => return Err(e),
            }
        };
        let lease = Arc::new(tokio::sync::Mutex::new(lease));
        let lost = Arc::new(AtomicBool::new(false));
        let renew = {
            let (repo, lease, lost) = (repo.clone(), lease.clone(), lost.clone());
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(LEASE_RENEW).await;
                    let mut l = lease.lock().await;
                    if let Err(e) = repo.renew_lease(&mut l, Some(LEASE_TTL_SECS)).await {
                        eprintln!("carry: lost the account lease: {e}");
                        lost.store(true, Ordering::SeqCst);
                        return;
                    }
                }
            })
        };
        Ok(LeaseGuard {
            repo: repo.clone(),
            lease,
            lost,
            renew,
        })
    }
    fn held(&self) -> bool {
        !self.lost.load(Ordering::SeqCst)
    }
    /// Stop renewing without touching the store (the caller deletes the lease object).
    async fn abandon(self) {
        self.renew.abort();
        // the renew task holds this lock while it writes; once we have it, none is in flight
        let _l = self.lease.lock().await;
    }
    /// Release, or, when the user or the account is gone (`user rm` / `app rm` won the
    /// race, or a first configure failed), delete the lease object and its versions so
    /// nothing is left under the deleted prefix.
    async fn finish(self, a: &Account) {
        let gone = match a.user_store.exists(USER_KEY).await {
            Ok(false) => true,
            Ok(true) => matches!(a.repo.read_head(&a.state).await, Ok(None)),
            Err(_) => false,
        };
        match gone {
            true => {
                let store = self.repo.store.clone();
                let key = format!("refs/{}/lease", a.state);
                self.abandon().await;
                let _ = store.delete(&key).await;
                // only this key's versions: a configure may own the account by now
                let _ = store.purge_versions_in(&key, &[], true).await;
            }
            false => self.release().await,
        }
    }
    async fn release(self) {
        self.renew.abort();
        let l = self.lease.lock().await.clone();
        if let Err(e) = self.repo.release_lease(l).await {
            eprintln!("carry: warning: lease not released ({e}); it expires in {LEASE_TTL_SECS}s");
        }
    }
}

// ---------- entries ----------

/// A snapshot entry plus its bytes when it needs a blob upload.
type Snap = BTreeMap<String, (Entry, Option<Vec<u8>>)>;

fn file_entry(repo: &Repo, bytes: Vec<u8>, mode: u32) -> (Entry, Option<Vec<u8>>) {
    let size = bytes.len() as u64;
    if bytes.len() < INLINE_MAX {
        (
            Entry {
                kind: EntryKind::File,
                mode,
                size,
                blob: None,
                inline: Some(B64.encode(&bytes)),
                target: None,
            },
            None,
        )
    } else {
        (
            Entry {
                kind: EntryKind::File,
                mode,
                size,
                blob: Some(repo.blob_id(&bytes)),
                inline: None,
                target: None,
            },
            Some(bytes),
        )
    }
}

fn entries_of(snap: &Snap) -> BTreeMap<String, Entry> {
    snap.iter()
        .map(|(k, (e, _))| (k.clone(), e.clone()))
        .collect()
}

/// Upload the blobs a snapshot needs. Call only while holding the account lease, so a
/// concurrent pruner cannot delete a blob between upload and commit.
async fn upload(repo: &Repo, snap: &Snap) -> Result<()> {
    for (e, bytes) in snap.values() {
        if let (Some(_), Some(b)) = (&e.blob, bytes) {
            repo.put_blob(b).await?;
        }
    }
    Ok(())
}

/// Three-way merge of path entries: take our change where the other writer left the
/// path alone (or made the same change); a path both changed differently is a conflict.
pub fn merge3(
    base: &BTreeMap<String, Entry>,
    ours: &BTreeMap<String, Entry>,
    theirs: &BTreeMap<String, Entry>,
) -> Result<BTreeMap<String, Entry>> {
    let mut out = theirs.clone();
    let paths: BTreeSet<&String> = base.keys().chain(ours.keys()).collect();
    for p in paths {
        let (b, o, t) = (base.get(p), ours.get(p), theirs.get(p));
        if o == b {
            continue;
        }
        if t == b || t == o {
            match o {
                Some(e) => out.insert(p.clone(), e.clone()),
                None => out.remove(p),
            };
        } else {
            return Err(CarryError::Conflict(format!(
                "{p} was changed by a concurrent writer"
            )));
        }
    }
    Ok(out)
}

fn next_manifest(
    prev: Option<(&Head, &Manifest)>,
    kind: &str,
    label: String,
    entries: BTreeMap<String, Entry>,
    env: BTreeMap<String, String>,
) -> Manifest {
    let mut m = ctx::empty_manifest(ctx::make_op(kind, vec![label]));
    m.format = FORMAT_VERSION;
    m.entries = entries;
    m.env = env;
    match prev {
        Some((h, _)) => {
            m.parent = Some(h.manifest.clone());
            m.seq = h.seq + 1;
        }
        None => m.seq = 1,
    }
    m
}

/// Keep the newest `keep` manifests of the account and the blobs they use; delete the
/// rest. Runs as the writer, under the lease, right after its commit. The oldest kept
/// manifest's parent dangles afterwards; nothing walks past it.
async fn prune(a: &Account, head: &Head, keep: usize) -> Result<usize> {
    let mut kept = BTreeSet::new();
    let mut blobs = BTreeSet::new();
    let mut id = Some(head.manifest.clone());
    for _ in 0..keep {
        let Some(i) = id.take() else { break };
        match a.repo.load_manifest(&a.state, &i).await {
            Ok(m) => {
                blobs.extend(m.entries.values().filter_map(|e| e.blob.clone()));
                id = m.parent.clone();
                kept.insert(i);
            }
            Err(CarryError::NotFound(_)) => break,
            Err(e) => return Err(e),
        }
    }
    let mut n = 0;
    for k in a.repo.store.list("manifests").await? {
        let mid = k.rsplit('/').next().unwrap_or_default();
        if !kept.contains(mid) {
            a.repo.store.delete(&k).await?;
            n += 1;
        }
    }
    for k in a.repo.store.list("blobs").await? {
        let bid = k.rsplit('/').next().unwrap_or_default();
        if !blobs.contains(bid) {
            a.repo.store.delete(&k).await?;
            n += 1;
        }
    }
    Ok(n)
}

// ---------- configure ----------

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct ConfigureInput {
    #[serde(default)]
    files: BTreeMap<String, String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    // gh
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    host: Option<String>,
    /// The account's login name (gh needs one in hosts.yml; default "carry").
    #[serde(default)]
    login: Option<String>,
    // aws
    #[serde(default)]
    access_key_id: Option<String>,
    #[serde(default)]
    secret_access_key: Option<String>,
    #[serde(default)]
    session_token: Option<String>,
    #[serde(default)]
    region: Option<String>,
}

fn one_line(what: &str, v: &str) -> Result<()> {
    if v.is_empty() || v.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(CarryError::Usage(format!(
            "{what} must be one non-empty word (no spaces or newlines)"
        )));
    }
    Ok(())
}

/// Config files (relative to the config root) and stored env from `--stdin`.
pub type Configured = (BTreeMap<String, Vec<u8>>, BTreeMap<String, String>);

/// Turn `--stdin` input into config files (relative to the config root) and stored env.
/// Error messages never include the input.
pub fn parse_configure(app: &App, input: &[u8]) -> Result<Configured> {
    let text = std::str::from_utf8(input)
        .map_err(|_| CarryError::Usage("--stdin input is not UTF-8".into()))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(CarryError::Usage("--stdin got no input".into()));
    }
    let mut inp = if trimmed.starts_with('{') {
        serde_json::from_str::<ConfigureInput>(trimmed).map_err(|e| {
            CarryError::Usage(format!(
                "--stdin JSON not understood for {} (line {}, column {})",
                app.name,
                e.line(),
                e.column()
            ))
        })?
    } else {
        match app.configure {
            Configure::GhToken => ConfigureInput {
                token: Some(trimmed.to_string()),
                ..Default::default()
            },
            Configure::RawFile(f) => {
                let mut i = ConfigureInput::default();
                i.files.insert(f.to_string(), text.to_string());
                i
            }
            _ => {
                return Err(CarryError::Usage(format!(
                    "{} expects a JSON object on stdin",
                    app.name
                )))
            }
        }
    };
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let typed = inp.token.is_some()
        || inp.host.is_some()
        || inp.access_key_id.is_some()
        || inp.secret_access_key.is_some()
        || inp.session_token.is_some()
        || inp.region.is_some();
    match app.configure {
        Configure::GhToken if inp.token.is_some() || inp.host.is_some() => {
            let token = inp
                .token
                .take()
                .ok_or_else(|| CarryError::Usage("gh needs a token".into()))?;
            one_line("token", &token)?;
            let host = inp.host.take().unwrap_or_else(|| "github.com".into());
            one_line("host", &host)?;
            let login = inp.login.take().unwrap_or_else(|| "carry".into());
            if login.is_empty()
                || !login
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                return Err(CarryError::Usage("login must be a GitHub user name".into()));
            }
            // The layout gh (2.40+) writes after its multi-account migration, byte for byte.
            // Without a user name, gh migrates on first use by asking the GitHub API who the
            // token belongs to, and every command fails when that call does (offline, or a
            // bad token). config.yml's version marks the migration as done.
            files.insert(
                "gh/hosts.yml".into(),
                format!(
                    "{host}:\n    users:\n        {login}:\n            oauth_token: {token}\n    git_protocol: https\n    user: {login}\n    oauth_token: {token}"
                )
                .into_bytes(),
            );
            files.insert("gh/config.yml".into(), b"version: \"1\"".to_vec());
        }
        Configure::AwsKeys if typed => {
            let (Some(ak), Some(sk)) = (inp.access_key_id.take(), inp.secret_access_key.take())
            else {
                return Err(CarryError::Usage(
                    "aws needs access_key_id and secret_access_key".into(),
                ));
            };
            one_line("access_key_id", &ak)?;
            one_line("secret_access_key", &sk)?;
            let mut cred =
                format!("[default]\naws_access_key_id = {ak}\naws_secret_access_key = {sk}\n");
            if let Some(t) = inp.session_token.take() {
                one_line("session_token", &t)?;
                cred.push_str(&format!("aws_session_token = {t}\n"));
            }
            let mut cfg = "[default]\n".to_string();
            if let Some(r) = inp.region.take() {
                one_line("region", &r)?;
                cfg.push_str(&format!("region = {r}\n"));
            }
            files.insert("aws/credentials".into(), cred.into_bytes());
            files.insert("aws/config".into(), cfg.into_bytes());
        }
        _ if typed => {
            return Err(CarryError::Usage(format!(
                "{} takes {{\"files\": .., \"env\": ..}} on stdin",
                app.name
            )))
        }
        _ => {}
    }
    for (rel, content) in std::mem::take(&mut inp.files) {
        let ok = !rel.starts_with('/')
            && rel
                .split('/')
                .all(|s| !s.is_empty() && s != "." && s != "..")
            && app.owns(&rel);
        if !ok {
            return Err(CarryError::Usage(format!(
                "file '{rel}' is not under {}'s config paths",
                app.name
            )));
        }
        files.insert(rel, content.into_bytes());
    }
    for k in inp.env.keys() {
        if !app.secret_env.contains(&k.as_str()) {
            return Err(CarryError::Usage(format!(
                "{} does not read env '{k}' (allowed: {})",
                app.name,
                app.secret_env.join(", ")
            )));
        }
    }
    if files.is_empty() && inp.env.is_empty() {
        return Err(CarryError::Usage("--stdin gave no credentials".into()));
    }
    if let Some(miss) = app.required_env.iter().find(|k| !inp.env.contains_key(**k)) {
        return Err(CarryError::Usage(format!(
            "{} needs env.{miss} in the --stdin JSON (it refuses to start without it)",
            app.name
        )));
    }
    Ok((files, inp.env))
}

pub async fn app_configure(s: &Settings, id: &str, spec: &str, input: &[u8]) -> Result<Value> {
    let (app, acct_name) = parse_app(spec)?;
    let (files, env) = parse_configure(app, input)?;
    let uc = open_user(s, id).await?;
    let a = account(&uc, app, &acct_name);
    let snap: Snap = files
        .into_iter()
        .map(|(rel, b)| {
            let (e, bytes) = file_entry(&a.repo, b, 0o600);
            (format!("/{rel}"), (e, bytes))
        })
        .collect();
    let guard = LeaseGuard::acquire(&a.repo, &a.state, timeout(s)).await?;
    let res = async {
        a.ensure_user().await?;
        upload(&a.repo, &snap).await?;
        let cur = ctx::current(&a.repo, &a.state).await?;
        let m = next_manifest(
            cur.as_ref().map(|(h, _, m)| (h, m)),
            "app_configure",
            a.label(),
            entries_of(&snap),
            env,
        );
        let head = a.repo.commit(&a.state, cur.map(|(_, e, _)| e), &m).await?;
        prune_if_held(&a, &head, &guard).await;
        Ok::<_, CarryError>(head)
    }
    .await;
    guard.finish(&a).await;
    let head = res?;
    Ok(json!({"user": id, "app": app.name, "account": acct_name, "version": head.seq}))
}

// ---------- login through the login browser ----------

/// The login browser's binary: CARRY_LOGIN_BROWSER, else `xbrowser` on PATH.
fn login_browser() -> String {
    std::env::var("CARRY_LOGIN_BROWSER")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "xbrowser".into())
}

/// Where the login link points: `--listen` (CARRY_LOGIN_LISTEN), and `--public-url`
/// (CARRY_LOGIN_PUBLIC_URL) or `--expose` (CARRY_LOGIN_EXPOSE), passed on when set. None
/// set: a loopback link.
fn login_exposure() -> Result<Vec<String>> {
    let get = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let mut a = Vec::new();
    if let Some(l) = get("CARRY_LOGIN_LISTEN") {
        if l.parse::<std::net::SocketAddr>().is_err() {
            return Err(CarryError::Usage(
                "CARRY_LOGIN_LISTEN must be an address:port, e.g. 127.0.0.1:8790".into(),
            ));
        }
        a.extend(["--listen".into(), l]);
    }
    match (get("CARRY_LOGIN_PUBLIC_URL"), get("CARRY_LOGIN_EXPOSE")) {
        (Some(_), Some(_)) => {
            return Err(CarryError::Usage(
                "set CARRY_LOGIN_PUBLIC_URL or CARRY_LOGIN_EXPOSE, not both".into(),
            ))
        }
        (Some(u), None) => {
            let ok = reqwest::Url::parse(&u).is_ok_and(|p| {
                matches!(p.scheme(), "https" | "http")
                    && p.host().is_some()
                    && p.username().is_empty()
                    && p.password().is_none()
                    && p.query().is_none()
                    && p.fragment().is_none()
            });
            if !ok {
                return Err(CarryError::Usage(
                    "CARRY_LOGIN_PUBLIC_URL must be an http(s) base URL".into(),
                ));
            }
            a.extend(["--public-url".into(), u]);
        }
        (None, Some(e)) => {
            if !e.bytes().all(|b| b.is_ascii_lowercase()) {
                return Err(CarryError::Usage(
                    "CARRY_LOGIN_EXPOSE takes the browser's exposer name, e.g. cloudflare".into(),
                ));
            }
            a.extend(["--expose".into(), e]);
        }
        (None, None) => {}
    }
    Ok(a)
}

/// How a login run ended, from the browser's terminal line.
#[derive(Debug, Default)]
struct LoginEnd {
    done: bool,
    reason: Option<String>,
    error: Option<String>,
}

/// What carry does with one line from the login browser.
#[derive(Debug, PartialEq)]
enum LoginLine {
    /// Print this (rebuilt) line on carry's stdout.
    Show(Value),
    /// Ask the browser to open this URL (already checked against the login domains).
    Open(String),
}

/// The URL in a `url_from_output` warning: its `url` field if it has one, else the URL in the
/// message ("child printed <url>; send ..."), which is followed by a `;` that is not part of it.
fn printed_url(v: &Value) -> Option<String> {
    if let Some(u) = v.get("url").and_then(Value::as_str) {
        return Some(u.to_string());
    }
    let msg = v.get("message").and_then(Value::as_str)?;
    let rest = &msg[msg.find("https://")?..];
    let end = rest
        .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '\u{1b}'))
        .unwrap_or(rest.len());
    let u = &rest[..end];
    Some(u.strip_suffix(';').unwrap_or(u).to_string())
}

/// An https URL with no user info whose host is one of the app's login domains (`*.name`:
/// a subdomain of name, not name itself). Returns the URL as parsed, which is what is sent.
fn login_url_allowed(u: &str, domains: &[&str]) -> Option<String> {
    let p = reqwest::Url::parse(u).ok()?;
    if p.scheme() != "https" || !p.username().is_empty() || p.password().is_some() {
        return None;
    }
    let host = p.domain()?.to_ascii_lowercase();
    let ok = domains.iter().any(|d| match d.strip_prefix("*.") {
        Some(base) => host
            .strip_suffix(base)
            .is_some_and(|sub| sub.len() > 1 && sub.ends_with('.')),
        None => host == *d,
    });
    ok.then(|| p.to_string())
}

/// A plain DNS host name, lower case: labels of letters, digits and inner dashes, at least two,
/// not all digits at the end (no IP address), no wildcard, scheme, port or path.
fn host_name_ok(h: &str) -> bool {
    let labels: Vec<&str> = h.split('.').collect();
    h.len() <= 253
        && labels.len() >= 2
        && labels.iter().all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
        && !labels.last().unwrap().bytes().all(|b| b.is_ascii_digit())
}

/// A one-time code is shown to the person, so only a short code of letters, digits and dashes
/// is passed on.
fn user_code_ok(c: &str) -> bool {
    !c.is_empty() && c.len() <= 64 && c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// One line from the login browser. Untrusted: only the fields carry needs are read, and what
/// is shown is rebuilt from those (never passed through). Unknown events are ignored.
fn login_line(line: &str, end: &mut LoginEnd, domains: &[&str]) -> Option<LoginLine> {
    let v: Value = serde_json::from_str(line).ok()?;
    if v.get("v").and_then(Value::as_u64) != Some(1) {
        return None;
    }
    let str_of = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    match v.get("event").and_then(Value::as_str)? {
        "warning" if str_of("code").as_deref() == Some("url_from_output") => {
            login_url_allowed(&printed_url(&v)?, domains).map(LoginLine::Open)
        }
        "user_code" => {
            let c = str_of("code").filter(|c| user_code_ok(c))?;
            Some(LoginLine::Show(json!({"event": "user_code", "code": c})))
        }
        "link" => {
            let url = str_of("url")?;
            if !(url.starts_with("https://") || url.starts_with("http://")) {
                return None;
            }
            let mut out = json!({"event": "link", "url": url});
            for k in ["expires_at", "reason", "session"] {
                if let Some(s) = str_of(k) {
                    out[k] = json!(s);
                }
            }
            Some(LoginLine::Show(out))
        }
        "error" => {
            end.error = str_of("code");
            None
        }
        "done" => {
            end.done = true;
            None
        }
        "closed" => {
            end.reason = str_of("reason");
            None
        }
        _ => None,
    }
}

/// `app configure <user> <app>[@account] --login`: run the app's login command under the login
/// browser in a fresh private dir, stream each link to stdout (JSONL), and on success store
/// what the login wrote. On error, a closed browser, a timeout or a kill: nothing is stored
/// and the dir is wiped (a killed carry's dir is swept by the next carry).
pub async fn configure_login(
    s: &Settings,
    id: &str,
    spec: &str,
    run_timeout: Option<Duration>,
    extra_domains: &[String],
) -> Result<Value> {
    let (app, acct_name) = parse_app(spec)?;
    let login = match (app.login, app.login_domains.is_empty()) {
        (Some(l), false) => l,
        _ => {
            return Err(CarryError::Usage(format!(
                "{} has no browser login in carry; use --stdin",
                app.name
            )))
        }
    };
    let exposure = login_exposure()?;
    // The catalog's login domains plus --allow-domain hosts, for this login only.
    let mut domains: Vec<&str> = app.login_domains.to_vec();
    for h in extra_domains {
        if !host_name_ok(h) {
            return Err(CarryError::Usage(format!(
                "--allow-domain takes a plain host name such as sso.example.com, not '{h}'"
            )));
        }
        domains.push(h);
    }
    let uc = open_user(s, id).await?;
    let a = account(&uc, app, &acct_name);
    // Stored env (apl's master key, say) carries over to a re-login of an existing account.
    let stored_env = match ctx::current(&a.repo, &a.state).await? {
        Some((_, _, m)) => m.env,
        None => BTreeMap::new(),
    };
    if let Some(k) = app
        .required_env
        .iter()
        .find(|k| !stored_env.contains_key(**k))
    {
        return Err(CarryError::Usage(format!(
            "{} needs {k}: store it first with 'app configure {id} {spec} --stdin' ({{\"env\": {{...}}}}), then log in",
            app.name
        )));
    }
    let dir = ExecDir::new()?;
    for p in app.paths {
        let path = dir.cfg().join(p.rel);
        let d = if p.is_dir {
            Some(path.as_path())
        } else {
            path.parent()
        };
        if let Some(d) = d {
            mkdir_private(d).map_err(|e| CarryError::Internal(anyhow::anyhow!("{e}")))?;
        }
    }
    let env = child_env(app, dir.path(), &stored_env, std::env::vars());
    let max_sessions = std::env::var("CARRY_LOGIN_MAX_SESSIONS")
        .ok()
        .filter(|v| v.parse::<u32>().is_ok())
        .unwrap_or_else(|| "4".into());
    let mut args: Vec<String> = vec![
        "run".into(),
        "--json".into(),
        "--allow-domains".into(),
        domains.join(","),
        "--max-sessions".into(),
        max_sessions,
    ];
    args.extend(exposure);
    args.push("--".into());
    if !app.login_env.is_empty() {
        args.push("env".into());
        args.extend(app.login_env.iter().map(|(k, v)| format!("{k}={v}")));
    }
    args.push(app.tool.into());
    args.extend(login.iter().map(|x| x.replace("{account}", &acct_name)));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    // carry is the browser's controller: its stdin is a pipe carry writes commands to, closed
    // once the terminal line arrives (and on every return, when ctl is dropped).
    let (ctl_tx, ctl_rx) = std::sync::mpsc::channel::<String>();
    let mut ctl = Some(ctl_tx);
    let mut opened = BTreeSet::new();
    let mut end = LoginEnd::default();
    let mut on_line =
        |line: String, end: &mut LoginEnd, ctl: &mut Option<std::sync::mpsc::Sender<String>>| {
            match login_line(&line, end, &domains) {
                Some(LoginLine::Show(v)) => {
                    use std::io::Write as _;
                    let mut o = std::io::stdout().lock();
                    let _ = writeln!(o, "{v}");
                    let _ = o.flush();
                }
                // A URL the login command printed instead of opening a browser: opened only if
                // its host is a login domain, and only once.
                Some(LoginLine::Open(u)) => {
                    if let Some(c) = ctl.as_ref() {
                        if opened.insert(u.clone()) {
                            let _ = c.send(json!({"cmd": "open", "url": u}).to_string());
                        }
                    }
                }
                None => {}
            }
            if end.done || end.reason.is_some() {
                *ctl = None;
            }
        };
    let rt = run_timeout_for(app, run_timeout);
    let browser = login_browser();
    let run = spawn_wait(&browser, &args, &env, true, rt, Some(tx), Some(ctl_rx));
    tokio::pin!(run);
    let co = loop {
        tokio::select! {
            Some(l) = rx.recv() => on_line(l, &mut end, &mut ctl),
            r = &mut run => break r,
        }
    };
    while let Ok(l) = rx.try_recv() {
        on_line(l, &mut end, &mut ctl);
    }
    drop(ctl);
    let co = co?;
    if co.timed_out || !end.done || co.code != 0 {
        drop(dir);
        let why = if co.timed_out {
            "timeout".to_string()
        } else {
            end.reason
                .clone()
                .unwrap_or_else(|| format!("exit {}", co.code))
        };
        let msg = match &end.error {
            Some(c) => format!("login did not complete ({why}, {c}); nothing stored"),
            None => format!("login did not complete ({why}); nothing stored"),
        };
        return Err(if end.reason.as_deref() == Some("max_sessions") {
            CarryError::Conflict(format!("{msg}: login capacity is full, retry later"))
        } else {
            CarryError::Refused(msg)
        });
    }
    let snap = snapshot(&a, &dir.cfg());
    drop(dir);
    let snap = snap?;
    if snap.is_empty() {
        return Err(CarryError::Invalid(
            "login reported success but left no credentials; nothing stored".into(),
        ));
    }
    let ours = entries_of(&snap);
    a.ensure_user().await?;
    let head = match a.repo.read_head(&a.state).await? {
        // A first login: create-if-absent, no lease (a lease object would outlive a kill).
        None => {
            upload(&a.repo, &snap).await?;
            let m = next_manifest(None, "app_login", a.label(), ours, stored_env);
            a.repo.commit(&a.state, None, &m).await?
        }
        // A re-login: under the lease, on top of the current version.
        Some(_) => {
            let guard = LeaseGuard::acquire(&a.repo, &a.state, timeout(s)).await?;
            let res = async {
                a.ensure_user().await?;
                upload(&a.repo, &snap).await?;
                let cur = ctx::current(&a.repo, &a.state).await?;
                let m = next_manifest(
                    cur.as_ref().map(|(h, _, m)| (h, m)),
                    "app_login",
                    a.label(),
                    ours,
                    stored_env,
                );
                let head = a.repo.commit(&a.state, cur.map(|(_, e, _)| e), &m).await?;
                prune_if_held(&a, &head, &guard).await;
                Ok::<_, CarryError>(head)
            }
            .await;
            guard.finish(&a).await;
            res?
        }
    };
    Ok(
        json!({"user": id, "app": app.name, "account": acct_name, "version": head.seq, "login": true}),
    )
}
async fn prune_if_held(a: &Account, head: &Head, guard: &LeaseGuard) {
    if !guard.held() {
        eprintln!("carry: warning: lease lost before pruning; old versions kept");
        return;
    }
    match keep_versions() {
        Ok(keep) => {
            if let Err(e) = prune(a, head, keep).await {
                eprintln!("carry: warning: prune failed ({e}); old versions kept");
            }
        }
        Err(e) => eprintln!("carry: warning: {e}; old versions kept"),
    }
}

fn timeout(s: &Settings) -> Duration {
    Duration::from_secs(s.timeout_secs.max(1))
}

// ---------- exec sandbox ----------

/// Private dir for one exec: `cfg/` (restored config, written back), `home/` and `tmp/`
/// (scratch). Removed on drop, on every return path.
pub struct ExecDir {
    root: PathBuf,
    /// Held for the whole run; a dir whose lock can be taken has no live owner.
    _owner: nix::fcntl::Flock<std::fs::File>,
}

/// CARRY_EXEC_DIR, else /dev/shm (memory-backed on Linux), else the temp dir.
pub fn exec_base() -> PathBuf {
    if let Some(d) = std::env::var_os("CARRY_EXEC_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(d);
    }
    let shm = Path::new("/dev/shm");
    if shm.is_dir() {
        return shm.to_path_buf();
    }
    std::env::temp_dir()
}

fn mkdir_private(p: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(p)
}

const EXEC_PREFIX: &str = "carry-exec-";
const STAGING_PREFIX: &str = ".carry-new-";
const OWNER_LOCK: &str = ".owner";
/// A staging dir with no lock file yet is either being created right now or was left by a
/// carry killed between mkdir and lock; only the second is ever this old.
const UNLOCKED_GRACE: Duration = Duration::from_secs(60);

/// Sweep the exec base at the start of every per-user command.
pub fn sweep_on_start() {
    sweep_stale(&exec_base());
}

/// Wipe exec dirs left by a carry that died (SIGKILL, OOM, power loss) before it could wipe
/// them. Each run holds an exclusive flock on <dir>/.owner for its whole life; the kernel
/// drops it when the process dies, so a dir whose lock can be taken has no live owner. A
/// stale dir is wiped, never written back. (The pid in the name is for people reading it;
/// a pid check would be wrong across pid namespaces and when every run is pid 1.)
pub fn sweep_stale(base: &Path) -> usize {
    use nix::fcntl::{Flock, FlockArg};
    let Ok(rd) = std::fs::read_dir(base) else {
        return 0;
    };
    let mut n = 0;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let staging = name.starts_with(STAGING_PREFIX);
        if !(staging || name.starts_with(EXEC_PREFIX))
            || !e.file_type().map(|t| t.is_dir()).unwrap_or(false)
        {
            continue;
        }
        // Taking the lock succeeds only if its owner is gone; it is held while wiping.
        let lock = match std::fs::File::open(e.path().join(OWNER_LOCK)) {
            Ok(f) => match Flock::lock(f, FlockArg::LockExclusiveNonblock) {
                Ok(l) => Some(l),
                Err(_) => continue, // a live run
            },
            // an exec dir always has its lock file (renamed into place after locking)
            Err(err) if err.kind() == std::io::ErrorKind::NotFound && !staging => None,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let old = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age > UNLOCKED_GRACE);
                if !old {
                    continue; // being created right now
                }
                None
            }
            Err(_) => continue, // cannot tell: leave it
        };
        if std::fs::remove_dir_all(e.path()).is_ok() {
            eprintln!("carry: wiped stale exec dir {name} (its carry is gone; not written back)");
            n += 1;
        }
        drop(lock);
    }
    n
}

impl ExecDir {
    pub fn new() -> Result<ExecDir> {
        Self::new_in(exec_base())
    }
    fn new_in(base: PathBuf) -> Result<ExecDir> {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        mkdir_private(&base).map_err(|e| {
            CarryError::Internal(anyhow::anyhow!("exec dir {}: {e}", base.display()))
        })?;
        let name = format!(
            "{}-{}",
            std::process::id(),
            hex::encode(rand::random::<[u8; 12]>())
        );
        // Created and locked under a staging name, then renamed: a sweeper never sees an
        // exec dir whose lock is not yet held.
        let staging = base.join(format!("{STAGING_PREFIX}{name}"));
        let root = base.join(format!("{EXEC_PREFIX}{name}"));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&staging)
            .map_err(|e| {
                CarryError::Internal(anyhow::anyhow!("exec dir {}: {e}", staging.display()))
            })?;
        let owner = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(staging.join(OWNER_LOCK))
            .and_then(|f| {
                nix::fcntl::Flock::lock(f, nix::fcntl::FlockArg::LockExclusiveNonblock)
                    .map_err(|(_, e)| std::io::Error::from(e))
            })
            .and_then(|o| std::fs::rename(&staging, &root).map(|_| o));
        let owner = match owner {
            Ok(o) => o,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&staging);
                return Err(CarryError::Internal(anyhow::anyhow!("exec dir lock: {e}")));
            }
        };
        let d = ExecDir {
            root,
            _owner: owner,
        };
        for sub in ["cfg", "home", "tmp"] {
            mkdir_private(&d.root.join(sub))
                .map_err(|e| CarryError::Internal(anyhow::anyhow!("exec dir: {e}")))?;
        }
        Ok(d)
    }
    pub fn cfg(&self) -> PathBuf {
        self.root.join("cfg")
    }
    pub fn path(&self) -> &Path {
        &self.root
    }
}

impl Drop for ExecDir {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.root) {
            if e.kind() != std::io::ErrorKind::NotFound {
                eprintln!(
                    "carry: warning: could not wipe {}: {e}",
                    self.root.display()
                );
            }
        }
    }
}

/// Write a manifest's files under `cfg`. Symlinks are refused (a credential dir needs none,
/// and a restored symlink could redirect a later write outside the sandbox).
async fn materialise(a: &Account, m: &Manifest, cfg: &Path) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    for p in a.app.paths {
        let target = cfg.join(p.rel);
        let dir = if p.is_dir {
            target.as_path()
        } else {
            target.parent().unwrap_or(cfg)
        };
        mkdir_private(dir).map_err(|e| CarryError::Internal(anyhow::anyhow!("mkdir: {e}")))?;
    }
    for (path, e) in &m.entries {
        crate::ops::check_path(path)?;
        let rel = path.trim_start_matches('/');
        if !a.app.owns(rel) {
            return Err(CarryError::Invalid(format!(
                "{path} is outside {}'s config paths",
                a.app.name
            )));
        }
        let bytes = match e.kind {
            EntryKind::Symlink => {
                return Err(CarryError::Invalid(format!(
                    "{path}: symlinks are not restored"
                )))
            }
            EntryKind::File => match (&e.inline, &e.blob) {
                (Some(i), _) => B64
                    .decode(i)
                    .map_err(|_| CarryError::Invalid(format!("{path}: bad inline data")))?,
                (None, Some(b)) => a.repo.get_blob(b).await?.to_vec(),
                (None, None) => Vec::new(),
            },
        };
        let dest = cfg.join(rel);
        if let Some(parent) = dest.parent() {
            mkdir_private(parent)
                .map_err(|e| CarryError::Internal(anyhow::anyhow!("mkdir: {e}")))?;
        }
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(e.mode & 0o700)
            .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits())
            .open(&dest)
            .map_err(|e| CarryError::Internal(anyhow::anyhow!("write {path}: {e}")))?;
        f.write_all(&bytes)
            .map_err(|e| CarryError::Internal(anyhow::anyhow!("write {path}: {e}")))?;
    }
    Ok(())
}

/// Read back the config tree: regular files under the app's config paths, minus ignored ones.
fn snapshot(a: &Account, cfg: &Path) -> Result<Snap> {
    use std::os::unix::fs::PermissionsExt;
    let mut out = Snap::new();
    let mut stack = vec![cfg.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rd = match std::fs::read_dir(&dir) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(CarryError::Internal(anyhow::anyhow!(
                    "read {}: {e}",
                    dir.display()
                )))
            }
        };
        for ent in rd {
            let ent = ent.map_err(|e| CarryError::Internal(anyhow::anyhow!("readdir: {e}")))?;
            let p = ent.path();
            let rel = p
                .strip_prefix(cfg)
                .map_err(|e| CarryError::Internal(anyhow::anyhow!(e)))?
                .to_string_lossy()
                .to_string();
            let md = std::fs::symlink_metadata(&p)
                .map_err(|e| CarryError::Internal(anyhow::anyhow!("stat {rel}: {e}")))?;
            if a.app.ignored(&rel) {
                continue;
            }
            if md.is_dir() {
                stack.push(p);
            } else if md.is_file() {
                if !a.app.owns(&rel) {
                    continue;
                }
                let bytes = std::fs::read(&p)
                    .map_err(|e| CarryError::Internal(anyhow::anyhow!("read {rel}: {e}")))?;
                // Owner bits only: restore always writes private files, so group/other bits
                // would read back differently and look like a change on every run.
                let mode = md.permissions().mode() & 0o700;
                out.insert(format!("/{rel}"), file_entry(&a.repo, bytes, mode));
            } else {
                eprintln!("carry: warning: {rel} is not a regular file; not saved");
            }
        }
    }
    Ok(out)
}

/// Child env: allowlisted caller env, then the sandbox paths and the app's own env.
pub fn child_env(
    app: &App,
    dir: &Path,
    stored: &BTreeMap<String, String>,
    process: impl IntoIterator<Item = (String, String)>,
) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = process
        .into_iter()
        .filter(|(k, _)| ENV_ALLOW.contains(&k.as_str()) || k.starts_with("LC_"))
        .collect();
    env.insert("HOME".into(), dir.join("home").display().to_string());
    env.insert("TMPDIR".into(), dir.join("tmp").display().to_string());
    for p in app.paths {
        env.insert(
            p.var.into(),
            dir.join("cfg").join(p.rel).display().to_string(),
        );
    }
    for (k, v) in app.fixed_env {
        env.insert((*k).into(), (*v).into());
    }
    for (k, v) in stored {
        if app.secret_env.contains(&k.as_str()) {
            env.insert(k.clone(), v.clone());
        }
    }
    env
}

pub struct SandboxOut {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// New version when the run changed the credentials and they were written back.
    pub version: Option<u64>,
    /// The run timeout expired (SIGTERM was sent).
    pub timed_out: bool,
    /// The tool had to be SIGKILLed: nothing was written back.
    pub killed: bool,
}

/// Load HEAD and materialise it; retried when a concurrent prune removed what we were reading.
async fn restore_into(a: &Account) -> Result<(Head, String, Manifest, ExecDir)> {
    let mut last = None;
    for attempt in 0..5 {
        let res = async {
            let (h, etag, m) = ctx::current(&a.repo, &a.state)
                .await?
                .ok_or_else(|| a.not_configured())?;
            let dir = ExecDir::new()?;
            materialise(a, &m, &dir.cfg()).await?;
            Ok::<_, CarryError>((h, etag, m, dir))
        }
        .await;
        match res {
            Err(CarryError::NotFound(m)) if !m.contains("not configured") => {
                last = Some(m);
                tokio::time::sleep(Duration::from_millis(50 << attempt)).await;
            }
            other => return other,
        }
    }
    Err(CarryError::NotFound(last.unwrap_or_default()))
}

/// Restore an account into a fresh dir, run `args` with its tool, write back what changed,
/// wipe. Rotating apps hold the account lease for the whole run; others take it only to
/// write back (three-way merge on top of whatever landed meanwhile).
pub(crate) async fn run_sandbox(
    s: &Settings,
    a: &Account,
    args: &[String],
    capture: bool,
    write_back: bool,
    held: Option<&LeaseGuard>,
    run_timeout: Duration,
) -> Result<SandboxOut> {
    // Check first: acquiring a lease creates the lease object, which would make an
    // unconfigured account look like it exists.
    if a.repo.read_head(&a.state).await?.is_none() {
        return Err(a.not_configured());
    }
    if held.is_some() || !a.app.rotates {
        return run_locked(s, a, args, capture, write_back, held, run_timeout).await;
    }
    let g = LeaseGuard::acquire(&a.repo, &a.state, timeout(s)).await?;
    let res = run_locked(s, a, args, capture, write_back, Some(&g), run_timeout).await;
    g.finish(a).await;
    res
}

async fn run_locked(
    s: &Settings,
    a: &Account,
    args: &[String],
    capture: bool,
    write_back: bool,
    guard: Option<&LeaseGuard>,
    run_timeout: Duration,
) -> Result<SandboxOut> {
    let (head, etag, base, dir) = restore_into(a).await?;
    let env = child_env(a.app, dir.path(), &base.env, std::env::vars());
    let co = spawn_wait(a.app.tool, args, &env, capture, run_timeout, None, None).await?;
    let (exit_code, stdout, stderr, timed_out, killed) =
        (co.code, co.stdout, co.stderr, co.timed_out, co.killed);
    if killed {
        // SIGKILLed mid-write: what it left is not trusted. Wipe; the caller releases the lease.
        drop(dir);
        eprintln!(
            "carry: {} was killed after its run timeout; its config is not written back",
            a.app.tool
        );
        return Ok(SandboxOut {
            exit_code,
            stdout,
            stderr,
            version: None,
            timed_out,
            killed,
        });
    }
    let snap = snapshot(a, &dir.cfg());
    drop(dir); // wipe before anything else can fail
    let snap = snap?;
    let ours = entries_of(&snap);
    let refused = a.app.no_write_back_exit_codes.contains(&exit_code);
    if refused && write_back && ours != base.entries {
        eprintln!(
            "carry: {} exited {exit_code} (its own store failed); its config is not written back",
            a.app.tool
        );
    }
    if !write_back || refused || ours == base.entries {
        return Ok(SandboxOut {
            exit_code,
            stdout,
            stderr,
            version: None,
            timed_out,
            killed,
        });
    }
    let new_head = match guard {
        Some(g) => {
            a.ensure_user().await?;
            upload(&a.repo, &snap).await?;
            let m = next_manifest(
                Some((&head, &base)),
                "exec",
                a.label(),
                ours,
                base.env.clone(),
            );
            let h = a.repo.commit(&a.state, Some(etag), &m).await?;
            prune_if_held(a, &h, g).await;
            h
        }
        None => {
            a.ensure_user().await?;
            let g = LeaseGuard::acquire(&a.repo, &a.state, timeout(s)).await?;
            let r = async {
                a.ensure_user().await?;
                // the account may have been removed (app rm) while the tool ran
                let (h2, etag2, theirs) = ctx::current(&a.repo, &a.state)
                    .await?
                    .ok_or_else(|| a.not_configured())?;
                upload(&a.repo, &snap).await?;
                let merged = if etag2 == etag {
                    ours
                } else {
                    merge3(&base.entries, &ours, &theirs.entries)?
                };
                let m = next_manifest(
                    Some((&h2, &theirs)),
                    "exec",
                    a.label(),
                    merged,
                    theirs.env.clone(),
                );
                let h = a.repo.commit(&a.state, Some(etag2), &m).await?;
                prune_if_held(a, &h, &g).await;
                Ok::<_, CarryError>(h)
            }
            .await;
            g.finish(a).await;
            r?
        }
    };
    Ok(SandboxOut {
        exit_code,
        stdout,
        stderr,
        version: Some(new_head.seq),
        timed_out,
        killed,
    })
}

/// What a tool run left: its exit code, output, and whether the run timeout ended it.
pub(crate) struct ChildOut {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// The run timeout expired and the tool got SIGTERM.
    pub timed_out: bool,
    /// The tool outlived the grace period and was SIGKILLed: nothing it left is trusted.
    pub killed: bool,
}

/// Default exec run timeout; the catalog may override it per app, `--run-timeout` per run.
pub(crate) const DEFAULT_RUN_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// SIGTERM .. SIGKILL.
pub(crate) const KILL_GRACE: Duration = Duration::from_secs(10);
/// After the tool exits, how long its output pipes may stay open (a grandchild kept them).
const PIPE_DRAIN: Duration = Duration::from_secs(2);

/// Parse a run timeout: `90s`, `30m`, `2h` or plain seconds. Zero is refused.
pub fn parse_duration(s: &str) -> Result<Duration> {
    let (num, mult) = match s.trim().char_indices().last() {
        Some((i, 's')) => (&s[..i], 1),
        Some((i, 'm')) => (&s[..i], 60),
        Some((i, 'h')) => (&s[..i], 3600),
        _ => (s.trim(), 1),
    };
    match num.parse::<u64>() {
        Ok(n) if n > 0 => Ok(Duration::from_secs(n.saturating_mul(mult))),
        _ => Err(CarryError::Usage(format!(
            "bad duration '{s}' (e.g. 90s, 30m, 2h; must be > 0)"
        ))),
    }
}

/// The run timeout for an app: the flag, else the catalog's, else 30 min.
pub(crate) fn run_timeout_for(app: &App, flag: Option<Duration>) -> Duration {
    flag.or(app.run_timeout_secs.map(Duration::from_secs))
        .unwrap_or(DEFAULT_RUN_TIMEOUT)
}

#[derive(Default)]
struct Pipe {
    buf: Vec<u8>,
    done: bool,
}

/// Read a child's pipe on its own thread. With `lines`, each line goes to the channel
/// instead of the buffer.
fn read_pipe(
    mut r: impl std::io::Read + Send + 'static,
    lines: Option<tokio::sync::mpsc::UnboundedSender<String>>,
) -> Arc<std::sync::Mutex<Pipe>> {
    let p = Arc::new(std::sync::Mutex::new(Pipe::default()));
    let q = p.clone();
    std::thread::spawn(move || {
        let (mut chunk, mut pending) = ([0u8; 8192], Vec::new());
        loop {
            let n = match r.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            match &lines {
                Some(tx) => {
                    pending.extend_from_slice(&chunk[..n]);
                    while let Some(i) = pending.iter().position(|b| *b == b'\n') {
                        let line: Vec<u8> = pending.drain(..=i).collect();
                        let _ = tx.send(String::from_utf8_lossy(&line[..i]).into_owned());
                    }
                    if pending.len() > 1 << 20 {
                        pending.clear(); // a "line" over 1 MiB is not a contract line
                    }
                }
                None => q.lock().unwrap().buf.extend_from_slice(&chunk[..n]),
            }
        }
        if let (Some(tx), false) = (&lines, pending.is_empty()) {
            let _ = tx.send(String::from_utf8_lossy(&pending).into_owned());
        }
        q.lock().unwrap().done = true;
    });
    p
}

/// Block until `pid` has exited, without reaping it: its pid (and so its process group
/// id) stays reserved until the caller reaps, so a late signal cannot hit a reused pid.
fn wait_exit_unreaped(pid: u32) {
    loop {
        // SAFETY: waitid with WNOWAIT only reads the child's state into a zeroed siginfo.
        let r = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if r == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return;
        }
    }
}

/// Spawn `tool` and wait for it, at most `run_timeout`; then SIGTERM, `KILL_GRACE`,
/// SIGKILL. A non-interactive run gets its own process group, so the signals reach what
/// it started too; an interactive one (stdin is a terminal) stays in carry's group, where
/// the terminal can still reach it, and only the tool itself is signalled.
pub(crate) async fn spawn_wait(
    tool: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
    capture: bool,
    run_timeout: Duration,
    lines: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    input: Option<std::sync::mpsc::Receiver<String>>,
) -> Result<ChildOut> {
    use nix::sys::signal::{kill, killpg, Signal};
    use std::io::IsTerminal;
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    type Pipes = (
        Option<Arc<std::sync::Mutex<Pipe>>>,
        Option<Arc<std::sync::Mutex<Pipe>>>,
    );
    let own_group = capture || !std::io::stdin().is_terminal();
    // A child that sets PR_SET_PDEATHSIG (xbrowser does) is signalled when the THREAD that
    // forked it exits, not the process. So the child is spawned and waited on from one
    // dedicated thread that lives for the whole run: never a blocking-pool thread, which
    // exits when idle and would kill a long, idle login.
    let (pid_tx, pid_rx) = tokio::sync::oneshot::channel::<std::io::Result<(u32, Pipes)>>();
    let (done_tx, mut done_rx) =
        tokio::sync::oneshot::channel::<std::io::Result<std::process::ExitStatus>>();
    // true once the child is reaped: no signal is sent after that (its pid may be reused).
    let reaped = Arc::new(std::sync::Mutex::new(false));
    let (t, a, e, r2) = (tool.to_string(), args.to_vec(), env.clone(), reaped.clone());
    std::thread::Builder::new()
        .name("carry-child".into())
        .spawn(move || {
            let mut cmd = std::process::Command::new(&t);
            cmd.args(&a).env_clear().envs(&e);
            if capture {
                cmd.stdin(if input.is_some() {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            }
            if own_group {
                cmd.process_group(0);
            }
            match cmd.spawn() {
                Err(err) => {
                    let _ = pid_tx.send(Err(err));
                }
                Ok(mut child) => {
                    // Control input: one line per message, written by its own thread; the
                    // pipe closes when the sender is dropped (or the child stops reading).
                    if let (Some(rx), Some(mut sin)) = (input, child.stdin.take()) {
                        let _ = std::thread::Builder::new()
                            .name("carry-stdin".into())
                            .spawn(move || {
                                use std::io::Write as _;
                                for l in rx {
                                    if writeln!(sin, "{l}").and_then(|_| sin.flush()).is_err() {
                                        break;
                                    }
                                }
                            });
                    }
                    let out = child.stdout.take().map(|p| read_pipe(p, lines));
                    let err = child.stderr.take().map(|p| read_pipe(p, None));
                    let _ = pid_tx.send(Ok((child.id(), (out, err))));
                    wait_exit_unreaped(child.id());
                    let st = {
                        let mut g = r2.lock().unwrap();
                        let st = child.wait();
                        *g = true;
                        st
                    };
                    let _ = done_tx.send(st);
                }
            }
        })
        .map_err(|e| CarryError::Internal(anyhow::anyhow!("spawn thread: {e}")))?;
    let lost = |_| CarryError::Internal(anyhow::anyhow!("child thread for {tool} vanished"));
    let (pid, (out_p, err_p)) = pid_rx.await.map_err(lost)?.map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => CarryError::NotFound(format!("tool '{tool}' not on PATH")),
        _ => CarryError::Internal(anyhow::anyhow!("cannot start {tool}: {e}")),
    })?;
    let npid = nix::unistd::Pid::from_raw(pid as i32);
    let signal = |sig: Signal| {
        let g = reaped.lock().unwrap();
        if !*g {
            let _ = if own_group {
                killpg(npid, sig)
            } else {
                kill(npid, sig)
            };
        }
    };
    let fwd = tokio::spawn(crate::run::forward_signals(npid));
    let (status, timed_out, killed) = tokio::select! {
        r = &mut done_rx => (r, false, false),
        _ = tokio::time::sleep(run_timeout) => {
            eprintln!(
                "carry: {tool} is still running after its run timeout ({}s): SIGTERM, then SIGKILL after {}s",
                run_timeout.as_secs(),
                KILL_GRACE.as_secs()
            );
            signal(Signal::SIGTERM);
            match tokio::time::timeout(KILL_GRACE, &mut done_rx).await {
                Ok(r) => (r, true, false),
                Err(_) => {
                    signal(Signal::SIGKILL);
                    (done_rx.await, true, true)
                }
            }
        }
    };
    fwd.abort();
    let st = status
        .map_err(lost)?
        .map_err(|e| CarryError::Internal(anyhow::anyhow!("wait for {tool}: {e}")))?;
    // The tool is gone; its pipes close unless something it started holds them.
    let deadline = Instant::now() + PIPE_DRAIN;
    let all_done = |ps: &[&Option<Arc<std::sync::Mutex<Pipe>>>]| {
        ps.iter()
            .all(|p| p.as_ref().is_none_or(|p| p.lock().unwrap().done))
    };
    while !all_done(&[&out_p, &err_p]) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let take = |p: Option<Arc<std::sync::Mutex<Pipe>>>| {
        p.map(|p| std::mem::take(&mut p.lock().unwrap().buf))
            .unwrap_or_default()
    };
    Ok(ChildOut {
        code: crate::run::exit_code(st),
        stdout: take(out_p),
        stderr: take(err_p),
        timed_out,
        killed,
    })
}

// ---------- commands over the sandbox ----------

pub enum ExecResult {
    /// Passthrough: the child's exit code.
    Exit(i32),
    Json(Value),
}

pub async fn exec(
    s: &Settings,
    id: &str,
    spec: &str,
    args: Vec<String>,
    run_timeout: Option<Duration>,
) -> Result<ExecResult> {
    let (app, acct_name) = parse_app(spec)?;
    let uc = open_user(s, id).await?;
    let a = account(&uc, app, &acct_name);
    let rt = run_timeout_for(app, run_timeout);
    let out = run_sandbox(s, &a, &args, s.json, true, None, rt).await?;
    if !s.json {
        // like timeout(1): 124 when the run timeout ended the tool
        return Ok(ExecResult::Exit(if out.timed_out {
            124
        } else {
            out.exit_code
        }));
    }
    Ok(ExecResult::Json(json!({
        "user": id,
        "app": app.name,
        "account": acct_name,
        "exit_code": out.exit_code,
        "stdout": String::from_utf8_lossy(&out.stdout),
        "stderr": String::from_utf8_lossy(&out.stderr),
        "written_back": out.version.is_some(),
        "version": out.version,
        "timed_out": out.timed_out,
        "killed": out.killed,
    })))
}

/// ready | needs_login | expired, from the health check's exit code and output.
pub fn classify(h: &catalog::Health, code: i32, stdout: &[u8], stderr: &[u8]) -> &'static str {
    if code == 0 {
        return "ready";
    }
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(stdout),
        String::from_utf8_lossy(stderr)
    )
    .to_ascii_lowercase();
    if h.expired_markers.iter().any(|m| text.contains(m)) {
        "expired"
    } else {
        "needs_login"
    }
}

async fn status_of(s: &Settings, a: &Account) -> Result<Value> {
    let base = json!({"app": a.app.name, "account": a.name});
    let with = |st: &str, reason: Option<String>| {
        let mut v = base.clone();
        v["status"] = json!(st);
        if let Some(r) = reason {
            v["reason"] = json!(r);
        }
        v
    };
    let Some(h) = a.app.health else {
        return Ok(with(
            "unknown",
            Some("no health check in the catalog".into()),
        ));
    };
    let args = catalog::render(h.args, &a.name);
    match run_sandbox(s, a, &args, true, true, None, run_timeout_for(a.app, None)).await {
        Ok(o) if o.timed_out => Ok(with(
            "unknown",
            Some("health check ran past its run timeout".into()),
        )),
        Ok(o) => Ok(with(classify(&h, o.exit_code, &o.stdout, &o.stderr), None)),
        Err(CarryError::NotFound(m)) if m.contains("not configured") => {
            Ok(with("needs_login", None))
        }
        Err(CarryError::NotFound(m)) => Ok(with("unknown", Some(m))),
        Err(e) => Err(e),
    }
}

pub async fn app_status(s: &Settings, id: &str, spec: Option<&str>) -> Result<Value> {
    let uc = open_user(s, id).await?;
    let accounts = match spec {
        Some(sp) => {
            let (app, name) = parse_app(sp)?;
            vec![account(&uc, app, &name)]
        }
        None => accounts_of(&uc).await?,
    };
    let mut apps = Vec::new();
    for a in &accounts {
        apps.push(status_of(s, a).await?);
    }
    Ok(json!({"user": id, "apps": apps}))
}

pub async fn app_rm(s: &Settings, id: &str, spec: &str, force: bool) -> Result<Value> {
    let (app, acct_name) = parse_app(spec)?;
    let uc = open_user(s, id).await?;
    let a = account(&uc, app, &acct_name);
    let configured = a.repo.read_head(&a.state).await?.is_some();
    if !configured && a.repo.store.list("").await?.is_empty() {
        return Err(a.not_configured());
    }
    // Hold the account lease through revoke and delete, so no write-back lands in between.
    let g = LeaseGuard::acquire(&a.repo, &a.state, timeout(s)).await?;
    let revoke = match revoke_locked(s, &a, configured, force, &g).await {
        Ok(r) => r,
        Err(e) => {
            g.release().await;
            return Err(e);
        }
    };
    let lease = format!("refs/{}/lease", a.state);
    let deleted = purge(&a.repo.store, None, vec![(g, lease)]).await?;
    Ok(
        json!({"user": id, "app": app.name, "account": acct_name, "revoke": revoke, "deleted": deleted}),
    )
}

async fn revoke_locked(
    s: &Settings,
    a: &Account,
    configured: bool,
    force: bool,
    g: &LeaseGuard,
) -> Result<String> {
    let revoke = match a.app.revoke {
        None => "unsupported".to_string(),
        Some(_) if !configured => "skipped".to_string(),
        Some(args) => {
            let args = catalog::render(args, &a.name);
            match run_sandbox(
                s,
                a,
                &args,
                true,
                false,
                Some(g),
                run_timeout_for(a.app, None),
            )
            .await
            {
                Ok(o) if o.exit_code == 0 => "revoked".to_string(),
                Ok(o) if !force => {
                    return Err(CarryError::Refused(format!(
                        "revoke failed (exit {}); nothing deleted; pass --force to delete anyway",
                        o.exit_code
                    )))
                }
                Err(e) if !force => {
                    return Err(CarryError::Refused(format!(
                        "revoke failed ({e}); nothing deleted; pass --force to delete anyway"
                    )))
                }
                _ => "failed".to_string(),
            }
        }
    };
    Ok(revoke)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::RepoConfig;
    use crate::store::Store;
    use object_store::memory::InMemory;

    fn file(b: &str) -> Entry {
        Entry {
            kind: EntryKind::File,
            mode: 0o600,
            size: b.len() as u64,
            blob: None,
            inline: Some(B64.encode(b)),
            target: None,
        }
    }
    fn map(v: &[(&str, &str)]) -> BTreeMap<String, Entry> {
        v.iter().map(|(k, b)| (k.to_string(), file(b))).collect()
    }

    #[test]
    fn merge3_takes_disjoint_changes_and_refuses_overlaps() {
        let base = map(&[("/a", "1"), ("/b", "1")]);
        let ours = map(&[("/a", "2"), ("/b", "1")]);
        let theirs = map(&[("/a", "1"), ("/b", "3"), ("/c", "1")]);
        let m = merge3(&base, &ours, &theirs).unwrap();
        assert_eq!(m, map(&[("/a", "2"), ("/b", "3"), ("/c", "1")]));
        // same change on both sides is fine
        assert_eq!(merge3(&base, &ours, &ours).unwrap(), ours);
        // deletes merge too
        let ours_del = map(&[("/b", "1")]);
        assert_eq!(
            merge3(&base, &ours_del, &theirs).unwrap(),
            map(&[("/b", "3"), ("/c", "1")])
        );
        // both changed /a differently
        let theirs2 = map(&[("/a", "9"), ("/b", "1")]);
        assert!(matches!(
            merge3(&base, &ours, &theirs2),
            Err(CarryError::Conflict(_))
        ));
    }

    #[test]
    fn configure_input_shapes_and_no_echo() {
        let gh = catalog::get("gh").unwrap();
        let (f, e) = parse_configure(gh, b"fake-token-123\n").unwrap();
        assert!(e.is_empty());
        let hosts = String::from_utf8(f["gh/hosts.yml"].clone()).unwrap();
        assert!(hosts.contains("oauth_token: fake-token-123") && hosts.starts_with("github.com:"));
        // gh's post-migration layout: a user name, so gh never calls the API to migrate
        assert!(hosts.contains("    user: carry\n") && hosts.contains("        carry:\n"));
        assert_eq!(f["gh/config.yml"], b"version: \"1\"");
        let (f, _) = parse_configure(gh, br#"{"token":"t1","login":"octo-cat"}"#).unwrap();
        assert!(String::from_utf8_lossy(&f["gh/hosts.yml"]).contains("user: octo-cat"));
        assert!(parse_configure(gh, br#"{"token":"t1","login":"a: b"}"#).is_err());
        let (f, _) = parse_configure(gh, br#"{"token":"t1","host":"ghe.example"}"#).unwrap();
        assert!(String::from_utf8_lossy(&f["gh/hosts.yml"]).starts_with("ghe.example:"));
        // a token with a newline could inject YAML
        let err = parse_configure(gh, br#"{"token":"a\nb: c"}"#).unwrap_err();
        assert!(!err.to_string().contains("b: c"));
        let aws = catalog::get("aws").unwrap();
        let (f, _) = parse_configure(
            aws,
            br#"{"access_key_id":"FAKEID","secret_access_key":"fake-secret","region":"eu-west-1"}"#,
        )
        .unwrap();
        assert!(String::from_utf8_lossy(&f["aws/credentials"])
            .contains("aws_secret_access_key = fake-secret"));
        assert!(String::from_utf8_lossy(&f["aws/config"]).contains("region = eu-west-1"));
        let err = parse_configure(aws, b"secret-raw-text").unwrap_err();
        assert!(
            matches!(err, CarryError::Usage(_)) && !err.to_string().contains("secret-raw-text")
        );
        // files must stay inside the app's config paths
        assert!(parse_configure(gh, br#"{"files":{"aws/credentials":"x"}}"#).is_err());
        assert!(parse_configure(gh, br#"{"files":{"gh/../../etc/passwd":"x"}}"#).is_err());
        let apl = catalog::get("apl").unwrap();
        let (_, e) = parse_configure(
            apl,
            br#"{"env":{"APL_MASTER_KEY":"k"},"files":{"xdg/config/apl/config.yaml":"a: 1"}}"#,
        )
        .unwrap();
        assert_eq!(e["APL_MASTER_KEY"], "k");
        assert!(parse_configure(apl, br#"{"env":{"PATH":"/evil"}}"#).is_err());
        let kc = catalog::get("kubectl").unwrap();
        let (f, _) = parse_configure(kc, b"apiVersion: v1\nkind: Config\n").unwrap();
        assert!(f.contains_key("kube/config"));
        assert!(parse_configure(gh, b"  \n").is_err());
        let bad = parse_configure(gh, br#"{"token": "secret-in-bad-json", }"#).unwrap_err();
        assert!(!bad.to_string().contains("secret-in-bad-json"));
    }

    #[test]
    fn login_lines_open_only_login_domains() {
        let gh = catalog::get("gh").unwrap().login_domains;
        let ok = |u: &str| login_url_allowed(u, gh);
        assert_eq!(
            ok("https://github.com/login/device").as_deref(),
            Some("https://github.com/login/device")
        );
        assert!(ok("https://api.github.com/x").is_some());
        assert!(ok("https://GitHub.com/login/device").is_some());
        for bad in [
            "http://github.com/login/device",
            "https://github.com.evil.test/login/device",
            "https://github.com@evil.test/",
            "https://user@github.com/",
            "https://evilgithub.com/",
            "https://evil.test/github.com",
            "https://140.82.112.3/",
            "github.com/login/device",
        ] {
            assert_eq!(ok(bad), None, "{bad}");
        }
        for good in ["sso.example.com", "adfs.corp-1.example.co.uk"] {
            assert!(host_name_ok(good), "{good}");
        }
        for bad in [
            "*.example.com",
            "https://sso.example.com",
            "sso.example.com/x",
            "sso.example.com:443",
            "SSO.example.com",
            "10.0.0.1",
            "localhost",
            "-a.example.com",
            "a..example.com",
            "",
        ] {
            assert!(!host_name_ok(bad), "{bad}");
        }
        // `*.name` is a subdomain, never the bare name
        assert_eq!(login_url_allowed("https://githubassets.com/", gh), None);
        assert!(login_url_allowed("https://x.githubassets.com/", gh).is_some());
        // the warning's message form: the `;` after the URL is not part of it
        let w = |m: &str| {
            json!({"v": 1, "event": "warning", "code": "url_from_output", "message": m}).to_string()
        };
        let mut end = LoginEnd::default();
        let line = w("child printed https://github.com/login/device; send {\"cmd\":\"open\",\"url\":...} to open it");
        assert_eq!(
            login_line(&line, &mut end, gh),
            Some(LoginLine::Open("https://github.com/login/device".into()))
        );
        assert_eq!(
            login_line(
                &w("child printed https://evil.test/login/device; send"),
                &mut end,
                gh
            ),
            None
        );
        // a url field wins over the message
        let line = json!({"v": 1, "event": "warning", "code": "url_from_output", "url": "https://github.com/a", "message": "child printed https://evil.test/; send"}).to_string();
        assert_eq!(
            login_line(&line, &mut end, gh),
            Some(LoginLine::Open("https://github.com/a".into()))
        );
        // other warnings never open anything
        let line = json!({"v": 1, "event": "warning", "code": "other", "message": "child printed https://github.com/x; send"}).to_string();
        assert_eq!(login_line(&line, &mut end, gh), None);
        // one-time codes: only the code, and only a plain one
        let uc =
            |c: Value| json!({"v": 1, "event": "user_code", "code": c, "extra": "x"}).to_string();
        assert_eq!(
            login_line(&uc(json!("ABCD-1234")), &mut end, gh),
            Some(LoginLine::Show(
                json!({"event": "user_code", "code": "ABCD-1234"})
            ))
        );
        for bad in [
            json!("<b>x</b>"),
            json!(""),
            json!("A".repeat(65)),
            json!(1234),
        ] {
            assert_eq!(login_line(&uc(bad.clone()), &mut end, gh), None, "{bad}");
        }
        assert!(!end.done && end.reason.is_none());
    }

    #[test]
    fn child_env_drops_caller_secrets() {
        let gh = catalog::get("gh").unwrap();
        let process = vec![
            ("PATH".to_string(), "/usr/bin".to_string()),
            ("GH_TOKEN".into(), "decoy".into()),
            ("GITHUB_TOKEN".into(), "decoy".into()),
            ("AWS_ACCESS_KEY_ID".into(), "bucket-key".into()),
            ("AWS_SECRET_ACCESS_KEY".into(), "bucket-secret".into()),
            ("CARRY_KEY".into(), "master".into()),
            ("CARRY_REPO".into(), "s3://b/p".into()),
            ("GH_CONFIG_DIR".into(), "/home/me/.config/gh".into()),
            ("LC_TIME".into(), "C".into()),
        ];
        let stored = BTreeMap::from([("APL_MASTER_KEY".to_string(), "x".to_string())]);
        let env = child_env(gh, Path::new("/x/e"), &stored, process);
        for k in [
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "CARRY_KEY",
            "CARRY_REPO",
            "APL_MASTER_KEY",
        ] {
            assert!(!env.contains_key(k), "{k} leaked");
        }
        assert_eq!(env["GH_CONFIG_DIR"], "/x/e/cfg/gh");
        assert_eq!(env["HOME"], "/x/e/home");
        assert_eq!(env["PATH"], "/usr/bin");
        assert_eq!(env["LC_TIME"], "C");
        let apl = catalog::get("apl").unwrap();
        let env = child_env(apl, Path::new("/x/e"), &stored, vec![]);
        assert_eq!(env["APL_MASTER_KEY"], "x");
        assert_eq!(env["XDG_DATA_HOME"], "/x/e/cfg/xdg/data");
    }

    #[test]
    fn classify_health() {
        let h = catalog::get("gh").unwrap().health.unwrap();
        assert_eq!(classify(&h, 0, b"", b""), "ready");
        assert_eq!(
            classify(&h, 1, b"", b"The token in hosts.yml is INVALID."),
            "expired"
        );
        assert_eq!(
            classify(&h, 1, b"", b"You are not logged into any GitHub hosts"),
            "needs_login"
        );
    }

    #[test]
    fn exec_dir_is_private_and_wiped() {
        use std::os::unix::fs::PermissionsExt;
        if std::env::var_os("CARRY_EXEC_DIR").is_none() && Path::new("/dev/shm").is_dir() {
            assert_eq!(
                exec_base(),
                Path::new("/dev/shm"),
                "Linux default must be tmpfs"
            );
        }
        let d = ExecDir::new().unwrap();
        let p = d.path().to_path_buf();
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o700
        );
        std::fs::write(d.cfg().join("secret"), "x").unwrap();
        drop(d);
        assert!(!p.exists());
    }

    /// Escrow: the user key is sealed to X25519 recipients from the repo config. The escrow
    /// private key alone opens a user. A second master key in the repo config (whatever
    /// profile holds it, read-only included) opens the repo but not the user. The seal is
    /// bound to the user id. A round-2 record's repo-key seal is ignored. An escrow list
    /// changed without the repo key is refused at user create.
    #[tokio::test]
    async fn escrow_private_key_opens_users_and_nothing_else_does() {
        use crate::repo::{EscrowRecipient, CONFIG_KEY};
        let store = Store::from_object_store(Arc::new(InMemory::new()), "e");
        let (primary, second) = (MasterKey::generate(), MasterKey::generate());
        let rk = DataKey::generate();
        let esk = EscrowSecret::generate();
        let cfg0 = RepoConfig {
            format: FORMAT_VERSION,
            encrypted: true,
            cipher: "x".into(),
            wrapped_keys: vec![rk.wrap(&primary), rk.wrap(&second)],
            escrow: vec![],
            escrow_mac: None,
        };
        store
            .put_if_absent(CONFIG_KEY, Bytes::from(serde_json::to_vec(&cfg0).unwrap()))
            .await
            .unwrap();
        let open_main = |cfg: &RepoConfig, mk: &MasterKey| {
            let k = DataKey::unwrap_any(&cfg.wrapped_keys, mk).unwrap();
            Repo::with_cipher(store.clone(), cfg.clone(), Cipher::Encrypted(k))
        };
        let m0 = open_main(&cfg0, &primary);
        assert!(m0.add_escrow(esk.public()).await.unwrap());
        assert!(!m0.add_escrow(esk.public()).await.unwrap(), "added twice");
        let cfg: RepoConfig =
            serde_json::from_slice(&store.get_opt(CONFIG_KEY).await.unwrap().unwrap()).unwrap();
        assert_eq!(cfg.escrow.len(), 1);
        let main_p = open_main(&cfg, &primary);
        let raw = serde_json::to_vec(
            &key_record(&main_p, &primary, "alice", &DataKey::generate()).unwrap(),
        )
        .unwrap();
        let alice = unwrap_user(&main_p, &primary, "alice", &raw).await.unwrap();
        let mut m = ctx::empty_manifest(ctx::make_op("t", vec![]));
        m.seq = 1;
        m.entries.insert("/gh/hosts.yml".into(), file("secret"));
        alice.commit("gh.default", None, &m).await.unwrap();
        // the escrow private key alone (no master key) opens alice's data
        let alice_e = unwrap_user_escrow(&store, &cfg, &esk, "alice", &raw).unwrap();
        let (h, _) = alice_e.read_head("gh.default").await.unwrap().unwrap();
        let got = alice_e
            .load_manifest("gh.default", &h.manifest)
            .await
            .unwrap();
        assert!(got.entries.contains_key("/gh/hosts.yml"));
        // a second master key opens the repo, but not the user
        let main_s = open_main(&cfg, &second);
        assert!(main_s.data_key().is_some());
        assert!(matches!(
            unwrap_user(&main_s, &second, "alice", &raw).await,
            Err(CarryError::BadKey(_))
        ));
        // a round-2 style record (seal under the repo key) still does not open with it
        let mut r2: Value = serde_json::from_slice(&raw).unwrap();
        r2["escrow"] = json!(B64.encode([7u8; 72]));
        r2["escrow_seals"] = json!([]);
        assert!(matches!(
            unwrap_user(&main_s, &second, "alice", &serde_json::to_vec(&r2).unwrap()).await,
            Err(CarryError::BadKey(_))
        ));
        // the seal is bound to alice: moved to bob it does not open
        let mut moved: UserKeyRecord = serde_json::from_slice(&raw).unwrap();
        moved.user = "bob".into();
        assert!(matches!(
            unwrap_user_escrow(
                &store,
                &cfg,
                &esk,
                "bob",
                &serde_json::to_vec(&moved).unwrap()
            ),
            Err(CarryError::BadKey(_))
        ));
        // another escrow key does not open it; a record without seals has no escrow
        assert!(matches!(
            unwrap_user_escrow(&store, &cfg, &EscrowSecret::generate(), "alice", &raw),
            Err(CarryError::BadKey(_))
        ));
        let mut none: UserKeyRecord = serde_json::from_slice(&raw).unwrap();
        none.escrow_seals.clear();
        assert!(matches!(
            unwrap_user_escrow(
                &store,
                &cfg,
                &esk,
                "alice",
                &serde_json::to_vec(&none).unwrap()
            ),
            Err(CarryError::BadKey(_))
        ));
        // a bucket writer adds a recipient without the repo key: user create refuses
        let thief = EscrowSecret::generate();
        let mut forged = cfg.clone();
        forged.escrow.push(EscrowRecipient {
            key_id: escrow_key_id(&thief.public()),
            public_key: B64.encode(thief.public()),
            added_at: chrono::Utc::now(),
        });
        let main_f = open_main(&forged, &primary);
        assert!(matches!(
            key_record(&main_f, &primary, "carol", &DataKey::generate()),
            Err(CarryError::Invalid(_))
        ));
        // ... and so does add (it checks the stored list before it extends it)
        let body = Bytes::from(serde_json::to_vec(&forged).unwrap());
        let (_, etag) = store.get_with_etag(CONFIG_KEY).await.unwrap().unwrap();
        store.put_if_match(CONFIG_KEY, body, &etag).await.unwrap();
        assert!(matches!(
            main_f.add_escrow(EscrowSecret::generate().public()).await,
            Err(CarryError::Invalid(_))
        ));
    }

    /// Stale exec dirs: a dir whose owner lock is free, or an exec dir with no lock file,
    /// is wiped; a locked one, a fresh staging dir without a lock yet, and anything not
    /// named like an exec dir are kept.
    #[test]
    fn sweep_wipes_only_dirs_without_a_live_owner() {
        use nix::fcntl::{Flock, FlockArg};
        let base = tempfile_dir();
        let (live, dead) = (
            base.join(format!("{EXEC_PREFIX}1-aa")),
            base.join(format!("{EXEC_PREFIX}1-bb")),
        );
        let (fresh, other) = (
            base.join(format!("{STAGING_PREFIX}1-cc")),
            base.join("not-carry"),
        );
        let unlocked = base.join(format!("{EXEC_PREFIX}1-dd"));
        for d in [&live, &dead, &fresh, &other, &unlocked] {
            std::fs::create_dir_all(d.join("cfg")).unwrap();
            std::fs::write(d.join("cfg/token"), "fake-token").unwrap();
        }
        std::fs::write(live.join(OWNER_LOCK), "").unwrap();
        std::fs::write(dead.join(OWNER_LOCK), "").unwrap();
        let _held = Flock::lock(
            std::fs::File::open(live.join(OWNER_LOCK)).unwrap(),
            FlockArg::LockExclusiveNonblock,
        )
        .unwrap();
        assert_eq!(sweep_stale(&base), 2);
        assert!(live.exists() && fresh.exists() && other.exists());
        assert!(!dead.exists() && !unlocked.exists());
        // a real ExecDir is locked while it lives, and gone after
        let d = ExecDir::new_in(base.clone()).unwrap();
        assert_eq!(sweep_stale(&base), 0);
        assert!(d.path().exists());
        drop(d);
        std::fs::remove_dir_all(&base).unwrap();
    }

    fn tempfile_dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "carry-sweep-test-{}",
            hex::encode(rand::random::<[u8; 6]>())
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[tokio::test]
    async fn user_keys_are_isolated_and_bound() {
        let store = Store::from_object_store(Arc::new(InMemory::new()), "p");
        let mk = MasterKey::generate();
        let cfg = RepoConfig {
            format: FORMAT_VERSION,
            encrypted: true,
            cipher: "x".into(),
            wrapped_keys: vec![],
            escrow: vec![],
            escrow_mac: None,
        };
        let main = Repo::with_cipher(store.clone(), cfg, Cipher::Encrypted(DataKey::generate()));
        let mut repos = Vec::new();
        for id in ["alice", "bob"] {
            let dk = DataKey::generate();
            let rec = UserKeyRecord {
                format: 1,
                user: id.into(),
                cipher: "x".into(),
                wrapped_keys: vec![dk.wrap_bound(&mk, id)],
                escrow_seals: vec![],
                created_at: chrono::Utc::now(),
            };
            let raw = serde_json::to_vec(&rec).unwrap();
            store
                .scoped(&user_prefix(id))
                .put(USER_KEY, Bytes::from(raw.clone()))
                .await
                .unwrap();
            repos.push((id, unwrap_user(&main, &mk, id, &raw).await.unwrap(), raw));
        }
        let (_, alice, alice_raw) = &repos[0];
        let (_, bob, _) = &repos[1];
        let mut m = ctx::empty_manifest(ctx::make_op("t", vec![]));
        m.seq = 1;
        m.entries.insert("/gh/hosts.yml".into(), file("secret"));
        alice.commit("gh.default", None, &m).await.unwrap();
        let (h, _) = alice.read_head("gh.default").await.unwrap().unwrap();
        // copy alice's manifest object into bob's namespace: bob's key cannot open it
        let obj = alice
            .store
            .get(&format!("manifests/{}", h.manifest))
            .await
            .unwrap();
        bob.store
            .put(&format!("manifests/{}", h.manifest), obj)
            .await
            .unwrap();
        assert!(matches!(
            bob.load_manifest("gh.default", &h.manifest).await,
            Err(CarryError::Invalid(_))
        ));
        // alice's key record under bob's id: refused (record names alice)
        assert!(matches!(
            unwrap_user(&main, &mk, "bob", alice_raw).await,
            Err(CarryError::BadKey(_))
        ));
        // ... and with the name field rewritten, the AEAD binding still refuses it
        let mut forged: UserKeyRecord = serde_json::from_slice(alice_raw).unwrap();
        forged.user = "bob".into();
        let forged = serde_json::to_vec(&forged).unwrap();
        assert!(matches!(
            unwrap_user(&main, &mk, "bob", &forged).await,
            Err(CarryError::BadKey(_))
        ));
        // wrong master key
        assert!(matches!(
            unwrap_user(&main, &MasterKey::generate(), "alice", alice_raw).await,
            Err(CarryError::BadKey(_))
        ));
    }
}
