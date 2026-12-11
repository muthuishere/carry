//! clap definitions, dispatch, JSON envelope and exit codes. See docs/cli-contract.md.
#![allow(dead_code)]

use crate::error::{CarryError, Result};
use crate::settings::{self, Settings};
use anyhow::anyhow;
use base64::Engine;
use clap::{Args, Parser, Subcommand};
use serde_json::{json, Value};
use std::io::{Read, Write};

#[derive(Debug, Parser)]
#[command(
    name = "carry",
    version,
    about = "Your container's tools and config, from any S3 bucket"
)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalArgs,
    #[command(subcommand)]
    pub cmd: Command,
}

#[derive(Debug, Clone, Args, Default)]
pub struct GlobalArgs {
    /// Named profile from the config file
    #[arg(long, global = true)]
    pub profile: Option<String>,
    /// Repository URL, e.g. s3://bucket/prefix
    #[arg(long, global = true)]
    pub repo: Option<String>,
    /// S3 endpoint URL
    #[arg(long, global = true)]
    pub endpoint: Option<String>,
    /// S3 region
    #[arg(long, global = true)]
    pub region: Option<String>,
    /// Emit one JSON envelope on stdout
    #[arg(long, global = true)]
    pub json: bool,
    /// Store timeout in seconds (default 30)
    #[arg(long, global = true)]
    pub timeout: Option<u64>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create the repository (idempotent)
    Init,
    /// Check store reachability and capabilities
    Doctor,
    /// Upload a file (or `-` for stdin) to <state:path>
    Put {
        target: String,
        source: String,
        /// Octal permission bits, e.g. 0755 (default: source file mode, or 0644 for stdin)
        #[arg(long)]
        mode: Option<String>,
    },
    /// Download <state:path> to stdout or a file
    Get {
        target: String,
        dest: Option<String>,
    },
    /// List <state>[:<dir>]
    Ls { target: String },
    /// Remove <state:path>
    Rm { target: String },
    /// Move <state:from> to <to>
    Mv { from: String, to: String },
    /// Show version history of a state
    Log {
        state: String,
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Compare two versions of a state
    Diff { state: String, v1: u64, v2: u64 },
    /// Make an old version current again
    Rollback { state: String, version: u64 },
    /// Manage a state's environment
    #[command(subcommand)]
    Env(EnvCmd),
    /// List states
    States,
    /// Local restore status
    Status,
    /// Restore, then run and supervise a command
    Run {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        cmd: Vec<String>,
    },
    /// Manage the shared tool store
    #[command(subcommand)]
    Tool(ToolCmd),
    /// Manage named profiles
    #[command(subcommand)]
    Profile(ProfileCmd),
    /// Per-user state: create, list, delete users (the caller names the user)
    #[command(subcommand)]
    User(UserCmd),
    /// A user's apps: list, configure, health status, remove
    #[command(subcommand)]
    App(AppCmd),
    /// Repository settings: escrow recipients
    #[command(subcommand)]
    Repo(RepoCmd),
    /// Run an app's tool as a user: restore its config to a private dir, run, write back if changed, wipe
    Exec {
        user: String,
        /// app[@account], e.g. gh@work (account defaults to "default")
        app: String,
        /// Stop the tool after this long (90s, 30m, 2h): SIGTERM, then SIGKILL 10s later.
        /// Default: the catalog's value for the app, else 30m.
        #[arg(long, value_parser = parse_run_timeout)]
        run_timeout: Option<std::time::Duration>,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

fn parse_run_timeout(s: &str) -> std::result::Result<std::time::Duration, String> {
    crate::users::parse_duration(s).map_err(|e| e.to_string())
}

#[derive(Debug, Subcommand)]
pub enum UserCmd {
    Create { id: String },
    Ls,
    Rm { id: String },
}

#[derive(Debug, Subcommand)]
pub enum RepoCmd {
    /// Escrow recipients: X25519 public keys every new user key is sealed to
    #[command(subcommand)]
    Escrow(EscrowCmd),
}

#[derive(Debug, Subcommand)]
pub enum EscrowCmd {
    /// Make an escrow key pair: the private key goes to --out (mode 0600), the public key is printed
    Keygen {
        #[arg(long)]
        out: std::path::PathBuf,
    },
    /// Add a recipient (base64 X25519 public key); users created afterwards are sealed to it
    Add { public_key: String },
    /// List the recipients
    Ls,
}

#[derive(Debug, Subcommand)]
pub enum AppCmd {
    /// Configured app accounts of a user, plus the catalog
    Ls { user: String },
    /// Store credentials for app[@account]
    Configure {
        user: String,
        app: String,
        /// Read credentials from stdin (a token, or JSON); never echoed
        #[arg(long, conflicts_with = "login")]
        stdin: bool,
        /// Log in through the login browser: each link is printed on stdout as a JSON line
        #[arg(long)]
        login: bool,
        /// Give up on the login after this long (default: the catalog's run timeout, else 30m)
        #[arg(long, value_parser = parse_run_timeout, requires = "login")]
        run_timeout: Option<std::time::Duration>,
        /// Also allow this host for this login only (repeatable), e.g. a company sign-in server
        #[arg(long = "allow-domain", value_name = "HOST", requires = "login")]
        allow_domain: Vec<String>,
    },
    /// Live health check: ready | needs_login | expired
    Status { user: String, app: Option<String> },
    /// Revoke where the app supports it, then delete the account and its history
    Rm {
        user: String,
        app: String,
        /// Delete even if the revoke fails
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum EnvCmd {
    Set {
        state: String,
        #[arg(required = true)]
        pairs: Vec<String>,
    },
    Unset {
        state: String,
        #[arg(required = true)]
        keys: Vec<String>,
    },
    Import {
        state: String,
        file: String,
    },
    Get {
        state: String,
        key: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum ToolCmd {
    Publish {
        /// name@version
        spec: String,
        #[arg(long, conflicts_with = "url", required_unless_present = "url")]
        file: Option<String>,
        #[arg(long)]
        url: Option<String>,
        #[arg(long, requires = "url")]
        sha256: Option<String>,
        /// os/arch, e.g. linux/amd64
        #[arg(long)]
        platform: String,
    },
    Promote {
        spec: String,
        #[arg(long)]
        channel: String,
    },
    Yank {
        spec: String,
    },
    Ls {
        name: Option<String>,
    },
    Add {
        state: String,
        /// name[@version]
        spec: String,
        #[arg(long)]
        channel: Option<String>,
        #[arg(long)]
        prefetch: bool,
        #[arg(long)]
        required: bool,
    },
    Rm {
        state: String,
        name: String,
    },
    Keygen {
        /// Where to write the private key (default ~/.config/carry/tool-signing.key)
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum ProfileCmd {
    List,
    Use { name: String },
    Current,
}

impl Command {
    fn name(&self) -> &'static str {
        match self {
            Command::Init => "init",
            Command::Doctor => "doctor",
            Command::Put { .. } => "put",
            Command::Get { .. } => "get",
            Command::Ls { .. } => "ls",
            Command::Rm { .. } => "rm",
            Command::Mv { .. } => "mv",
            Command::Log { .. } => "log",
            Command::Diff { .. } => "diff",
            Command::Rollback { .. } => "rollback",
            Command::Env(_) => "env",
            Command::States => "states",
            Command::Status => "status",
            Command::Run { .. } => "run",
            Command::Tool(_) => "tool",
            Command::Profile(_) => "profile",
            Command::User(_) => "user",
            Command::App(_) => "app",
            Command::Repo(_) => "repo",
            Command::Exec { .. } => "exec",
        }
    }

    /// Commands that mutate the store; refused under a readonly profile.
    fn is_write(&self) -> bool {
        match self {
            Command::Init
            | Command::Put { .. }
            | Command::Rm { .. }
            | Command::Mv { .. }
            | Command::Rollback { .. } => true,
            Command::Env(e) => !matches!(e, EnvCmd::Get { .. }),
            Command::Tool(t) => !matches!(t, ToolCmd::Ls { .. } | ToolCmd::Keygen { .. }),
            Command::User(u) => !matches!(u, UserCmd::Ls),
            // status and exec write back credentials a tool refreshed
            Command::App(a) => !matches!(a, AppCmd::Ls { .. }),
            Command::Exec { .. } => true,
            Command::Repo(RepoCmd::Escrow(e)) => matches!(e, EscrowCmd::Add { .. }),
            _ => false,
        }
    }
}

// ---------- path parsing ----------

/// Parse `<state>:<absolute path>`.
pub fn parse_state_path(s: &str) -> Result<(String, String)> {
    let (state, path) = s
        .split_once(':')
        .ok_or_else(|| CarryError::Usage(format!("expected <state>:<path>, got '{s}'")))?;
    if state.is_empty() {
        return Err(CarryError::Usage(format!("empty state name in '{s}'")));
    }
    if !path.starts_with('/') {
        return Err(CarryError::Usage(format!("path must be absolute in '{s}'")));
    }
    Ok((state.to_string(), path.to_string()))
}

/// Parse `<state>[:<dir>]`.
fn parse_state_dir(s: &str) -> Result<(String, Option<String>)> {
    match s.split_once(':') {
        Some(_) => parse_state_path(s).map(|(a, b)| (a, Some(b))),
        None if s.is_empty() => Err(CarryError::Usage("empty state name".into())),
        None => Ok((s.to_string(), None)),
    }
}

/// Parse `name@version` (version required) or `name[@version]` when `optional`.
fn parse_spec(s: &str, optional: bool) -> Result<(String, Option<String>)> {
    match s.split_once('@') {
        Some((n, v)) if !n.is_empty() && !v.is_empty() => Ok((n.into(), Some(v.into()))),
        None if optional && !s.is_empty() => Ok((s.into(), None)),
        _ => Err(CarryError::Usage(format!(
            "expected name@version, got '{s}'"
        ))),
    }
}

// ---------- output ----------

fn emit_ok(json_mode: bool, result: &Value) {
    let mut out = std::io::stdout().lock();
    if json_mode {
        let _ = writeln!(out, "{}", json!({"ok": true, "result": result}));
    } else {
        let _ = write!(out, "{}", render_human(result));
    }
}

fn emit_err(json_mode: bool, e: &CarryError) {
    if json_mode {
        let v = json!({"ok": false, "error": {"code": e.code(), "message": e.to_string()}});
        println!("{v}");
    } else {
        eprintln!("carry: {e}");
    }
}

fn scalar(v: &Value) -> String {
    match v {
        Value::Null => "-".into(),
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(scalar).collect::<Vec<_>>().join(","),
        other => other.to_string(),
    }
}

/// Concise human rendering: scalars as `key: value`, arrays of objects as aligned tables.
fn render_human(v: &Value) -> String {
    let mut s = String::new();
    let Value::Object(map) = v else {
        return format!("{}\n", scalar(v));
    };
    for (k, val) in map {
        match val {
            Value::Array(rows) if rows.iter().all(|r| r.is_object()) && !rows.is_empty() => {
                let cols: Vec<String> = rows[0].as_object().unwrap().keys().cloned().collect();
                let cells: Vec<Vec<String>> = rows
                    .iter()
                    .map(|r| cols.iter().map(|c| scalar(&r[c.as_str()])).collect())
                    .collect();
                let widths: Vec<usize> = cols
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        cells
                            .iter()
                            .map(|r| r[i].len())
                            .max()
                            .unwrap_or(0)
                            .max(c.len())
                    })
                    .collect();
                s.push_str(&format!("{k}:\n"));
                let line = |r: &[String]| {
                    r.iter()
                        .zip(&widths)
                        .map(|(c, w)| format!("{c:<w$}"))
                        .collect::<Vec<_>>()
                        .join("  ")
                        .trim_end()
                        .to_string()
                };
                let hdr: Vec<String> = cols.iter().map(|c| c.to_uppercase()).collect();
                s.push_str(&format!("  {}\n", line(&hdr)));
                for r in &cells {
                    s.push_str(&format!("  {}\n", line(r)));
                }
            }
            Value::Object(inner) => {
                s.push_str(&format!("{k}:\n"));
                for (ik, iv) in inner {
                    s.push_str(&format!("  {ik}: {}\n", scalar(iv)));
                }
            }
            other => s.push_str(&format!("{k}: {}\n", scalar(other))),
        }
    }
    s
}

// ---------- entry ----------

pub fn main() -> i32 {
    let argv: Vec<String> = std::env::args().collect();
    let json_hint = argv
        .iter()
        .take_while(|a| *a != "--")
        .any(|a| a == "--json");
    let cli = match Cli::try_parse_from(&argv) {
        Ok(c) => c,
        Err(e) => {
            use clap::error::ErrorKind;
            if matches!(e.kind(), ErrorKind::DisplayHelp | ErrorKind::DisplayVersion) {
                let _ = e.print();
                return 0;
            }
            if json_hint {
                let msg = e.kind().to_string();
                emit_err(
                    true,
                    &CarryError::Usage(format!("{msg}: {}", first_line(&e.to_string()))),
                );
            } else {
                let _ = e.print();
            }
            return 2;
        }
    };
    let json_mode = cli.global.json;

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            emit_err(
                json_mode,
                &CarryError::Internal(anyhow!("tokio runtime: {e}")),
            );
            return 1;
        }
    };
    rt.block_on(async move {
        match dispatch(cli).await {
            Ok(Outcome::Json(v)) => {
                emit_ok(json_mode, &v);
                0
            }
            Ok(Outcome::Done) => 0,
            Ok(Outcome::Exit(code)) => code,
            Err(e) => {
                emit_err(json_mode, &e);
                e.exit_code()
            }
        }
    })
}

fn first_line(s: &str) -> String {
    s.lines()
        .next()
        .unwrap_or("")
        .trim_start_matches("error: ")
        .to_string()
}

enum Outcome {
    Json(Value),
    /// Output already written (raw `get`).
    Done,
    /// Exit with a child's code (`run`).
    Exit(i32),
}

async fn dispatch(cli: Cli) -> Result<Outcome> {
    let g = cli.global;
    // Profile management works without a resolvable store config.
    if let Command::Profile(p) = &cli.cmd {
        return Ok(Outcome::Json(match p {
            ProfileCmd::List => {
                let (current, profiles) = settings::profile_list()?;
                json!({"current": current, "profiles": profiles})
            }
            ProfileCmd::Use { name } => json!({"current": settings::profile_use(name)?}),
            ProfileCmd::Current => {
                json!({"current": settings::profile_current(g.profile.as_deref())?})
            }
        }));
    }

    let s = Settings::resolve(&g)?;
    if cli.cmd.is_write() && s.readonly {
        return Err(CarryError::ReadOnly(s.profile.clone().unwrap_or_default()));
    }
    if cli.cmd.is_write() && s.master_key.is_none() && s.escrow_key.is_some() {
        return Err(CarryError::Refused(
            "an escrow key alone opens users read-only; writes need a master key".into(),
        ));
    }

    if matches!(
        cli.cmd,
        Command::User(_) | Command::App(_) | Command::Exec { .. }
    ) {
        crate::users::sweep_on_start();
    }
    let v = match cli.cmd {
        Command::Init => adapter::init(&s).await?,
        Command::Doctor => adapter::doctor(&s).await?,
        Command::Put {
            target,
            source,
            mode: mode_flag,
        } => {
            let (state, path) = parse_state_path(&target)?;
            let mode_flag = match mode_flag {
                Some(m) => Some(u32::from_str_radix(m.trim_start_matches("0o"), 8).map_err(
                    |_| {
                        CarryError::Usage(format!(
                            "invalid --mode '{m}' (expected octal like 0644)"
                        ))
                    },
                )?),
                None => None,
            };
            if source == "-" {
                let (bytes, mode) = read_source(&source)?;
                adapter::put(&s, &state, &path, bytes, mode_flag.unwrap_or(mode)).await?
            } else {
                // Files stream from disk with bounded memory.
                let md = std::fs::metadata(&source).map_err(|e| match e.kind() {
                    std::io::ErrorKind::NotFound => CarryError::NotFound(source.clone()),
                    _ => CarryError::Usage(format!("cannot read {source}: {e}")),
                })?;
                use std::os::unix::fs::PermissionsExt;
                let mode = mode_flag.unwrap_or(md.permissions().mode() & 0o7777);
                crate::ops::put_file(&s, &state, &path, std::path::Path::new(&source), mode).await?
            }
        }
        Command::Get { target, dest } => {
            let (state, path) = parse_state_path(&target)?;
            let out = adapter::get(&s, &state, &path).await?;
            if s.json {
                json!({
                    "path": path,
                    "size": out.bytes.len(),
                    "mode": out.mode,
                    "content_base64": base64::engine::general_purpose::STANDARD.encode(&out.bytes),
                })
            } else {
                write_dest(dest.as_deref(), &out.bytes, out.mode)?;
                return Ok(Outcome::Done);
            }
        }
        Command::Ls { target } => {
            let (state, dir) = parse_state_dir(&target)?;
            adapter::ls(&s, &state, dir.as_deref()).await?
        }
        Command::Rm { target } => {
            let (state, path) = parse_state_path(&target)?;
            adapter::rm(&s, &state, &path).await?
        }
        Command::Mv { from, to } => {
            let (state, from) = parse_state_path(&from)?;
            // `to` may be a bare absolute path or the same `state:path`.
            let to = if to.starts_with('/') {
                to
            } else {
                let (ts, tp) = parse_state_path(&to)?;
                if ts != state {
                    return Err(CarryError::Usage("mv cannot move between states".into()));
                }
                tp
            };
            adapter::mv(&s, &state, &from, &to).await?
        }
        Command::Log { state, limit } => adapter::log(&s, &state, limit).await?,
        Command::Diff { state, v1, v2 } => adapter::diff(&s, &state, v1, v2).await?,
        Command::Rollback { state, version } => adapter::rollback(&s, &state, version).await?,
        Command::Env(e) => match e {
            EnvCmd::Set { state, pairs } => {
                let kv = pairs
                    .iter()
                    .map(|p| {
                        p.split_once('=')
                            .filter(|(k, _)| !k.is_empty())
                            .map(|(k, v)| (k.to_string(), v.to_string()))
                            .ok_or_else(|| CarryError::Usage(format!("expected K=V, got '{p}'")))
                    })
                    .collect::<Result<Vec<_>>>()?;
                adapter::env_set(&s, &state, kv).await?
            }
            EnvCmd::Unset { state, keys } => adapter::env_unset(&s, &state, keys).await?,
            EnvCmd::Import { state, file } => {
                let (bytes, _) = read_source(&file)?;
                let text = String::from_utf8(bytes)
                    .map_err(|_| CarryError::Invalid(format!("{file} is not UTF-8")))?;
                adapter::env_import(&s, &state, &text).await?
            }
            EnvCmd::Get { state, key } => adapter::env_get(&s, &state, key.as_deref()).await?,
        },
        Command::States => adapter::states(&s).await?,
        Command::Status => adapter::status(&s).await?,
        Command::Run { cmd } => return Ok(Outcome::Exit(adapter::run(&s, cmd).await)),
        Command::Tool(t) => match t {
            ToolCmd::Publish {
                spec,
                file,
                url,
                sha256,
                platform,
            } => {
                let (name, ver) = parse_spec(&spec, false)?;
                let src = match (file, url) {
                    (Some(f), _) => ToolSource::File(f.into()),
                    (None, Some(u)) => ToolSource::Url { url: u, sha256 },
                    _ => return Err(CarryError::Usage("--file or --url is required".into())),
                };
                adapter::tool_publish(&s, &name, &ver.unwrap(), src, &platform).await?
            }
            ToolCmd::Promote { spec, channel } => {
                let (name, ver) = parse_spec(&spec, false)?;
                adapter::tool_promote(&s, &name, &ver.unwrap(), &channel).await?
            }
            ToolCmd::Yank { spec } => {
                let (name, ver) = parse_spec(&spec, false)?;
                adapter::tool_yank(&s, &name, &ver.unwrap()).await?
            }
            ToolCmd::Ls { name } => adapter::tool_ls(&s, name.as_deref()).await?,
            ToolCmd::Add {
                state,
                spec,
                channel,
                prefetch,
                required,
            } => {
                let (name, version) = parse_spec(&spec, true)?;
                let r = crate::model::ToolRef {
                    version,
                    channel,
                    prefetch,
                    required,
                };
                adapter::tool_add(&s, &state, &name, r).await?
            }
            ToolCmd::Rm { state, name } => adapter::tool_rm(&s, &state, &name).await?,
            ToolCmd::Keygen { out } => adapter::tool_keygen(&s, out.as_deref()).await?,
        },
        Command::User(u) => match u {
            UserCmd::Create { id } => crate::users::user_create(&s, &id).await?,
            UserCmd::Ls => crate::users::user_ls(&s).await?,
            UserCmd::Rm { id } => crate::users::user_rm(&s, &id).await?,
        },
        Command::App(a) => match a {
            AppCmd::Ls { user } => crate::users::app_ls(&s, &user).await?,
            AppCmd::Configure {
                user,
                app,
                stdin,
                login,
                run_timeout,
                allow_domain,
            } => {
                if !login && (run_timeout.is_some() || !allow_domain.is_empty()) {
                    return Err(CarryError::Usage(
                        "--run-timeout and --allow-domain go with --login".into(),
                    ));
                }
                if login {
                    return Ok(Outcome::Json(
                        crate::users::configure_login(&s, &user, &app, run_timeout, &allow_domain)
                            .await?,
                    ));
                }
                if !stdin {
                    return Err(CarryError::Usage(
                        "app configure needs --stdin or --login".into(),
                    ));
                }
                use std::io::IsTerminal;
                if std::io::stdin().is_terminal() {
                    return Err(CarryError::Usage(
                        "--stdin expects piped input; carry never prompts".into(),
                    ));
                }
                let mut buf = Vec::new();
                std::io::stdin()
                    .read_to_end(&mut buf)
                    .map_err(|e| CarryError::Internal(anyhow!("reading stdin: {e}")))?;
                crate::users::app_configure(&s, &user, &app, &buf).await?
            }
            AppCmd::Status { user, app } => {
                crate::users::app_status(&s, &user, app.as_deref()).await?
            }
            AppCmd::Rm { user, app, force } => crate::users::app_rm(&s, &user, &app, force).await?,
        },
        Command::Exec {
            user,
            app,
            run_timeout,
            args,
        } => match crate::users::exec(&s, &user, &app, args, run_timeout).await? {
            crate::users::ExecResult::Exit(c) => return Ok(Outcome::Exit(c)),
            crate::users::ExecResult::Json(v) => v,
        },
        Command::Repo(RepoCmd::Escrow(e)) => match e {
            EscrowCmd::Keygen { out } => crate::users::escrow_keygen(&out)?,
            EscrowCmd::Add { public_key } => crate::users::escrow_add(&s, &public_key).await?,
            EscrowCmd::Ls => crate::users::escrow_ls(&s).await?,
        },
        Command::Profile(_) => unreachable!("handled above"),
    };
    Ok(Outcome::Json(v))
}

/// Read a put/import source: a path or `-` for stdin. Returns (bytes, unix mode).
fn read_source(src: &str) -> Result<(Vec<u8>, u32)> {
    if src == "-" {
        let mut buf = Vec::new();
        std::io::stdin()
            .read_to_end(&mut buf)
            .map_err(|e| CarryError::Internal(anyhow!("reading stdin: {e}")))?;
        return Ok((buf, 0o644));
    }
    let bytes = std::fs::read(src).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => CarryError::NotFound(src.to_string()),
        _ => CarryError::Usage(format!("cannot read {src}: {e}")),
    })?;
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(src)
            .map(|m| m.permissions().mode() & 0o7777)
            .unwrap_or(0o644)
    };
    #[cfg(not(unix))]
    let mode = 0o644;
    Ok((bytes, mode))
}

fn write_dest(dest: Option<&str>, bytes: &[u8], mode: u32) -> Result<()> {
    match dest {
        None | Some("-") => std::io::stdout()
            .lock()
            .write_all(bytes)
            .map_err(|e| CarryError::Internal(anyhow!("writing stdout: {e}"))),
        Some(p) => {
            std::fs::write(p, bytes)
                .map_err(|e| CarryError::Usage(format!("cannot write {p}: {e}")))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode));
            }
            Ok(())
        }
    }
}

