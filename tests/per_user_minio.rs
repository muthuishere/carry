//! Per-user apps (carry#2) end to end against a real S3 (MinIO). Runs only when
//! CARRY_TEST_ENDPOINT is set (plus CARRY_TEST_ACCESS_KEY / CARRY_TEST_SECRET_KEY, optional
//! CARRY_TEST_BUCKET, default "carry-test"); otherwise every test prints "skipping" and passes.
//!
//! Fake CLIs (shell scripts named gh, az, gcloud on PATH) stand in for the real tools, and a
//! fake OAuth token endpoint rotates refresh tokens and rejects reused ones. No real login,
//! no real credential: every token here is a made-up "fake-..." string.
//!
//! Every carry invocation gets a fresh HOME and CARRY_ROOT, which must still be empty
//! afterwards, and the exec dir must be empty after every command: nothing local survives.
use base64::Engine;
use futures::TryStreamExt;
use object_store::aws::{AmazonS3, AmazonS3Builder};
use object_store::path::Path as OPath;
use object_store::{ObjectStore, PutPayload};
use serde_json::Value;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const FAKE_GH: &str = r#"#!/bin/sh
# fake gh: reads only its own config dir, like the real one with GH_CONFIG_DIR set
hosts="$GH_CONFIG_DIR/hosts.yml"
tok=$(sed -n 's/^ *oauth_token: *//p' "$hosts" 2>/dev/null)
# the real gh rewrites state.yml on many runs; carry must not treat that as a change
date > "$GH_CONFIG_DIR/state.yml"
case "$1" in
auth)
  if [ -z "$tok" ] || [ "$tok" = "nologin" ]; then
    echo "You are not logged into any GitHub hosts. To log in, run: gh auth login" >&2; exit 1
  fi
  case "$tok" in *expired*) echo "X github.com: The token in $hosts is invalid." >&2; exit 1;; esac
  echo "Logged in to github.com"; exit 0;;
whoami)
  echo "config_dir=$GH_CONFIG_DIR"
  echo "token=$tok"
  echo "gh_token_env=$GH_TOKEN$GITHUB_TOKEN"
  echo "aws_env=$AWS_ACCESS_KEY_ID$AWS_SECRET_ACCESS_KEY"
  echo "carry_env=$CARRY_KEY$CARRY_KEY_FILE$CARRY_REPO"
  echo "decoy=$DECOY_VAR"
  echo "home=$HOME"
  exit 0;;
rotate)
  n=$(cat "$GH_CONFIG_DIR/counter" 2>/dev/null || echo 0); n=$((n+1)); echo "$n" > "$GH_CONFIG_DIR/counter"
  printf 'github.com:\n    oauth_token: fake-rotated-%s\n    git_protocol: https\n' "$n" > "$hosts"
  if [ -f "$GH_CONFIG_DIR/big.dat" ]; then
    i=0; : > "$GH_CONFIG_DIR/big.dat"
    while [ $i -lt 120 ]; do echo "fake-filler-line-$n-$i-0123456789abcdef0123456789abcdef" >> "$GH_CONFIG_DIR/big.dat"; i=$((i+1)); done
  fi
  exit 0;;
writehome)
  echo "$tok" > "$HOME/copied-token"; echo "$tok" > "$TMPDIR/copied-token"; exit 0;;
addfile)
  sleep 0.3; echo "$2" > "$GH_CONFIG_DIR/extra-$2"; exit 0;;
lsfiles) ls "$GH_CONFIG_DIR"; exit 0;;
fail) echo "failing on purpose" >&2; exit 7;;
crash) kill -9 $$;;
esac
echo "fake gh: unknown command $*" >&2; exit 64
"#;

const FAKE_AZ: &str = r#"#!/bin/sh
# fake az: one refresh token in the MSAL cache, rotated on every refresh (single use)
here=$(dirname "$0")
f="$AZURE_CONFIG_DIR/msal_token_cache.json"
case "$1" in
refresh)
  rt=$(cat "$f")
  d=$2; [ -z "$d" ] && d=0.2
  sleep "$d"   # widen the race window: without the lease two runs would reuse one token
  new=$(curl -fsS -X POST --data "refresh_token=$rt" "$(cat "$here/../oauth_url")/token") || {
    echo "invalid_grant: refresh token rejected" >&2; exit 9; }
  printf '%s' "$new" > "$f"
  echo "rotated"; exit 0;;
show) cat "$f"; exit 0;;
esac
echo "fake az: unknown command $*" >&2; exit 64
"#;

const FAKE_GCLOUD: &str = r#"#!/bin/sh
here=$(dirname "$0")
case "$1 $2" in
"auth revoke")
  echo "revoke $(cat "$CLOUDSDK_CONFIG/credentials.db")" >> "$here/../revoke.log"
  if [ -f "$here/../revoke-fails" ]; then echo "revoke failed" >&2; exit 1; fi
  exit 0;;
"auth print-access-token") echo "fake-access-token"; exit 0;;
esac
echo "fake gcloud: unknown command $*" >&2; exit 64
"#;

#[derive(Clone)]
struct S3 {
    endpoint: String,
    ak: String,
    sk: String,
    bucket: String,
}

