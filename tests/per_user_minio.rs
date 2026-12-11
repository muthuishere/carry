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
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const FAKE_GH: &str = r#"#!/bin/sh
# fake gh: reads only its own config dir, like the real one with GH_CONFIG_DIR set
here=$(dirname "$0")
hosts="$GH_CONFIG_DIR/hosts.yml"
tok=$(sed -n 's/^ *oauth_token: *//p' "$hosts" 2>/dev/null | head -n 1)
# the real gh rewrites state.yml on many runs; carry must not treat that as a change
date > "$GH_CONFIG_DIR/state.yml"
case "$1" in
auth)
  if [ "$2" = "login" ]; then
    # what a completed device-flow login leaves (gh's post-migration layout)
    printf 'github.com:\n    users:\n        carry:\n            oauth_token: fake-login-token\n    git_protocol: https\n    user: carry\n    oauth_token: fake-login-token\n' > "$hosts"
    echo "! First copy your one-time code: FAKE-CODE"; exit 0
  fi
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
slowrotate) sleep "$2"; exec "$0" rotate;;
idle)
  # like xbrowser: dies with the thread that spawned it (PR_SET_PDEATHSIG) where setpriv exists
  echo $$ > "$here/../idle.pid"
  if command -v setpriv >/dev/null 2>&1; then exec setpriv --pdeathsig KILL sleep "$2"; fi
  exec sleep "$2";;
fail) echo "failing on purpose" >&2; exit 7;;
crash) kill -9 $$;;
termok)
  # hangs, but on SIGTERM saves a refreshed token and exits 0 (inside the grace period)
  echo $$ > "$here/../hang.pid"
  trap 'printf "github.com:\n    oauth_token: fake-saved-on-term\n" > "$hosts"; exit 0' TERM
  while :; do sleep 1; done;;
ignoreterm)
  # hangs and ignores SIGTERM, having half-written its config: must be SIGKILLed, never written back
  echo $$ > "$here/../hang.pid"
  trap '' TERM
  printf "github.com:\n    oauth_token: fake-half-writ" > "$hosts"
  while :; do sleep 1; done;;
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
hang)
  echo $$ > "$here/../hang.pid"
  trap '' TERM
  printf 'fake-hung-token' > "$f"
  while :; do sleep 1; done;;
esac
echo "fake az: unknown command $*" >&2; exit 64
"#;

/// Fake login browser: emits contract v1 JSON lines, runs the login command it is given
/// after `--`. The mode is read from `xb.mode` next to it (the env is cleared). Where setpriv
/// exists it re-execs itself with a death signal, so it dies with the thread that spawned it.
const FAKE_XB: &str = r#"#!/bin/sh
here=$(dirname "$0")
if [ "$XB_PDEATH" != "1" ] && command -v setpriv >/dev/null 2>&1; then
  XB_PDEATH=1 exec setpriv --pdeathsig TERM "$0" "$@"
fi
mode=$(cat "$here/xb.mode" 2>/dev/null || echo ok)
printf '%s\n' "$@" > "$here/../xb.args"
[ "$1" = run ] || exit 2
while [ $# -gt 0 ] && [ "$1" != "--" ]; do shift; done; shift
n=0
ev() { n=$((n+1)); printf '{"v":1,"seq":%d,"ts":"2026-12-11T00:00:00.000Z","event":"%s"%s}\n' "$n" "$1" "$2"; }
case "$mode" in maxs)
  ev error ',"code":"max_sessions","message":"cap"'; ev closed ',"reason":"max_sessions","code":125,"signal":null'; exit 125;;
esac
# carry must ignore what it does not know, and pass nothing through
ev unknown_to_carry ',"data":"fake-login-token"'
echo "not json"
ev link ',"session":"s_fake","url":"https://login.example.test/s/s_fake?t=fake-link-1","expires_at":"2026-12-11T00:05:00Z","extra":"dropped"'
case "$mode" in
ok|slow)
  [ "$mode" = slow ] && sleep 4
  "$@" >/dev/null 2>&1; rc=$?
  if [ $rc -eq 0 ]; then ev done ',"code":0'; exit 0; fi
  ev closed ',"reason":"fake_child","code":'$rc',"signal":null'; exit $rc;;
error)
  ev error ',"code":"fake_failure","message":"fake"'; ev closed ',"reason":"error","code":125,"signal":null'; exit 125;;
closed)
  "$@" >/dev/null 2>&1   # credentials written, but the browser timed out: not stored
  ev closed ',"reason":"fake_timeout","code":124,"signal":null'; exit 124;;
ctl|ctlerr)
  # a login command that prints its URL instead of opening a browser: carry, as the controller,
  # must ask to open the allowed one only, then close stdin after the terminal line
  m='; send {\"cmd\":\"open\",\"url\":...} to open it"'
  ev warning ',"code":"other","message":"child printed https://github.com/other'"$m"
  ev warning ',"code":"url_from_output","message":"child printed https://evil.example.test/login/device'"$m"
  ev warning ',"code":"url_from_output","message":"child printed https://github.com.evil.example.test/login/device'"$m"
  ev warning ',"code":"url_from_output","message":"child printed https://github.com/login/device'"$m"
  IFS= read -r l; printf '%s\n' "$l" > "$here/../xb.stdin"
  ev user_code ',"code":"FAKE-1234","extra":"dropped"'
  ev user_code ',"code":"<b>FAKE</b>"'
  "$@" >/dev/null 2>&1; rc=$?
  if [ "$mode" = ctlerr ]; then
    ev error ',"code":"fake_failure","message":"fake"'; ev closed ',"reason":"error","code":125,"signal":null'; rc=125
  else
    ev done ',"code":0'
  fi
  cat >> "$here/../xb.stdin"; echo EOF >> "$here/../xb.stdin"
  exit $rc;;
lie)
  ev done ',"code":0'; exit 0;;
hang)
  "$@" >/dev/null 2>&1
  echo $$ > "$here/../xb.pid"
  while :; do sleep 1; done;;
esac
exit 2
"#;