pub enum ToolSource {
    File(std::path::PathBuf),
    Url { url: String, sha256: Option<String> },
}

pub struct GetOutput {
    pub bytes: Vec<u8>,
    pub mode: u32,
}

// =====================================================================
// ADAPTER: the only place cli.rs touches ops/restore/run/tools.
// Each stub below is to be replaced by a one-line call into the owning
// module once it lands. Expected signatures (all `async`, all return
// `crate::error::Result<serde_json::Value>` shaped per docs/cli-contract.md
// unless noted):
//
//   ops::init(&Settings) -> Result<Value>
//   ops::doctor(&Settings) -> Result<Value>
//   ops::put(&Settings, state: &str, path: &str, bytes: Vec<u8>, mode: u32) -> Result<Value>
//   ops::get(&Settings, state: &str, path: &str) -> Result<cli::GetOutput>   // {bytes, mode}
//   ops::ls(&Settings, state: &str, dir: Option<&str>) -> Result<Value>
//   ops::rm(&Settings, state: &str, path: &str) -> Result<Value>
//   ops::mv(&Settings, state: &str, from: &str, to: &str) -> Result<Value>
//   ops::log(&Settings, state: &str, limit: Option<usize>) -> Result<Value>
//   ops::diff(&Settings, state: &str, v1: u64, v2: u64) -> Result<Value>
//   ops::rollback(&Settings, state: &str, version: u64) -> Result<Value>
//   ops::env_set(&Settings, state: &str, kv: Vec<(String, String)>) -> Result<Value>
//   ops::env_unset(&Settings, state: &str, keys: Vec<String>) -> Result<Value>
//   ops::env_import(&Settings, state: &str, dotenv_text: &str) -> Result<Value>
//   ops::env_get(&Settings, state: &str, key: Option<&str>) -> Result<Value>
//   ops::states(&Settings) -> Result<Value>
//   restore::status(&Settings) -> Result<Value>          // reads <root>/status.json
//   run::run(&Settings, cmd: Vec<String>) -> i32         // child's exit code; never JSON
//   tools::publish(&Settings, name: &str, version: &str, src: cli::ToolSource, platform: &str) -> Result<Value>
//   tools::promote(&Settings, name: &str, version: &str, channel: &str) -> Result<Value>
//   tools::yank(&Settings, name: &str, version: &str) -> Result<Value>
//   tools::ls(&Settings, name: Option<&str>) -> Result<Value>
//   tools::add(&Settings, state: &str, name: &str, r: model::ToolRef) -> Result<Value>
//   tools::rm(&Settings, state: &str, name: &str) -> Result<Value>
//   tools::keygen(&Settings) -> Result<Value>            // writes key file, never prints private key
// =====================================================================
mod adapter {
    use super::{GetOutput, ToolSource};
    use crate::error::{CarryError, Result};
    use crate::model::ToolRef;
    use crate::settings::Settings;
    use anyhow::anyhow;
    use serde_json::Value;

