# @muthuishere/carry

Node.js SDK for [carry](https://github.com/muthuishere/carry): your container's tools and config, from any S3 bucket.
A thin wrapper that runs the `carry` binary with `--json` and raises typed errors
(contract: [docs/cli-contract.md](https://github.com/muthuishere/carry/blob/main/docs/cli-contract.md)). It needs the `carry` CLI
installed (constructor option, then `CARRY_BIN`, then `carry` on `PATH`).

```sh
curl -fsSLO https://github.com/muthuishere/carry/releases/download/v0.2.1/muthuishere-carry-0.2.1.tgz
npm install ./muthuishere-carry-0.2.1.tgz
```

It is not on the npm registry: every release attaches it as `muthuishere-carry-<version>.tgz` (swap the version in the URL). npm 12 refuses a remote tarball URL by default, hence the download; `npm install --allow-remote=all <url>` also works.

```js
import { Carry, ConflictError } from "@muthuishere/carry";
const carry = new Carry({ profile: "dev" });
await carry.put("web-1:/etc/app.yaml", "x: 1");
const bytes = await carry.get("web-1:/etc/app.yaml"); // Buffer
```

Methods: `put, get, ls, rm, mv, log, diff, rollback, envSet, envUnset, envGet, toolAdd, status, states, run`.
Errors: UsageError (exit 2), UnreachableError (3), RefusedError (4), ConflictError (5), CarryError (base).
Secrets never go in argv: values and file contents are sent over stdin.

Full docs: [sdk/README.md](https://github.com/muthuishere/carry/blob/main/sdk/README.md). License: Apache-2.0.
