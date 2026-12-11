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
| az | `AZURE_CONFIG_DIR` | yes | none |
| gcloud | `CLOUDSDK_CONFIG` | no | `gcloud auth revoke --all` |
| kubectl | `KUBECONFIG` | yes (OIDC) | none |
| apl | `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `APL_MASTER_KEY` | yes | `apl logout <account> --yes` |

Only gh, az and gcloud were exercised, and only through fake CLIs. The other entries follow the
tools' documentation and are unverified.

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
4. Run the tool with an allowlisted env (PATH, locale, TERM, TZ, proxy and CA settings). On top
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
   - Blobs are uploaded only while the lease is held.
7. Prune (below), release the lease.

If carry itself is SIGKILLed mid-run, the exec dir stays until tmpfs is cleared: the container
exits, or the machine reboots. On macOS it stays in the temp dir. The lease expires after 15 s.
A token the provider rotated in that window is lost, and the account then reports `needs_login`.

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

`app rm` runs the revoke command in the sandbox, then deletes the account prefix. If the revoke
fails, nothing is deleted (`refused`, exit 4) unless `--force` is given.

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
code and a URL. The browser (xbrowser) consumes the `link` events, and carry writes back on success.
Tests will use a fake OAuth provider with device flow and loopback/PKCE, and fake CLIs.

## Bundle tools (design only)

The login browser engine is a 165 MB tarball (340 MB unpacked). The tool store (ADR 0006) holds
single binaries. The proposal:

- `carry tool publish xbrowser@1.0 --bundle ./xbrowser.tar.zst --entry bin/xbrowser --platform linux/amd64`.
- `ToolBuild` gains `kind: "bundle"`, `entry`, `unpacked_size` and `files` (path → sha256, mode),
  all inside the signed `tool.json`. The new fields are skipped when empty, so metadata signed
  before them still verifies (same trick as `seq`).
- Upload uses the existing chunked, multipart, bounded-memory blob path (1 MiB AEAD chunks,
  8 MiB parts). The 165 MB archive never sits in memory.
- On first use, the launcher stream-verifies the archive sha256, then unpacks to
  `<cache>/tools/<name>/<ver>/<platform>.tmp` on disk, not tmpfs. Unpacking refuses absolute
  paths, `..`, links leaving the tree, and device files. Every file is checked against the signed
  `files` list, the directory is renamed into place atomically, and the launcher execs `entry`.
  A later run verifies only the marker file and the entry hash.
- It needs a tar reader (the `tar` crate). zstd is already a dependency.

## Open questions

- **Escrow.** User keys are wrapped only with the master key the caller supplies, so the repo's
  escrow keys do not cover them. Options: wrap with every master key the caller holds, or wrap with
  the repo data key, which escrow already covers.
- **Bucket versioning.** On a versioned bucket, deletes leave noncurrent versions behind. "No
  object remains" then needs a lifecycle rule or version deletes, which `object_store` does not
  expose.
- **`user rm` / `app rm` racing an `exec`.** A write-back that lands after the purge leaves
  orphan manifests and blobs (after `user rm`, nobody can decrypt them). Both rm commands retry
  the listing 3 times. A tombstone, or taking the account lease during rm, would close this.
- **Tool resolution.** `exec` resolves the tool on PATH; it is not yet wired to the signed tool
  store (ADR 0006).
- **Long runs.** A long `exec` of a rotating app holds the account lease for its whole run.
- **apl.** apl's entry is unverified: its `XDG_DATA_HOME` may hold large data that is not
  credentials, so it needs an ignore list from apl's owner.