fn s3() -> Option<S3> {
    let Ok(endpoint) = std::env::var("CARRY_TEST_ENDPOINT") else {
        eprintln!("skipping: CARRY_TEST_ENDPOINT not set");
        return None;
    };
    Some(S3 {
        endpoint,
        ak: std::env::var("CARRY_TEST_ACCESS_KEY").expect("CARRY_TEST_ACCESS_KEY"),
        sk: std::env::var("CARRY_TEST_SECRET_KEY").expect("CARRY_TEST_SECRET_KEY"),
        bucket: std::env::var("CARRY_TEST_BUCKET").unwrap_or_else(|_| "carry-test".into()),
    })
}

fn block<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}

fn random_key() -> String {
    base64::engine::general_purpose::STANDARD.encode(rand::random::<[u8; 32]>())
}

fn write_exe(p: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(p, body).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(p);
            }
        }
    }
    out
}

struct H {
    dir: tempfile::TempDir,
    exec: PathBuf,
    s3: S3,
    prefix: String,
    key: String,
    n: AtomicUsize,
}

impl H {
    fn new(name: &str) -> Option<H> {
        let s3 = s3()?;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        write_exe(&bin.join("gh"), FAKE_GH);
        write_exe(&bin.join("az"), FAKE_AZ);
        write_exe(&bin.join("gcloud"), FAKE_GCLOUD);
        // CARRY_TEST_EXEC_BASE=/dev/shm puts the exec dirs on tmpfs (the Linux default).
        let exec = match std::env::var("CARRY_TEST_EXEC_BASE") {
            Ok(b) => PathBuf::from(b).join(format!(
                "carry-it-{}",
                hex::encode(rand::random::<[u8; 6]>())
            )),
            Err(_) => dir.path().join("exec"),
        };
        std::fs::create_dir_all(&exec).unwrap();
        Some(H {
            exec,
            prefix: format!(
                "per-user-it-{}-{name}-{}",
                std::process::id(),
                hex::encode(rand::random::<[u8; 4]>())
            ),
            dir,
            s3,
            key: random_key(),
            n: AtomicUsize::new(0),
        })
    }
    fn path(&self, p: &str) -> PathBuf {
        self.dir.path().join(p)
    }
    fn exec_dir(&self) -> PathBuf {
        self.exec.clone()
    }