/// Fake apl in its stateless mode: refuses to start without APL_STATELESS=1, an
/// APL_MASTER_KEY and absolute XDG dirs; keeps a rotating refresh token in
/// $XDG_DATA_HOME/apl/token. `netfail` saves a refreshed token then fails (exit 3);
/// `storefail` cannot save it (exit 7, the code carry must not write back).
const FAKE_APL: &str = r#"#!/bin/sh
here=$(dirname "$0")
if [ "$APL_STATELESS" != "1" ] || [ -z "$APL_MASTER_KEY" ]; then
  echo '{"ok":false,"error":{"code":"usage","message":"stateless mode needs APL_STATELESS=1 and APL_MASTER_KEY"}}'; exit 1
fi
case "$XDG_CONFIG_HOME" in /*) ;; *) echo '{"ok":false,"error":{"code":"usage"}}'; exit 1;; esac
case "$XDG_DATA_HOME" in /*) ;; *) echo '{"ok":false,"error":{"code":"usage"}}'; exit 1;; esac
tok="$XDG_DATA_HOME/apl/token"
refresh() {
  curl -fsS -X POST --data "refresh_token=$(cat "$tok")" "$(cat "$here/../oauth_url")/token"
}
case "$1" in
refresh)
  d=$2; [ -z "$d" ] && d=0.3
  sleep "$d"   # widen the race: without the lease two runs would present one token
  new=$(refresh) || { echo '{"ok":false,"error":{"code":"auth"}}'; exit 2; }
  printf '%s' "$new" > "$tok"; echo '{"ok":true}'; exit 0;;
netfail)
  # the token was refreshed and saved, then the API call failed on the network
  new=$(refresh) || exit 2
  printf '%s' "$new" > "$tok"; echo '{"ok":false,"error":{"code":"network"}}'; exit 3;;
storefail)
  # the token was refreshed but could not be saved: what is on disk is not trustworthy
  new=$(refresh) || exit 2
  printf 'partial-' > "$tok"; echo '{"ok":false,"error":{"code":"store"}}'; exit 7;;
show) cat "$tok"; exit 0;;
login) mkdir -p "$XDG_DATA_HOME/apl"; printf 'fake-apl-login-token' > "$tok"; exit 0;;
env)
  echo "stateless=$APL_STATELESS"; echo "config=$XDG_CONFIG_HOME"; echo "data=$XDG_DATA_HOME"
  [ -n "$APL_MASTER_KEY" ] && echo "master_key=set"; exit 0;;
esac
echo '{"ok":false,"error":{"code":"usage"}}'; exit 1
"#;

const FAKE_GCLOUD: &str = r#"#!/bin/sh
here=$(dirname "$0")
case "$1 $2" in
"auth revoke")
  echo "revoke $(cat "$CLOUDSDK_CONFIG/credentials.db")" >> "$here/../revoke.log"
  if [ -f "$here/../revoke-fails" ]; then echo "revoke failed" >&2; exit 1; fi
  exit 0;;
"auth print-access-token") echo "fake-access-token"; exit 0;;
"auth login")
  # like gcloud on Linux: no display variable means no browser, so it asks for a pasted code
  if [ -z "$DISPLAY$WAYLAND_DISPLAY$MIR_SOCKET" ]; then echo "Enter authorization code:" >&2; exit 1; fi
  printf 'fake-gcloud-login-credentials' > "$CLOUDSDK_CONFIG/credentials.db"; exit 0;;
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
        Self::new_in(name, s3()?)
    }
    /// The same, on a versioned bucket (CARRY_TEST_VERSIONED_BUCKET, created with
    /// versioning on); None when unset.
    fn versioned(name: &str) -> Option<H> {
        let mut s3 = s3()?;
        let Ok(b) = std::env::var("CARRY_TEST_VERSIONED_BUCKET") else {
            eprintln!("skipping: CARRY_TEST_VERSIONED_BUCKET not set");
            return None;
        };
        s3.bucket = b;
        Self::new_in(name, s3)
    }
    fn new_in(name: &str, s3: S3) -> Option<H> {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        write_exe(&bin.join("gh"), FAKE_GH);
        write_exe(&bin.join("az"), FAKE_AZ);
        write_exe(&bin.join("gcloud"), FAKE_GCLOUD);
        write_exe(&bin.join("apl"), FAKE_APL);
        write_exe(&bin.join("xbrowser"), FAKE_XB);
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
        let (mut c, home, root) = self.command(args, extra);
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
        self.after(&home, &root, check_exec_dir);
        o
    }

    /// The carry command with the clean env, plus its fresh HOME and CARRY_ROOT.
    fn command(&self, args: &[&str], extra: &[(&str, &str)]) -> (Command, PathBuf, PathBuf) {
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
        (c, home, root)
    }

    /// HOME and CARRY_ROOT must be empty after a run; the exec dir too, when asked.
    fn after(&self, home: &Path, root: &Path, check_exec_dir: bool) {
        for d in [home, root] {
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
    /// Every object version and delete marker under <prefix>/<sub>: (key, "Version" |
    /// "DeleteMarker"). Signed ListObjectVersions, since object_store has no such call.
    fn versions(&self, sub: &str) -> Vec<(String, String)> {
        let p = format!("{}/{}", self.prefix, sub.trim_start_matches('/'));
        let mut out = Vec::new();
        let xml = self.signed("GET", &format!("?versions=&prefix={}", urlenc(&p)));
        for tag in ["Version", "DeleteMarker"] {
            for item in xml.split(&format!("<{tag}>")).skip(1) {
                let key = item
                    .split("<Key>")
                    .nth(1)
                    .and_then(|r| r.split("</Key>").next());
                out.push((key.unwrap_or("").to_string(), tag.to_string()));
            }
        }
        out
    }
    /// Delete every version under the whole test prefix (cleanup on a versioned bucket).
    fn wipe_versions(&self) {
        let xml = self.signed(
            "GET",
            &format!("?versions=&prefix={}", urlenc(&format!("{}/", self.prefix))),
        );
        for tag in ["Version", "DeleteMarker"] {
            for item in xml.split(&format!("<{tag}>")).skip(1) {
                let f = |t: &str| {
                    item.split(&format!("<{t}>"))
                        .nth(1)
                        .and_then(|r| r.split(&format!("</{t}>")).next())
                        .unwrap_or("")
                        .to_string()
                };
                let key: String = f("Key")
                    .split('/')
                    .map(urlenc)
                    .collect::<Vec<_>>()
                    .join("/");
                self.signed(
                    "DELETE",
                    &format!("/{key}?versionId={}", urlenc(&f("VersionId"))),
                );
            }
        }
    }
    fn signed(&self, method: &str, path_query: &str) -> String {
        use object_store::aws::{AwsAuthorizer, AwsCredential};
        let url = format!("{}/{}{path_query}", self.s3.endpoint, self.s3.bucket);
        let cred = AwsCredential {
            key_id: self.s3.ak.clone(),
            secret_key: self.s3.sk.clone(),
            token: None,
        };
        block(async {
            let http = reqwest::Client::new();
            let mut req = http.request(method.parse().unwrap(), &url).build().unwrap();
            AwsAuthorizer::new(&cred, "s3", "us-east-1").authorize(&mut req, None);
            let r = http.execute(req).await.unwrap();
            assert!(r.status().is_success(), "{method} {url}: {}", r.status());
            r.text().await.unwrap()
        })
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

fn urlenc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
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
            "killed",
            "stderr",
            "stdout",
            "timed_out",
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

// ---------- 13 ----------

/// apl in its stateless mode: APL_STATELESS=1, absolute XDG dirs in the exec dir and
/// APL_MASTER_KEY reach it; configure refuses without the key; two overlapping execs on
/// one rotating account both refresh (the lease spans restore to write-back); exit 3
/// (network) is written back, exit 7 (store) is not.
#[test]
fn t13_apl_stateless_overlapping_execs_and_exit_codes() {
    let Some(h) = H::new("t13") else { return };
    let (url, prov) = start_provider("fake-rt-0");
    std::fs::write(h.path("oauth_url"), &url).unwrap();
    h.ok(&["user", "create", "alice"], None);
    assert_eq!(
        h.err(
            &["app", "configure", "alice", "apl", "--stdin"],
            Some(br#"{"files": {"xdg/data/apl/token": "fake-rt-0"}}"#),
            &[]
        ),
        (2, "usage".into())
    );
    assert_eq!(h.raw_keys("users/alice/apps"), Vec::<String>::new());
    h.configure(
        "alice",
        "apl",
        r#"{"env": {"APL_MASTER_KEY": "fake-apl-master-key"}, "files": {"xdg/data/apl/token": "fake-rt-0"}}"#,
    );
    let r = h.exec_json("alice", "apl", &["env"]);
    let out = r["stdout"].as_str().unwrap();
    assert_eq!(line(out, "stateless"), "1");
    assert_eq!(line(out, "master_key"), "set");
    for k in ["config", "data"] {
        let p = line(out, k);
        assert!(
            p.starts_with(h.exec_dir().to_str().unwrap()),
            "{k}={p} is not under the exec dir"
        );
    }
    assert_eq!(r["written_back"], false);
    // two overlapping execs on one rotating account
    let outs: Vec<Output> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..2)
            .map(|_| {
                sc.spawn(|| {
                    h.run_with(
                        &["--json", "exec", "alice", "apl", "--", "refresh", "0.8"],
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
        assert_eq!(v["result"]["exit_code"], 0, "a run used a stale token: {v}");
        assert_eq!(v["result"]["written_back"], true, "{v}");
    }
    let counts = || {
        let g = prov.lock().unwrap();
        (g.rotations, g.stale)
    };
    assert_eq!(counts(), (2, 0), "provider saw a reused refresh token");
    assert_eq!(h.version("alice", "apl", "default"), Some(3));
    // exit 3 (network): the refreshed token was saved; written back
    let r = h.exec_json("alice", "apl", &["netfail"]);
    assert_eq!(r["exit_code"], 3);
    assert_eq!(r["written_back"], true);
    assert_eq!(h.version("alice", "apl", "default"), Some(4));
    let r = h.exec_json("alice", "apl", &["refresh", "0"]);
    assert_eq!(
        r["exit_code"], 0,
        "the token saved by the exit-3 run is not the live one"
    );
    assert_eq!(h.version("alice", "apl", "default"), Some(5));
    // exit 7 (store): the refreshed token could not be saved; nothing written back
    let r = h.exec_json("alice", "apl", &["storefail"]);
    assert_eq!(r["exit_code"], 7);
    assert_eq!(r["written_back"], false);
    assert_eq!(r["version"], Value::Null);
    assert_eq!(h.version("alice", "apl", "default"), Some(5));
    let r = h.exec_json("alice", "apl", &["show"]);
    // the bucket keeps the last good token; the provider rotated past it in the failed
    // run (apl's own save failed), which is the documented token-loss case
    assert_eq!(r["stdout"].as_str().unwrap(), "fake-rt-4");
    assert_eq!(counts(), (5, 0));
    h.assert_no_local_copy("fake-apl-master-key");
}

// ---------- 14 ----------

/// rm racing a write-back. rm takes each account's lease before deleting. A non-rotating
/// exec writes back under the lease only after its tool ends; if the user or account was
/// deleted meanwhile it writes nothing. A rotating exec holds the lease from restore, so rm
/// waits for it. Either way nothing is left in the bucket afterwards.
#[test]
fn t14_rm_racing_a_write_back_leaves_nothing() {
    let Some(h) = H::new("t14") else { return };
    rm_races(&h, false);
}

/// The same races on a versioned bucket: no object version or delete marker is left
/// either, and the late writer's lease leaves no history behind.
#[test]
fn t18_rm_races_on_a_versioned_bucket_leave_no_version() {
    let Some(h) = H::versioned("t18") else { return };
    rm_races(&h, true);
    h.wipe_versions();
}

fn rm_races(h: &H, versioned: bool) {
    let (url, _prov) = start_provider("fake-rt-0");
    std::fs::write(h.path("oauth_url"), &url).unwrap();
    let no_versions = |sub: &str| {
        if versioned {
            assert_eq!(h.versions(sub), Vec::<(String, String)>::new(), "{sub}");
        }
    };
    let race = |user: &str, app: &str, tool: &[&str], rm: &[&str]| -> (Value, Value) {
        let mut ex = vec!["--json", "exec", user, app, "--"];
        ex.extend_from_slice(tool);
        let mut r = vec!["--json"];
        r.extend_from_slice(rm);
        std::thread::scope(|sc| {
            let t = sc.spawn(|| envelope(&h.run_with(&ex, None, &[], false)));
            std::thread::sleep(std::time::Duration::from_millis(700));
            let rm_out = envelope(&h.run_with(&r, None, &[], false));
            (t.join().unwrap(), rm_out)
        })
    };
    let none = Vec::<String>::new();
    // user rm vs a non-rotating exec: the late write-back finds the user gone
    h.ok(&["user", "create", "alice"], None);
    h.configure("alice", "gh", "fake-gh-token-t14a");
    let (ex, rm) = race(
        "alice",
        "gh",
        &["slowrotate", "2"],
        &["user", "rm", "alice"],
    );
    assert_eq!(rm["ok"], true, "{rm}");
    assert_eq!(ex["ok"], false, "{ex}");
    assert_eq!(ex["error"]["code"], "not_found", "{ex}");
    assert_eq!(h.raw_keys("users/alice"), none);
    no_versions("users/alice/");
    // user rm vs a rotating exec: rm waits for the exec's lease, then deletes everything
    h.ok(&["user", "create", "bob"], None);
    h.configure(
        "bob",
        "az",
        r#"{"files": {"az/msal_token_cache.json": "fake-rt-0"}}"#,
    );
    let (ex, rm) = race("bob", "az", &["refresh", "2"], &["user", "rm", "bob"]);
    assert_eq!(ex["result"]["written_back"], true, "{ex}");
    assert_eq!(rm["ok"], true, "{rm}");
    assert_eq!(h.raw_keys("users/bob"), none);
    no_versions("users/bob/");
    // app rm vs a non-rotating exec: the late write-back finds the account gone
    h.ok(&["user", "create", "carol"], None);
    h.configure("carol", "gh", "fake-gh-token-t14c");
    h.configure("carol", "gh@keep", "fake-gh-token-t14k");
    let (ex, rm) = race(
        "carol",
        "gh",
        &["slowrotate", "2"],
        &["app", "rm", "carol", "gh"],
    );
    assert_eq!(rm["ok"], true, "{rm}");
    assert_eq!(ex["error"]["code"], "not_found", "{ex}");
    assert_eq!(h.raw_keys("users/carol/apps/gh/default"), none);
    no_versions("users/carol/apps/gh/default/");
    assert!(!h.raw_keys("users/carol/apps/gh/keep").is_empty());
    assert!(std::fs::read_dir(h.exec_dir()).unwrap().next().is_none());
}

// ---------- 15 ----------

/// On a versioned bucket a plain delete only hides an object. user rm and app rm delete
/// every version and delete marker under the prefix.
#[test]
fn t15_rm_on_a_versioned_bucket_deletes_every_version() {
    let Some(h) = H::versioned("t15") else { return };
    h.ok(&["user", "create", "alice"], None);
    h.configure("alice", "gh", "fake-gh-token-t15");
    h.exec_json("alice", "gh", &["rotate"]);
    h.exec_json("alice", "gh", &["rotate"]);
    h.configure(
        "alice",
        "gcloud",
        r#"{"files": {"gcloud/credentials.db": "fake-gcloud-cred-t15"}}"#,
    );
    // prove the bucket keeps old versions: the HEAD was overwritten twice
    let heads = h
        .versions("users/alice/apps/gh/default/refs")
        .into_iter()
        .filter(|(k, t)| k.ends_with("/HEAD") && t == "Version")
        .count();
    assert!(
        heads >= 3,
        "bucket does not keep versions ({heads} HEAD versions)"
    );
    h.ok(&["app", "rm", "alice", "gcloud"], None);
    assert_eq!(h.versions("users/alice/apps/gcloud/"), vec![]);
    assert!(!h.versions("users/alice/apps/gh/").is_empty());
    h.ok(&["user", "rm", "alice"], None);
    assert_eq!(h.versions("users/alice/"), vec![]);
    h.wipe_versions();
    assert_eq!(h.versions(""), vec![]);
}

// ---------- 16 ----------

fn wait_for_pid(f: &Path) -> i32 {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        if let Some(p) = std::fs::read_to_string(f)
            .ok()
            .and_then(|s| s.trim().parse().ok())
        {
            return p;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the tool never started"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Running and not a zombie.
fn alive(pid: i32) -> bool {
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        let state = stat.rsplit(')').next().unwrap_or("").trim_start();
        return !state.starts_with('Z');
    }
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok()
        && !cfg!(target_os = "linux")
}

fn kill_and_reap(pid: i32) {
    let _ = nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid),
        nix::sys::signal::Signal::SIGKILL,
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while alive(pid) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// carry SIGKILLed mid-exec cannot wipe its exec dir, which still holds the restored
/// credential. The next carry finds the dir's owner lock free, wipes it at start, and
/// never writes it back.
#[test]
fn t16_killed_carry_leaves_a_dir_the_next_run_wipes() {
    let Some(h) = H::new("t16") else { return };
    h.ok(&["user", "create", "alice"], None);
    h.configure("alice", "gh", "fake-gh-token-t16");
    let pidf = h.path("idle.pid");
    let _ = std::fs::remove_file(&pidf);
    let (mut c, home, root) = h.command(&["exec", "alice", "gh", "--", "idle", "30"], &[]);
    let mut child = c
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let tool = wait_for_pid(&pidf);
    child.kill().unwrap(); // SIGKILL: no destructor runs
    child.wait().unwrap();
    kill_and_reap(tool); // the orphaned tool, where nothing killed it with carry
    h.after(&home, &root, false);
    let left: Vec<PathBuf> = std::fs::read_dir(h.exec_dir())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(contains(
        &std::fs::read(left[0].join("cfg/gh/hosts.yml")).unwrap(),
        b"fake-gh-token-t16"
    ));
    // the next run wipes it (run() asserts the exec dir is empty afterwards)
    let o = h.run(
        &["--json", "exec", "alice", "gh", "--", "whoami"],
        None,
        &[],
    );
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("wiped stale exec dir"),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(envelope(&o)["result"]["written_back"], false);
    assert_eq!(h.version("alice", "gh", "default"), Some(1));
}

// ---------- 17 ----------

/// A tool that dies with the thread that spawned it (PR_SET_PDEATHSIG, as xbrowser sets):
/// carry spawns and waits from one thread that lives for the whole run, so a long idle run
/// survives (past tokio's 10 s blocking-pool keep-alive), and killing carry ends the tool.
/// Linux only (setpriv sets the death signal for the fake tool).
#[test]
fn t17_pdeathsig_tool_survives_idle_run_and_dies_with_carry() {
    let Some(h) = H::new("t17") else { return };
    if !cfg!(target_os = "linux") || Command::new("setpriv").arg("--version").output().is_err() {
        eprintln!("skipping: needs Linux and setpriv");
        return;
    }
    h.ok(&["user", "create", "alice"], None);
    h.configure("alice", "gh", "fake-gh-token-t17");
    let t = std::time::Instant::now();
    let r = h.exec_json("alice", "gh", &["idle", "12"]);
    assert_eq!(r["exit_code"], 0, "the idle tool was killed: {r}");
    assert!(t.elapsed() >= std::time::Duration::from_secs(12));
    let pidf = h.path("idle.pid");
    let _ = std::fs::remove_file(&pidf);
    let (mut c, home, root) = h.command(&["exec", "alice", "gh", "--", "idle", "60"], &[]);
    let mut child = c
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let tool = wait_for_pid(&pidf);
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(alive(tool));
    child.kill().unwrap();
    child.wait().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while alive(tool) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let survived = alive(tool);
    kill_and_reap(tool);
    assert!(!survived, "the tool outlived carry");
    h.after(&home, &root, false);
}

// ---------- 19 ----------

/// The last JSON line on stdout (configure --login prints link lines before it).
fn last_envelope(o: &Output) -> Value {
    let s = String::from_utf8_lossy(&o.stdout);
    let last = s.trim().lines().last().unwrap_or("");
    serde_json::from_str(last).unwrap_or_else(|_| {
        panic!(
            "no JSON envelope on stdout: {s} / stderr: {}",
            String::from_utf8_lossy(&o.stderr)
        )
    })
}

/// Run carry with a wall-clock watchdog: a carry that never ends (a missing kill) fails the
/// test instead of hanging it. Kills the tool named by `pidf` too on the way out.
fn run_watched(h: &H, args: &[&str], limit: u64, pidf: &Path) -> Output {
    let (mut c, home, root) = h.command(args, &[]);
    let child = c
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id() as i32;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(std::time::Duration::from_secs(limit)) {
        Ok(o) => {
            h.after(&home, &root, true);
            o.unwrap()
        }
        Err(_) => {
            kill_and_reap(pid);
            if let Ok(t) = std::fs::read_to_string(pidf) {
                kill_and_reap(t.trim().parse().unwrap_or(0));
            }
            panic!("carry did not end within {limit}s: the run timeout did not stop the tool");
        }
    }
}

/// exec --run-timeout: SIGTERM at the deadline, SIGKILL 10 s later. A tool that exits in
/// the grace period is written back by the normal rules; one that had to be killed is not
/// (its dir is wiped) and its process group is gone. The lease of a rotating account is
/// released either way, so the next run and rm go straight through.
#[test]
fn t19_run_timeout_terms_then_kills_and_never_writes_back_a_killed_tool() {
    let Some(h) = H::new("t19") else { return };
    h.ok(&["user", "create", "alice"], None);
    h.configure("alice", "gh", "fake-gh-token-t19");
    let pidf = h.path("hang.pid");
    // 1. exits on SIGTERM, saving a token: written back, timed_out, not killed
    let t = std::time::Instant::now();
    let o = run_watched(
        &h,
        &[
            "--json",
            "exec",
            "--run-timeout",
            "2s",
            "alice",
            "gh",
            "--",
            "termok",
        ],
        30,
        &pidf,
    );
    let r = envelope(&o)["result"].clone();
    assert_eq!(r["timed_out"], true, "{r}");
    assert_eq!(r["killed"], false, "{r}");
    assert_eq!(r["exit_code"], 0, "{r}");
    assert_eq!(r["written_back"], true, "{r}");
    assert!(
        t.elapsed() < std::time::Duration::from_secs(10),
        "{:?}",
        t.elapsed()
    );
    let w = h.exec_json("alice", "gh", &["whoami"]);
    assert_eq!(
        line(w["stdout"].as_str().unwrap(), "token"),
        "fake-saved-on-term"
    );
    let v = h.version("alice", "gh", "default").unwrap();
    // 2. ignores SIGTERM, half-wrote its config: SIGKILLed after the grace, not written back
    let _ = std::fs::remove_file(&pidf);
    let t = std::time::Instant::now();
    let o = run_watched(
        &h,
        &[
            "--json",
            "exec",
            "--run-timeout",
            "2s",
            "alice",
            "gh",
            "--",
            "ignoreterm",
        ],
        40,
        &pidf,
    );
    let r = envelope(&o)["result"].clone();
    assert_eq!(r["timed_out"], true, "{r}");
    assert_eq!(r["killed"], true, "{r}");
    assert_eq!(r["written_back"], false, "{r}");
    assert!(
        t.elapsed() >= std::time::Duration::from_secs(12),
        "{:?}",
        t.elapsed()
    );
    let tool: i32 = std::fs::read_to_string(&pidf)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(!alive(tool), "the tool survived SIGKILL");
    assert_eq!(h.version("alice", "gh", "default"), Some(v));
    let w = h.exec_json("alice", "gh", &["whoami"]);
    assert_eq!(
        line(w["stdout"].as_str().unwrap(), "token"),
        "fake-saved-on-term"
    );
    // 3. without --json the exit code is 124, like timeout(1); the flag after the positionals
    let o = run_watched(
        &h,
        &["exec", "alice", "gh", "--run-timeout", "1s", "--", "termok"],
        30,
        &pidf,
    );
    assert_eq!(o.status.code(), Some(124));
    // 4. a rotating account: the lease is released after a kill
    h.configure(
        "alice",
        "az",
        r#"{"files": {"az/msal_token_cache.json": "fake-rt-t19"}}"#,
    );
    let _ = std::fs::remove_file(&pidf);
    let o = run_watched(
        &h,
        &[
            "--json",
            "exec",
            "--run-timeout",
            "1s",
            "alice",
            "az",
            "--",
            "hang",
        ],
        40,
        &pidf,
    );
    assert_eq!(envelope(&o)["result"]["killed"], true);
    let t = std::time::Instant::now();
    let r = h.ok(
        &["--timeout", "3", "exec", "alice", "az", "--", "show"],
        None,
    );
    assert_eq!(r["stdout"], "fake-rt-t19", "{r}");
    assert!(
        t.elapsed() < std::time::Duration::from_secs(3),
        "waited for a lease"
    );
    h.ok(
        &["--timeout", "3", "app", "rm", "alice", "az", "--force"],
        None,
    );
}

// ---------- 20 ----------

fn xb_mode(h: &H, mode: &str) {
    std::fs::write(h.path("bin/xb.mode"), mode).unwrap();
}

/// The bucket keys of one account (state, blobs, lease).
fn account_keys(h: &H, user: &str, app: &str, account: &str) -> Vec<String> {
    h.raw_keys("")
        .into_iter()
        .filter(|k| k.contains(&format!("users/{user}/apps/{app}/{account}/")))
        .collect()
}

/// configure --login: the login browser runs the catalog's login command with --json,
/// --allow-domains and --max-sessions. carry prints each link as a JSON line (only the
/// fields it knows; nothing else the browser printed), then the envelope, and stores what
/// the login wrote. On Linux the browser dies with the thread that spawned it, so a slow
/// login passing also checks that carry's spawning thread lives for the whole run.
#[test]
fn t20_login_streams_links_and_stores_the_account() {
    let Some(h) = H::new("t20") else { return };
    h.ok(&["user", "create", "alice"], None);
    xb_mode(&h, "ok");
    let o = h.run(
        &["--json", "app", "configure", "alice", "gh@work", "--login"],
        None,
        &[],
    );
    let out = String::from_utf8_lossy(&o.stdout).to_string();
    assert!(
        o.status.success(),
        "{out} / {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let lines: Vec<Value> = out
        .trim()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2, "{out}");
    assert_eq!(
        lines[0],
        json!({"event": "link", "url": "https://login.example.test/s/s_fake?t=fake-link-1",
               "expires_at": "2026-12-11T00:05:00Z", "session": "s_fake"})
    );
    assert_eq!(lines[1]["ok"], true);
    assert_eq!(lines[1]["result"]["version"], 1);
    assert!(!contains(&o.stdout, b"fake-login-token") && !contains(&o.stderr, b"fake-login-token"));
    let args = std::fs::read_to_string(h.path("xb.args")).unwrap();
    let args: Vec<&str> = args.lines().collect();
    assert_eq!(
        args[..8],
        [
            "run",
            "--json",
            "--allow-domains",
            "github.com,*.github.com,*.githubassets.com,*.githubusercontent.com",
            "--max-sessions",
            "4",
            "--",
            "gh"
        ]
    );
    assert!(args.contains(&"--insecure-storage"), "{args:?}");
    let w = h.exec_json("alice", "gh@work", &["whoami"]);
    assert_eq!(
        line(w["stdout"].as_str().unwrap(), "token"),
        "fake-login-token"
    );
    // the helper t21/t22 rely on does see a stored account
    assert!(!account_keys(&h, "alice", "gh", "work").is_empty());
    // gcloud: the login env reaches the login command (through env), so it takes the redirect
    // flow instead of asking for a pasted code
    let r = last_envelope(&h.run(
        &["--json", "app", "configure", "alice", "gcloud", "--login"],
        None,
        &[],
    ));
    assert_eq!(r["ok"], true, "{r}");
    let args = std::fs::read_to_string(h.path("xb.args")).unwrap();
    assert!(
        args.contains("--\nenv\nMIR_SOCKET=carry-login\ngcloud\nauth\nlogin\n"),
        "{args}"
    );
    assert!(!account_keys(&h, "alice", "gcloud", "default").is_empty());
    // apl: a first login without its master key stored is refused before anything runs
    let (code, ecode) = h.err(&["app", "configure", "alice", "apl", "--login"], None, &[]);
    assert_eq!((code, ecode.as_str()), (2, "usage"));
    // ... stored first (env only), the login then runs with it and keeps it
    h.configure(
        "alice",
        "apl",
        r#"{"env": {"APL_MASTER_KEY": "fake-apl-master-key"}}"#,
    );
    let r = last_envelope(&h.run(
        &["--json", "app", "configure", "alice", "apl", "--login"],
        None,
        &[],
    ));
    assert_eq!(r["result"]["version"], 2, "{r}");
    let r = h.exec_json("alice", "apl", &["show"]);
    assert_eq!(r["stdout"], "fake-apl-login-token", "{r}");
    // no browser login for an app without login domains
    let (code, ecode) = h.err(
        &["app", "configure", "alice", "kubectl", "--login"],
        None,
        &[],
    );
    assert_eq!((code, ecode.as_str()), (2, "usage"));
    if cfg!(target_os = "linux") && Command::new("setpriv").arg("--version").output().is_ok() {
        xb_mode(&h, "slow");
        let r = last_envelope(&h.run(
            &["--json", "app", "configure", "alice", "gh@slow", "--login"],
            None,
            &[],
        ));
        assert_eq!(
            r["ok"], true,
            "the login browser died before the login ended: {r}"
        );
    }
}

// ---------- 21 ----------

/// An error, a closed browser (even one whose command wrote credentials), a "done" with
/// nothing written and a full session cap all store nothing and leave nothing behind.
#[test]
fn t21_login_error_closed_or_empty_stores_nothing() {
    let Some(h) = H::new("t21") else { return };
    h.ok(&["user", "create", "alice"], None);
    for (mode, exit, code) in [
        ("error", 4, "refused"),
        ("closed", 4, "refused"),
        ("lie", 4, "invalid"),
        ("maxs", 5, "conflict"),
    ] {
        xb_mode(&h, mode);
        let o = h.run(
            &["--json", "app", "configure", "alice", "gh", "--login"],
            None,
            &[],
        );
        let v = last_envelope(&o);
        assert_eq!(v["ok"], false, "{mode}: {v}");
        assert_eq!(
            (o.status.code(), v["error"]["code"].as_str()),
            (Some(exit), Some(code)),
            "{mode}: {v}"
        );
        assert!(!contains(&o.stdout, b"fake-login-token"), "{mode}");
        assert!(
            account_keys(&h, "alice", "gh", "default").is_empty(),
            "{mode}: stored something"
        );
        assert_eq!(
            h.ok(&["app", "ls", "alice"], None)["apps"],
            json!([]),
            "{mode}"
        );
    }
    // a login past its run timeout (flags after the positionals): the browser goes, nothing stays
    xb_mode(&h, "hang");
    let pidf = h.path("xb.pid");
    let _ = std::fs::remove_file(&pidf);
    let t = std::time::Instant::now();
    let o = h.run(
        &[
            "--json",
            "app",
            "configure",
            "alice",
            "gh",
            "--login",
            "--run-timeout",
            "2s",
        ],
        None,
        &[],
    );
    let v = last_envelope(&o);
    assert_eq!(v["error"]["code"], "refused", "{v}");
    assert!(
        v["error"]["message"].as_str().unwrap().contains("timeout"),
        "{v}"
    );
    assert!(
        t.elapsed() < std::time::Duration::from_secs(14),
        "{:?}",
        t.elapsed()
    );
    let xb: i32 = std::fs::read_to_string(&pidf)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(!alive(xb), "the login browser outlived the run timeout");
    assert!(account_keys(&h, "alice", "gh", "default").is_empty());
}

// ---------- 22 ----------

/// carry SIGKILLed mid-login: the browser goes with it (Linux: the death signal), nothing
/// reaches the bucket, and the next carry wipes the dir the login left.
#[test]
fn t22_killed_carry_mid_login_leaves_nothing() {
    let Some(h) = H::new("t22") else { return };
    h.ok(&["user", "create", "alice"], None);
    xb_mode(&h, "hang");
    let pidf = h.path("xb.pid");
    let (mut c, home, root) = h.command(
        &["--json", "app", "configure", "alice", "az", "--login"],
        &[],
    );
    let mut child = c
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let xb = wait_for_pid(&pidf);
    child.kill().unwrap();
    child.wait().unwrap();
    if cfg!(target_os = "linux") && Command::new("setpriv").arg("--version").output().is_ok() {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while alive(xb) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let survived = alive(xb);
        kill_and_reap(xb);
        assert!(!survived, "the login browser outlived carry");
    } else {
        kill_and_reap(xb);
    }
    h.after(&home, &root, false);
    assert!(account_keys(&h, "alice", "az", "default").is_empty());
    let left = std::fs::read_dir(h.exec_dir()).unwrap().flatten().count();
    assert_eq!(left, 1);
    let o = h.run(&["--json", "app", "ls", "alice"], None, &[]);
    assert!(String::from_utf8_lossy(&o.stderr).contains("wiped stale exec dir"));
    assert_eq!(envelope(&o)["result"]["apps"], json!([]));
}

// ---------- 23 ----------

/// Escrow recipients: keygen writes the private key to a file only; add/ls; users created
/// after the add are sealed to it; the escrow key alone opens them read-only, not users
/// created before; a recipient planted in the config without the repo key is refused.
#[test]
fn t23_escrow_recipient_opens_users_alone_and_read_only() {
    let Some(h) = H::new("t23") else { return };
    h.ok(&["user", "create", "bob"], None);
    let keyf = h.path("escrow.key");
    let g = h.ok(
        &["repo", "escrow", "keygen", "--out", keyf.to_str().unwrap()],
        None,
    );
    let sk = std::fs::read_to_string(&keyf).unwrap();
    assert!(
        !g.to_string().contains(sk.trim()),
        "keygen printed the private key"
    );
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&keyf).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let pk = g["public_key"].as_str().unwrap().to_string();
    assert_eq!(h.ok(&["repo", "escrow", "add", &pk], None)["added"], true);
    assert_eq!(h.ok(&["repo", "escrow", "add", &pk], None)["added"], false);
    let ls = h.ok(&["repo", "escrow", "ls"], None);
    assert_eq!(ls["recipients"].as_array().unwrap().len(), 1);
    assert_eq!(ls["recipients"][0]["key_id"], g["key_id"]);
    h.ok(&["user", "create", "alice"], None);
    h.configure("alice", "gh", "fake-gh-token-t23");
    let esc = [
        ("CARRY_KEY", ""),
        ("CARRY_ESCROW_KEY_FILE", keyf.to_str().unwrap()),
    ];
    let r = h.ok_env(&["app", "ls", "alice"], None, &esc);
    assert_eq!(r["apps"][0]["app"], "gh", "{r}");
    // bob predates the recipient: no seal, no escrow
    assert_eq!(h.err(&["app", "ls", "bob"], None, &esc).1, "bad_key");
    // escrow alone is read-only
    let (code, ecode) = h.err(&["exec", "alice", "gh", "--", "whoami"], None, &esc);
    assert_eq!((code, ecode.as_str()), (4, "refused"));
    // a recipient planted without the repo key: user create refuses to seal to it
    let cfg = h.raw_get("config");
    let mut v: Value = serde_json::from_slice(&cfg).unwrap();
    let mut planted = v["escrow"][0].clone();
    planted["key_id"] = json!("0000000000000000");
    v["escrow"].as_array_mut().unwrap().push(planted);
    h.raw_put("config", serde_json::to_vec(&v).unwrap());
    assert_eq!(h.err(&["user", "create", "carol"], None, &[]).1, "invalid");
    h.raw_put("config", cfg);
    h.ok(&["user", "create", "carol"], None);
}

/// carry as the browser's controller: a login command that prints its URL (instead of opening
/// a browser) gets that URL opened, but only for a login-domain host; the one-time code is
/// passed on; stdin is closed after the terminal line; an error stores nothing.
#[test]
fn t24_login_controller_opens_only_login_domains() {
    let Some(h) = H::new("t24") else { return };
    h.ok(&["user", "create", "alice"], None);
    let stdin_log = h.path("xb.stdin");
    for (mode, spec, acct) in [("ctl", "gh", "default"), ("ctlerr", "gh@err", "err")] {
        xb_mode(&h, mode);
        let _ = std::fs::remove_file(&stdin_log);
        let o = h.run(
            &[
                "--json",
                "app",
                "configure",
                "alice",
                spec,
                "--login",
                "--run-timeout",
                "20s",
            ],
            None,
            &[],
        );
        let v = last_envelope(&o);
        // exactly one command was sent, for the allowed host, then the pipe was closed
        let sent = std::fs::read_to_string(&stdin_log).unwrap();
        let lines: Vec<&str> = sent.lines().collect();
        assert_eq!(
            lines.last(),
            Some(&"EOF"),
            "{mode}: stdin not closed: {sent}"
        );
        let cmds: Vec<Value> = lines[..lines.len() - 1]
            .iter()
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            cmds,
            vec![json!({"cmd": "open", "url": "https://github.com/login/device"})],
            "{mode}"
        );
        let out = String::from_utf8_lossy(&o.stdout);
        let codes: Vec<Value> = out
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|l| l["event"] == "user_code")
            .collect();
        assert_eq!(
            codes,
            vec![json!({"event": "user_code", "code": "FAKE-1234"})],
            "{mode}: {out}"
        );
        if mode == "ctl" {
            assert_eq!(v["ok"], true, "{v}");
            assert!(!account_keys(&h, "alice", "gh", acct).is_empty());
        } else {
            assert_eq!(v["error"]["code"], "refused", "{v}");
            assert!(
                account_keys(&h, "alice", "gh", acct).is_empty(),
                "an error stored something"
            );
        }
    }
}

/// Where the login link points comes from carry's env: none set is a loopback link (no flags);
/// a public URL or an exposer (not both) and a listen address reach the browser before `--`.
#[test]
fn t25_login_exposure_flags() {
    let Some(h) = H::new("t25") else { return };
    h.ok(&["user", "create", "alice"], None);
    xb_mode(&h, "ok");
    let login = ["--json", "app", "configure", "alice", "gh", "--login"];
    let args = |extra: &[(&str, &str)]| {
        let o = h.run(&login, None, extra);
        assert_eq!(last_envelope(&o)["ok"], true, "{extra:?}");
        let a = std::fs::read_to_string(h.path("xb.args")).unwrap();
        a.split("\n--\n").next().unwrap().to_string()
    };
    let a = args(&[]);
    for f in ["--public-url", "--expose", "--listen"] {
        assert!(!a.contains(f), "{a}");
    }
    let a = args(&[
        ("CARRY_LOGIN_PUBLIC_URL", "https://login.example.test"),
        ("CARRY_LOGIN_LISTEN", "127.0.0.1:8790"),
    ]);
    assert!(
        a.contains("\n--public-url\nhttps://login.example.test"),
        "{a}"
    );
    assert!(a.contains("\n--listen\n127.0.0.1:8790"), "{a}");
    let a = args(&[("CARRY_LOGIN_EXPOSE", "cloudflare")]);
    assert!(a.contains("\n--expose\ncloudflare"), "{a}");
    // --allow-domain extends the list for this login only
    let o = h.run(
        &[
            "--json",
            "app",
            "configure",
            "alice",
            "gh",
            "--login",
            "--allow-domain",
            "sso.example.com",
            "--allow-domain",
            "idp.example.org",
        ],
        None,
        &[],
    );
    assert_eq!(last_envelope(&o)["ok"], true);
    let a = std::fs::read_to_string(h.path("xb.args")).unwrap();
    assert!(
        a.contains("\n--allow-domains\ngithub.com,*.github.com,*.githubassets.com,*.githubusercontent.com,sso.example.com,idp.example.org\n"),
        "{a}"
    );
    args(&[]);
    let a = std::fs::read_to_string(h.path("xb.args")).unwrap();
    assert!(!a.contains("example"), "an extra domain was kept: {a}");
    for bad in [
        "*.example.com",
        "https://sso.example.com",
        "10.0.0.1",
        "sso.example.com:443",
    ] {
        let _ = std::fs::remove_file(h.path("xb.args"));
        let (code, ecode) = h.err(
            &[
                "app",
                "configure",
                "alice",
                "gh",
                "--login",
                "--allow-domain",
                bad,
            ],
            None,
            &[],
        );
        assert_eq!((code, ecode.as_str()), (2, "usage"), "{bad}");
        assert!(!h.path("xb.args").exists(), "{bad}: the browser ran");
    }
    // without --login they are a usage error, and nothing is stored
    for extra in [
        ["--allow-domain", "sso.example.com"],
        ["--run-timeout", "5s"],
    ] {
        let mut a = vec!["app", "configure", "alice", "gh", "--stdin"];
        a.extend(extra);
        let (code, ecode) = h.err(&a, Some(b"x"), &[]);
        assert_eq!((code, ecode.as_str()), (2, "usage"), "{extra:?}");
    }
    for bad in [
        vec![
            ("CARRY_LOGIN_PUBLIC_URL", "https://login.example.test"),
            ("CARRY_LOGIN_EXPOSE", "cloudflare"),
        ],
        vec![("CARRY_LOGIN_PUBLIC_URL", "ftp://login.example.test")],
        vec![("CARRY_LOGIN_PUBLIC_URL", "https://login.example.test/?t=1")],
        vec![("CARRY_LOGIN_EXPOSE", "Cloud flare")],
        vec![("CARRY_LOGIN_LISTEN", "localhost")],
    ] {
        let _ = std::fs::remove_file(h.path("xb.args"));
        let (code, ecode) = h.err(&login[1..], None, &bad);
        assert_eq!((code, ecode.as_str()), (2, "usage"), "{bad:?}");
        assert!(!h.path("xb.args").exists(), "{bad:?}: the browser ran");
    }
}
