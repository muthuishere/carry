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
use crate::crypto::{Cipher, DataKey, MasterKey, WrappedKey};
use crate::ctx;
use crate::error::{CarryError, Result};
use crate::model::{Entry, EntryKind, Head, Manifest, FORMAT_VERSION, INLINE_MAX};
use crate::repo::{Lease, Repo};
use crate::settings::Settings;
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

async fn unwrap_user(main: &Repo, mk: &MasterKey, id: &str, raw: &[u8]) -> Result<Repo> {
    let rec: UserKeyRecord = serde_json::from_slice(raw)
        .map_err(|e| CarryError::Invalid(format!("user key record: {e}")))?;
    if rec.user != id {
        return Err(CarryError::BadKey(format!(
            "key record under users/{id} names another user"
        )));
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
        let rec = UserKeyRecord {
            format: FORMAT_VERSION,
            user: id.to_string(),
            cipher: "xchacha20poly1305+zstd".into(),
            wrapped_keys: vec![dk.wrap_bound(&mk, id)],
            created_at: chrono::Utc::now(),
        };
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
async fn purge(store: &crate::store::Store, first: Option<&str>) -> Result<usize> {
    let mut n = 0;
    if let Some(k) = first {
        if store.exists(k).await? {
            store.delete(k).await?;
            n += 1;
        }
    }
    for _ in 0..3 {
        let keys = store.list("").await?;
        if keys.is_empty() {
            return Ok(n);
        }
        for k in keys {
            store.delete(&k).await?;
            n += 1;
        }
    }
    let left = store.list("").await?.len();
    if left == 0 {
        Ok(n)
    } else {
        Err(CarryError::Conflict(format!(
            "{left} objects reappeared during delete (a concurrent writer?)"
        )))
    }
}

pub async fn user_rm(s: &Settings, id: &str) -> Result<Value> {
    check_name("user id", id)?;
    let mk = master_key(s)?;
    let main = ctx::open_repo(s).await?;
    require_encrypted(&main)?;
    let store = main.store.scoped(&user_prefix(id));
    // Only someone holding the master key may delete: the key record must open.
    match store.get_opt(USER_KEY).await? {
        Some(raw) => {
            unwrap_user(&main, &mk, id, &raw).await?;
        }
        None if store.list("").await?.is_empty() => {
            return Err(CarryError::NotFound(format!("user '{id}'")))
        }
        None => {} // half-deleted user: finish the purge
    }
    let deleted = purge(&store, Some(USER_KEY)).await?;
    Ok(json!({"user": id, "deleted": deleted}))
}

// ---------- app accounts ----------

pub struct Account {
    pub app: &'static App,
    pub name: String,
    pub repo: Repo,
    pub state: String,
}

fn account(uc: &UserCtx, app: &'static App, name: &str) -> Account {
    Account {
        app,
        name: name.to_string(),
        repo: uc.repo.scoped(&format!("apps/{}/{name}", app.name)),
        state: format!("{}.{name}", app.name),
    }
}

impl Account {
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
                "browser_login": a.login.is_some(),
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
struct LeaseGuard {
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
            files.insert(
                "gh/hosts.yml".into(),
                format!("{host}:\n    oauth_token: {token}\n    git_protocol: https\n")
                    .into_bytes(),
            );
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
    guard.release().await;
    let head = res?;
    Ok(json!({"user": id, "app": app.name, "account": acct_name, "version": head.seq}))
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

impl ExecDir {
    pub fn new() -> Result<ExecDir> {
        use std::os::unix::fs::DirBuilderExt;
        let base = exec_base();
        mkdir_private(&base).map_err(|e| {
            CarryError::Internal(anyhow::anyhow!("exec dir {}: {e}", base.display()))
        })?;
        let root = base.join(format!(
            "carry-exec-{}",
            hex::encode(rand::random::<[u8; 12]>())
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .map_err(|e| {
                CarryError::Internal(anyhow::anyhow!("exec dir {}: {e}", root.display()))
            })?;
        let d = ExecDir { root };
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
pub async fn run_sandbox(
    s: &Settings,
    a: &Account,
    args: &[String],
    capture: bool,
    write_back: bool,
) -> Result<SandboxOut> {
    // Check first: acquiring a lease creates the lease object, which would make an
    // unconfigured account look like it exists.
    if a.repo.read_head(&a.state).await?.is_none() {
        return Err(a.not_configured());
    }
    let guard = if a.app.rotates {
        Some(LeaseGuard::acquire(&a.repo, &a.state, timeout(s)).await?)
    } else {
        None
    };
    let res = run_locked(s, a, args, capture, write_back, guard.as_ref()).await;
    if let Some(g) = guard {
        g.release().await;
    }
    res
}

async fn run_locked(
    s: &Settings,
    a: &Account,
    args: &[String],
    capture: bool,
    write_back: bool,
    guard: Option<&LeaseGuard>,
) -> Result<SandboxOut> {
    let (head, etag, base, dir) = restore_into(a).await?;
    let env = child_env(a.app, dir.path(), &base.env, std::env::vars());
    let (exit_code, stdout, stderr) = spawn_wait(a.app.tool, args, &env, capture).await?;
    let snap = snapshot(a, &dir.cfg());
    drop(dir); // wipe before anything else can fail
    let snap = snap?;
    let ours = entries_of(&snap);
    if !write_back || ours == base.entries {
        return Ok(SandboxOut {
            exit_code,
            stdout,
            stderr,
            version: None,
        });
    }
    let new_head = match guard {
        Some(g) => {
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
            let g = LeaseGuard::acquire(&a.repo, &a.state, timeout(s)).await?;
            let r = async {
                upload(&a.repo, &snap).await?;
                let (h2, etag2, theirs) = ctx::current(&a.repo, &a.state)
                    .await?
                    .ok_or_else(|| a.not_configured())?;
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
            g.release().await;
            r?
        }
    };
    Ok(SandboxOut {
        exit_code,
        stdout,
        stderr,
        version: Some(new_head.seq),
    })
}

async fn spawn_wait(
    tool: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
    capture: bool,
) -> Result<(i32, Vec<u8>, Vec<u8>)> {
    use std::process::Stdio;
    let mut cmd = tokio::process::Command::new(tool);
    cmd.args(args).env_clear().envs(env).kill_on_drop(true);
    if capture {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
    }
    let child = cmd.spawn().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => CarryError::NotFound(format!("tool '{tool}' not on PATH")),
        _ => CarryError::Internal(anyhow::anyhow!("cannot start {tool}: {e}")),
    })?;
    let pid = child.id().map(|p| nix::unistd::Pid::from_raw(p as i32));
    let fwd = pid.map(|p| tokio::spawn(crate::run::forward_signals(p)));
    let res = if capture {
        child
            .wait_with_output()
            .await
            .map(|o| (crate::run::exit_code(o.status), o.stdout, o.stderr))
    } else {
        let mut child = child;
        child
            .wait()
            .await
            .map(|st| (crate::run::exit_code(st), Vec::new(), Vec::new()))
    };
    if let Some(f) = fwd {
        f.abort();
    }
    res.map_err(|e| CarryError::Internal(anyhow::anyhow!("wait for {tool}: {e}")))
}

// ---------- commands over the sandbox ----------

pub enum ExecResult {
    /// Passthrough: the child's exit code.
    Exit(i32),
    Json(Value),
}

pub async fn exec(s: &Settings, id: &str, spec: &str, args: Vec<String>) -> Result<ExecResult> {
    let (app, acct_name) = parse_app(spec)?;
    let uc = open_user(s, id).await?;
    let a = account(&uc, app, &acct_name);
    let out = run_sandbox(s, &a, &args, s.json, true).await?;
    if !s.json {
        return Ok(ExecResult::Exit(out.exit_code));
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
    match run_sandbox(s, a, &args, true, true).await {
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
    if a.repo.read_head(&a.state).await?.is_none() && a.repo.store.list("").await?.is_empty() {
        return Err(a.not_configured());
    }
    let revoke = match app.revoke {
        None => "unsupported".to_string(),
        Some(args) => {
            let args = catalog::render(args, &acct_name);
            match run_sandbox(s, &a, &args, true, false).await {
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
    let deleted = purge(&a.repo.store, None).await?;
    Ok(
        json!({"user": id, "app": app.name, "account": acct_name, "revoke": revoke, "deleted": deleted}),
    )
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

    /// Two users' keys are independent, and a key record copied to another user's
    /// prefix does not open there (the wrap is bound to the user id).
    #[tokio::test]
    async fn user_keys_are_isolated_and_bound() {
        let store = Store::from_object_store(Arc::new(InMemory::new()), "p");
        let mk = MasterKey::generate();
        let cfg = RepoConfig {
            format: FORMAT_VERSION,
            encrypted: true,
            cipher: "x".into(),
            wrapped_keys: vec![],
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