    /// Run carry with a clean env (fresh HOME and CARRY_ROOT, both checked empty afterwards).
    fn run_with(
        &self,
        args: &[&str],
        stdin: Option<&[u8]>,
        extra: &[(&str, &str)],
        check_exec_dir: bool,
    ) -> Output {
        let i = self.n.fetch_add(1, Ordering::SeqCst);
        let home = self.path(&format!("home-{i}"));
        let root = self.path(&format!("root-{i}"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        let mut c = Command::new(env!("CARGO_BIN_EXE_carry"));
        c.args(args)
            .env_clear()
            .env(
                "PATH",
                format!(
                    "{}:/usr/bin:/bin:/usr/sbin:/sbin",
                    self.path("bin").display()
                ),
            )
            .env("HOME", &home)
            .env("CARRY_ROOT", &root)
            .env("CARRY_CONFIG", self.path("none.yaml"))
            .env(
                "CARRY_REPO",
                format!("s3://{}/{}", self.s3.bucket, self.prefix),
            )
            .env("CARRY_S3_ENDPOINT", &self.s3.endpoint)
            .env("CARRY_S3_REGION", "us-east-1")
            .env("AWS_ACCESS_KEY_ID", &self.s3.ak)
            .env("AWS_SECRET_ACCESS_KEY", &self.s3.sk)
            .env("CARRY_KEY", &self.key)
            .env("CARRY_EXEC_DIR", self.exec_dir())
            .env("HOSTNAME", "it");
        for (k, v) in extra {
            c.env(k, v);
        }
        let o = match stdin {
            None => c.stdin(Stdio::null()).output().unwrap(),
            Some(b) => {
                let mut ch = c
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap();
                ch.stdin.take().unwrap().write_all(b).unwrap();
                ch.wait_with_output().unwrap()
            }
        };
        for d in [&home, &root] {
            let left = files_under(d);
            assert!(
                left.is_empty(),
                "carry left local state in {}: {left:?}",
                d.display()
            );
            std::fs::remove_dir_all(d).unwrap();
        }
        if check_exec_dir {
            let left: Vec<_> = std::fs::read_dir(self.exec_dir())
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .collect();
            assert!(left.is_empty(), "exec dir not wiped: {left:?}");
        }
        o
    }
    fn run(&self, args: &[&str], stdin: Option<&[u8]>, extra: &[(&str, &str)]) -> Output {
        self.run_with(args, stdin, extra, true)
    }
    /// --json, success expected; returns result.
    fn ok(&self, args: &[&str], stdin: Option<&[u8]>) -> Value {
        self.ok_env(args, stdin, &[])
    }
    fn ok_env(&self, args: &[&str], stdin: Option<&[u8]>, extra: &[(&str, &str)]) -> Value {
        let mut a = vec!["--json"];
        a.extend_from_slice(args);
        let o = self.run(&a, stdin, extra);
        let v = envelope(&o);
        assert!(
            o.status.success() && v["ok"] == true,
            "carry {args:?} failed: {v} / {}",
            String::from_utf8_lossy(&o.stderr)
        );
        v["result"].clone()
    }
    /// --json, failure expected; returns (exit code, error.code).
    fn err(&self, args: &[&str], stdin: Option<&[u8]>, extra: &[(&str, &str)]) -> (i32, String) {
        let mut a = vec!["--json"];
        a.extend_from_slice(args);
        let o = self.run(&a, stdin, extra);
        let v = envelope(&o);
        assert_eq!(v["ok"], false, "expected failure for {args:?}: {v}");
        (
            o.status.code().unwrap_or(-1),
            v["error"]["code"].as_str().unwrap().to_string(),
        )
    }

    fn client(&self) -> AmazonS3 {
        AmazonS3Builder::new()
            .with_endpoint(&self.s3.endpoint)
            .with_allow_http(true)
            .with_bucket_name(&self.s3.bucket)
            .with_access_key_id(&self.s3.ak)
            .with_secret_access_key(&self.s3.sk)
            .with_region("us-east-1")
            .build()
            .unwrap()
    }
    /// Raw object keys under <prefix>/<sub>, relative to <prefix>.
    fn raw_keys(&self, sub: &str) -> Vec<String> {
        let c = self.client();
        let p = OPath::from(format!("{}/{}", self.prefix, sub.trim_matches('/')));
        let strip = format!("{}/", self.prefix);
        let mut v: Vec<String> =
            block(async { c.list(Some(&p)).try_collect::<Vec<_>>().await.unwrap() })
                .into_iter()
                .map(|m| {
                    m.location
                        .to_string()
                        .strip_prefix(&strip)
                        .unwrap()
                        .to_string()
                })
                .collect();
        v.sort();
        v
    }
    fn raw_get(&self, key: &str) -> Vec<u8> {
        let c = self.client();
        let p = OPath::from(format!("{}/{key}", self.prefix));
        block(async { c.get(&p).await.unwrap().bytes().await.unwrap().to_vec() })
    }
    fn raw_put(&self, key: &str, body: Vec<u8>) {
        let c = self.client();
        let p = OPath::from(format!("{}/{key}", self.prefix));
        block(async { c.put(&p, PutPayload::from(body)).await.unwrap() });
    }
    fn raw_delete(&self, key: &str) {
        let c = self.client();
        let p = OPath::from(format!("{}/{key}", self.prefix));
        block(async { c.delete(&p).await.unwrap() });
    }
    /// No local file anywhere under the test dir (fake bins excluded) holds the needle.
    fn assert_no_local_copy(&self, needle: &str) {
        for f in files_under(self.dir.path()) {
            if f.starts_with(self.path("bin")) {
                continue;
            }
            let b = std::fs::read(&f).unwrap_or_default();
            assert!(
                !contains(&b, needle.as_bytes()),
                "{} holds the credential",
                f.display()
            );
        }
    }
    fn configure(&self, user: &str, app: &str, input: &str) -> Value {
        self.ok(
            &["app", "configure", user, app, "--stdin"],
            Some(input.as_bytes()),
        )
    }
    fn exec_json(&self, user: &str, app: &str, args: &[&str]) -> Value {
        let mut a = vec!["exec", user, app, "--"];
        a.extend_from_slice(args);
        self.ok(&a, None)
    }
    fn version(&self, user: &str, app: &str, account: &str) -> Option<u64> {
        let r = self.ok(&["app", "ls", user], None);
        r["apps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["app"] == app && a["account"] == account)
            .map(|a| a["version"].as_u64().unwrap())
    }
}

impl Drop for H {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.exec);
        for k in self.raw_keys("") {
            self.raw_delete(&k);
        }
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn envelope(o: &Output) -> Value {
    let s = String::from_utf8_lossy(&o.stdout);
    assert_eq!(
        s.trim().lines().count(),
        1,
        "exactly one JSON line on stdout, got: {s} / stderr: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    serde_json::from_str(s.trim()).unwrap()
}

fn line<'a>(out: &'a str, key: &str) -> &'a str {
    out.lines()
        .find_map(|l| l.strip_prefix(&format!("{key}=")))
        .unwrap_or_else(|| panic!("no {key}= in {out}"))
}

// ---------- fake OAuth provider ----------

#[derive(Default)]
struct ProviderState {
    current: String,
    n: u64,
    rotations: u64,
    stale: u64,
}

/// Token endpoint that rotates the refresh token on every use and rejects a reused one
/// (refresh-token rotation, as Entra ID and GitHub Apps do).
fn start_provider(initial: &str) -> (String, Arc<Mutex<ProviderState>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let st = Arc::new(Mutex::new(ProviderState {
        current: initial.into(),
        ..Default::default()
    }));
    let st2 = st.clone();
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            handle(s, &st2);
        }
    });
    (url, st)
}