    fn todo_dispatch<T>(cmd: &str) -> Result<T> {
        Err(CarryError::Internal(anyhow!("not implemented: {cmd}")))
    }

    pub async fn init(s: &Settings) -> Result<Value> {
        crate::ops::init(s).await
    }
    pub async fn doctor(s: &Settings) -> Result<Value> {
        crate::ops::doctor(s).await
    }
    pub async fn put(
        s: &Settings,
        state: &str,
        path: &str,
        bytes: Vec<u8>,
        mode: u32,
    ) -> Result<Value> {
        crate::ops::put(s, state, path, bytes, mode).await
    }
    pub async fn get(s: &Settings, state: &str, path: &str) -> Result<GetOutput> {
        crate::ops::get(s, state, path).await
    }
    pub async fn ls(s: &Settings, state: &str, dir: Option<&str>) -> Result<Value> {
        crate::ops::ls(s, state, dir).await
    }
    pub async fn rm(s: &Settings, state: &str, path: &str) -> Result<Value> {
        crate::ops::rm(s, state, path).await
    }
    pub async fn mv(s: &Settings, state: &str, from: &str, to: &str) -> Result<Value> {
        crate::ops::mv(s, state, from, to).await
    }
    pub async fn log(s: &Settings, state: &str, limit: Option<usize>) -> Result<Value> {
        crate::ops::log(s, state, limit).await
    }
    pub async fn diff(s: &Settings, state: &str, v1: u64, v2: u64) -> Result<Value> {
        crate::ops::diff(s, state, v1, v2).await
    }
    pub async fn rollback(s: &Settings, state: &str, version: u64) -> Result<Value> {
        crate::ops::rollback(s, state, version).await
    }
    pub async fn env_set(s: &Settings, state: &str, kv: Vec<(String, String)>) -> Result<Value> {
        crate::ops::env_set(s, state, kv).await
    }
    pub async fn env_unset(s: &Settings, state: &str, keys: Vec<String>) -> Result<Value> {
        crate::ops::env_unset(s, state, keys).await
    }
    pub async fn env_import(s: &Settings, state: &str, text: &str) -> Result<Value> {
        crate::ops::env_import(s, state, text).await
    }
    pub async fn env_get(s: &Settings, state: &str, key: Option<&str>) -> Result<Value> {
        crate::ops::env_get(s, state, key).await
    }
    pub async fn states(s: &Settings) -> Result<Value> {
        crate::ops::states(s).await
    }
    pub async fn status(s: &Settings) -> Result<Value> {
        crate::restore::status(s).await
    }
    pub async fn run(s: &Settings, cmd: Vec<String>) -> i32 {
        crate::run::run(s, cmd).await
    }
    pub async fn tool_publish(
        s: &Settings,
        name: &str,
        ver: &str,
        src: ToolSource,
        platform: &str,
    ) -> Result<Value> {
        crate::tools::publish(s, name, ver, src, platform).await
    }
    pub async fn tool_promote(s: &Settings, name: &str, ver: &str, channel: &str) -> Result<Value> {
        crate::tools::promote(s, name, ver, channel).await
    }
    pub async fn tool_yank(s: &Settings, name: &str, ver: &str) -> Result<Value> {
        crate::tools::yank(s, name, ver).await
    }
    pub async fn tool_ls(s: &Settings, name: Option<&str>) -> Result<Value> {
        crate::tools::ls(s, name).await
    }
    pub async fn tool_add(s: &Settings, state: &str, name: &str, r: ToolRef) -> Result<Value> {
        crate::tools::add(s, state, name, r).await
    }
    pub async fn tool_rm(s: &Settings, state: &str, name: &str) -> Result<Value> {
        crate::tools::rm(s, state, name).await
    }
    pub async fn tool_keygen(s: &Settings, out: Option<&std::path::Path>) -> Result<Value> {
        crate::tools::keygen(s, out).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_path() {
        assert_eq!(
            parse_state_path("web-1:/etc/a").unwrap(),
            ("web-1".into(), "/etc/a".into())
        );
        assert!(parse_state_path("web-1").is_err());
        assert!(parse_state_path("web-1:rel").is_err());
        assert!(parse_state_path(":/x").is_err());
        assert_eq!(parse_state_dir("w").unwrap(), ("w".into(), None));
        assert_eq!(
            parse_spec("jq@1.7", false).unwrap(),
            ("jq".into(), Some("1.7".into()))
        );
        assert!(parse_spec("jq", false).is_err());
        assert_eq!(parse_spec("jq", true).unwrap(), ("jq".into(), None));
    }
}
