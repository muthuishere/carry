#!/bin/sh
# Run scripts/catalog-check.sh with no network (docker --network none) and report every
# outbound attempt: connect/sendto/sendmsg via strace, and DNS names via a stub resolver on lo.
# Needs docker. Fake files only, values never printed (see catalog-check.sh).
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)
docker build -q -t carry-netblocked "$here/scripts/netblocked" >/dev/null
out=$(mktemp -d); trap 'rm -rf "$out"' EXIT
docker run --rm --network none --cap-add SYS_PTRACE --security-opt seccomp=unconfined \
  -v "$here":/src:ro -v "$out":/out carry-netblocked sh /src/scripts/netblocked/run.sh