fn handle(mut s: TcpStream, st: &Mutex<ProviderState>) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    let body_start = loop {
        let n = s.read(&mut tmp).unwrap_or(0);
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..body_start]).to_ascii_lowercase();
    let len: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    while buf.len() < body_start + len {
        let n = s.read(&mut tmp).unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = String::from_utf8_lossy(&buf[body_start..]).to_string();
    let presented = body
        .strip_prefix("refresh_token=")
        .unwrap_or("")
        .trim()
        .to_string();
    let (code, reply) = {
        let mut g = st.lock().unwrap();
        if !presented.is_empty() && presented == g.current {
            g.n += 1;
            g.rotations += 1;
            g.current = format!("fake-rt-{}", g.n);
            (200, g.current.clone())
        } else {
            g.stale += 1;
            (400, "invalid_grant".to_string())
        }
    };
    let _ = write!(
        s,
        "HTTP/1.1 {code} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    );
}

// ---------- 1 ----------

#[test]
fn t01_user_create_ls_rm_purges_whole_history() {
    let Some(h) = H::new("t01") else { return };
    assert_eq!(h.ok(&["user", "create", "alice"], None)["created"], true);
    assert_eq!(h.ok(&["user", "create", "alice"], None)["created"], false);
    h.ok(&["user", "create", "bob"], None);
    assert_eq!(
        h.ok(&["user", "ls"], None)["users"],
        serde_json::json!(["alice", "bob"])
    );
    // history: several versions of two accounts
    h.configure("alice", "gh", "fake-gh-token-a1");
    h.configure("alice", "gh@work", "fake-gh-token-a2");
    for _ in 0..3 {
        h.exec_json("alice", "gh", &["rotate"]);
    }
    h.configure("bob", "gh", "fake-gh-token-b1");
    assert!(h.raw_keys("users/alice").len() > 5);
    let bob_before = h.raw_keys("users/bob");

    let r = h.ok(&["user", "rm", "alice"], None);
    assert!(r["deleted"].as_u64().unwrap() > 5);
    assert_eq!(
        h.raw_keys("users/alice"),
        Vec::<String>::new(),
        "objects left under the user's prefix"
    );
    assert_eq!(
        h.raw_keys("users/bob"),
        bob_before,
        "another user's objects changed"
    );
    assert_eq!(
        h.ok(&["user", "ls"], None)["users"],
        serde_json::json!(["bob"])
    );
    assert_eq!(
        h.err(&["user", "rm", "alice"], None, &[]),
        (2, "not_found".into())
    );
    assert_eq!(
        h.err(&["app", "ls", "alice"], None, &[]),
        (2, "not_found".into())
    );
    // a re-created alice is a new user with a new key: no old data visible
    h.ok(&["user", "create", "alice"], None);
    assert_eq!(
        h.ok(&["app", "ls", "alice"], None)["apps"],
        serde_json::json!([])
    );
}

// ---------- 2 ----------

#[test]
fn t02_user_keys_isolated_and_wrong_master_key_is_bad_key() {
    let Some(h) = H::new("t02") else { return };
    h.ok(&["user", "create", "alice"], None);
    h.ok(&["user", "create", "bob"], None);
    h.configure("alice", "gh", "fake-gh-token-alice");
    h.configure("bob", "gh", "fake-gh-token-bob");
    // the bucket only ever holds ciphertext: no plaintext token, and no manifest or blob
    // body decompresses (an unencrypted one would: format byte, then zstd)
    let mut sealed = 0;
    for k in h.raw_keys("") {
        let b = h.raw_get(&k);
        assert!(
            !contains(&b, b"fake-gh-token"),
            "plaintext credential in {k}"
        );
        if k.contains("/manifests/") || k.contains("/blobs/") {
            assert!(zstd::decode_all(&b[1..]).is_err(), "{k} is not encrypted");
            sealed += 1;
        }
    }
    assert!(
        sealed >= 4,
        "expected manifests of both users, found {sealed}"
    );
    // a wrong master key: bad_key, exit 4, on every per-user command
    let wrong = random_key();
    let w = [("CARRY_KEY", wrong.as_str())];
    assert_eq!(h.err(&["user", "ls"], None, &w), (4, "bad_key".into()));
    assert_eq!(
        h.err(&["app", "ls", "alice"], None, &w),
        (4, "bad_key".into())
    );
    assert_eq!(
        h.err(&["exec", "alice", "gh", "--", "whoami"], None, &w),
        (4, "bad_key".into())
    );
    assert_eq!(
        h.err(&["user", "rm", "alice"], None, &w),
        (4, "bad_key".into())
    );
    // someone with bucket write copies alice's whole namespace over bob's:
    // bob's commands refuse it instead of running with alice's credentials
    for k in h.raw_keys("users/bob") {
        h.raw_delete(&k);
    }
    for k in h.raw_keys("users/alice") {
        let dst = k
            .replacen("users/alice/", "users/bob/", 1)
            .replace("/refs/u-alice/", "/refs/u-bob/");
        h.raw_put(&dst, h.raw_get(&k));
    }
    assert_eq!(
        h.err(&["exec", "bob", "gh", "--", "whoami"], None, &[]),
        (4, "bad_key".into())
    );
    // alice is unaffected
    let r = h.exec_json("alice", "gh", &["whoami"]);
    assert_eq!(
        line(r["stdout"].as_str().unwrap(), "token"),
        "fake-gh-token-alice"
    );
}

// ---------- 3 ----------

#[test]
fn t03_token_reaches_only_the_process_through_its_config_dir() {
    let Some(h) = H::new("t03") else { return };
    h.ok(&["user", "create", "alice"], None);
    let o = h.run(
        &["--json", "app", "configure", "alice", "gh", "--stdin"],
        Some(b"fake-gh-token-t03\n"),
        &[],
    );
    assert!(o.status.success());
    assert!(
        !contains(&o.stdout, b"fake-gh-token-t03") && !contains(&o.stderr, b"fake-gh-token-t03"),
        "configure echoed the token"
    );
    // decoys in the caller's env must not override the per-user config dir
    let decoys = [
        ("GH_TOKEN", "decoy-gh-env"),
        ("GITHUB_TOKEN", "decoy-gh-env"),
        ("DECOY_VAR", "decoy"),
    ];
    let o = h.run(&["exec", "alice", "gh", "--", "whoami"], None, &decoys);
    assert_eq!(
        o.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    let out = String::from_utf8_lossy(&o.stdout).to_string();
    assert_eq!(line(&out, "token"), "fake-gh-token-t03");
    assert_eq!(line(&out, "gh_token_env"), "");
    assert_eq!(
        line(&out, "aws_env"),
        "",
        "the bucket's credentials reached the tool"
    );
    assert_eq!(
        line(&out, "carry_env"),
        "",
        "carry's own settings reached the tool"
    );
    assert_eq!(line(&out, "decoy"), "");
    let cfg = PathBuf::from(line(&out, "config_dir"));
    assert!(
        cfg.starts_with(h.exec_dir()),
        "config dir {cfg:?} not in the exec dir"
    );
    assert!(cfg.ends_with("cfg/gh"));
    assert!(PathBuf::from(line(&out, "home")).starts_with(h.exec_dir()));
    // gone afterwards (run() checked the exec dir), and no local copy anywhere
    assert!(!cfg.exists());
    h.assert_no_local_copy("fake-gh-token-t03");
}

// ---------- 4 ----------

#[test]
fn t04_exec_leaves_nothing_behind_on_success_failure_and_sigkill() {
    let Some(h) = H::new("t04") else { return };
    h.ok(&["user", "create", "alice"], None);
    h.configure("alice", "gh", "fake-gh-token-t04");
    // success, and the tool copied the token into HOME and TMPDIR (scratch, wiped)
    let o = h.run(&["exec", "alice", "gh", "--", "writehome"], None, &[]);
    assert_eq!(o.status.code(), Some(0));
    // non-zero exit passes through
    let o = h.run(&["exec", "alice", "gh", "--", "fail"], None, &[]);
    assert_eq!(o.status.code(), Some(7));
    assert_eq!(h.exec_json("alice", "gh", &["fail"])["exit_code"], 7);
    // the child is SIGKILLed
    let o = h.run(&["exec", "alice", "gh", "--", "crash"], None, &[]);
    assert_eq!(o.status.code(), Some(128 + 9));
    assert_eq!(h.exec_json("alice", "gh", &["crash"])["exit_code"], 137);
    // every run above checked the exec dir is empty; nothing holds the token locally
    h.assert_no_local_copy("fake-gh-token-t04");
    assert!(std::fs::read_dir(h.exec_dir()).unwrap().next().is_none());
}

// ---------- 5 ----------

#[test]
fn t05_write_back_only_when_changed() {
    let Some(h) = H::new("t05") else { return };
    let keep = [("CARRY_CRED_KEEP", "10")];
    h.ok_env(&["user", "create", "alice"], None, &keep);
    h.ok_env(
        &["app", "configure", "alice", "gh", "--stdin"],
        Some(b"fake-gh-token-t05"),
        &keep,
    );
    let manifests = || h.raw_keys("users/alice/apps/gh/default/manifests").len();
    assert_eq!(h.version("alice", "gh", "default"), Some(1));
    let before = h.raw_keys("users/alice");
    // fake gh rewrites state.yml on every run (ignored); its credentials are unchanged
    for _ in 0..3 {
        let r = h.ok_env(&["exec", "alice", "gh", "--", "whoami"], None, &keep);
        assert_eq!(r["written_back"], false);
        assert_eq!(r["version"], Value::Null);
    }
    assert_eq!(
        h.raw_keys("users/alice"),
        before,
        "an unchanged run wrote to the bucket"
    );
    // a tool that rewrites its token: exactly one new version per run
    let r = h.ok_env(&["exec", "alice", "gh", "--", "rotate"], None, &keep);
    assert_eq!(r["written_back"], true);
    assert_eq!(r["version"], 2);
    assert_eq!(manifests(), 2);
    assert_eq!(h.version("alice", "gh", "default"), Some(2));
    let r = h.ok_env(&["exec", "alice", "gh", "--", "whoami"], None, &keep);
    assert_eq!(
        line(r["stdout"].as_str().unwrap(), "token"),
        "fake-rotated-1"
    );
    assert_eq!(r["written_back"], false);
    assert_eq!(manifests(), 2);
}

// ---------- 6 ----------

#[test]
fn t06_concurrent_exec_with_rotating_token_loses_no_update() {
    let Some(h) = H::new("t06") else { return };
    let (url, prov) = start_provider("fake-rt-0");
    std::fs::write(h.path("oauth_url"), &url).unwrap();
    h.ok(&["user", "create", "alice"], None);
    h.configure(
        "alice",
        "az",
        r#"{"files": {"az/msal_token_cache.json": "fake-rt-0"}}"#,
    );
    const N: usize = 6;
    let results: Vec<Output> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..N)
            .map(|_| {
                sc.spawn(|| {
                    h.run_with(
                        &["--json", "exec", "alice", "az", "--", "refresh"],
                        None,
                        &[],
                        false,
                    )
                })
            })
            .collect();
        hs.into_iter().map(|t| t.join().unwrap()).collect()
    });
    for o in &results {
        let v = envelope(o);
        assert_eq!(
            v["ok"],
            true,
            "{v} / {}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert_eq!(
            v["result"]["exit_code"], 0,
            "a run used a stale refresh token: {v}"
        );
    }
    let (rotations, stale, current) = {
        let g = prov.lock().unwrap();
        (g.rotations, g.stale, g.current.clone())
    };
    assert_eq!(
        (rotations, stale),
        (N as u64, 0),
        "provider saw a reused refresh token"
    );
    let r = h.exec_json("alice", "az", &["show"]);
    assert_eq!(
        r["stdout"].as_str().unwrap().trim(),
        current,
        "the bucket does not hold the newest token"
    );
    assert_eq!(h.version("alice", "az", "default"), Some(1 + N as u64));
    assert!(std::fs::read_dir(h.exec_dir()).unwrap().next().is_none());
}

