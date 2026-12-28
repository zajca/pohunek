---
type: Guide
id: guide/sandboxed-sessions
title: Sandboxed sessions
description: Set up and run Firecracker-isolated sessions on x86_64 Linux, manage host-side model logins, require sandboxes per project, and understand what remains possible and known limits.
source_kind: manual
intents: [setup, debug, help]
---

# Sandboxed sessions

Built to run code you do not trust. It relies on an up-to-date host kernel.

A sandboxed session runs inside a jailed Firecracker microVM on `x86_64` Linux
with no shared host folder and no network card. Repository contents enter on a
read-only seed disk and leave only as checked git objects through
`pohunek sandbox take`. Credentials stay on the host behind a jailed login proxy.

## Supported platforms

- **`x86_64` Linux**: enabled by the daemon when `pohunek-sandbox` and
  `pohunek-sandbox-guest` sit beside `pohunekd`. Requires KVM (`/dev/kvm`) and
  `bubblewrap`. `pohunek sandbox status` reports `unavailable`, `not_set_up`,
  or `ready`.
- **`aarch64` Linux and macOS**: not supported. The daemon leaves its sandbox
  slot empty, reports `off`, and clients refuse `--sandbox` before sending the
  request.

## Set up the host

Check readiness and install the pinned kernel, root image, and Firecracker
files:

```sh
pohunek sandbox status
pohunek sandbox setup
```

`pohunek sandbox status` makes no changes and prints the machine limits, root
image digest, any tools left out of the guest, and a warning when the host
kernel release is in a range affected by upstream KVM escapes. `sandbox setup`
must run on the daemon's own host; it downloads the pinned files, verifies each
SHA-256, hands them to the daemon, and deletes the temporary downloads.

After a kernel or Pohunek update, the next session start or resume re-runs the
host checks automatically.

## Configure defaults in `service.toml`

An optional `[sandbox]` table in `service.toml` overrides the defaults:

```toml
[sandbox]
cpus = 2
memory_mib = 4096
disk_mib = 20480
read = ["~/work/shared"]
network = "public"       # or "list"
names = []               # used when network = "list"
ports = [80, 443]
```

If `[sandbox]` contains an unknown key or an invalid value, the daemon still
starts and serves normal host sessions, while sandbox status reports
`unavailable` naming the offending key.

## Run a sandboxed session and take work out

```sh
pohunek session new --sandbox --login work
pohunek session diff <session-id>
pohunek sandbox take <session-id>
```

Inside the sandbox, `/tmp`, `/run`, and `/dev/shm` are memory and cleared on
stop; the checkout and home stay on the session disk. Stopping or removing a
session that holds untaken work refuses unless you pass `--discard-work`.

## Manage logins

Model credentials live only on the host under
`<data-dir>/sandbox/logins/<name>.json` (mode `0600` in a `0700` directory).
The guest receives only a placeholder value; the host-side proxy injects the
real credential for the single confirmed origin and exact route list.

```sh
pohunek sandbox login add work --api-key --origin https://api.example.com --protocol openai-responses --model gpt-5
pohunek sandbox login add gw --gateway https://gateway.example.internal --protocol anthropic
pohunek sandbox login add claude --claude-subscription
pohunek sandbox login list
pohunek sandbox login rm work   # alias: pohunek sandbox logout work
```

- Keys are never accepted as command-line arguments (`--key` and `--secret`
  fail with a usage error). Provide them with `--key-stdin` or at the hidden
  terminal prompt.
- Every add uses two-step confirmation: the first call proposes the origin,
  resolved addresses, routes, and a SHA-256 digest; the second confirms with
  `--expect <digest>`.
- `--from-package <runtime>` proposes an API-key login from an installed
  runtime package's `[[sandbox.proposal]]` entry. Nothing is stored until you
  confirm the digest.
- `--claude-subscription` uses a host-side handover through your installed
  `claude` binary and requires accepting the subscription terms risk.
- `--openai-plan` is not available in this release and is refused with
  `sandbox_login_refused`.

## Require a sandbox per project

```sh
pohunek project set <id|label> --sandbox required
pohunek project set <id|label> --sandbox off
```

A repository can also commit `.pohunek/sandbox.toml` with `required = true`.
Only the owner can lift the requirement with `--sandbox off` for that clone.
On a host that cannot run sandboxes, a required session refuses to start rather
than falling back to the host.

## What remains possible

Even with the sandbox enabled, hostile code inside the guest can still:

- Use the configured agent account or declared gateway during the session
  (model requests only, counted).
- Carry project content out through the model service's web tools, including
  when `network = "list"`.
- Send project content to the public internet (`network = "list"` narrows the
  allowed destinations).
- Put harmful code into the project that you later run on the host (review
  changes in `pohunek sandbox take`, which flags auto-run files).
- Pretend to be finished, or attempt to persuade a person or parent agent.
- Reach a port that your router forwards from its public address back to a
  device on your local network.
- Break out of `egress` or `login` into a jailed helper with no host files and
  no Unix sockets, though still with host TCP access.
- Escape the microVM through a KVM or CPU vulnerability, or read data via
  processor side channels. Every launch checks that nested virtualization is
  hidden, and keeping the host kernel and processor firmware up to date is
  required.

A login typed directly inside the sandbox (instead of registered on the host)
can be stolen by code in the guest.

## Known limits

- A gateway that uses a certificate signed by a private certificate authority
  is not supported: root certificates are compiled into the login proxy.
- The response leak check matches the raw credential token, not encoded forms
  such as base64 or hex.
- Any process running as the owner's Unix user on the host can read the login
  files under `<data-dir>/sandbox/logins/`.
