# Per-user apps (spike, carry#2)

Status: spike on branch `spike/per-user-apps`. Token-based apps only; the login browser is the next step.

carry is the interface and keeps no state of its own. The caller names the user (there is no
`carry login`), every command reads and writes only the S3 bucket it is given, and each
`exec` runs the tool in a private directory that is wiped before carry returns.

## Commands

```text
carry user create|ls|rm <id>
carry app ls <id>
carry app configure <id> <app>[@account] --stdin     # a token, or JSON; never echoed
carry app status <id> [<app>[@account]]              # ready | needs_login | expired
carry app rm <id> <app>[@account] [--force]          # revoke where supported, then delete
carry exec <id> <app>[@account] -- <args>            # restore, run, write back if changed, wipe
```

The account defaults to `default`. Result shapes and exit codes are in [cli-contract.md](cli-contract.md).

Carry's own flags go before `--`: `carry exec u1 gh --json -- api user`; anything after `--`
goes to the tool. `exec`, `app status` (whose health check may write back a refreshed token) and
the other writing commands are refused under a read-only profile.

`exec` without `--json` passes the tool's stdio through and exits with its exit code, like
`run`. With `--json` it captures the tool's output into one envelope and exits 0; the
tool's code is `result.exit_code`. Passthrough cannot tell a tool's exit 3 from carry's
`unreachable`; callers that need to tell them apart use `--json`.

## Layout

Each user is its own namespace inside the repo prefix, so deleting a user or an app account is
one prefix delete that takes the whole history with it:

```text
users/<id>/key                         per-user data key, wrapped by the master key, bound to <id>
users/<id>/refs/u-<id>/HEAD            the user's own state: the user exists iff this exists
users/<id>/apps/<app>/<account>/       one namespace per app account
    refs/<app>.<account>/HEAD          compare-and-swap HEAD (ADR 0003)
    refs/<app>.<account>/lease         account lease (ADR 0007)
    manifests/<id>, blobs/<ab>/<id>    encrypted with the user's key
```