// ---------- 7 ----------

#[test]
fn t07_pruning_keeps_configured_number_of_versions() {
    let Some(h) = H::new("t07") else { return };
    let keep = [("CARRY_CRED_KEEP", "2")];
    h.ok(&["user", "create", "alice"], None);
    // > 4 KiB so it is stored as a blob (smaller files are inline in the manifest)
    let big: String = (0..120)
        .map(|i| format!("fake-filler-line-0-{i}-0123456789abcdef0123456789abcdef\n"))
        .collect();
    assert!(big.len() > 4096);
    let input = serde_json::json!({"files": {
        "gh/hosts.yml": "github.com:\n    oauth_token: fake-prune-0\n",
        "gh/big.dat": big,
    }})
    .to_string();
    h.ok_env(
        &["app", "configure", "alice", "gh", "--stdin"],
        Some(input.as_bytes()),
        &keep,
    );
    let acct = "users/alice/apps/gh/default";
    for i in 1..=10u64 {
        let r = h.ok_env(&["exec", "alice", "gh", "--", "rotate"], None, &keep);
        assert_eq!(r["version"], 1 + i);
        assert!(h.raw_keys(&format!("{acct}/manifests")).len() <= 2);
    }
    assert_eq!(h.raw_keys(&format!("{acct}/manifests")).len(), 2);
    let blobs = h.raw_keys(&format!("{acct}/blobs"));
    assert_eq!(
        blobs.len(),
        2,
        "one big.dat blob per kept version: {blobs:?}"
    );
    // still restorable after pruning
    let r = h.ok_env(&["exec", "alice", "gh", "--", "whoami"], None, &keep);
    assert_eq!(
        line(r["stdout"].as_str().unwrap(), "token"),
        "fake-rotated-10"
    );
    // keep=1
    h.ok_env(
        &["exec", "alice", "gh", "--", "rotate"],
        None,
        &[("CARRY_CRED_KEEP", "1")],
    );
    assert_eq!(h.raw_keys(&format!("{acct}/manifests")).len(), 1);
    assert_eq!(h.raw_keys(&format!("{acct}/blobs")).len(), 1);
    assert_eq!(h.version("alice", "gh", "default"), Some(12));
}

