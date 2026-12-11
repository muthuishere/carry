# 0010. Per-user namespaces with their own data key (spike)

- Status: Proposed (spike, carry#2)
- Date: 2026-12-11

## Context
carry is becoming the interface for per-user CLI credentials: the caller names a user, and every app (gh, aws, az, ...) keeps its config for that user in the bucket. Deleting a user must leave nothing behind, history included. Deleting a user must also destroy their key. ADR 0003 keeps every state's blobs and manifests in one shared pool under one repo data key (ADR 0004), so a user stored as a plain state could only be removed with a reachability GC over every state, and the repo key would still decrypt it.

## Decision
- A user is a namespace `users/<id>/` inside the repo prefix. It holds `key`, a random data key wrapped by the master key with the user id in the AEAD associated data, and the user state `u-<id>`, whose HEAD is the existence marker.
- Each app account is a separate namespace `users/<id>/apps/<app>/<account>/` with one state `<app>.<account>`, encrypted with the user's key. CAS HEAD, lease and retention work per credential.
- Deleting a user or an account is a prefix delete, key record first.
- Credential states keep `CARRY_CRED_KEEP` versions (default 2). The writer prunes right after its commit, under the account lease. There is no rollback.
- Rotating apps hold the account lease from restore to write-back. Other apps take it only to write back, and three-way merge onto the current HEAD.

## Consequences
- `user rm` / `app rm` meet "no object remains" without a GC, and the key goes with the data.
- Escrow: each new user key is also sealed to every escrow recipient listed in the repo config
  (X25519 public keys, sealed-box style, bound to the user id). The escrow private key alone opens
  those users, read-only. Master keys do not open seals, so another master key in the repo
  config, a read-only profile's included, does not open users it did not create. The recipient
  list carries a MAC under the repo data key, so a bucket writer cannot add a recipient.
- `user rm` / `app rm` hold the account leases while deleting and delete every object version,
  so "no object remains" holds on versioned buckets and against a racing write-back.
- This departs from the issue's wording, "one state per user (`u-<id>`)". The user still has exactly one state, `u-<id>`; its credentials live in per-account states inside the user's namespace.