Why not a single state `u-<id>` in the shared repo (the issue's wording): ADR 0003 keeps every
state's `blobs/` and `manifests/` in one pool under the repo data key. A user stored there
could only be removed with a reachability GC over every state, and the per-repo data key would
still decrypt it. A per-user namespace gives "rm leaves no object under the user's prefix, history
included" and "deleting the state destroys the key" by construction. One state per app account
(instead of one per user) gives each credential its own CAS, lease and retention, so a long
`az` run does not block `gh`.

## Keys (extends ADR 0004)

- `user create` generates a random 256-bit data key and stores it in `users/<id>/key`, wrapped by
  the master key (`CARRY_KEY` / `CARRY_KEY_FILE`). The wrap's AEAD associated data includes the user
  id, so a key record copied over another user's prefix does not open there (`bad_key`).
- Manifests are sealed with the state name `<app>.<account>` as associated data, so a manifest
  cannot be swapped between accounts.
- Escrow: the record also holds the user key sealed under the repo data key (associated data
  binds the user id). The repo data key is wrapped by every master key in the repo `config`,
  escrow keys included, so a caller holding only an escrow key still opens every user created
  after this change. Sealing under the repo key, rather than wrapping once per escrow key, is
  needed because `user create` sees only the caller's master key, not the escrow keys.
  Records written before this change have no seal and open only with the original key.
- Per-user commands refuse an unencrypted repo.
- `user rm` deletes the key record first: if the purge stops halfway, what is left is
  ciphertext nobody can open, and re-running `user rm` finishes it.

## App catalog

Compiled into the binary (`src/catalog.rs`). For each app it records:

- the tool it runs;
- the env vars pointing its config into the exec dir;
- fixed env that keeps the tool non-interactive;
- paths never written back (logs, caches, update checks);
- the login command (the seam for the login browser);
- the health check, with markers that mean "expired";
- the revoke command, where a server-side revoke exists;
- whether the provider rotates refresh tokens.

| app | config env | rotates | revoke |
|---|---|---|---|
| gh | `GH_CONFIG_DIR` | no | none (a PAT cannot be revoked by the CLI) |
| aws | `AWS_CONFIG_FILE`, `AWS_SHARED_CREDENTIALS_FILE` | no | none |
| az | `AZURE_CONFIG_DIR` (token cache encryption pinned off) | yes | none |
| gcloud | `CLOUDSDK_CONFIG` | no | `gcloud auth revoke --all` |
| kubectl | `KUBECONFIG` | yes (OIDC) | none |
| apl | `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `APL_STATELESS=1`, stored `APL_MASTER_KEY` | yes | `apl logout <account> --yes` |

Two per-app rules beyond paths:

- **No write-back on some exit codes.** apl exits 4 when its own store failed (it could not
  read it, or could not save a refreshed token). What it left on disk is then not trustworthy,
  so carry never writes that run back. After any other exit code carry writes back if the dir
  changed, failures included: a run can refresh and save a token and still fail later.
- **Required env.** apl refuses to start without `APL_MASTER_KEY`, so `app configure` refuses
  (`usage`) unless the `--stdin` JSON carries it in `env`.

### Checked against the real CLIs

`scripts/catalog-check.sh` runs each installed CLI offline with a scrubbed env and a scratch
HOME, points it at a scratch dir through the catalog's env var, plants fake files there, and
reports whether the tool read them and what it wrote where. Values are compared inside the
script and never printed. Then the same fake configs went through `carry exec` three times
each with a read-only command. Run on macOS (arm64), 2026-12-11:

| CLI | version | reads the carried config | writes back on a read-only run |
|---|---|---|---|
| gh | 2.93.0 | yes (`hosts.yml`; no token found outside `GH_CONFIG_DIR`) | never |
| aws | 2.34.63 | yes (both files) | never |
| az | 2.87.0 | yes (`azureProfile.json`) | once: the first run creates az's own `config` |
| gcloud | 571.0.0 | yes (it reports `CLOUDSDK_CONFIG` as its config dir) | never |
| kubectl | v1.33.9 | yes (`KUBECONFIG`) | never |
| apl | v0.7.0-22 (local build) | not checked: this build has no stateless mode | |

What the check changed:

- **gh hosts.yml layout.** A `hosts.yml` with only `oauth_token` (what configure wrote before)
  makes gh 2.40+ run its multi-account migration on first use. That asks the GitHub API who owns
  the token, and gh refuses every command when the call fails (offline, or a bad token).
  Configure now writes the post-migration layout gh itself writes (`users:`, `user:`, plus
  `config.yml` `version: "1"`), byte for byte, with the user name from `login` (default
  `carry`). The fake gh did not catch this; only the real binary did.
- **gh login.** `gh auth login` stores the token in the system credential store when there is
  one (the macOS login keychain), outside `GH_CONFIG_DIR`. The catalog's login command adds
  `--insecure-storage` so the token lands in `hosts.yml`, which carry encrypts.
- **az token cache.** az keeps its MSAL cache as a plain file in `AZURE_CONFIG_DIR` except on
  Windows, unless `core.encrypt_token_cache` is on, in which case it moves to the Keychain or
  libsecret, outside the carried dir. The catalog pins `AZURE_CORE_ENCRYPT_TOKEN_CACHE=false`.
- **Ignore lists.** az writes `commandIndex.json` (the catalog had `command_index.json`),
  `az.sess`, `az.json`, `helpIndex.json`, `extensionIndex.json` and `extensionHelpIndex.json`
  on runs that change no credential; gcloud writes `config_sentinel`. All are ignored now.
- gh writes `.local/state/gh/device-id` under HOME, which is scratch: nothing to carry.
- Not checked (needs a login): aws SSO and CLI caches go under `~/.aws/sso/cache` and
  `~/.aws/cli/cache` (HOME, scratch), so an SSO session is re-derived each run; kubectl exec
  plugins (EKS, GKE) cache tokens under `~/.kube` (HOME, scratch).

The signed override state in the bucket is not implemented. The proposed form is
`catalog/override.json`, signed with the tool publisher key and verified against
`CARRY_TOOL_PUBKEY` like tool metadata. An unsigned override would let anyone with bucket write
choose the binary that receives a user's credentials.

## exec

1. Open the user: master key, then the user key (`bad_key` / `not_found` otherwise).
2. For a rotating app, take the account lease and hold it until write-back (step 6). The wait is
   bounded by `--timeout`, and the lease is renewed every 5 s while held. A restored refresh token is
   single-use, so two concurrent runs must not both restore it; CAS alone cannot prevent that.
3. Restore HEAD into a new 0700 directory (`CARRY_EXEC_DIR`, else `/dev/shm`, else the temp dir).
   It holds `cfg/` (written back) plus `home/` and `tmp/` (scratch). Symlinks are never
   restored. Files are restored with owner-only permissions.
4. Run the tool, spawned and waited on from one dedicated thread that lives for the whole run.
   A tool that sets `PR_SET_PDEATHSIG` (xbrowser does) is signalled when the *thread* that forked
   it exits, so it must never be spawned from a pool thread that can retire mid-run (tokio's
   blocking pool retires idle threads after 10 s). Killing carry still ends such a tool. The tool
   gets an allowlisted env (PATH, locale, TERM, TZ, proxy and CA settings). On top
   of that go `HOME`/`TMPDIR` in the sandbox, the catalog's config vars, and the account's stored
   secret env. The caller's `CARRY_*`, the bucket's `AWS_*` and token vars such as `GH_TOKEN` never
   reach the tool. Signals are forwarded.
5. Snapshot `cfg/`: regular files under the app's config paths, minus ignored paths, owner
   permission bits only. Then wipe the directory before anything else can fail. A drop guard
   also wipes it on every error path and on panic.
6. Write back only if the snapshot differs from what was restored, comparing path, mode and
   content id (not mtime):
   - Rotating apps commit against the HEAD they restored (CAS); a lost race is `conflict`.
   - Other apps take the lease just for the write-back and three-way merge onto the current
     HEAD. A path both sides changed differently is `conflict`; there is no last-writer-wins.
   - Blobs are uploaded only while the lease is held, and only after checking under the lease
     that the user key and the account HEAD still exist. A write-back racing `user rm` or
     `app rm` therefore writes nothing and fails `not_found`.
   - Not after an exit code the catalog lists (apl's 4).
7. Prune (below), release the lease.

### carry killed mid-run

Each run holds an exclusive `flock` on `<dir>/.owner` for its whole life; the kernel drops it
when the process dies, however it dies. The dir is created and locked under a staging name
(`.carry-new-*`) and only then renamed to `carry-exec-*`, so no exec dir is ever visible
unlocked. Every per-user command (`user`, `app`, `exec`) starts by sweeping the exec base: an
exec dir whose lock it can take, or that has no lock file, has no live owner and is wiped, never
written back. A staging dir without a lock file is left alone for 60 s (it is being created);
a lock file that cannot be opened for any other reason leaves the dir alone. A lock, unlike a pid
check, is right across pid namespaces and when every run is pid 1. Limits: `flock` on a network
filesystem is not reliable, so the exec base should be local (tmpfs); the sweep runs only when
carry next runs on that machine (a container's `/dev/shm` goes with the container anyway).

Token-loss window: a lease held by the killed run expires after 15 s. If the tool had already
refreshed a rotating token at the provider, that new token died with the exec dir; the bucket
still holds the old one, which the provider now rejects. The next run fails auth, and
`app status` reports `expired` (or `needs_login`) until the account is configured again.
Non-rotating apps lose nothing. The same holds when apl exits 4 after its provider rotated.

## Retention

Prune on write: after each commit, the writer, still holding the lease, keeps the newest
`CARRY_CRED_KEEP` versions (default 2, range 1 to 10) of that account and the blobs they use, and
deletes the rest. There is no rollback for credentials: a rotated refresh token is dead once
replaced. The oldest kept manifest's parent dangles on purpose; nothing walks past it. A reader
that loses a race with a prune retries its restore.

## status and rm

`app status` runs the catalog health check through the same sandbox, and writes back, because a
health check can rotate a token:

- exit 0 → `ready`;
- non-zero with an expired marker in the output → `expired`;
- any other non-zero, or an account that was never configured → `needs_login`;
- no health check in the catalog, or the tool is not on PATH → `unknown`, with a `reason`.

`app rm` takes the account lease, runs the revoke command in the sandbox, then deletes the account
prefix. If the revoke fails, nothing is deleted (`refused`, exit 4) unless `--force` is given.
`user rm` takes every account's lease, then deletes the user key first, then everything else.
Holding the leases means no write-back lands during the delete; deleting the key first means a
write-back that starts after it finds the user gone and writes nothing.

Both delete every object version and delete marker under the prefix (S3 ListObjectVersions, then
DeleteObject with each versionId), so "no object remains" holds on a versioned bucket too. Order:
current objects except the held leases; then every version except the leases', still under the
leases; then each lease (stop renewing, delete it, delete its old versions, keeping a live one a
new writer may hold by then). A write-back that loses the race cleans its own lease and lease
history the same way. This needs `s3:ListBucketVersions` and `s3:DeleteObjectVersion`. Without
the first, rm asks `GetBucketVersioning`: a bucket never versioned is fine; otherwise rm deletes
the current objects and fails `refused`, saying older versions may remain. A store with no
versions API (`NotImplemented`) is treated as having none. A versioned bucket with Object Lock cannot be
purged by anyone before retention ends; do not use one for credentials.

## Login browser seam (next step, not built)

`app configure <id> <app>[@account] --login` will run the catalog's login command in the sandbox
under the account lease. It will stream JSONL on stdout, one event per line, ending with `done`
or `error`:

```text
{"event":"started","app":"gh","account":"work"}
{"event":"link","url":"https://github.com/login/device","code":"ABCD-1234"}
{"event":"waiting"}
{"event":"done","status":"ready","version":3}
```

A per-app adapter turns the tool's output into `link` events. For example, gh prints a one-time
code and a URL; apl prints its sign-in URL. The browser
(xbrowser) consumes the `link` events, and carry writes back on success. Tests will use a fake
OAuth provider with device flow and loopback/PKCE (xbrowser's suite has one to reuse), and fake
CLIs.

When carry drives xbrowser itself, it follows xbrowser's versioned JSON contract: one event
per line, a `link` event carrying the URL, and exactly one terminal line, which carry maps to
`done` or `error`.

- carry passes `--allow-domains` with the app's login domains (a catalog field to add) and
  `--max-sessions` per container.
- xbrowser exits when its parent dies (`PR_SET_PDEATHSIG` plus a getppid poll). carry spawns it
  from the dedicated per-run thread described under exec step 4, so a long, idle login survives
  and killing carry ends the browser (test t17 checks both with a fake tool that sets the same
  death signal).

## Bundle tools (design only)

Implementation deferred; this is the design against the engine's bundle format. The login
browser engine ships as a deterministic gzip tarball (`chrome` at the root, `licenses/`) plus
`manifest.json` (version, platform, sha256 of the tarball, of `chrome` and of every file). Its
reference consumer keeps a content-addressed cache and re-verifies on reuse. The tool store
(ADR 0006) holds single binaries. The proposal:

- `carry tool publish xbrowser@1.0 --bundle ./engine.tar.gz --manifest ./manifest.json --entry chrome --platform linux/amd64`.
  Publish checks the tarball against the manifest before uploading anything.
- `ToolBuild` gains `kind: "bundle"`, `entry`, `unpacked_size`, the tarball sha256 and `files`
  (path → sha256, mode), copied from the engine manifest into the signed `tool.json`. carry signs
  it with its own Ed25519 publisher key (ADR 0006); no minisign. The new fields are skipped when
  empty, so metadata signed before them still verifies (same trick as `seq`).
- Upload uses the existing chunked, multipart, bounded-memory blob path (1 MiB AEAD chunks,
  8 MiB parts). The 165 MB archive never sits in memory.
- On first use, the launcher stream-verifies the tarball sha256, then unpacks to a
  content-addressed cache, `<cache>/bundles/<tarball sha256>.tmp`, on disk, not tmpfs. Unpacking
  refuses absolute paths, `..`, links leaving the tree, device files, and any file not in the
  signed list. Every file is checked against its sha256, the directory is renamed into place
  atomically, and the launcher execs `entry`.
- On reuse it re-verifies every file's sha256 and mode against the signed list before exec, as
  the engine's own consumer does (a 340 MB hash costs about a second); a mismatch wipes the cache
  entry and unpacks again. `carry tool rm` removes the cache entry and leaves nothing.
- Tests to add with the implementation: a small fake bundle; a tampered tarball, a tampered
  manifest and a tampered cached file are all refused; reuse re-verifies; removal leaves nothing.
- It needs a tar reader (the `tar` crate) and gzip (`flate2`).

## Open questions

Decided and built in the second round: escrow covers user keys, rm deletes every version, rm
holds the account leases, stale exec dirs are swept, the catalog was checked against the real
CLIs. Still open:

- **Escrow keys have no CLI.** ADR 0004 allows several wrapped master keys in the repo `config`,
  but no command adds one; today an escrow key is added by hand. Users created before the escrow
  seal need a `user rekey` (not built) to gain one.
- **Tool resolution.** `exec` resolves the tool on PATH; it is not yet wired to the signed tool
  store (ADR 0006).
- **Long runs.** A long `exec` of a rotating app holds the account lease for its whole run.
- **apl.** The entry follows apl's stateless-mode contract and is tested against a fake apl. The
  installed apl build predates that mode, so the entry is unverified against a real binary, and
  its `XDG_DATA_HOME` may hold large non-credential data that needs an ignore list.
- **Still deferred:** the signed catalog override, the device-flow / PKCE fake provider, wiring
  exec to the signed tool store, and the bundle kind.