// ---------- 8 ----------

#[test]
fn t08_multi_account_stays_separate() {
    let Some(h) = H::new("t08") else { return };
    h.ok(&["user", "create", "alice"], None);
    h.configure("alice", "gh@work", "fake-gh-token-work");
    h.configure("alice", "gh@personal", "fake-gh-token-personal");
    h.configure("alice", "gh", "fake-gh-token-default");
    for (acct, tok) in [
        ("gh@work", "fake-gh-token-work"),
        ("gh@personal", "fake-gh-token-personal"),
        ("gh", "fake-gh-token-default"),
    ] {
        let r = h.exec_json("alice", acct, &["whoami"]);
        assert_eq!(line(r["stdout"].as_str().unwrap(), "token"), tok);
    }
    // rotating one account leaves the others alone
    h.exec_json("alice", "gh@work", &["rotate"]);
    assert_eq!(h.version("alice", "gh", "work"), Some(2));
    assert_eq!(h.version("alice", "gh", "personal"), Some(1));
    let ls = h.ok(&["app", "ls", "alice"], None);
    let accts: Vec<String> = ls["apps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| {
            format!(
                "{}@{}",
                a["app"].as_str().unwrap(),
                a["account"].as_str().unwrap()
            )
        })
        .collect();
    assert_eq!(accts, vec!["gh@default", "gh@personal", "gh@work"]);
    let r = h.ok(&["app", "rm", "alice", "gh@work"], None);
    assert_eq!(r["revoke"], "unsupported");
    assert_eq!(h.raw_keys("users/alice/apps/gh/work"), Vec::<String>::new());
    assert_eq!(
        h.err(&["exec", "alice", "gh@work", "--", "whoami"], None, &[]),
        (2, "not_found".into())
    );
    let r = h.exec_json("alice", "gh@personal", &["whoami"]);
    assert_eq!(
        line(r["stdout"].as_str().unwrap(), "token"),
        "fake-gh-token-personal"
    );
}

// ---------- 9 ----------

#[test]
fn t09_status_ready_needs_login_expired_and_revoke_on_rm() {
    let Some(h) = H::new("t09") else { return };
    h.ok(&["user", "create", "alice"], None);
    h.configure("alice", "gh@ok", "fake-ok-token");
    h.configure("alice", "gh@old", "fake-expired-token");
    h.configure("alice", "gh@none", "nologin");
    let st = |spec: &str| {
        h.ok(&["app", "status", "alice", spec], None)["apps"][0]["status"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(st("gh@ok"), "ready");
    assert_eq!(st("gh@old"), "expired");
    assert_eq!(st("gh@none"), "needs_login");
    assert_eq!(st("gh@never"), "needs_login");
    // a rotating app takes a lease; an unconfigured account must not leave one behind
    assert_eq!(st("az@never"), "needs_login");
    assert_eq!(h.raw_keys("users/alice/apps/az"), Vec::<String>::new());
    assert_eq!(
        h.err(&["app", "rm", "alice", "az@never"], None, &[]),
        (2, "not_found".into())
    );
    let all = h.ok(&["app", "status", "alice"], None);
    let mut got: Vec<(String, String)> = all["apps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| {
            (
                a["account"].as_str().unwrap().into(),
                a["status"].as_str().unwrap().into(),
            )
        })
        .collect();
    got.sort();
    assert_eq!(
        got,
        vec![
            ("none".to_string(), "needs_login".to_string()),
            ("ok".into(), "ready".into()),
            ("old".into(), "expired".into())
        ]
    );
    // the fake gh writes state.yml during the health check: ignored, no new version
    assert_eq!(h.version("alice", "gh", "ok"), Some(1));

    // rm revokes first where the app supports it (gcloud auth revoke)
    h.configure(
        "alice",
        "gcloud@a",
        r#"{"files": {"gcloud/credentials.db": "fake-gcloud-cred-a"}}"#,
    );
    let r = h.ok(&["app", "rm", "alice", "gcloud@a"], None);
    assert_eq!(r["revoke"], "revoked");
    assert!(std::fs::read_to_string(h.path("revoke.log"))
        .unwrap()
        .contains("revoke fake-gcloud-cred-a"));
    assert_eq!(
        h.raw_keys("users/alice/apps/gcloud/a"),
        Vec::<String>::new()
    );
    // a failed revoke deletes nothing unless forced
    std::fs::write(h.path("revoke-fails"), "").unwrap();
    h.configure(
        "alice",
        "gcloud@b",
        r#"{"files": {"gcloud/credentials.db": "fake-gcloud-cred-b"}}"#,
    );
    assert_eq!(
        h.err(&["app", "rm", "alice", "gcloud@b"], None, &[]),
        (4, "refused".into())
    );
    assert!(!h.raw_keys("users/alice/apps/gcloud/b").is_empty());
    let r = h.ok(&["app", "rm", "alice", "gcloud@b", "--force"], None);
    assert_eq!(r["revoke"], "failed");
    assert_eq!(
        h.raw_keys("users/alice/apps/gcloud/b"),
        Vec::<String>::new()
    );
}

// ---------- 10 ----------

#[test]
fn t10_json_contract_one_envelope_no_prompts_exit_codes() {
    let Some(h) = H::new("t10") else { return };
    let keys = |v: &Value| -> Vec<String> {
        let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
        k.sort();
        k
    };
    // success shapes (ok() asserts exactly one JSON line and exit 0)
    assert_eq!(
        keys(&h.ok(&["user", "create", "alice"], None)),
        ["created", "user"]
    );
    assert_eq!(keys(&h.ok(&["user", "ls"], None)), ["users"]);
    assert_eq!(
        keys(&h.configure("alice", "gh", "fake-gh-token-t10")),
        ["account", "app", "user", "version"]
    );
    let ls = h.ok(&["app", "ls", "alice"], None);
    assert_eq!(keys(&ls), ["apps", "catalog", "user"]);
    assert_eq!(keys(&ls["apps"][0]), ["account", "app", "version"]);
    assert_eq!(
        keys(&ls["catalog"][0]),
        ["app", "browser_login", "revoke", "rotates", "tool"]
    );
    let st = h.ok(&["app", "status", "alice", "gh"], None);
    assert_eq!(keys(&st), ["apps", "user"]);
    assert_eq!(keys(&st["apps"][0]), ["account", "app", "status"]);
    let ex = h.exec_json("alice", "gh", &["whoami"]);
    assert_eq!(
        keys(&ex),
        [
            "account",
            "app",
            "exit_code",
            "stderr",
            "stdout",
            "user",
            "version",
            "written_back"
        ]
    );
    assert_eq!(
        keys(&h.ok(&["app", "rm", "alice", "gh"], None)),
        ["account", "app", "deleted", "revoke", "user"]
    );
    assert_eq!(
        keys(&h.ok(&["user", "rm", "alice"], None)),
        ["deleted", "user"]
    );

    // errors: one envelope each, exit code per docs/cli-contract.md (err() asserts one line)
    h.ok(&["user", "create", "bob"], None);
    type Case<'a> = (Vec<&'a str>, Option<&'a [u8]>, (i32, &'a str));
    let cases: Vec<Case> = vec![
        (vec!["user", "create", "Bad Id!"], None, (2, "usage")),
        (vec!["user", "rm", "nobody"], None, (2, "not_found")),
        (vec!["app", "ls", "nobody"], None, (2, "not_found")),
        (
            vec!["app", "configure", "bob", "nosuchapp", "--stdin"],
            Some(b"x"),
            (2, "usage"),
        ),
        (vec!["app", "configure", "bob", "gh"], None, (2, "usage")),
        // stdin closed: carry never waits for input
        (
            vec!["app", "configure", "bob", "gh", "--stdin"],
            None,
            (2, "usage"),
        ),
        (
            vec!["app", "configure", "bob", "aws", "--stdin"],
            Some(b"not-json"),
            (2, "usage"),
        ),
        (vec!["app", "status", "nobody"], None, (2, "not_found")),
        (
            vec!["app", "rm", "bob", "gh@nothere"],
            None,
            (2, "not_found"),
        ),
        (
            vec!["exec", "bob", "gh@nothere", "--", "whoami"],
            None,
            (2, "not_found"),
        ),
        (
            vec!["exec", "bob", "gh@bad/acct", "--", "whoami"],
            None,
            (2, "usage"),
        ),
    ];
    for (args, stdin, (code, ecode)) in cases {
        assert_eq!(
            h.err(&args, stdin, &[]),
            (code, ecode.to_string()),
            "{args:?}"
        );
    }
    // the tool is missing from PATH: not_found, not a hang or a crash
    h.configure(
        "bob",
        "aws",
        r#"{"access_key_id":"FAKEACCESSKEY","secret_access_key":"fake-secret"}"#,
    );
    assert_eq!(
        h.err(
            &["exec", "bob", "aws", "--", "sts", "get-caller-identity"],
            None,
            &[]
        ),
        (2, "not_found".into())
    );
    // store unreachable: exit 3
    assert_eq!(
        h.err(
            &["user", "ls"],
            None,
            &[("CARRY_S3_ENDPOINT", "http://127.0.0.1:1")]
        ),
        (3, "unreachable".into())
    );
    // passthrough exec without --json prints the tool's own output, not an envelope
    h.configure("bob", "gh", "fake-gh-token-bob");
    let o = h.run(&["exec", "bob", "gh", "--", "whoami"], None, &[]);
    assert!(String::from_utf8_lossy(&o.stdout).starts_with("config_dir="));
    // --json before "--" is carry's; after "--" it belongs to the tool
    let o = h.run(&["exec", "bob", "gh", "--json", "--", "whoami"], None, &[]);
    assert_eq!(envelope(&o)["result"]["exit_code"], 0);
    let o = h.run(&["exec", "bob", "gh", "--", "whoami", "--json"], None, &[]);
    assert!(String::from_utf8_lossy(&o.stdout).starts_with("config_dir="));
}

// ---------- lease renewal and lease-wait timeout ----------

/// A rotating exec that outlives the 15 s lease TTL keeps its lease by renewing it: a second
/// exec waits instead of restoring the same single-use token, and a third with a short
/// --timeout gives up with conflict (exit 5).
#[test]
fn t11_long_rotating_exec_renews_lease_and_waiters_time_out() {
    let Some(h) = H::new("t11") else { return };
    let (url, prov) = start_provider("fake-rt-0");
    std::fs::write(h.path("oauth_url"), &url).unwrap();
    h.ok(&["user", "create", "alice"], None);
    h.configure(
        "alice",
        "az",
        r#"{"files": {"az/msal_token_cache.json": "fake-rt-0"}}"#,
    );
    let (a, b, c) = std::thread::scope(|sc| {
        let a = sc.spawn(|| {
            h.run_with(
                &[
                    "--json",
                    "--timeout",
                    "90",
                    "exec",
                    "alice",
                    "az",
                    "--",
                    "refresh",
                    "20",
                ],
                None,
                &[],
                false,
            )
        });
        std::thread::sleep(std::time::Duration::from_secs(3));
        let b = sc.spawn(|| {
            h.run_with(
                &[
                    "--json",
                    "--timeout",
                    "90",
                    "exec",
                    "alice",
                    "az",
                    "--",
                    "refresh",
                ],
                None,
                &[],
                false,
            )
        });
        std::thread::sleep(std::time::Duration::from_secs(1));
        let c = h.run_with(
            &[
                "--json",
                "--timeout",
                "1",
                "exec",
                "alice",
                "az",
                "--",
                "show",
            ],
            None,
            &[],
            false,
        );
        (a.join().unwrap(), b.join().unwrap(), c)
    });
    let c = envelope(&c);
    assert_eq!(c["error"]["code"], "conflict", "{c}");
    for o in [&a, &b] {
        let v = envelope(o);
        assert_eq!(v["result"]["exit_code"], 0, "{v}");
    }
    let (rotations, stale) = {
        let g = prov.lock().unwrap();
        (g.rotations, g.stale)
    };
    assert_eq!(
        (rotations, stale),
        (2, 0),
        "a waiter restored a token the long run still held"
    );
    assert_eq!(h.version("alice", "az", "default"), Some(3));
}

// ---------- three-way merge through the CLI ----------

/// Non-rotating apps run concurrently and take the lease only to write back; disjoint
/// changes all land (no last-writer-wins).
#[test]
fn t12_concurrent_non_rotating_execs_merge_disjoint_changes() {
    let Some(h) = H::new("t12") else { return };
    h.ok(&["user", "create", "alice"], None);
    h.configure("alice", "gh", "fake-gh-token-t12");
    const N: usize = 4;
    let names: Vec<String> = (1..=N).map(|i| i.to_string()).collect();
    let outs: Vec<Output> = std::thread::scope(|sc| {
        let hs: Vec<_> = names
            .iter()
            .map(|n| {
                let h = &h;
                sc.spawn(move || {
                    h.run_with(
                        &["--json", "exec", "alice", "gh", "--", "addfile", n],
                        None,
                        &[],
                        false,
                    )
                })
            })
            .collect();
        hs.into_iter().map(|t| t.join().unwrap()).collect()
    });
    for o in &outs {
        let v = envelope(o);
        assert_eq!(v["result"]["written_back"], true, "{v}");
    }
    let r = h.exec_json("alice", "gh", &["lsfiles"]);
    let ls = r["stdout"].as_str().unwrap();
    for n in &names {
        assert!(
            ls.lines().any(|l| l == format!("extra-{n}")),
            "extra-{n} lost: {ls}"
        );
    }
    assert_eq!(h.version("alice", "gh", "default"), Some(1 + N as u64));
}
