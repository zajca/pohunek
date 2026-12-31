# Knowledge Bundle Log

Each change records its entry as its own fragment under `log.d/`, named
`<issue>-<slug>.md`. The shipped bundle shows the fragments here as
`## Unreleased` sections, and `scripts/release` files them under the release
heading. Entries are newest first.

## 0.51.0

### 2026-12-29, durable launchd retirement records, #2924

The macOS launchd worker backend now persists captured process-group members
(PID and same-boot start identity) and `ExitTimeOut` atomically in
`<definitions>/.<label>.retirement` (`0o600`) before running `bootout`
(`crates/platform/src/supervisor/launchd/retirement.rs`). If retirement is
interrupted after `bootout` or fails before group teardown finishes, the next
`retire` of the same job loads that record, merges any live matching members,
ends surviving members while verifying start identity immediately before every
signal so a reused PID is never signalled, and removes the record only once
every member is confirmed gone. A corrupt, partial, mismatched, oversized, or
unsafe record fails closed before `bootout` or any signal. While a valid
`.<label>.retirement` exists for an absent label, `inspect` and
`discover`/`discover_strict` report the worker as `ServiceState::Stopping`
(using any usable stored definition) and `start` refuses registration;
`discovery::classify` puts invalid retirement records in `rejected`, and
`inspect`/`start`/`retire` fail closed on them.

### 2026-12-29, Sandbox Core 2 follow-ups, #2946

Resolved all five verified follow-ups deferred from [#2945](https://github.com/zajca/pohunek/pull/2945):

- **Bounded `session.diff` notes:** `not shown for its size` note lines now shorten paths longer than 512 bytes (omitting the shell `git diff` command for shortened paths) and cap the total JSON-escaped note size at 64 KiB so responses stay within the 1 MiB control line limit.
- **Credential files outside tool homes in `[sandbox] read`:** `.npmrc`, `.netrc`, `.pypirc`, `.git-credentials`, and `.docker/config.json` are excluded by default wherever they appear inside a named `[sandbox] read` folder (including outside known tool homes).
- **Ordinary top-level `credentials/` directory in `[sandbox] read`:** an ordinary top-level `credentials/` directory inside a named `[sandbox] read` folder is allowed (matching deeper levels), while `uv/credentials/`, `credentials/` directories containing `credentials.toml`, and top-level `credentials` files remain excluded.
- **Symlink-aware `..` handling in `leads_to_what_stays`:** symlinks are resolved component by component before collapsing `..` when checking whether a link leaves a tool folder into `$HOME`, fixing both missed notes and false positives on links like `sym/../secret`.
- **Remote host named in `no_capable_agent` hint:** `pohunek assistant --host <host>` now rewrites the `no_capable_agent` recovery step through `for_host` so the install command explicitly names `on <host>`.

### 2026-12-29, Claude sandbox first-run theme defaults, #2968

Resolved item 4 of #2968 (Claude Code interactive TUI first-run theme prompt in
sandbox):

- **First-run defaults (`sandbox-recipe-v1`):** `[[sandbox.first_run]]` now
  accepts an optional `defaults` table of safe scalar fallbacks (booleans or
  plain printable ASCII strings of at most 64 bytes) restricted to keys listed
  in `keys`. When a declared key is absent on the host — or when the host file
  is missing, unreadable, a symlink, oversized, or not a JSON object — the
  default is written on session create; valid host values still win (see
  [Runtime packages](guides/runtime-packages.md)).
- **Claude package `2.6.1`:** verified against Claude Code `2.1.358` that
  interactive launches show `Choose the text style that looks best with your
  terminal` whenever `.claude.json` lacks `hasCompletedOnboarding: true`
  (even when `.claude/settings.json` has `theme`). The Claude sandbox recipe
  now sets `defaults = { hasCompletedOnboarding = true, theme = "dark" }` for
  `.claude.json` and copies only `theme` from `.claude/settings.json` so
  migrated non-default themes (`light`, `auto`, `dark-ansi`) are preserved
  without leaking hooks or credentials.

### 2026-12-29, Sandbox Core 3 P3b follow-ups, #2968

Resolved the three P3b follow-ups from [#2967](https://github.com/zajca/pohunek/pull/2967):

- **Sandbox login model validation:** `sandbox.login.add` now validates every
  entry in `models` before calculating the proposal digest or storing it
  (non-empty, at most 256 bytes, no leading `-`, no whitespace, control
  characters, quotes, backticks, backslashes, or braces), escaping control
  characters in refusal messages.
- **Hermes `0.20.0` sandbox hook plugin enablement:** enabled the hook-only
  `pohunek` sandbox reporter plugin statically in Hermes `1.5.0` via
  `plugins.enabled: [pohunek]` in both `config-chat.yaml` and
  `config-responses.yaml`, restoring sandbox native resume/hook reporting
  without exposing host CLI tools inside the guest (see
  [Hermes runtime package](guides/hermes-package.md)).
- **Codex global npm layouts and gateway `{model}` forwarding:** Codex `1.15.0`
  adds the verified `@openai/codex@0.164.0` global npm install layouts under
  `/usr/lib/node_modules/@openai/codex/node_modules/@openai/codex-linux-{x64,arm64}`
  and `/usr/local/lib/node_modules/@openai/codex/node_modules/@openai/codex-linux-{x64,arm64}`
  (direct native musl binaries with required `codex-code-mode-host` sibling) and sets optional `model_args = ["--model", "{model}"]` on
  `gateway` logins (appended only when a model is declared, so model-free
  `gateway` logins continue to work) while keeping `api-key` logins model-free (see
  [Codex runtime package](guides/codex-package.md)).

### 2026-12-28, Codex hook review and resume directory blockers, #2922

Added `hooks_review_prompt` and `resume_directory_prompt` (`state = "blocked"`,
`priority = 1000`, `visible_blocker = true`) to
`runtime-packages/codex/detect.toml`, with sanitized Codex 0.180.0 PTY captures
in `compat/codex/screens/regressions/`. Neither screen sets an OSC title:
the hook review screen emits OSC 7501 with `id=startup/hooks` (parsed as a
child record and ignored for root state), and the resume directory question
emits no OSC 7501 record. At 20 columns Codex truncates the hook review
heading to `Hooks need revie`, so `hooks_review_prompt` covers 30 columns and
wider; `resume_directory_prompt` covers 20 columns and wider. See
[guides/codex-package.md](guides/codex-package.md).

### 2026-12-28, live session worktree-in-use checks, #2927

`worktree.remove` and `project.remove` with `prune_worktrees` count a live
session (or a session stopped only because a move is running) as a user of a
worktree when it owns the worktree's binding, when its launch directory or
current directory lies inside the worktree (canonical paths compared by
component), or when its recorded `worktree_path` matches. The check is
re-verified atomically against live sessions and in-flight launches right
before each removal starts, so a session that changed directory out of its
worktree or started with `session new --cwd` inside an existing worktree is
refused with `worktree_in_use` and skipped by a prune. See
[concepts/worktrees.md](concepts/worktrees.md).

### 2026-12-28, sandbox switch-on, #2949

- Enabled sandboxed sessions on `x86_64` Linux daemons by filling the sandbox
  slot from `[sandbox]` in `service.toml` (defaults when absent) and resolving
  `pohunek-sandbox` and `pohunek-sandbox-guest` beside `pohunekd`. Other
  targets (`aarch64` Linux, macOS) continue to answer `off` and refuse
  `--sandbox`.
- Removed `test-util` gating from runtime sandbox plumbing (`enable_sandbox`,
  `enable_sandbox_host`, `follow`, and `idle_export_interval`) so ended and
  idle sandboxed sessions export and import work in release builds.
- Unhid `pohunek sandbox`, `session new --sandbox`, `session new --login`, and
  `session rm --discard-work` in the CLI and generated shell completions.
- Added the [sandboxed sessions guide](guides/sandboxed-sessions.md) covering
  setup, logins, what remains possible, known limits, and the exact security
  claim.

### 2026-12-27, sandbox-recipe-v1 and Claude recipe, #2949

Added the `sandbox-recipe-v1` runtime feature, descriptor parser and
install-time guards for running agent runtimes inside isolated VM sandboxes
(see [Runtime packages](guides/runtime-packages.md#sandbox-recipe)). Raised
`MAX_TOOL_DISKS` from 6 to 7 to carry an agent program disk built from allowed
system directories or core's fixed home `PROGRAM_ROOTS` (`.local/share/claude`,
`.codex/packages/standalone`, `.hermes/hermes-agent`) with credential and `.env`
exclusions. Added `guest-files.json` (mode `0600`), `Start.files` with base64
encoding (`MAX_HOST_MESSAGE_BYTES` 512 KiB, guest files at most 192 KiB), and a
symlink-safe guest writer (`O_NOFOLLOW` on every path component). Wired recipe
command, environment, launch hook contribution (`private_dir =
/run/pohunek/launch`, `config_home = None`), native resume, and guest
reference validation (preserving the first launch identity against nested
reports). Added the `[sandbox]` recipe to `runtime-packages/claude` (bumped to
`2.6.0`). `session_new_sandbox_supported` remains `false` and the store schema
stays at `27` (unchanged from `main`).

### 2026-12-27, Codex, Pi, and Hermes sandbox recipes, #2949

Added `sandbox-recipe-v1` `[sandbox]` recipes to the official Codex
(`1.14.0`), Pi (`1.7.0`), and Hermes (`1.4.0`) runtime packages (see
[Runtime packages](guides/runtime-packages.md#sandbox-recipe)). Added three
optional descriptor fields under `sandbox-recipe-v1`:
`sandbox.program[].siblings` (required sibling executables beside `exec`, used
to enforce `codex-code-mode-host`), `sandbox.login[].args` (per-login launch
argument templates, used by Pi to select the provider and model per protocol),
and `sandbox.file[].protocol` (protocol-scoped static guest files, used by
Hermes for `chat_completions` vs `codex_responses`). Fixed duplicate path
collision checks across unscoped and protocol-scoped guest files, scoped
`needs_model` to matching protocol files, and tightened guest-file placeholder
validation to reject whitespace-padded tokens while allowing structural braces
in JSON, YAML, and source files. Added a generic Python virtualenv
self-containment check refusing venvs whose interpreter or `pyvenv.cfg` `home`
points outside the resolved program root. Hermes configures
`provider: custom:pohunek` with `context_length: 64000`, `codex_responses` for
Responses logins, and offline metadata/Copilot-suppression seed files; sandbox
native resume is not enabled for Hermes `0.20.0` because materialized user
plugins start `"not enabled"` without `hermes plugins enable`.
`session_new_sandbox_supported` remains `false` and the store schema stays at
`27`.

### 2026-12-26, supervision retry isolation and startup sweep budget, #2925

The background supervision retry serves up to eight pending sessions at once
(one pass per session), so a stuck worker job holding its supervisor settle
bound no longer delays healthy sessions waiting behind it. During daemon
startup, lost-runtime process sweeps and surveys share the existing 15 s
startup budget with worker job retirements; a sweep the budget does not cover
defers its session as `reconnecting` (`runtime_supervision_unavailable`)
without retiring its job or publishing it as ended, and the background retry
finishes it with no budget. See [concepts/sessions.md](concepts/sessions.md)
and [runbooks/debug-session-runtime.md](runbooks/debug-session-runtime.md).

### 2026-12-25, sandbox logins in the CLI, #2949

- `pohunek sandbox login add|list|rm` and its alias `pohunek sandbox logout`,
  hidden from help like the other sandbox commands. A login holds the
  credential a sandboxed session uses to reach a model provider; the daemon
  keeps it and the client never holds it.
- The credential is never an argument: `--key` and `--secret` are a usage
  error and their value is never echoed. The key is read from stdin with
  `--key-stdin` or typed at a terminal that does not echo it.
- A login is confirmed in two steps: the first call proposes it and names the
  digest of the proposal, the second names that digest with `--expect` and
  carries the key. A terminal asks between the two.
- `pohunek session new --login <name>` names the login a sandboxed session
  may use. It needs `--sandbox`.

### 2026-12-24, taking sandboxed work again after an earlier take, #2949

A `sandbox.take` after a `take --uncommitted` replaces the branch when it
names exactly the snapshot that take wrote, the commit taken then is an
ancestor of the new tip, and nothing holds the branch. The outcome is
`replaced`; the old snapshot id is in `state.branch_at` and in a note. A take
without `--uncommitted` while those files are still loose replaces the
snapshot too and says they left the branch, which `--uncommitted` brings.
The branch is replaced by one compare-and-swap `update-ref --stdin`
transaction after the commit is fetched without a destination ref, so no
repository hook runs and a lost race is `sandbox_result_changed`. A branch
that a worktree holds in any way, including a bisect or a rebase's
`--update-refs`, is `sandbox_branch_checked_out`
(`crates/daemon/src/session/sandbox/take.rs`).

## 0.50.0

### 2026-12-23, session move commands and waits, #1563

Commands printed about a moved session name the host they belong to and quote
their arguments. `take-back`, `take-over`, `move allow-to` and `move
allow-from` run only on their own host, so for another host they are printed as
`on <host>, run: <command>`, and `--json` carries that host in `host`. Every
wait of `session move` and of an attached terminal ends when the move is over,
a request that waits for the owner is its own situation (`awaiting_approval`),
and pairing a host again replaces its earlier entry. See
[Moving a session to another host](guides/remote-hosts.md#moving-a-session-to-another-host).

### 2026-12-23, moving a session between hosts, #1563

- New methods `session.prepared`, `session.take_over` and `session.keep`;
  `session.remove` takes `lose_newer_work` for a moved copy that holds newer
  work ([Sessions](concepts/sessions.md#custody)).
- `move.allow_target` takes `prepare`: sessions of those repositories are sent
  to the host after each finished turn.
- `session.custody` carries `situation`, one value for each thing a person is
  told about a moved session.

### 2026-12-23, a repository git does not open, #2933

`project add` and `session new --repo` of a repository git refuses to open, for
example under `safe.bareRepository` or for another owner's directory, say git's
own reason instead of only that the path is not a git repository.

### 2026-12-23, `session new --sandbox`, #2933

- `pohunek session new --sandbox` (hidden while no release runs sandboxed
  sessions) checks the daemon first. A sandbox that only lacks its files is set
  up on the spot: a download is offered as one question on a terminal and is
  refused with `pohunek sandbox setup` in a script or inside a session.
- A sandboxed session starts from the commit checked out in the directory the
  command names, and refuses target options it cannot honour.

### 2026-12-23, a sandboxed shell session can be created, #2933

- On a daemon configured to run sandboxes, `session.new` with `sandbox` starts
  `bash` in a guest, in a clone of the base commit at the usual worktree path.
  Nothing of the daemon's environment except terminal and locale settings goes
  in, and a session with an agent runtime, secrets or a profile environment is
  refused with `sandbox_agent_unsupported`.
- Released daemons do not run sandboxes. Stop, resume, removal and taking work
  out are separate steps of the same issue.

### 2026-12-23, what leaves a sandbox when its program ends, #2933

- The guest sends the new commits, then a snapshot of the working tree without
  ignored files, but for those git's index holds, and without folders that hold
  their own repository. The
  supervisor stores the bytes without reading them. A stop of a sandboxed
  session leaves 20 s for this beside the program's grace.
- What does not come out is named: a repository below the checkout with work of
  its own, one under `.git/modules`, and a linked worktree, of the checkout or
  of any of these, with changes or with such a repository; one that lay in the
  guest's memory is named as gone where nothing staged of it lies on the disk,
  and commits of its submodules are named on their own. A worktree whose folder
  is gone and whose index holds staged files is named by its git directory. An
  ignored submodule that is tracked keeps
  its pointer in the snapshot. A commit counts as kept only when a remote on another
  computer holds it or the export carries it, and a tag dated after the session's first start counts as
  the session's own. Judging ends after half of those 20 s, fetches nothing,
  and names what it did not reach.

### 2026-12-23, what a sandboxed session starts from, #2933

- The host fetches for a sandboxed session what it fetches for a worktree: the
  base branch, `origin/<branch>` with `--from-remote`, and the ref of
  `fetch_ref`. The seed holds both histories, and the guest gets the extra ref
  under the reported name. No branch of the host is created or moved.

### 2026-12-23, the owner inside a sandbox, #2933

The program of a sandboxed session runs as the owner: their account name,
numbers and home path, with `sudo` without a password. The launch plan carries
the account; the guest writes it in place of any the image has with the same
name or number. An export writes its objects apart from the repository.

### 2026-12-23, seeds, builds and checks of a sandbox host, #2933

- A shallow clone gives a sandbox the same shallow history. A repository of
  either object format works whatever the owner's git settings say.
- The builds of a create end by a deadline and hold up no other sandbox
  operation. git fetches nothing for a seed: a partial clone that lacks objects
  is refused with the command that completes it. A host without room is refused
  before anything is built.
- A host that was set up runs its checks again by itself when a session starts
  or resumes after an update of its kernel or of Pohunek.
- `sandbox.status` gives the limits of a new session, its root image and a
  warning about a host kernel older than the fixes of known KVM escapes.
- The session disk takes the guest's flushes to the host's disk.
- A snapshot of an owner without a git name or address is committed as a fixed
  identity.
- `pohunek service install` takes the sandbox programs on Linux x86_64 only.

### 2026-12-23, resume and removal in the provider, #2933

- `pohunek-sandbox host` can ready a stopped instance again on its session disk,
  with the monitor, kernel and guest helper of the running core. It creates no
  disk: a missing disk or image refuses.
- It can also remove an instance with its session disk, once every process of
  it is gone. Reap keeps the instance record beside a kept session disk, so the
  session can run again after a lost worker.

### 2026-12-23, taking code out of a sandbox: the import jail, #2933

- What a guest exports is read only in a jail without network or
  configuration, which adds up every object before unpacking, checks the pack
  and writes a new one. The host takes the bounded answer and the named packs.

### 2026-12-23, a sandbox left without a worker, #2933

- After reconciliation the daemon ends every sandbox machine that no worker
  owns: its session is lost, ended or not registered. The session disk stays.
  `doctor` names a machine that still runs that way. The host request that lists
  running machines signals nothing and changes no file.

### 2026-12-23, export of a running sandbox, #2933

`session.diff` and a `sandbox.take` preview of a running sandboxed session ask
its supervisor (`request.sock` in the instance directory) for an export first,
and so does a session turning idle, at most once per interval. Only the export
a guest makes once its program ended marks a session fully exported.

### 2026-12-23, projects that require a sandbox, #2933

A project requires a sandbox by the owner's `project set --sandbox required` or
by `.pohunek/sandbox.toml` in a checkout or commit of its repository.
`crates/daemon/src/sandbox_policy.rs` answers it when a create starts, on the
commit about to be checked out, and before any program starts on the host. Only
the owner's `--sandbox off` sets a requirement aside, and one that cannot be met
refuses the start.

The host rules of a sandboxed session are decided by its record: no directory of
its guest is looked up on the host and none of its repository hooks runs.

### 2026-12-23, refused connections of a sandbox, #2933

`session inspect` lists what the network of a sandboxed session refused.
`egress` reports each refusal on its standard output, the supervisor keeps the
last 16 without repeats in `refusals.json` of the instance, and the daemon
reads it for the answer. A guest has the host name `sandbox`.

### 2026-12-23, removing a sandboxed session, #2933

- Removing a sandboxed session ends its machine and deletes its disk, and
  the seed no other session uses. A failed create leaves nothing behind.
- A session whose sandbox holds work that was not taken out is kept:
  `session rm` asks once at a terminal and otherwise refuses without
  `--discard-work`, and a retention sweep holds it.

### 2026-12-23, resuming a sandboxed session, #2933

- `session resume` of a stopped or lost sandboxed session starts its program
  again on the same session disk, with the files and commits of before. A
  missing session disk refuses with `sandbox_unavailable`; no blank disk takes
  its place.
- Such a session reports that it can resume, although `shell` sessions on the
  host cannot.

### 2026-12-23, seed and instance on the daemon's side, #2933

- The daemon can prepare an instance for a repository: a bare seed with the
  history of the base commit and no other ref, configuration, hook or remote,
  its disk image, the machine plan and the worker's launch.

### 2026-12-23, logout and shutdown of a sandboxed session, #2933

- A stop of a sandboxed worker's job (logout, shutdown) signals the worker
  alone (`KillMode=mixed`). The worker ends the program, the supervisor stops
  the machine with its disk synced, and only then does the job end. Its stop
  timeout covers that. Unsandboxed workers keep `KillMode=control-group`.

### 2026-12-23, stopping a sandboxed session, #2933

- A sandboxed generation gets at least 30 seconds to stop, whatever the stop
  grace of host sessions is. The program in the guest is terminated as fast as
  one on the host; the rest of the time is the guest's to sync its disk and
  power off, and the stop ends as soon as that is done.

### 2026-12-23, reviewing and taking sandboxed work, #2933

`session.diff` of a sandboxed session shows the commits and the uncommitted
changes as two labelled parts and carries `sandbox`; a terminal is shown the
guest's control characters written out. `sandbox.take` names exactly what it
would write (a name too long for the answer is shown shortened, without its
bytes), a link that leads out of the repository or into or through a submodule, or cannot
be followed, and a submodule of a listed name, are asked about at every take and
said not to be examined, a refusal prints a command that
is held to the refused state (`--expect`), and `sandbox_import_refused` says that nothing came out.
The import limits the paths a tree expands to and each session's result
repository keeps only the last commits and snapshot
(`crates/daemon/src/session/sandbox/repository.rs`).
`sandbox.take` and the diff of a sandboxed session wait up to 15 minutes unless
the caller chose a timeout; other diffs keep the ordinary one. Commands shown
for a session of a remote host name the host (those of `plugin`, `service`,
`setup`, `integration`, `daemon` and `doctor` are to be run on it), a take of a running session says
that later work is not included, `HEAD` is refused as a branch, and both work on
a bare project under `safe.bareRepository=explicit`.

### 2026-12-23, tool folders of a sandbox, #2933

A sandboxed session sees the known tool folders of the owner (Rust, Node,
Bun, uv, mise) and those of `[sandbox] read` at their own paths, each as an
overlay of a tool disk built on the host; what it writes stays on its session
disk. `crates/daemon/src/sandbox_host/tools.rs` holds the include list. Of
`~/.local/bin` it takes the links that lead into uv's folder, and `uv` and
`uvx` where they are regular files of the owner.

The places of the tool folders that can hold a credential never go in, also
through `[sandbox] read`: Cargo's `credentials` and `config` files, npm's
`etc/npmrc` and `.npmrc` of every Node version of nvm and mise, Bun's
`.npmrc` and `bunfig.toml`, uv's credential store and tool receipts (also
those below mise), pipx's metadata below mise, `pip.conf` in the prefix of
every uv and mise interpreter and environment and in the home, git's
`~/.config/git/credentials`, and `~/.config/mise`. The same places are left out
where a variable such as `CARGO_HOME` moves their folder, where a link on the
way to them leads, and below every folder of `[sandbox] read`, where a plain
`config` or `config.toml` counts only in a Cargo home (one holding `registry` or
`bin/cargo`). At any depth of such a folder the same places are recognised for
a tool home that lies there, and a file an agent keeps its login in
(`auth.json`, `.credentials.json`, `oauth_creds.json`, and every name that
starts with `.claude.json`) is left out wherever it is. A place of more than
one name shows its tool home also above the folder and behind a link to a
folder. Cargo's own three count only as a file or a link. A folder of `read`
named through links is recognised by each link on the way. Where the links of
one added folder lead stays out of every other one, under whichever name a
folder is reached. `doctor` looks at the folders under a bound and names one it
cannot read. A folder of
secrets below `.config`, `.local/share` or `.local/state` is refused where its
XDG variable moves it too. Each folder of `[sandbox] read` is judged alone: one
that does not answer, is too large or cannot be read or copied is left out and
named, and one inside a tool's folder arrives with the tool or, without it, on
its own. Where a disk has no room, added folders are dropped before the tool.
The copy a disk is written from writes through no link; an entry that changed
since it was read fails its folder only.

### 2026-12-23, work out of a sandboxed session, #2933

A sandboxed session has no working tree on the host. `session.diff` compares
trees of its result repository, and `sandbox.take`
(`crates/daemon/src/session/sandbox/take.rs`) is the only step that writes the
work into the owner's repository.

### 2026-12-22, session move content, #1563

Runtime packages can declare what a session move carries in a `[transfer]`
table (feature `transfer-v1`, see
[runtime packages](guides/runtime-packages.md#session-transfer)); the Claude
Code, Codex and Pi packages declare it. `service.toml` takes an optional
`[move]` table with the size, age and time limits of a move (see
[setup](guides/setup.md)).

A move names each reason its content cannot travel, warns about what stays and
about untracked files that look like credentials, keeps closed file permissions,
refuses a target that lacks a git filter of the worktree, and checks the size
before the agent stops ([sessions](concepts/sessions.md#custody)).

### 2026-12-22, session custody, #1563

- A session record can carry `custody`: the ownership epoch and whether this host
  may start it or give it input. A session being moved, or owned by another host,
  refuses resume, input, attach, `session adopt` and tree removal with
  `session_moving` or `session_moved` ([Sessions](concepts/sessions.md#custody)).
- New method `session.take_back` (local control socket, owner only) returns a
  moved session to this host.
- Store schema 27 adds `custody` and the `move` record kind.
- `move.peers`, `move.allow_target`, `move.allow_source` manage the move
  allow-list `move.toml`; `handover.resolve` and `handover.supersede` answer
  admitted peer daemons.
- `[transfer.trust]` says where an agent records a trusted folder; the move
  preflight reads it and answers `folder_trust_missing` or `folder_trust_unknown`.
- `handover.open` and a second connection carry a move's manifest and parts to the
  target, resumable after a cut.
- `handover.stage` imports a received move and `handover.commit` makes the
  target own the session and start it. A revoked or abandoned import is
  reverted, also after a restart.

### 2026-12-22, checkout from a seed disk, #2933

- A plan may name a checkout and a second read-only disk, the seed. The guest
  clones it on its session disk once, with the seed as alternate, removes the
  remote, and finds its work again on the next launch. `pohunek-sandbox host`
  writes a seed image from a bare repository.

### 2026-12-22, how long the daemon waits for a sandboxed launch, #2933

- A sandboxed `initialize` is answered within the daemon's answer deadline plus
  the worker's 90 s confirmation wait and its stop bounds, also when the caller
  dropped the request, so the daemon never gives up before the worker does.

### 2026-12-22, sandbox provider as a host command, #2933

- `pohunek-sandbox host` answers one request: preflight, probe, setup, prepare
  or reap. The setup record holds one stamp per checked digest, so changed
  kernel, monitor or guest helper read as not set up, and a session disk made
  earlier stays usable. `scripts/sandbox-vm.pin.toml` also pins the sizes and
  the digests of the two Firecracker programs.

### 2026-12-22, reaping a sandbox instance, #2933

- `reap` answers `Gone` only when every recorded process is known to have ended:
  a process status that cannot be read is an error, and a record without the
  jail's own process is refused. A reaped instance keeps its session disk and
  the record of its launch gate, and loses its run files.

### 2026-12-22, sandbox setup, #2933

- `sandbox.status` and `sandbox.setup`, and `pohunek sandbox status|setup`,
  hidden from help. The CLI downloads and unpacks; the daemon installs only
  files with its pinned digests and checks the host in `pohunek-sandbox host`.
  Only a test build can turn sandboxed sessions on: a released daemon reports
  `off` and refuses a setup.

### 2026-12-22, sandboxed sessions: wire and store, #2933

- `SessionNewParams.sandbox`, `SessionInfo.sandbox` and
  `ProjectInfo.sandbox_required` are on the wire, and store schema 26 keeps
  them. No daemon advertises `session_new_sandbox_supported`: a request for a
  sandbox is refused with `session_new_sandbox_unsupported`, by both clients
  before sending and by the daemon.

## 0.49.0

### 2026-12-23, repository scripts are asked about at the start, #2937

- `session new` in a terminal shows new or changed `.pohunek/` scripts and
  takes one key; `session resume` and `pohunek assistant` ask the same way.
  Starts that cannot ask leave such scripts off and say so.
- Scripts in use are allowed at the first start after the upgrade.
- `pohunek project hooks <project>` replaces the `list`, `allow` and `revoke`
  subcommands. See [worktrees](concepts/worktrees.md), the
  [setup guide](guides/setup.md) and [repo `.pohunek/`](safety/repo-pohunek.md).

### 2026-12-23, follow-ups of the repository script question, #2939

- A start or resume that is refused because of a held branch or an
  unresumable session asks no question; the rules for a removed directory at
  the upgrade and for the refusal of a required `post-create` are spelled out.
  See [worktrees](concepts/worktrees.md).

### 2026-12-22, startup retirements share one budget, #2919

- Startup reconciliation waits at most 15 s in total for worker jobs to retire,
  so a generation whose process cannot be reaped no longer keeps the daemon
  from reporting readiness within the start timeout. A retirement the budget
  does not cover is a failed one: the session stays `reconnecting` with
  `runtime_supervision_unavailable` and the background retry finishes it. See
  [sessions](concepts/sessions.md) and the
  [runtime runbook](runbooks/debug-session-runtime.md).

### 2026-12-22, caller rules for every method, #2921

- Every control method has a declared caller rule. A session whose profile sets
  `[rights] spawn_profiles` is refused the methods that change the host
  (`session_right_denied`, `reason=profile_limited`); a session without the
  list, the owner and the owner's shells keep them.
- A session launched from a bare runtime name has no profile and so no limit,
  also while the package of its runtime is disabled.
- `worktree.remove` and `project.remove` with pruning delete only worktrees of
  the calling session's descendants; a refused prune removes nothing.
- The rules are a guard rail within one operator's trust boundary, not a
  sandbox. See [trust model](safety/trust-model.md),
  [agent profiles](concepts/agent-profiles.md) and `docs/public-api.md`.

### 2026-12-22, sandbox contract and jail, #2929

New crate `crates/sandbox` (`pohunek-sandbox`): the provider contract
(`probe`, `prepare`, `launch`, `stop`, `reap`), the machine plan of one
instance, and the bubblewrap jail of the sandbox's host processes. Nothing
starts a sandboxed session yet. The jail scenarios need unprivileged user
namespaces; a host without them skips them with a message, and
`POHUNEK_SANDBOX_E2E=1` makes the skip a failure.

### 2026-12-22, sandbox network, #2929

A plan with a network policy gives the session a network without a network card.
The guest hands out stand-in addresses in its own DNS responder, sends every TCP
connection to a local listener and passes name and port to
`pohunek-sandbox egress` over vsock. There is no UDP and no ICMP.

`egress` runs in a jail with the host's network and restricts its own sockets to
IPv4, IPv6 and netlink routes before it serves, so it reaches no Unix socket of
the host. It accepts only strictly written names and addresses on the ports of
the policy, resolves names itself, and refuses an address by its class and by
the route the kernel would use: only a default route is accepted, or two IPv4
`/1` routes through one device and gateway. So this computer, home networks, a
server on the same link and every VPN that takes only a part are refused. Names
are asked with a final dot, so the hosts file is not consulted.

The jail's `/etc` is a read-only directory that holds only a copy of the host's
resolver file. The supervisor renews the copy by a rename while the session
runs, so a change of network is followed.

A process that takes over `egress` can still open TCP connections from the
host, private networks included.

### 2026-12-22, Firecracker provider and launch gate, #2929

`pohunek-sandbox` has a Firecracker provider for Linux x86_64 and a binary with
the supervisor role `run`. Setup checks the SHA-256 of every host file and that
KVM applies the CPU template of the processor vendor; a launch compares each
file's stamp. The supervisor lets the guest go on only after its report shows
neither SVM nor VMX. Nothing starts a sandboxed session yet. The Intel template
has not run on an Intel processor.

A file the launch opened and checked reaches the jail bound by its descriptor
(bubblewrap with `--ro-bind-fd`), and otherwise bound by its path under
directories only the owner can write, with the jail held until the file seen
inside has the same device and inode. The provider's readiness names which of
the two it uses. Ubuntu 24.04 uses the descriptor since its security update of
bubblewrap 0.9.0.

The supervisor records the processor bits the guest reported in the instance's
`gate.json`.

Where bubblewrap cannot create a user namespace the provider reports the reason
and a remedy; with `kernel.apparmor_restrict_unprivileged_userns=1` the remedy
is an AppArmor profile that allows `userns` for `/usr/bin/bwrap`. The remedy
has not run on an Ubuntu host.

### 2026-12-22, sandbox guest helper and session, #2929

`pohunek-sandbox-guest` is the guest's `/init`, linked statically for
`x86_64-unknown-linux-musl` and packed into the initial ramdisk. It passes the
launch gate before it mounts a disk, puts an overlay on the session disk over
the read-only root image and runs the program on a terminal of its own. The
supervisor puts its terminal into raw mode, carries input, output and resizes,
turns `SIGTERM`, `SIGINT` and `SIGHUP` into a stop with a grace period, and
exits with the program's status.

Release builds do not ship the helper or the initial ramdisk yet.

### 2026-12-22, sandbox relay and terminal filter, #2929

`pohunek-sandbox relay` runs in a jail without network that holds only its own
statically linked binary and the session's hook directory. It is the one host
process that reads a running guest: the supervisor reads only the processor
report before the launch gate and a two-byte status from the relay.

The terminal output of a sandboxed program passes an allow list: text, colours,
cursor and screen control, keyboard modes, the queries agents wait for, titles,
web links, numeric progress and program state. The clipboard, notifications,
the working directory, images, device control strings and unknown sequences are
dropped.

The guest listens at the program's `POHUNEK_WORKER_SOCKET_PATH`; the relay
passes on one line holding a JSON object per connection, of at most 64 KiB and
at a bounded rate, to the host's hook socket, where the worker admits it by
the channel it came through.

The provider reports `Missing` when a configured file is absent or the
supervisor does not start on its own.

### 2026-12-22, sandboxed launches, worker protocol 11, #2929

Worker protocol 11 adds `Initialize::sandbox` and the `sandbox` capability. A
daemon sends the field only to a connection that was granted it, so an older
worker, which would ignore it and run the program on the host, is never asked.
Workers of the previous releases are adopted as before. No released daemon sets
the field yet: there is no option that starts a sandboxed session.

For a sandboxed generation the worker's child is the supervisor, which gets the
program behind `--` and the program's environment as its own. A hook report is
admitted when the peer of its connection descends from the supervisor; the
process the report names is replaced by the supervisor's, and the journal
records the instance and `attestation = channel`.

One supervisor at a time holds an instance, and every jail holds the same
lock. A free lock shows that the jails' first processes are gone, not yet that
the machine is, so the supervisor records the monitor's processes and the
provider's `stop` and `reap` wait for them too. What has not ended is
`Uncertain`, and no second machine starts for the instance meanwhile. The daemon does not call `reap` yet; a worker that ends
closes the terminal, which stops the supervisor.

### 2026-12-22, hook-only worker socket, #2929

Each session worker listens for hook reports on a socket of its own,
`workers/<session-id>/h/hook.sock`, and `POHUNEK_WORKER_SOCKET_PATH` names it.
The control socket accepts no hook report. Workers already running keep their
single socket. See [the trust model](safety/trust-model.md).

### 2026-12-22, repository hooks run once allowed, #2930

- A checkout's `.pohunek/` hook scripts run only when the owner allowed them
  for the project (`pohunek project hooks`). The
  permission names each script by event and content, so a changed script is
  off until allowed again. Host hooks are unaffected. See
  [worktrees](concepts/worktrees.md) and the
  [setup guide](guides/setup.md).
- `--no-repo-hooks` also covers submodules, and its session diff shows
  submodules in the short form without a `-dirty` marker.

## 0.48.0

### 2026-12-21, forward-compatible runtime version probe launches untested, #2917

- A probed agent release at or beyond its declared `below` bound ("highest
  tested") but in the same major as the declared minimum now launches
  instead of being refused. `host.inspect` reports it with
  `supported: false` and `version_untested: true`
  (`AgentRuntime.version_untested`, only `true` travels on the wire), and
  the launched session carries exactly one `runtime_version_untested`
  session warning naming the probed release and the declared range.
  `pohunek doctor` reports the release as a warning instead of failing,
  and upgrade preflight treats it as supported. Below the declared
  minimum, a different major than the minimum, and a pre-release of
  `below` stay refused. The persisted warning kind bumps the store
  schema to 24 with a no-op migration.
- A runtime package can deny exact known-broken releases with
  `runtime.version_probe.deny`, gated by the `version-probe-deny-list-v1`
  runtime feature; a denied release is refused wherever it stands with
  an `agent_runtime_unsupported` error (the wire code; the constructor is
  `agent_runtime_version_denied`). `below` is now documented as
  the highest tested release rather than a hard future-release refusal
  bound; the declared range itself is unchanged and widened deliberately
  once the new release is verified. See
  [runtime packages](guides/runtime-packages.md) and
  `docs/public-api.md`.

### 2026-12-18, admission refuses a core range with no lower bound, #2829

- `cargo xtask index check-entry --stage core-floor` refuses a core range
  that has no lower bound (`<1.0`, `0.*`, `<=0.46.1`) with
  `predicate=core-lower-bound`, for runtime and context entries alike,
  before comparing the computed floor. The stage previously reported the
  compared bound as `0.0.0` under `predicate=core-floor` (or, when the
  computed floor was reachable only through that same sentinel, misattributed
  the refusal to the first-index-core guard of `core-range`), so the error a
  range without a stated floor produced named the wrong predicate. The guard
  mirrors the first-index-core rule of the `core-range` stage (0.40.0 for a
  runtime entry, 0.42.0 for a context entry); `core-range` is unchanged.
- The `[fork]` floor case is now also proven against the real loader: the
  scenario builds a vibe-shape descriptor (no `[fork]` table) and a
  0.40-shaped control, feeds both through `definition_from_archive` of a
  checked-out `v0.40.0` tree, and observes the 0.40.x loader refuse the first
  (`descriptor_invalid`: the required `[fork]` table is missing) and accept
  the second. The scenario is manual evidence (a checkout build cannot be a
  CI scenario); the CI-portable behaviour stays the `core-floor` refusal at
  `predicate=core-floor` with the computed floor 0.41.0.

## 0.47.0

### 2026-12-14, attach ownership default and in-attach claim, #2911

- A client's first attach asks for the role the daemon recommends in
  `host.inspect` as `attach_default_ownership`: `"take"` under the
  `last_wins` policy of the new `[attach] ownership` key of `service.toml`, and
  `"auto"` under `sticky`. `last_wins` is the default, so the newest attach
  takes the session and a terminal opened after a forgotten attach elsewhere is
  not left a viewer with refused geometry. The daemon never applies the policy
  itself, because it cannot tell an automatic reconnect from a fresh attach: a
  reconnect always asks for `auto` and never takes the role back, and the
  installed `attach.conf` may pin `attach_ownership` for one terminal.
- `session.claim_ownership` (`SessionClaimOwnershipParams { stream_id }`,
  `SessionClaimOwnershipResult { is_owner }`) promotes an already redeemed
  attach stream in place: the role moves in `state.clients`, the settled
  chain below the claimer is dropped the way a redeemed `take` drops it, and no
  undisplaced token or displaced-owner entry appears (#2661, #2664). An unknown
  stream and a refused claim both answer `is_owner: false`, so a guessed stream
  id reveals nothing. Capability: `session_claim_ownership_supported`.
- The attach menu grows `o  Take ownership` (the role in the header reads
  `owner` or `viewer`), and the client sends its size right after a successful
  claim, because a stream's resize is accepted only while it owns the session.
  `pohunek attach --viewer` watches a session without claiming it and conflicts
  with `--take`. `pohunek session inspect` shows an `attach_ownership` row.
  See [sessions](concepts/sessions.md) and `docs/public-api.md`.
- The new `attach_ownership` event carries the same view `session.inspect`
  reports, and the daemon publishes it whenever a role moves: a claim, a
  release, a lapsed or restored grace, a client listed or unlisted. Session
  events cannot carry the view, because a `SessionInfo` in a `session_updated`
  event names no attach ownership; a connected client therefore follows its
  own role -- a promotion after a grace lapse, a displacement by another
  client's claim -- from the event instead of reconnecting. The CLI keeps the
  menu header's `role:` row on the same event.
- The self-target refusal of the session rights rule exempts
  `session.claim_ownership` the way it exempts `session.detach`: a session that
  runs its own attach client may claim that stream, while a stream outside its
  tree stays refused and answers the unknown-id `is_owner: false` line.

### 2026-12-13, worker controller handoff on daemon shutdown, #2675

- `DaemonShutdown::run` now hands the controller leases back after the registry
  phase: once `SessionRegistry::shutdown` reports quiescent background work, it
  calls the new `SessionRegistry::hand_off_worker_controllers`, which asks every
  live `RuntimeHandle::Worker` for a `ControllerReleased` answer and reports the
  count as `DaemonShutdownReport::released_controllers`. The registry phase and
  the handoff share one `shutdown_timeout` budget measured from the start of the
  phase, so a slow registry shutdown leaves the handoff only the remainder and a
  phase that used the budget up skips the handoff with a warning: two budgets
  would let them take up to twice `registry_shutdown_ms` and overrun the margin
  the exit timeout reserves. The release is worker state, not a store write, so
  the "shutdown writes nothing more" contract holds. A worker that is gone, slow
  or refusing is logged and left to the next daemon's startup reconciliation; a
  registry shutdown whose tracked work outlived the deadline skips the handoff,
  because a watcher still running could reconnect and take the lease back.
- The handoff asks the workers concurrently (`futures::future::join_all` over
  per-worker `tokio::time::timeout_at`). The sequential form it replaced broke
  out of the loop on the first worker that did not answer before the deadline,
  so one wedged worker starved the healthy siblings behind it: they kept their
  leases until the process dropped them and the next daemon retried
  `ControllerBusy` for exactly the workers the handoff exists to free. The unit
  tests in `crates/daemon/src/session/handoff.rs` cover that case (a wedged
  worker and a refusing worker next to a healthy one: all three are asked, only
  the acknowledging one counts) and the skip path (a spent budget asks no
  worker at all).
- The handoff stays out of `SessionRegistry::shutdown` on purpose: the worker
  closes the control connection when it answers the release, so a caller that
  keeps a worker handle across a registry shutdown loses it. The in-crate restart
  fixtures (`crates/daemon/src/session/tests/native_supersede.rs`,
  `crates/daemon/src/session/package_scenarios/test_fixture.rs`) do exactly that
  to steer a worker while no daemon runs, and releasing from the registry broke
  16 of those scenarios; the documented contract there is that shutdown stops the
  watchers and its owner hands the workers over.
- The stale connection came from `spawn_worker_exit_watcher`, a cooperative task
  holding a `SessionRegistry` clone that outlives `drop(registry)`: its
  reconnect branch stopped only on the daemon shutdown token, and the worker's
  lease recheck verified the still-running peer, so the lease never lapsed. A
  daemon starting in that window retried `ControllerBusy` until
  `worker_connect_deadline` and then settled on the record alone, so the stall
  never showed in `pohunek session inspect`.
- `crates/daemon/tests/health_socket/restart_adoption.rs` (moved out of
  `crates/daemon/tests/health_socket.rs`, which is back under the file-size
  ratchet at 10797 lines): the two live restart scenarios share one
  `SubprocessWorkerLauncher` across both daemons, as a service manager outlives
  a daemon process, keep the stopped registry alive while the next daemon
  starts, and stop the first daemon through the real `DaemonShutdown::run`, so
  only the handoff frees the lease. They assert the quiescent report and
  `released_controllers == 1`, and bound the restarted daemon's startup with
  `RESTART_ADOPTION_BOUND` (5 s): a daemon that has to wait out a held lease now
  fails the scenario instead of passing about 30 s later at the
  `worker_connect_deadline` the two scenarios used to allow. The adoption itself
  measured 47-60 ms over 16 sightings, so the bound is headroom, not a slow path,
  and it stays under half the 10 s deadline the missing release has to wait out.
- `docs/architecture.md` and `docs/runbooks/durable-session-workers.md`
  describe the handoff and what a stalled `reconnecting` restart means.

### 2026-12-13, version-probe line templates, #2703

- A `line` template must not put a letter directly after `{version}`: a
  descriptor that declares one is refused when the package is validated,
  naming `runtime.version_probe.line`. Before, the pre-release token's greedy
  scan read `v1.0.0x` as `1.0.0` with the template `v{version}x` but could not
  read `v1.0.0-rc.1x` at all, so one template answered two banners differently.
  No shipped package declared such a template, and the descriptor's
  `version_probe` section in `docs/public-api.md` states the rule.
- The same section now says `line` is accepted by all three line parsers
  (`semver-line-v1`, `semver-revision-line-v1` and `semver-prerelease-line-v1`),
  not only by `semver-line-v1`, and states the exclusion of `below`'s
  pre-release line as a deliberate range rule, not as a consequence of
  pre-release precedence.
- [Agent profiles](concepts/agent-profiles.md) and
  [Declaring a version probe](guides/runtime-packages.md#declaring-a-version-probe)
  list `semver-prerelease-line-v1` when choosing a parser.
- [The Codex package guide](guides/codex-package.md) and the verification
  instructions name `crates/cli-daemon-tests/tests/codex_version_probe.rs` for
  the supported-range and banner tests, which no longer live in
  `codex_package.rs`.

### 2026-12-13, gap repaint mode reset on a stream that wrote bytes, #2728

- A repaint that follows a `Gap` is now preceded by the terminal mode cleanup
  even when the attach did not keep the terminal from a previous stream. The
  cleanup used to be gated on the kept terminal ([#2715](https://github.com/zajca/pohunek/issues/2715)),
  so a first attach whose stream set a mode and then lost the matching
  off-switch inside the dropped range kept that mode on: mouse tracking, focus
  reporting and the alternate screen a TUI quit left behind. Any output the
  client applied to the terminal now arms the cleanup, so it covers the
  session's own bytes and not only a terminal a previous stream handed over.
- `RepaintModes` in `crates/cli/src/commands/attach/resume.rs` owns the arming
  state: the construct takes the kept terminal, `output_applied` arms it, `gap`
  disarms the reset again (the off-switches it held are gone) and `repaint`
  writes the cleanup in front of a repaint fragment and keeps it out of the
  rest. Only the first fragment of a multi-fragment repaint gets the reset,
  because a reset between the fragments would switch off the modes the first
  one just set. An open attach menu owns the screen the repaint paints, so the
  cleanup joins the buffer the menu replays at its close instead of going to
  the terminal under the dialog, and only the first fragment restarts the
  shadow grid and clears that buffer: a continuation fragment carries the rest
  of the same screen, so clearing there would drop the reset and the fragments
  before it. A `Gap` ends the repaint in flight as well: the worker abandons
  the snapshot it was yielding and starts a new one, so the fragment that
  follows opens a repaint again and restarts the shadow grid and the buffer
  rather than continuing the abandoned repaint.
- `crates/cli/tests/attach_reconnect_loop.rs` pins all five halves:
  `a_gap_repaint_on_a_stream_that_wrote_output_resets_the_modes_first` asserts
  one cleanup between the live output and the repaint bytes on a stream
  without a resume point and none before that output,
  `a_gap_repaint_split_over_fragments_resets_the_modes_once` asserts one
  cleanup in front of the first fragment of a two-fragment repaint, and
  `a_gap_repaint_under_the_open_menu_keeps_the_cleanup_for_the_close` asserts
  the user sees no cleanup while the dialog is up and one in front of the
  repaint the close replays, and
  `a_gap_repaint_split_under_the_open_menu_keeps_both_fragments` asserts the
  close replays both fragments of a two-fragment gap repaint behind that
  cleanup, and
  `a_gap_mid_repaint_under_the_open_menu_replays_the_replacement_repaint`
  asserts a `Gap` in the middle of a repaint leaves the buffer with the
  replacement repaint alone, behind one cleanup. All five fail on the code
  before the fix: the first two see no cleanup at all, the next two fail the
  no-cleanup-under-the-dialog assertion (with the widening in place) or the
  close assertion (without it), and the last one replays the fragment the gap
  abandoned ahead of the replacement.

### 2026-12-13, attach stream rights, #2809

- `session.detach` and the attach-stream redeem now run the per-session
  rights check against the stream's (or token's) session, like
  `session.attach`. Detach is looked up from the stream id, so the
  session is only known when the stream is pending or active; an
  unknown id keeps the historical `detached: false` no-op.
- A denied detach returns the identical unknown-stream shape and
  leaves the stream live, so a denied caller cannot enumerate stream
  ids; the refusal is still audited. A denied redeem returns typed
  `session_right_denied` and does not consume the token, so a
  legitimate redeemer inside its TTL still succeeds. Both refusals are
  audited on `audit.session_change` as `outcome=refused` with the
  denial `reason` (the redeem under `kind=attach.stream`, the detach
  under `kind=session.detach`); stream ids are never logged.
- Minted stream ids are `a-` plus 32 lowercase hex digits from the
  operating-system entropy source, never a counter; entropy failure
  refuses the mint with `attach_stream_id_unavailable`. The protocol
  version stays 5, so older daemons and clients interoperate: an
  older daemon still mints sequential ids and skips these checks.
- The redeem pre-check treats an expired token as absent: it prunes
  expired tokens (releasing their ownership claim) before the rights
  check, so an expired id answers the typed
  `attach_not_found`/`attach_expired` and is never turned into a
  `session_right_denied` refusal of a stream that no longer exists.
- A pending-token detach (`session.detach` with a minted but not yet
  redeemed stream id) stays rights-checked in the same way; it is not
  a separate exempt path. See the attach stream section of
  `docs/public-api.md`.

### 2026-12-13, override manifest refusals name a position, #2811

- A launch through a host profile whose override detection manifest does not
  parse is refused with `invalid_profile`, which names the failure kind and, for
  a TOML error, its line and column, as `daemon.doctor` reports it. The refusal
  carries no TOML parser message, because that message echoes the offending
  manifest line with its rule id and matcher values. See
  [Agent profiles](concepts/agent-profiles.md).

### 2026-12-13, launch-claim retry off the accept loop, #2886

The session worker's launch-claim retry runs as its own task beside the accept
loop, so a slow deferred verification no longer stops the worker from accepting
a new connection. The retry still holds the session state lock for its whole run
and persists under it exactly as before; a request that needs the state lock waits
for the retry to finish, but the connection itself is accepted and its handler
runs. If a retry task ends abnormally, the accept loop clears its running
flag on the same path and the next tick retries again. See [Sessions](concepts/sessions.md) for the pending launch claim and its
retry.

### 2026-12-13, integration version names its source, #2894

- The update-after-release runbook and the Claude package guide no longer
  state a hard-coded integration asset version as the current one. Both name
  `EXPECTED_INTEGRATION_VERSION` (`crates/protocol/src/integration.rs`) as the
  source of the current value; the runbook keeps the value at the time of
  writing for an operator reading it offline. The public API likewise names
  the constant instead of repeating its number in the two places that
  described the shipped hooks. Historical entries (this log, the changelog
  history) keep the numbers of the releases they describe.

### 2026-12-13, reporter derived from the attestation proof, #2898

- `Reporter` moves from `server.rs` into `server/hook_peer.rs` with private
  fields and no constructor outside that module. `attest_hook_reporter`
  takes the wire `(pid, start_identity)` primitives and builds the
  `Reporter` inside the peer module, after the reverify / ancestry /
  start-pin / reverify sequence; it is the only place a `Reporter` is
  constructed. All seven hook arms (`identity_report`,
  `identity_release`, `subagent_start`, `subagent_stop`,
  `subagent_snapshot`, `prompt_accepted`, `notification_create`) consume
  `attested.subject()`; `apply_prompt_accepted` and
  `apply_subagent_snapshot` read the subject from the proof they already
  receive. The hook authorization paths accept only `AttestedReporter`,
  so a `Reporter` cannot be obtained from wire fields alone.
- Journaled-state reconstructions use a separate `JournaledReporter`
  type: the forwarded daemon claims in `server/forwarded_identity.rs`
  (the lease-authenticated daemon peer, not a hook peer), `identity_pins`,
  identity marks, subagent evidence, and one unit test. No hook
  authorization path accepts a `JournaledReporter`, and there is no
  conversion back to `Reporter` or `AttestedReporter`; the only
  conversion is the one-way `Reporter -> JournaledReporter` used after
  attestation to store the subject in marks and evidence.
- No behaviour change: the reporter scenarios R1, N1-N3, M2 and A1-A3 stay
  green; accepted and refused reports, rejection reasons and log events
  are unchanged. No protocol, worker-protocol, integration, schema or
  journal change.
- The `clear_exited_owner` doc in `server.rs` now states the read-time
  verification: under the lock the attested subject is validated by
  `validate_hook_process`, so a late claim from a dead owner fails there.
  The session-runtime runbook states that a peer-refused `identity_report`
  logs only `worker.identity.rejected`, with no
  `worker.identity.answered` line.

### 2026-12-13, reporter follow-ups from the #2899 review, #2901

- `apply_background` in `server.rs` takes the snapshot's `SnapshotClaim` and
  reads the sequence, the task count and the owner pair from it. The claim's
  reporter is the attested subject of the peer proof, so the same-owner check
  and the persisted `background_owner` name the process the worker verified,
  never the wire request's copy of the pair. No behaviour change: the wire
  pid and start identity the attestation binds are the same values, so
  `reporter_peer` and the subagent scenarios stay green, and no protocol,
  worker-protocol, journal or schema change is involved.
- The `clear_exited_owner` doc names both refusal points of a later claim from
  the exited owner: `attest_hook_reporter` refuses it before the state lock
  when the peer cannot be attested, and `validate_hook_process`, reached
  through `hook_claim_valid` under the lock, refuses the owner that died while
  its claim waited for the lock.
- `docs/knowledge/runbooks/debug-session-runtime.md`: the list of worker
  outcome lines now names `worker.identity.rejected` with `identity.operation`
  `subagent_start` or `subagent_stop` for a claim refused by the peer
  attestation, the hook schema admissibility or `hook_claim_valid`, and states
  that an applied start or stop legitimately writes no line because its
  outcome is the subagent row in `session inspect`.
- `config.rs` and the `worker.launch_identity.retry.drain_timeout` message
  describe the production end of an overdue retry: `pohunek-sessiond` drops
  the runtime that holds the retry task when `serve` returns, and
  `ServerHandle::terminate` is the in-process test launcher's path.
- `crates/session-worker/src/server/tests/launch_retry_off_accept.rs`: the
  tick scenario pauses the clock, holds the auto-advance inhibitor and
  advances past one retry interval while the retry is gated, so the
  one-retry-at-a-time count has a barrier instead of hoping a real tick lands;
  the shutdown-drain scenario runs `launch_retry_drain_timeout` on the paused
  clock instead of waiting out a real 10 ms budget; the failed-persist
  scenario counts the verifications of its own run at the gate and waits for
  a later increment instead of an absolute `>= 2`.

### 2026-12-12, the loader enforces the program-status authority gate, #2829

- `manifest_covered` now enforces `program-status-gate-v1`: a detection
  manifest that declares `[program_status] authority_from` or a rule with
  `below_authority = true` needs the feature in the descriptor's `requires`
  (an explicit `below_authority = false` is the same as absent),
  otherwise the package is refused with `runtime_feature_unsupported`
  naming `detect_manifest`. Before this change the feature owned the two
  keys only in the registry and the admission floor rules (ruling R3), so a
  package could use them without listing the feature and an older core
  never saw the refusal. The Phase 1 inventory of the signed plugin index
  (13 entries, digests verified) found no published archive using either
  key, so the enforcement breaks no published plugin; the core Pi, Claude
  and Codex packages already list the feature and still load. The two
  `manifest-key` rows of `fixtures/floor-rules.txt` stay: a 0.40.x core
  faults a manifest holding the keys as unknown fields before it can read
  `requires`, so admission must still raise such an entry's floor to
  0.41.0. The descriptor-keys snapshot gains the two rows under the
  feature as appends after the landing block (latest row wins); the
  landing rows stay `baseline` because the snapshot is append-only. See
  [Declaring program status](guides/runtime-packages.md#declaring-program-status).

### 2026-12-12, plugins stay forward compatible, #2835

- A plugin release stays installable on later core releases of the same
  major: its index entry's `core` range runs from the computed floor to
  the next major (`>=<floor>, <1.0.0` while core is 0.x), never to the
  next minor: at a major core release a new plugin release is required
  (the range never admits the new major), and a same-major core release
  by itself requires no plugin release.
  The release skill now makes the assistant plugin release conditional:
  it is required when the runtime API (`SUPPORTED_RUNTIME_API` or a
  required runtime feature), the descriptor/bundle schema
  (`SUPPORTED_SCHEMA`, the context descriptor shape, or the context
  reader's expected bundle shape), or the protocol
  (`PROTOCOL_VERSION`/`MIN_PROTOCOL_VERSION`, for runtime plugins)
  changes, each with its detecting check, and at a major bump (detected
  from the release bump); otherwise it is optional, decided at release
  with the decision recorded (step 9 of the release skill); moving the index
  `CORE_TAG` and admitting a new assistant release are optional
  release-time steps. See
  [Compatibility declaration](guides/plugin-repositories.md#compatibility-declaration)
  and
  [Choosing the core floor of an index entry](guides/runtime-packages.md#choosing-the-core-floor-of-an-index-entry).
  Scenarios `s7`/`s8` in `crates/cli/tests/assistant_setup_install.rs`
  prove the forward range installs on a later core minor and that a
  one-minor-capped entry is refused with the not-listed recovery
  (#2835). `scripts/release` now also diffs the plugin-facing
  `SUPPORTED_SCHEMA` and `SUPPORTED_RUNTIME_API`
  (`compat_constants`), so a release that changes either aborts until
  the notes name it, with a regression scenario in
  `scripts/tests/test_release_compat_check.py` (#2835). The installed
  package version is no longer tied to the core version in the CLI:
  `pohunek assistant` warns only when the index lists a newer package
  for this core, and `service upgrade` reports an already-current
  package as current instead of `not_published`. A frozen published-shape
  bundle fixture in `crates/knowledge/tests/` is read with the current
  reader, so a reader change that breaks published bundles goes red
  (#2835).

### 2026-12-12, compiled handler/parser id domains snapshot-guarded and `since` checked against the release record, #2840, #2851

- `host::descriptor_keys` derives one `variant:<id>` identity per compiled
  id at `integration.handler` (the union of the handlers its hook schemas
  drive, the set `is_known_hook_handler` accepts), `transcripts.parser`
  (every compiled `TranscriptParser`) and `runtime.version_probe.parser`
  (the four compiled semver parsers). The ids are validated strings, not
  serde enums, so no recorder drive could see the domain: a new id without
  a `Value` gate and its row now fires C1, a removed id fires C2, and a
  gated id's row naming a feature without a covering `Value` gate fires
  C5. Only the six ungated ids that predate the guard
  (`BASELINE_VARIANT_IDS`: `hermes-hook-v1`, `codex-hook-v1`,
  `claude-hook-v1`, `jsonl-head-v1`, `semver-v1`, `semver-line-v1`) may
  name `baseline` after the landing marker; a new compiled id needs a
  `Value` gate and a feature row, and every other post-marker `baseline`
  row is refused (C5).
- `cargo xtask snapshot-append-only` refuses a `features.txt` row a change
  appends whose `since` is not strictly greater than the highest released
  `v*` tag. Every `v<semver>` tag in the local repository counts,
  including a maintenance tag not on `main`; tags are read from local git
  and the check fails closed (a usage error) when none is present. The
  CI step fetches tags explicitly before running it. `plugin
  features-check` was verified first: it checks `requires` membership
  against the registry and does not compare `since` with tags.

### 2026-12-12, Bun 1.4 pin and SDK URL installs, #2849

- The repository Bun pin is 1.4.5 (`.bun-version`, the root `packageManager`
  and `@types/bun`, and every `bun-version:` in `ci.yml`, `release.yml` and
  `release-build.yml`, cache keys included). The SDK workspace gates run under
  it, including the pack contract's consumer install at Bun's default network
  concurrency.
- URL installs of the TypeScript SDK release assets need Bun 1.4.0 or later.
  Both `@pohunek/sdk` and `@pohunek/testkit` depend on `@pohunek/protocol`
  through its release-asset URL, and Bun before 1.4.0 can fail such an install
  with `@pohunek/protocol@<url> failed to resolve` when one parent tarball
  arrives late, although the server answers every tarball with 200. On an
  older Bun, `bun install --network-concurrency=1` resolves the tarballs
  sequentially and avoids the failure. See `docs/public-api.md` (TypeScript
  SDK Surface) and the `@pohunek/sdk` README.
- The pack contract's slow-first-response scenario is the regression guard: it
  delays the first tarball response by 500 ms and installs at default
  concurrency, the shape consumers run.

### 2026-12-12, assistant content floor at admission, #2853

- The `core-floor` admission stage computes a context entry's floor from
  the minor of its `[source] built_with` (never below 0.42.0) instead of
  the fixed first context core, and refuses, under `predicate=core-floor`,
  a context entry whose package version tracks a different minor or whose
  range admits the next major after `built_with`. A context bundle is
  markdown content written for one core minor; its signed range now says
  so, and the package version's major.minor equals `built_with`'s so a
  client that sees only the installed version knows which core minor the
  bundle describes. Selection is unchanged (highest admitted), so a host
  gets the bundle built for its core minor or the nearest older one.
  Runtime entries are unaffected: their computed floor still ignores
  `built_with`.
- The assistant release procedure records that the entry range starts at
  the released core tag's minor (`>=X.Y.0, <1.0.0` while core is 0.x), so
  the index admission's `CORE_TAG` move to the released tag runs before
  every assistant admission; a core release without a plugin release
  still keeps selecting the newest older bundle.

See [Choosing the core floor of an index entry](guides/runtime-packages.md#choosing-the-core-floor-of-an-index-entry)
and [Admission through the index](guides/plugin-repositories.md#admission-through-the-index).

### 2026-12-12, the launch note answered by the serving daemon, #2853

- The assistant launch note no longer reads a stored index copy on the
  launching host: `assistant.materialize` carries an additive `listed`
  field the serving daemon answers from its own verified stored signed
  index copy, on its own core version and platform — the version it lists
  for this core, or the cause none could be listed (`no_stored_index`,
  `expired`, `unverified`, `not_listed`, `not_listed_for_core`,
  `not_listed_for_platform`). A remote launch is answered about the
  remote host's daemon, and the note's selection is the same highest
  admitted generation the installer picks, so an older host is never
  pointed at a generation built for a newer core. When the bundle's own
  `major.minor` names a newer core minor than the serving daemon's, the
  note names the bundle's core against the daemon's and still runs the
  bundle. The launch itself opens no network connection.
  Scenarios `n2_*`, `n3_*`, `n4_*` and `n5_*` in
  `crates/cli/tests/assistant_setup_install.rs` and
  `crates/cli/tests/plugin_index_n2_install.rs` prove the generation
  selection on both boundaries, the expired-cause answer, the newer-core
  note naming both cores, and that a CLI-side stored copy is never
  consulted. See [Host setup](guides/setup.md) ("Host setup" in
  `docs/cli.md`).

### 2026-12-12, doctor package_revoked downgrade hint, #2862

- When `pohunek doctor` fails the `plugin_index` check with `package_revoked`
  for the selected version and the stored verified index admits only lower
  versions for this host's core and platform, the detail names
  `pohunek plugin install <id>@<highest admitted> --yes` followed by
  `pohunek plugin select <id> --version <highest admitted>` (by digest
  when that digest is already installed) and notes that
  `pohunek plugin update` does not downgrade. An admitted equal or higher
  version names install by id and select by version (by digest when the
  admitted digest is already installed), and an empty admitted
  set names uninstalling the delisted version (#2866). The admitted predicate is the plugin
  index selection predicate (`IndexEntry::supports`) with the daemon's own
  version reduced to its release triple, so a pre-release daemon matches
  release ranges the same way `plugin install <id>` picks a version. Nothing is
  fetched, installed or selected by doctor; the named commands run the usual
  consent (install repeats with `--yes`) and selection rules.

### 2026-12-12, doctor package_revoked hint for admitted equal/higher and empty sets, #2866

- When `pohunek doctor` fails the `plugin_index` check with `package_revoked`
  for the selected version and the stored verified index admits a higher
  version for this host's core and platform, the detail names
  `pohunek plugin install <id> --yes` followed by
  `pohunek plugin select <id> --version <highest admitted>`, never
  `pohunek plugin update <id>` (which takes an archive path and a trust
  flag and does not parse). When that admitted digest is already
  installed, the select names the digest, because selecting by version
  is refused as ambiguous whenever another digest of the same version is
  installed. When the admitted version is installed under an older
  digest the index no longer admits (the index republished that
  version), either the higher or the lower branch first names
  `pohunek plugin uninstall <id> --digest <older digest> --yes`, because
  the install is refused with `package_identity_installed` while that
  digest stays installed. When the highest admitted version equals the
  selected one under another digest, the detail names
  `pohunek plugin uninstall <id> --digest <delisted digest> --yes` first,
  then the same install and select, because the registry refuses a second
  digest of an installed id and version (`package_identity_installed`).
  A detail naming uninstalling a delisted digest adds that the profile
  pin or the session using it must be removed first, because uninstall is
  refused while referenced.
  When the verified index admits no version for this host, the detail says
  so and names `pohunek plugin uninstall <id> --version <delisted version>
  --yes`, or selecting another installed admitted version by its digest
  when one exists. The lower-only branch of #2862 keeps its install and
  the referenced clause and now also selects by digest when the admitted
  digest is installed. Nothing is
  fetched, installed, selected or uninstalled by doctor; the named
  commands run the usual consent and selection rules.

### 2026-12-12, worker query replies serialized against immediate fragment steps, #2881

- Worker-originated terminal replies (answers to cursor-position and similar
  queries) take a reply gate that a control plan holds between two fragments
  that follow each other without a delay, so a reply never lands between a
  body fragment and the fragment that follows it immediately. A program gated
  on the typed body of a single-plan input therefore reads the submit Enter
  where it belongs instead of the first byte of the reply. The gate is free
  during a fragment's `delay_after`, where a probe reply must still land
  while the plan pauses. Inputs for runtimes with a configured submit delay
  are written by the daemon as two separate one-fragment plans (body, delay,
  Enter) so the agent activity can be re-checked before Enter; a reply can
  still land in that gap, and that behaviour is unchanged.
- The attach-query scenario fixture is a single Python process that owns the
  terminal, discards until the gate byte and then until CR, reads exactly six
  reply bytes, and stays alive holding the terminal. The raw-stream marker
  reader now preserves bytes coalesced after a marker for the next read.

### 2026-12-12, hook reporter waits for the worker answer, #2882

- The Codex `session` action, the Claude `session` action and the Claude
  `release` action wait for the worker's answer on the connection they sent
  the report on, up to the remaining announced retry deadline (never less
  than the 0.5 s socket timeout), when the daemon announced a retry policy.
  Without a policy the 0.5 s bound stands, the daemon fallback keeps 0.5 s,
  and the Claude `stop` repeat of the identity report keeps 0.5 s. The
  report is never resent: a worker-route timeout still traces
  `worker_timeout` and falls back. No wire, worker-protocol, environment or
  journal change.
- Why: the worker rechecks the reporting process when it processes the
  report, so a reporter that exits after a 0.5 s timeout loses its report
  permanently (no native reference reaches the daemon). Waiting keeps the
  reporter alive until the worker decides; the worker still refuses a
  report whose reporter exited, as the worker-boundary scenarios pin.
- `EXPECTED_INTEGRATION_VERSION` and `POHUNEK_INTEGRATION_VERSION` go 19 to
  20 for every managed asset. Sessions launched after the upgrade get the
  new bytes without a reinstall; running sessions keep the script they
  launched with, and copies in a config home read as outdated until
  `pohunek integration install` runs.

### 2026-12-12, hook peer authorized before the state lock, #2885

- All seven one-shot hook arms (`identity_report`, `identity_release`,
  `subagent_start`, `subagent_stop`, `subagent_snapshot`, `prompt_accepted`,
  `notification_create`) attest the connecting peer after the request bytes
  are read and before `shared.state.lock().await`: `reverify`, the ancestry
  walk (`peer_vouches_for`), a pin of the reported `(pid, start_identity)`,
  and a trailing `reverify`. The step returns the typed `AttestedReporter`
  proof; under-lock code consumes it and runs only the state-dependent
  `validate_hook_process` (plus `root_report_from_root` where it already
  ran). Control and data streams keep their per-decision recheck. No
  protocol, worker-protocol, integration, schema or journal change.
- Consequence 1: a PTY-descendant reporter that exits during the lock wait
  keeps a report naming the PTY root (case R1; red on the old code with
  `peer_exited`). The reporter's liveness after the read is not part of the
  decision, because the peer controls its own lifetime: a recheck after the
  wait loses honest reporters without stopping a connector that hands its
  descriptor off and stays alive.
- Consequence 2: the reported process is still guarded under the lock. If
  the reported `(pid, start_identity)` exits and is reaped, or is replaced,
  during the wait, `validate_hook_process` refuses with
  `reported_process_invalid` (case N3, with a positive control). An exited
  but unreaped subject still resolves and passes, which includes the PTY
  root the worker keeps unreaped. The pid-reuse window is closed by the
  `(pid, start_identity)` pair, never by the pid alone.
- Consequence 3: on Darwin the closed-client case is settled by the
  attestation, not by `reverify` on a closed socket: a live reporter that
  drops its client end during the wait keeps its report on both operating
  systems (case M2). A foreign live peer and an exited/replaced peer are
  refused before the lock with `peer_outside_subject` / `peer_exited` and
  journal nothing (cases N1/N2; A1-A3 pin the same refusal before the lock
  for `prompt_accepted`, `subagent_start` and `notification_create`).
- `docs/public-api.md` now states the read-time verification: a reporter
  that exits before the read is refused; one that exits after the read keeps
  its report unless it is itself the named process and has been reaped. The
  shipped reporters still wait for the answer up to the announced retry
  deadline (#2882); that wait is about the worker's slow answer, not about
  keeping the reporter alive for a recheck. A peer-refused `identity_report`
  no longer logs `worker.identity.answered`: it returns through the generic
  refusal before the timed answer path, so the refusal itself is the only
  record. No contract promised one answered event per report.
- Reason order follows the move: peer reasons (`peer_outside_subject`,
  `peer_exited`, `reported_process_invalid` from the start pin) are logged
  before the under-lock schema, runtime-generation (`runtime_mismatch`) and
  phase reasons. An operator therefore sees the peer verdict first when both
  the peer binding and the generation fail; the generation verdict is unchanged
  whenever the peer attests. The wire answer stays the generic refusal, so no
  new oracle appears. The Codex package diagnostics scenario
  (`assert_private_hook_diagnostics`) connects from the test process, which is
  outside the reported process's subtree, so its first failure is now the peer
  verdict; its leak checks are unchanged.

### 2026-12-12, per-action reporter budgets, #2887

- The async Codex `model-request-pre`/`model-request-post` actions now wait
  for the worker's answer on the connection they sent the claim on, up to
  the remaining announced retry deadline (never less than the 0.5 s socket
  timeout), when the daemon announced a retry policy. Without a policy the
  0.5 s bound stands. The claim is never resent.
- The synchronous worker claims keep the 0.5 s socket bound by a named
  constant: Codex and Claude `subagent-start`/`subagent-stop`, Claude
  `prompt-submit`, the Claude turn-end snapshot and its identity repeat.
  They block the provider's next step, so waiting out the deadline would
  add seconds of visible latency under load. A late answer for these
  actions is still lost until #2885 makes the worker authorize the hook
  peer before waiting for its state lock.
- `EXPECTED_INTEGRATION_VERSION` and `POHUNEK_INTEGRATION_VERSION` go 20 to
  21 for every managed asset. Sessions launched after the upgrade get the
  new bytes without a reinstall; running sessions keep the script they
  launched with, and copies in a config home read as outdated until
  `pohunek integration install` runs. No wire, worker-protocol,
  environment or journal change.

### 2026-12-11, internal crate split, #2759

- Two internal crates now sit below `pohunek-daemon` and neither depends back
  on it: `pohunek-native-session` (`crates/native-session/`) holds the native
  session reference vocabulary, launch templates, and reference strategies;
  `pohunek-daemon-store` (`crates/daemon-store/`) holds the JSON-lines
  metadata store — session resume, worktree, and project records with
  startup schema migration. The daemon re-exports both at their historical
  paths (`pohunek_daemon::agent::…`, `pohunek_daemon::store::…`), so no call
  site changes.
- Daemon-owned policy stays in the daemon. `InputRules` never moved: its
  conversions to and from the persisted `StoredInputRules` now live in the
  daemon beside `InputRules` (`from_stored`, `with_stored_framing`); the
  store keeps `StoredInputRules` as plain data. `LaunchPin` and
  `ProfileRevision` moved to the store crate as plain data, and a
  `RuntimeDefinition` records its pin through `launch_pin()`; the keyed
  profile-revision MAC machinery stays in `agent/host/source.rs`.
  `project_id` moved with the store. The store holds its own frozen legacy
  runtime-id set (`LEGACY_BASE_RUNTIME_IDS`), pinned against the daemon's
  `RESERVED_RUNTIME_IDS` by a daemon test.
- The store's startup migration returns its own `StartupMigrationError`;
  the daemon maps it onto `DaemonError::StoreSchema` / `StoreMigration`,
  preserving the error text. Fault injection is behind the store crate's
  `test-util` feature, enabled only from the daemon's dev-dependencies.
- No persisted change: every store fixture and shape snapshot is a byte
  rename, `STORE_SCHEMA_VERSION` is untouched, and there is no protocol
  change. Editing `crates/daemon-store/src/schema.rs` now rebuilds only the
  store crate's test target instead of the whole daemon test target.

### 2026-12-11, supported upstream ranges run to the next major, #2825

- The plugin-authoring guides state the range rule for every new plugin:
  a descriptor's `version_probe` range runs to the next major release of
  `min` (`below` is that major, never the next minor), and an official
  package always declares `below`, because an omitted `below` would admit a
  new upstream major without a package release reviewing it. See
  [Declaring a version probe](guides/runtime-packages.md#declaring-a-version-probe)
  and the same rule in
  [Plugin repositories](guides/plugin-repositories.md#compatibility-declaration);
  the public API's version-probe section states it for the descriptor shape.
- The guides also state how to choose an index entry's `core` floor: the
  highest of the required runtime features' `since` versions, the first core
  accepting the descriptor's `runtime_api`, and the first core whose
  descriptor schema parses the descriptor (the `[fork]` table is required
  by cores 0.40.x and optional from 0.41.0). `built_with` is never the
  floor: it names the core tag the archive was rebuilt with at admission,
  and copying it excludes older cores that load the package. See
  [Choosing the core floor of an index entry](guides/runtime-packages.md#choosing-the-core-floor-of-an-index-entry);
  proving the floor at admission is #2829.
- `packaging/official-plugins.lock.json` is synced to the signed official
  index release `index-1796988460`: the lock now admits vibe 0.2.0
  (sha256:e624d29436885a444db9f4a758d399fe2a08812e9b052fe9ce29f0e92c791bd6),
  agy 0.1.1, cline 0.2.1, muse 0.2.1 and opencode 0.1.0, so `plugin
  lock-check` is clean and a fresh install resolves the current revision
  of every official plugin.

### 2026-12-11, admission proves the core floor, #2829

- `cargo xtask index check-entry --stage core-floor --archive <FILE>` proves
  an added entry's core floor against its archive. The stage verifies the
  archive against the entry's digest before parsing, then computes the
  floor as the highest of the first index core (0.42.0 for a context entry),
  the `since` of every feature in the descriptor's `requires`, the first
  core accepting the descriptor's `runtime_api`, and every row of the new
  daemon snapshot `crates/daemon/src/agent/host/fixtures/floor-rules.txt`
  whose condition the descriptor or its detection manifest meets. A range
  that admits a core below the computed floor is refused with
  `predicate=core-floor`; a floor above the computed one passes and prints
  both `lower_bound=` and `computed_floor=`, so a floor copied from
  `built_with` (the agy 0.1.1 case) or below the true minimum (the vibe
  0.2.0 `[fork]` case) is visible at admission instead of silent. The three
  initial floor rules all raise the floor to 0.41.0: the `[fork]` table
  0.40.x required, a non-bool `native_reference.assign_fork`, and the
  detection-manifest `authority_from` / rule `below_authority` keys. See
  [Choosing the core floor of an index entry](guides/runtime-packages.md#choosing-the-core-floor-of-an-index-entry).

### 2026-12-11, descriptor key set snapshot-guarded, #2829

- A daemon test (`host::descriptor_keys`, test-only) derives the key set
  every descriptor and detection-manifest `Raw*` type accepts by driving
  them through a recording `serde::Deserializer` and compares it with the
  append-only snapshot
  `crates/daemon/src/agent/host/fixtures/descriptor-keys.txt`: one row per
  key path with its document kind, value shape, requiredness and owning
  feature, plus a `variant:` row for every serde enum variant. Requiredness
  is decided inside the recorder by withhold drives (omitting one field at
  a time), cycles are cut by struct name, and no maximal fixture files are
  involved. The snapshot enforces C1-C7: every derived identity has a row,
  every row is derived, the latest row's status matches the derived status,
  flips to `required` are forbidden and relaxations need a `Missing` gate,
  an origin needs a covering gate, a new required key needs a newly gated
  optional parent table (a new identity, not a re-stated landing row; an
  array of tables is the parent of its item keys), and `FEATURE_REQUIRED_KEYS` paths stay `optional`
  at the serde level. The guard runs only under `#[cfg(test)]` and never
  refuses a published descriptor at load (#2835). See
  [Runtime packages](guides/runtime-packages.md) and
  [Plugin repositories](guides/plugin-repositories.md).

### 2026-12-11, daemon fixture snapshots append-only against the merge base, #2839

- `cargo xtask snapshot-append-only` runs in the `docs` CI job beside the
  file-size ratchet with the same per-event merge base: the body of
  `features.txt`, `floor-rules.txt` and `descriptor-keys.txt` — the raw
  lines from the first data line to the last non-empty line — must be
  exactly the merge-base body, so a row edited, moved, inserted above or
  deleted together with its source fails although the in-tree snapshot
  guards compare only the edited tree. Comment lines before the first
  data line and blank lines after the body may change; every other line,
  comments included, is body.
- Rule C6 of the descriptor key-set guard is decided against the merge
  base by the same check: every appended `required` row needs an
  optional ancestor row appended in the same change, of the same kind
  and origin, at a path the merge base holds no row for. A parent table
  an earlier change appended after the landing block therefore no
  longer satisfies a new required key. The in-tree guard keeps the
  structural necessary condition only and reads no version, so appends
  never turn it red for rows already in the tree. The guard stays
  test-only and never refuses a published descriptor at load (#2835).
  See [Runtime packages](guides/runtime-packages.md).

### 2026-12-10, session.detection explain and manifest diagnostics, #59

- `session.detection` returns an optional `explain` section (additive on
  protocol 5; no new request parameter, an older daemon sends none). It names
  the manifest in use (`origin` `package`, `profile_override` or `builtin`, the
  SHA-256 `digest` of its source and the `rule_count`), the `outcome`
  (`rule_matched`, `rule_suppressed`, `no_rule_matched`, `no_manifest`,
  `detection_disabled`), the `winner` with its priority, region, state and
  flags, the `suppression` reason when the winner did not decide the state
  (`skip_state_update`, `program_status_record`), the debounced `pending`
  candidate and one `rules` entry per rule with its outcome (`won`,
  `outranked`, `no_match`, `region_absent`, `composer_fact_unknown`,
  `needs_held_record`, `authority_open`). It holds rule ids, regions, numbers
  and enums only; a rule id is cut at 256 bytes. `pohunek session detection`
  prints it as an `explain:` block and `--json` passes it through; the
  TypeScript SDK has a `sessionDetection` method and generated types for it.
  See `docs/public-api.md` and the
  [session debugging runbook](runbooks/debug-session-runtime.md).
- A manifest that does not parse is now diagnosable: the package install and
  load refusal and the `daemon.doctor` checks for an override or an embedded
  manifest name the kind of failure, and the line and column of a TOML error (never the parser's message, which can quote a value or an unknown key). The text
  quotes no manifest content (no rule ids, patterns or source lines), because
  the doctor must never echo owner-authored manifest text; it is cut at 512
  bytes.

### 2026-12-10, detection manifest skip_state_update, #61

- A detection manifest rule may set `skip_state_update = true` for a viewer
  overlay. The rule is chosen by priority and hides the lower-priority rules,
  but while it wins the detector publishes nothing: the previous state, a
  pending candidate and the evidence age stay as they are, the bytes are not a
  process fallback, the staleness clock does not run and the winner is no idle
  evidence for `manifest_idle` input readiness. A held OSC 7501 record still
  publishes its own state. The key cannot be combined with `visible_blocker` or
  `overrides_program_status` (`ConflictingRuleFlags`), and a package that uses
  it lists the runtime feature `detect-skip-state-v1` (since 0.47.0), which the
  host checks against the manifest the descriptor names. See
  [runtime packages](guides/runtime-packages.md) and the arbitration table in
  `docs/architecture.md`.
- `visible_working` and `visible_idle` are not added: `overrides_program_status`
  with a plain rule and a flagged copy already covers an authoritative visible
  working or idle state.

### 2026-12-10, loss groups and recover, #423

- A lost session now records when the daemon committed the loss
  (`runtime.loss_detected_at`) and the incident it belongs to
  (`runtime.loss_group`, an `lg-` id). The losses of one daemon-start reconcile
  pass share a group; live losses share the open group while each is detected
  within `[recovery] loss_group_window_ms` (default 120000 ms) of the group's
  latest member. Both fields clear when the runtime leaves `lost`; a loss
  recorded before them is listed as ungrouped. See
  [debug a session runtime](runbooks/debug-session-runtime.md) and
  [setup](guides/setup.md).
- New read-only `session.loss_groups` lists the groups, and with `preflight`
  runs the checks of `session.resume` for each member, reporting
  `would_recover` or `not_recoverable` with the reason a resume would return.
  Host capability `session_loss_groups_supported` advertises it.
- New `pohunek session lost` lists the groups; `pohunek session recover`
  (`--group`, `--latest`, `--since` or session targets, with `--dry-run`)
  resumes the recoverable members one at a time through `session resume`. The
  operator procedure is in the durable session workers runbook, section
  "Recover a host-wide loss".
- Store schema 23 adds the two optional fields with a no-op migration from 22.
  No protocol bump; the method is additive.

### 2026-12-10, crash-recovery note, #424

- A session resumed after the host lost its runtime now receives one
  crash-recovery note, so the agent continues the interrupted work instead of
  asking what happened. The note is rendered from a closed variable set
  (`${session_id}`, `${session_name}`, `${loss_detected_at}`, `${lost_at}`,
  `${cause}`, `${cause_code}`, `${last_activity_at}`, `${recovered_at}`) and
  never from transcript content or environment values.

  ```toml
  [recovery_note]
  mode = "submit"        # off | prefill | submit; submit is the default
  template = "…"         # optional; core's one-line default when absent
  ready_grace_ms = 5000  # optional; how long to wait for an editable prompt
  ```

- `[recovery_note]` is read from `service.toml` and from an agent profile. A
  profile's table overrides the host in either direction, key by key, and is
  excluded from the profile revision, so editing it never causes
  `agent_profile_changed`. A preset may carry one too; it layers over its
  parent's.
- A caller that resumes the session itself opts out for that call:
  `recovery_note: false` on `session.resume`, or `--no-recovery-note` on
  `pohunek session resume` and `pohunek session recover`.
- The delivery never blocks or fails a resume. `session.resume` answers with
  `SessionInfo.recovery_note` as `pending` (or `disabled`), and the delivery
  settles afterwards as `prefilled`, `submitted`, `blocked` (the agent showed a
  dialog such as a trust prompt), `not_ready` (no editable prompt within the
  grace), `template_invalid` (an unknown variable; nothing is written and
  `pohunek doctor` reports the name for the host table and for every installed
  profile template), `refused` (the render holds a control byte, or a
  multi-line note on a runtime without bracketed paste), or `failed`. A
  template that can never render says `template_invalid` in the answer itself,
  because no delivery is started for it. The state is live-only: it is never
  stored, and a daemon restart ends it.
- A delivery belongs to the runtime generation it started for. A resumed
  runtime that is lost again and replaced neither receives the older note nor
  loses the state its own delivery settled, so two generations never fight over
  one session's note.
- The note is delivered only when the runtime being replaced was `lost`. A
  session resumed after a clean exit gets none, and `recovery_note` stays
  absent.
- `pohunek session recover` waits, per member, until the note left `pending`
  (bounded by the client's own 60 s budget) before it resumes the next member,
  so two agents are never typing a note at once. `recover_sessions` in the Rust
  client and `recoverSessions` in the TypeScript SDK take the same opt-out.
- No protocol bump and no store schema change: `recovery_note` on
  `SessionResumeParams` and `SessionInfo` is additive, and the note never
  reaches the durable record.
- See [sessions](concepts/sessions.md), [agent profiles]
  (concepts/agent-profiles.md), [setup](guides/setup.md) and the "Recover a
  host-wide loss" section of the durable-session-workers runbook.

### 2026-12-10, memory pressure watching and session bounds, #425

- `service.toml` takes two optional tables: `[memory_bounds]` sets the systemd
  `MemoryHigh`, `MemoryMax` and `MemorySwapMax` of each worker unit and of the
  session slice (Linux only), and `[memory_watch]` tunes the daemon's
  memory-pressure watcher. No schema bump; both are described in
  [the setup guide](guides/setup.md). Worker bounds reach new worker
  generations only, and the slice bounds apply at each daemon start.
- The daemon raises one `system` notification when the host enters a memory
  pressure level, with the dedupe key `memory_pressure:warning` or
  `memory_pressure:critical`. Only the daemon creates these keys, and they are
  not session attention. The record names the signals crossed, Shmem held by
  tmpfs, and the top sessions by id and agent kind.
- `pohunek doctor` and `daemon.doctor` gain `memory_bounds` and
  `memory_pressure`. On macOS nothing is sampled and no launchd memory bound
  is enforced.
- The durability boundary is stated in full: sessions survive closing a
  terminal and a daemon restart, crash or upgrade. They end as `lost` with
  `runtime_lost` on logout, reboot, a worker failure, or the end of the user
  service manager, see [debug a session runtime](runbooks/debug-session-runtime.md)
  and [the architecture concept](concepts/architecture.md).

### 2026-12-10, overlays, #1113

- One host can run NetBird and Tailscale together. `providers` in
  `overlays.toml` takes a non-empty list of known ids, each at most once (an
  empty list, an unknown id and a repeated id are
  `overlay_configuration_invalid`), and `[netbird]` static peers are accepted
  whenever `netbird` is listed. See
  [Run NetBird and Tailscale together](guides/tailscale.md#run-netbird-and-tailscale-together).
- On Linux with both ids, `pohunek doctor` and `daemon.doctor` report one
  `overlay_coexistence` warning: the Tailscale client drops `100.64.0.0/10`
  traffic that is not Tailscale's, which stops NetBird traffic until the rule is
  removed (`disable-linux-cgnat-drop-rule` node attribute or
  `--netfilter-mode=nodivert`). macOS never reports it.
- `overlay_host_ambiguous` for a name on two overlays offers `<overlay>:<name>`
  for each overlay that matched exactly one peer, before the `peer~` and `fqdn~`
  forms.
- `pohunek host list` and `host discover` print NAME, OVERLAY, FQDN, ROUTE,
  STATUS and VERSION and keep the rows of one machine on two overlays adjacent,
  unmerged. A failed overlay is named on stderr and a listing that left an
  overlay out is never cached as complete. `pohunek-client` adds
  `discover_hosts_report` and `collect_resolution_notes`.
- An address that both overlays report is withheld from discovery
  (`reason = address_ambiguous`) and refused for a bare name or
  `<overlay>:<selector>` with `overlay_host_ambiguous`.

### 2026-12-10, attach client stream id in session.inspect, #2792

- `session.inspect` → `attach_ownership.clients[]` entries carry `stream_id`,
  the id the client's `session.attach` returned. A client recognises itself by
  matching it against its latest attach and reads `owner` there; a reconnect
  mints a new id, so the match always uses the latest attach.
- The `owner` entry has no `stream_id`: the owner can be a `take` token that has
  not redeemed yet, and a token redeems by its id alone. An unredeemed token is
  not in `clients` either. A daemon without the field omits it, and the client
  keeps its fallback. See [sessions](concepts/sessions.md).

### 2026-12-09, plugin index on core v0.46.1 with the tier scope, #2468

- The index repository's `CORE_TAG` is `v0.46.1` (it was `v0.45.0`), and its
  wrapper passes the tier to the core: `scripts/sign-build` gives its tier to
  both `index build` calls as `--scope`, `attach-verified` passes
  `--scope verified` to `index attach` and `index verify`, and `verify-live`
  passes the scope of the tier it re-queries
  (`pohunekd/pohunek-plugin-index` pull request 30, merged as `5b739241f`).
  The two had to land together: at `v0.45.0` `index build` has no `--scope`
  argument at all, and at `v0.46.1` the three commands default to `official`
  and `index build` refuses a verified key record built as `official`
  (`crates/xtask/src/plugin_index/build.rs:223`).
- From core `v0.46.0` on, the index builds the core's `xtask` with
  `cargo build --locked -p xtask --no-default-features`. `xtask` enables the
  `libghostty` feature by default since that release, the feature links the
  prebuilt library named by `LIBGHOSTTY_VT_DIR`, and a fresh core checkout has
  none, so the plain build fails. The index repository's daily `reprove` run,
  which builds the newest core release rather than `CORE_TAG`, failed on it
  once, on 2026-12-08 when that release was `v0.46.0`; the same build would
  have stopped `sign`, `admission` and step 5 of `scripts/admit` on any 0.46
  `CORE_TAG`. All ten build sites carry the flag (`sign.yml`, `admission.yml`,
  `reprove.yml`, `scripts/sign-build`, `scripts/admit`); at `v0.45.0` it
  changes nothing, the binary is byte-identical.
- The official chain did not change. For the same tree and sequence the
  `v0.46.1` `xtask` writes the same unsigned documents and the same signed
  messages as `v0.45.0`, byte for byte, and the signature of the published
  `index-1796739998` attaches to the `v0.46.1` build and reproduces the
  published files. The merge published `index-1796783778`, the first index
  built by the `v0.46.1` `xtask`.
- The verified tier is still inert: no `keys/verified.record.json` is
  committed and `index-sign-verified` holds no secret. With `CORE_TAG` and the
  scope flag in place, that owner half is all it waits for. The verified chain
  has run only as far as `index build` with a throwaway key record; no verified
  signature has been attached, published or re-verified yet. The second tier
  directory stays in #1619.
- [The key ceremony runbook](runbooks/plugin-index-keys.md) and
  [plugin repositories](guides/plugin-repositories.md) state the current
  `CORE_TAG`, the scope arguments and the `--no-default-features` build, and
  step 9b of the release skill says what a `CORE_TAG` pull request must show
  before the owner's GO.

## 0.46.1

### 2026-12-08, upgrade test follows the Claude hook delivery, #2776

- The release-upgrade E2E reads the hook delivery the previous release uses
  instead of assuming the static one. A release before `0.46.0` writes
  `pohunek-agent-state.sh` and `pohunek-agent-notify.sh` into the Claude config
  home, so `pohunek integration install --agent claude` leaves a home the
  upgrade reinstalls; from `0.46.0` on
  (`claude-launch-hook-v1`, [#2553](https://github.com/zajca/pohunek/issues/2553))
  the daemon writes nothing there, the install reports no hook path, and the
  home stays out of the upgrade plan because it holds no hooks.
- The fake `claude` of the scenario runs the hooks the launch delivered: it
  resolves `launch-input.claude-state.sh` and `launch-input.claude-notify.sh`
  beside the hook document the launch passes with `--settings`, and falls back
  to the scripts of the config home for a previous release that installs them.
  A launch that delivers no hook fails the agent instead of reporting nothing.
- `scripts/upgrade-test --previous v0.46.0` is the pair that exercises the
  per-launch delivery, because the release under test is then the previous
  release itself (only the `+upgrade.<commit>` build metadata differs) and the
  scenario is a self-upgrade. The failure this fixed was reported as
  `/home/runner/.claude/hooks/pohunek-agent-state.sh was not installed` in
  [run 48060176272](https://github.com/zajca/pohunek/actions/runs/48060176272),
  the first main run after `v0.46.0` became `latest`.
- No product behaviour changed: the upgrade test was the only place that
  assumed a single delivery.

## 0.46.0

### 2026-12-07, the verified plugin index tier, #2467

- The plugin index has two tiers, `official` and `verified` (`IndexScope`,
  `OFFICIAL_SCOPE`, `VERIFIED_SCOPE` in `crates/package/src/plugin_index.rs`).
  `verify_index`, `verify_key_record_document` and `check_index_body` take the
  tier they expect as an explicit input instead of hard-coding `official`, and
  require the body's `scope` (`check_body`) and every key record's `scope`
  (`check_key_record`) to carry it. A verified key therefore cannot sign an
  official document and an official key cannot satisfy a verified one, and both
  scope fields sit inside the signature that covers them, so neither can be
  relabelled. The official documents, the stored `official-v1.json` /
  `official-v2.json` copies, the anchor and the channel stay byte-identical;
  the install path names `IndexScope::Official` and still refuses everything it
  refused before, proved by `the_install_path_reads_the_official_tier_only`:
  a document and key record of the verified tier are refused as untrusted and
  record nothing, while the same key and entry install under the official
  scope. `IndexError::ScopeMismatch` reports the tier the document names, or
  `None` when its `scope` names no tier, never the document's own text: the
  scope check runs before a key record's endorsement is verified, so echoing
  that string would put unauthenticated document text into the daemon log.
  `IndexVerifierState` (the high-water marks and the revoked ids) is
  tier-agnostic; if a host ever reads both tiers, it must keep one state per
  tier, or a verified sequence would gate the official one.
- `cargo xtask index endorse --scope` accepts `official` and `verified` and
  refuses any other name with the name it was given; `index build`,
  `index attach` and `index verify` take a `--scope` that defaults to
  `official`, and `index build` refuses a `--key-record` of the other tier.
  `index endorse` refuses a key id the other tier already endorses: one key
  signs one tier, which nothing in a document can show, because an official
  document carries only official records. The check is not optional and takes
  no flag: both records are published side by side in the index repository as
  `keys/official.record.json` and `keys/verified.record.json`, so the command
  reads the other tier's record beside its `--output` whatever the caller
  passes, and `--other-tier-record` only adds a record published elsewhere.
  The file name of `--output` is part of the rule the derivation relies on:
  `index endorse` refuses an output that is not named `<tier>.record.json`, or
  whose derived sibling would be the output itself, so no record can carry the
  other tier's name. The command cannot tell the index repository from another
  directory, so a record written outside it leaves the derived sibling absent
  and skips the cross-tier check; the key ceremony runbook therefore writes
  every record into `$index/keys/` and says so.
  This is what lets `pohunekd/pohunek-plugin-index` create and sign
  `keys/verified.record.json`, `verified-index-v1.json` and
  `verified-index-v2.json` in the `index-sign-verified` environment; the index
  repository side is tracked in #2468, which this change unblocks. The key
  ceremony runbook and the plugin index concept and admission guide state the
  tier model and which check enforces it.

### 2026-12-06, official plugin snapshot and release proof, #1618

- The release input is the official plugin snapshot:
  `packaging/official-plugins.lock.json` (schema 1), one entry per official
  runtime package with `repo`, `repo_id`, `tag`, `package_id`, `runtime_id`,
  `version`, `sha256`, `platforms` and `index_sequence`. The committed file is
  the four official plugins the current index publishes (`agy` 0.1.0,
  `cline` 0.2.0, `muse` 0.2.0, `vibe` 0.1.0) at index sequence 1796558076; a
  context package serves no runtime and stays out.
- `cargo xtask plugin sync-lock` takes the snapshot from the published signed
  index: it verifies the document with the daemon's own verifier against the
  committed anchor and channel file, reads each entry's `[source]` from the
  entries tree of the same `index-<sequence>` release (the signed entry carries
  no source metadata), refuses a repository, tag, digest, URL or platform list
  that differs from the signed entry, and rewrites the file atomically only
  when it changed. `cargo xtask plugin lock-check` fails when the index no
  longer authorizes a locked archive and warns when it admits a newer version.
- A hotfix leaves a package out or holds one version through the reviewed
  `packaging/official-plugins.exclusions.json` (schema 1: `action` `exclude` or
  `pin`, `package_id`, optional `version`, `reason`), never by hand-editing the
  lock. `sync-lock` refuses an unknown id, a malformed or duplicate entry, an
  unsorted list or a missing file by name, records the applied exceptions in
  the lock's `exclusions` array, and resolves a pin only to a version the
  current index still lists with the digest the previous lock records; a
  version the index dropped, or one it now lists with another digest, is
  refused by name. `lock-check` exempts a pin from the drift warning alone,
  because holding that version is why the pin exists, and keeps its revocation
  check like every other entry's. A lock with every package excluded proves
  zero plugins, so a core-only hotfix ships without the proof gate blocking it;
  an empty lock whose exclusions do not cover every runtime package the index
  publishes fails `lock-check`, because that file was truncated or emptied by
  hand rather than reviewed.
- The nightly CI tier runs `plugin lock-check`, so drift between the lock and
  the index is reported every day; `scripts/release` runs `sync-lock` in the
  release commit and checks the lock when the tree was already bumped.
- `release-evidence.yml` carries the proof protocol: `plugin-lock` (the lock
  check) and `prove` (`scripts/release-workflow/prove-plugins`: dispatch this
  repository's own `plugin-proof.yml` once per locked plugin with the run's own
  token and `actions: write`, poll every run in one loop, cancel and fail on the
  120-minute budget, verify the evidence against
  `zajca/pohunek/.github/workflows/plugin-proof.yml` at the dispatched ref and
  the locked package digest). `assemble` requires a successful proof, and the
  verdict requires the protocol of each mode.
- The proof runs from core: `.github/workflows/plugin-proof.yml` is dispatched
  per locked plugin, takes the kit bundle and the core daemon archive from the
  calling run's artifacts, reads the entry from the locked index sequence and
  verifies the plugin's own release provenance with the index's admission
  predicate (core's reusable `plugin-release.yml` at the entry's
  `[source].built_with` tag object, qualified by the source tag and commit). The
  trade-off is named in the guide: the evidence attestation is core's statement
  and restates what collect already knows, while the asset's origin stays the
  plugin repository's own statement, verified through that reusable workflow.
  The [plugin repositories guide](guides/plugin-repositories.md#release-snapshot)
  states it, the owner setup it needs (the `plugin-release-prove` environment,
  the `pohunek-release-prover` App, its variable and secret), and that the
  rehearsal now stages and deletes one prerelease outside `zajca/pohunek`.
- Step 6 of the issue (signing the locked entries into the release catalog and
  bundling their archives under `runtime/`) and the offline-install regression
  of #1011 and #1013 are not in this change: they are downstream of a proof
  that cannot run before the plugin side ships, and the catalog and the
  installer have no plugin-package contract yet.

### 2026-12-06, official package namespace rule, #1659

- A runtime package id inside the official `pohunek.` namespace installs only
  with official authorization: the signed release catalog or the signed
  official plugin index. Both local trust paths, an explicit owner digest
  (`--sha256`) and a linked developer directory (`plugin link`), refuse the
  archive with `package_id_reserved` before anything is written, a dry run
  included, and the check covers every package shape, a context or commands
  package that serves no runtime too. The error keeps the fixed message and
  recovery text of the package error contract.
- The plugin kit's isolated `smoke` and `prove` roots keep testing an
  unadmitted `pohunek.*` archive: they install their own throwaway anchor and
  index channel only beside their private copy of the daemon, and a normal
  host reads its anchor only from beside the daemon executable, so there is no
  override to add.
- The `prove --pre-install` archive is authorized by the same throwaway index
  as the proved archive instead of an owner digest, because a second version
  of a `pohunek.*` package can no longer install locally. The commands-only
  kit fixture uses a third-party package id for the same reason.
- `docs/public-api.md` names `package_id_reserved`, and the runtime packages
  guide, the plugin repositories guide, the architecture's "Runtime Packages
  and Trust" section, the plugin index concept, the recovery runbook and the
  Pi install pages describe the namespace rule.

### 2026-12-06, Codex startup screens recaptured on 0.164.0, #1960

- The Codex package's startup captures are the pinned release's own again:
  `compat/codex/screens/startup-dialogs/` (login, API-key entry, folder trust,
  incompatible settings) and `compat/codex/screens/update-popup/` were recorded
  from a real Codex 0.164.0, every launch carrying `--no-daemon`. The previous
  0.160.0 set, startup dialogs and update popup included, moved to
  `compat/codex/screens/n-1/`.
- The capture harness now covers those surfaces:
  `crates/cli/tests/codex_package/captures.rs` writes them under
  `POHUNEK_CODEX_CAPTURE_DIR` (`capture_the_real_codex_first_run_dialogs`,
  `..._folder_trust_dialogs`, `..._update_popup`), and
  `..._run_without_daemon_dialog` records the incompatible-settings dialog with
  the flag dropped, after measuring that `--no-daemon` never draws it.
- The manifest accepts both recorded releases' wording: the login third choice,
  the dropped API-key storage hint, the folder dialog's `2. Quit` and the
  settings dialog's `(recommended)` suffix. The
  `startup_incompatible_settings_prompt` rule stays for a Codex launched without
  the flag, which is the only launch that can show that dialog.

### 2026-12-06, verified-tier signing for the plugin index, #2468

- The index repository's `sign.yml` gains the verified tier beside the official
  one: `build-verified` builds the unsigned verified documents with
  `scripts/sign-build verified`, `sign-verified` runs in the environment
  `index-sign-verified` with `INDEX_SIGNING_KEY_VERIFIED` and refuses a seed
  whose derived public key differs from `keys/verified.record.json`, and
  `attach-verified` attaches and verifies the pair against the core's anchor
  and channel. `publish` uploads `verified-index-v1.json` and
  `verified-index-v2.json` into the same `index-<sequence>` release and lists
  them in `SHA256SUMS`; `verify-live` re-queries them. A failing verified chain
  never withholds a fresh official index, because `publish` is guarded on the
  official `attach` alone.
- The tier is inert by construction: `build-verified` prints `publish=false`
  and stops when `keys/verified.record.json` is not admitted, and
  `sign-verified` writes one notice and exits 0 when the environment holds no
  secret, so no run fails over the missing owner half (#2465 D1-D5).
- It has never published anything: no `keys/verified.record.json` is
  committed and `index-sign-verified` holds no secret. Completing the owner
  half alone still publishes nothing, because the workflow runs `xtask` at its
  `CORE_TAG` of `v0.45.0`, a release that knows one tier and whose `index
  build` has no scope check: `build-verified` succeeds and `sign-verified`
  really signs the verified documents with the verified key, but `attach-verified`
  then re-verifies the document through `verify_index` -> `check_key_record`
  (`crates/package/src/plugin_index.rs:796` at that tag), which rejects a key
  record whose scope is not `official`. A signature is produced and never
  published. The chain starts working when
  the index repository bumps `CORE_TAG` past `v0.45.0` to a core release that
  carries the tier-aware `index build`, and passes `--scope verified` to that
  tier's `index build`, `index attach` and `index verify`; on this core all
  three default to `official` and refuse the mismatch
  (`crates/xtask/src/plugin_index/build.rs:223`).
- Once it signs, the verified tier signs the same `official/` entries as the
  official tier: a second signature by a second endorsed key, not a second
  package list. The verified tree needs the core's `index build` to read a
  second tier directory, so it lands with #1619 and a core release.
- [The key ceremony runbook](runbooks/plugin-index-keys.md) documents the
  verified environment and secret, and
  [plugin repositories](guides/plugin-repositories.md) states what the running
  job does while the tier is unconfigured.

### 2026-12-06, SSH remote transport, #2554

- An owner can now reach a host over `ssh` instead of an overlay. The
  owner-private `~/.config/pohunek/hosts.toml` names a host's transport
  (`overlay` or `ssh`) and, for SSH, the destination, an optional user and port
  and extra `-o` options. Every connection
  of an SSH host runs `ssh -T -o BatchMode=yes -o StrictHostKeyChecking=yes -o
  ConnectTimeout=<s> [-p <port>] [-o <Key=Value>...] <destination> pohunek
  bridge`; the new `pohunek bridge` subcommand forwards its standard streams to
  the machine's owner-only daemon socket, so the remote daemon accepts an
  ordinary local owner connection. No listener is opened for an SSH host, no
  wire verb, request field or authentication mode is added, and the relay is
  untouched.
- The two decisive host key options are fixed and nothing in the file can relax
  them: `BatchMode=yes` and `StrictHostKeyChecking=yes` are sent first, OpenSSH
  keeps the first value it is given, and a command-line value wins over
  `~/.ssh/config`. That pinning covers those two keys only: `ssh` still reads the
  user's own config for the destination, and a trust key set there
  (`KnownHostsCommand`, `UserKnownHostsFile`, `HostKeyAlias`, `ProxyCommand` and
  the rest) is honoured and can change which key
  `StrictHostKeyChecking=yes` accepts, so the docs say so instead of promising
  more.
  An entry's `options` is an allowlist of the keys that cannot influence which
  host key the client trusts (`ConnectionAttempts`, `ServerAliveInterval`,
  `ServerAliveCountMax`, `TCPKeepAlive`, `IdentityFile`, `IdentitiesOnly`,
  `CertificateFile`, exported as `ADMITTED_OPTION_KEYS` with the reason each one
  is safe). Every other key is refused at load time with
  `ssh_option_not_allowed`, which names the key and never a value from the file;
  the list is an allowlist because a denylist of trust keys goes stale with the
  next OpenSSH release, and there is no opt-in that admits a refused key. A key
  the transport emits itself is refused the same way: `ConnectTimeout` is derived
  from the caller's connect budget and always sent first, so an entry value could
  only be shadowed.
  `host_configuration_invalid` and `ssh_unavailable` are the other two transport
  errors; a broken `hosts.toml` or `overlays.toml` never breaks the other route,
  and neither breaks a local command.
- Discovery is unchanged for overlay hosts: `host discover` and `host list`
  report overlay peers only, and an SSH host is never resolved on an overlay
  (nor checked for this machine's own identity there). An `--all-hosts` fan-out,
  such as `session list --all-hosts` or `notifications watch --all-hosts`, adds
  every host configured as SSH, because it is explicit configuration rather than
  a discovered peer. `pohunek bridge` refuses a remote `--host` with
  `local_only_command`, since it runs on the machine whose daemon it reaches.
- Scenarios in `crates/cli/tests/ssh_transport.rs` run the real CLI against a
  real `pohunekd` in a second home whose daemon serves its owner-only socket
  alone (`--local-only`), with a fake `ssh` that records its argv and pid and
  then runs the real `pohunek bridge`: `session new` and `session list` over
  SSH, attach with the Ctrl-] detach and a reattach, `notifications
  watch --all-hosts` across the local and the SSH host, a dropped SSH link
  during an attach, the refusal of a hostile host key option, the documented
  opt-in, and the absence of the SSH host from overlay discovery. The waits in
  those scenarios poll through `pohunek_test_support::wait::poll_until`, so the
  timing ratchet sees no real-time sleep except the one justified keystroke
  retry cadence after a link drop.

### 2026-12-05, one nextest archive extraction per checkout, #774

- `scripts/test-partitions` extracts a nextest archive once per checkout
  instead of once per invocation. After a successful list it records the
  archive's SHA-256, the digests of the extracted metadata files and the stat
  fingerprint (size, inode, mtime, ctime) of the extracted binaries in `target/nextest/extraction-provenance.json`; a later invocation
  reuses the extraction only while the record matches the archive it is given
  and the files on disk (a build that rewrote a binary invalidates it), and
  otherwise removes the record and extracts again. The heavy CI job's
  `check --parts`, `check-ignored-buckets` and `run heavy --part` steps share
  one extraction, as do `check-macos` and `run-macos`.

### 2026-12-05, Codex child row reopens from PreModelRequest, #1807

- The Codex state hook reports `PreModelRequest` as a `subagent_start` and a cancelled `PostModelRequest` as a `subagent_stop` with outcome `cancelled`, for a request that carries an `agent_id`. No worker, schema or wire change: a start newer than the recorded claim already reopens a terminal row and keeps its start time, parent and type, and a stop already carries an outcome. `EXPECTED_INTEGRATION_VERSION` and `POHUNEK_INTEGRATION_VERSION` go 18 to 19 for every managed asset (the marker is shared, so Claude homes also read as outdated until their next install), and existing Codex installs register the two hooks after a reinstall.
- Why: Codex 0.164.0, the package minimum, fires both hooks around every model request (`codex-rs/hooks/src/events/model_request.rs`). The #916 ruling left a follow-up or resumed turn unrecorded until its stop; the capture in `compat/codex/subagent-hook-sequences.json` now shows a child's `PreModelRequest` before each of its turns and a `PostModelRequest` with status `cancelled` for an interrupt that lands while a request streams. The `PreModelRequest` input has `agent_id` and `agent_type` and no `parent_agent_id`, so a reopen keeps the parent the first start recorded.
- Check 1, latency: both hooks are registered `async: true` and the trusted hash is computed with `"async":true` (the installer hashed `false` for every hook; a hash for the wrong handler leaves Codex running nothing). In Codex 0.164.0 `core/src/session/turn.rs:2689` sets `defer_tool_dispatch` when the `PostModelRequest` hook mode is `Sync`, and `turn.rs:2723` awaits a `PreModelRequest` hook before it streams the request; an async handler runs on a background task (`hooks/src/engine/dispatcher.rs`, `schedule_async_hook`). A synchronous registration is not the managed one: `integration.doctor` reports it outdated. Real Codex 0.164.0 with the installed hooks passes the `a_real_codex_*` tests of `codex_package.rs`.
- Check 2, the root: its requests carry no `agent_id`, so each request costs two hook runs (a `PreModelRequest` and a `PostModelRequest`), each one `sh` and one `python3 -I` start that sends nothing. Measured on the development host (24 cores, Python 3.14.10, 500 calls, run twice, wall time per call): 15.4 ms for a root `PreModelRequest`, 15.5 ms for a root `PostModelRequest`, so about 31 ms of host time per root request, against 6.8 ms for a bare `python3 -I -c pass`, 0.6 ms for `sh -c :` and 0.8 ms when `POHUNEK_ENV` is unset (the shell part exits). The hooks are async, so that time runs beside the request and is not added to it; a model request takes seconds. Accepted as is, with no prefilter: skipping the interpreter for a root request would mean parsing the hook input in `sh`.
- Ordering: the hooks are async, so Codex orders them against nothing (the capture shows `SubagentStop` before the `PostModelRequest` of the same turn). The worker orders claims by the sequence the script reads from `CLOCK_MONOTONIC` after its interpreter has started, about 15 ms after Codex starts the hook, not by the Codex event. Two races follow and are accepted: a `PreModelRequest` whose interpreter starts later than the rest of its request (heavy host load, or a request that ends within milliseconds) reopens a row the turn's stop already completed, and the row stays `running` until a later stop or the end of the runtime; and a cancelled or failed `PostModelRequest` that ends within about 15 ms of its own `PreModelRequest` (a stream that fails to open) can be read before it, so the row ends and is reopened and stays `running` when the turn gives up without a stop; and a cancelled or failed `PostModelRequest` read after the `PreModelRequest` of an immediately following turn shows that turn as `cancelled` until its stop. A `turn_id` carried on the claim would order both exactly; it needs a wire field and is not part of this change. A `PostModelRequest` that completed is not a claim: it ends one request, not the turn. A cancelled `PostModelRequest` that reaches a terminal row of a turn-reporting provider is recorded as one more turn with phase `cancelled`.
- Not covered, and a row stays `running` until a later stop or the end of the runtime (then `lost`): an interrupt that lands while a tool runs (the turn's last request already completed, and no hook fires on the abort; `core/src/session/turn.rs` runs `SubagentStop` only when a turn ends without a follow-up), and a child closed while its request runs. A failed request (`PostModelRequest` with status `failed`, no `SubagentStop`) is reported as a stop with outcome `failed`; a retry of the same turn fires its own `PreModelRequest` after its backoff and reopens the row, so a retried row shows `failed` for the backoff. Before this change such a follow-up turn kept the row `completed`; now it shows `running`.
- Capture: `child_model_requests` per flow in `compat/codex/subagent-hook-sequences.json` counts a child's model-request inputs by how the request ended and keeps them out of the ordered lists. `close_running_v1` does not record the cancelled count: it appeared in some captures and not in others, because the process exits under the async hook.
- Scenarios (`worker_hook_tests/subagent_sequences/model_request_scenarios.rs`, the real Codex state hook against a real worker): a follow-up or resumed turn runs from its `PreModelRequest` and completes at its stop; an interrupted request ends the row `cancelled` and it stays so when the runtime ends, and a turn after an interrupt reopens the row; root requests and a completed request claim nothing and leave no trace line. `codex_model_request_hooks_install_async_and_a_sync_registration_is_not_current` (`integration/model_request_tests.rs`) pins the async registration, its trusted hash and the outdated verdict of a synchronous one. The scenarios deliver hooks one after another, so the two races above have no scenario; the worker's ordering rules they rest on (a start or stop not newer than the recorded claim is ignored) are the existing `StaleSequence` cases.

### 2026-12-05, Codex launch-time hooks, #2553

- The `integration-codex-launch-hook-v1` runtime feature (since 0.46.0) adds
  the `codex-launch-hook-v1` handler, and the Codex package 1.11.0 names it.
  Every create and resume places `launch-input.codex-state.sh` and
  `launch-input.codex-notify.sh` (0500) in the session's private state
  directory and launches Codex with `--no-daemon -c hooks=<inline table>` after
  the profile arguments and before the native resume arguments. The table
  registers the seven managed hooks against those private scripts and carries
  their trust records under `hooks.state."/<session-flags>/config.toml:<event>:0:0"`,
  so they run trusted as Codex's own `SessionFlags` config layer, beside the
  user's `hooks.json` and `config.toml` hooks and without touching the user's
  trust records (row X3, real Codex 0.164.0,
  `a_real_codex_runs_the_users_trusted_hooks_beside_the_injected_ones`). The
  launch injects no `notify` and never uses `--dangerously-bypass-hook-trust`.
  See [Codex package: hook delivery](guides/codex-package.md#hook-delivery).
- For this handler `integration install` writes no hooks (with `--skill` only
  the skill), `status` reports `current` with no asset paths, and the doctor
  never reports `hooks_not_installed` or `install_drift`. `uninstall` removes
  the hooks, scripts and trust records an earlier install wrote, through the v1
  removal rules.
- While the launch's `hooks.json` still registers a command the v1 installer
  owned, the launch injects only `--no-daemon` (the two sets would fire every
  event twice), carries a `hook` session warning naming `pohunek integration
  uninstall --agent codex` (`--profile <name>` for a profile home), and the
  doctor reports `legacy_hooks_installed`. A user's `features.hooks = false` is
  never overridden: the launch warns and the doctor reports
  `codex_hooks_feature_disabled` as a warning. A `hooks.json` or `config.toml`
  the bounded inspection cannot read or parse gets a warning naming the file
  (doctor: `provider_config_invalid`, severity `warning`) and the injection,
  unless the earlier installer's scripts are still in the home, in which case
  the launch injects only `--no-daemon`.
- Profile arguments that set the `hooks` key through `-c` or `--config` (pair,
  `--config=`, `-c<value>`, dotted `hooks.<x>` forms) refuse the launch with the
  existing `runtime/integration_launch_arg_conflict` before a worker starts;
  other `-c` overrides pass, and a profile that carries `--no-daemon` itself is
  not given a second copy.
- `codex-hook-v1` and `codex-launch-hook-v1` with the same hook schema are
  compatible package versions, like the Claude pair. Package versions that name
  `codex-hook-v1` (1.10.0 and older, pinned in a host profile) keep the install
  path and its outdated-asset warning.

### 2026-12-05, vt100 fallback lane runs the worker and daemon scenarios, #2593

- The `terminal vt100 fallback (--no-default-features)` CI job now also runs
  the session-worker `output_snapshot` rows and the daemon
  `session_screen_links` scenarios on the vt100 model, so the shipped fallback
  keeps its worker and daemon coverage while the default build runs on
  libghostty. `screen_model_and_format_version_reach_the_session_screen_reply`
  pins the model the daemon reply reports to the build's default (vt100
  without the `libghostty` feature) instead of accepting either.

### 2026-12-05, libghostty repaint limited to the active screen, #2596

- The libghostty backend's repaint (`GhosttyScreen::state`) now formats the
  active screen rows only: `HeadlessTerminal::format_vt_active` sets the C
  formatter's `GHOSTTY_FORMATTER_OPT_SELECTION` to the cells from the top-left
  to the bottom-right of the active area, where `format_vt` covers the whole
  screen including the history the library retains. An attach or gap repaint
  therefore grows with the screen, not with the scrollback
  (`SCROLLBACK_MAX_BYTES`, 8 MiB, bounds the retained text, not the formatted
  output). Measured at the 5000-line flood of
  `crates/terminal/tests/screen_backend.rs`: 405,103 bytes before, 1,966 after.
- `ffi::Selection` mirrors `GhosttySelection`; its 40-byte size is asserted
  against the header's frozen layout instead of a probed value.
- The `resize-wrap` and `scrollback` libghostty goldens were regenerated with
  `cargo test --test screen_backend -- --ignored regenerate_golden`: their
  repaints no longer replay the rows that scrolled off. libghostty has not
  shipped in a release, so `CURRENT_FORMAT_VERSION` stays 1.

### 2026-12-05, shared host lock for unreadable-holder tests, #2710

- Test hosts only: a registry that observes the real process table takes the
  host lock of unreadable-holder tests shared, and a test that starts such a
  holder takes it exclusively. A `test-util` build of `pohunekd` takes it for
  the process lifetime on a background thread, so readiness does not wait;
  only reading process ownership markers waits for an exclusive holder. The
  release daemon does not compile this. A static guard in `xtask` fails a
  producer without the exclusive lock.

### 2026-12-05, first resumed reconnect retry line, #2712

- The attach loop decides whether a reconnect resumes from the resume memory
  the stream left, not from the empty memory the first stream started with, and
  drops the memory first on a terminal too short for the menu. The first
  reconnect of a framed attach therefore prints no stderr retry line when the
  next attach presents a resume point. A later reconnect after a stream that
  left no resume point (a gap, a new runtime identity or a cut repaint) starts
  from a snapshot and prints the line once; it is pinned by
  `a_later_reconnect_after_a_gap_prints_the_retry_line_once`.

### 2026-12-05, kept terminal modes on a snapshot reattach, #2715

- An attach onto a terminal the previous stream kept now resets the terminal
  modes before the snapshot repaint, whether or not the attach presents a
  resume point, and again before every later repaint of the same stream (a
  repaint cut by a subscriber overflow, a `Gap`, then a new repaint). A
  terminal resized below the menu minimum between two streams drops the resume
  point but keeps the cleanup debt, so the reattach used to skip the reset.
  The vt100 repaint writes keypad, cursor-key and bracketed-paste modes
  absolutely (`screen.rs`, `term.rs` in vt100 0.16.2) but never switches mouse
  tracking, mouse encoding or focus reporting off, and the alternate screen is
  only entered by the pohunek prologue (`?1049h`), never left. Those stayed on
  when the old stream had set them and the session had since turned them off.
  A repaint split over several frames gets one reset in front of its first
  frame. A raw stream answered to such an attach resets the modes before its
  first byte as well. A resumed reconnect served from the output ring still
  writes nothing.

### 2026-12-05, libghostty scrollback retention, #2722

- The libghostty-backed terminal retains 1 MiB of scrollback
  (`SCROLLBACK_MAX_BYTES`) instead of the 8 MiB inherited from the spike. No
  product surface reads history: `visible_text`, the attach and gap repaint,
  `session.screen` and `session.read` cover the active rows, and
  `session.search` scans the raw output ring. The one reader is the library's
  resize, which pushes rows into history on a row shrink and restores them on
  the grow back (probed: 4 rows shrunk to 2 and grown to 4 show `row-3`,
  `row-4` with no history and all four with it). Pages are about 400 KB and
  the limit rounds up to whole pages, so 1 MiB (about 1,050 rows of 80
  columns) is the smallest effective non-zero value. Measured on a 64 MiB
  flood into a 24x80 terminal: 11,938 rows and 8.2 MiB resident at 8 MiB,
  1,051 rows and 1.0 MiB at 1 MiB (512 KiB gives the same), 0 rows and 0.1 MiB
  at 0. The limit grows only with a product history reader or a window taller
  than the retained rows.

### 2026-12-05, libghostty links read failures, #2723

- A failed libghostty read while collecting screen links no longer panics under
  the worker's output lock. `TerminalTracker::links` returns
  `Result<Vec<ScreenLink>, SnapshotError>`, and the `AnchorScreen` view the
  OSC 8 record reads through reports a failed read instead of unwrapping it.
  A read that fails while an OSC 8 sequence is recorded latches on the tracker:
  `links` keeps returning the error, never a list that silently lacks the
  anchor, until a resize or buffer switch rebuilds the record. The worker
  answers a `terminal_snapshot` request that asks for links with a
  non-retryable `worker_runtime_fault` (`session.screen` then reports
  `session_terminal_unavailable`) instead of panicking the request. The `size()` read of the
  libghostty screen is fallible too, so `Debug` formatting of a tracker cannot
  panic. The libghostty-sys crate gains a test-only `fault-injection` feature
  that fails the reads of the calling thread, which the new
  `links_read_failure` scenarios sweep across every read position.

### 2026-12-03, spawned-daemon test isolation, #2592

- A spawned test daemon can observe the host through the same test-host
  process view as the in-process harnesses. A `test-util` build of `pohunekd`
  reads `POHUNEK_TEST_HOST_VIEW=readable` and treats a process whose ownership
  markers cannot be read as one that exited, so another test's non-dumpable
  fixture process neither refuses its `session.remove` with
  `runtime_supervision_ambiguous` nor gets signalled. Tests opt in through
  `pohunek_test_support::spawned_daemon::use_test_host_view`; a release daemon
  does not compile the switch and keeps the fail-closed production view. A
  scenario whose subject is an unreadable-marker decision must not set it.

### 2026-12-02, attach grace clock, #2635

- A disconnected attach owner's grace now lapses on the daemon's timer at the
  deadline instead of on the next ownership read. The promotion and the
  worker's role update therefore happen before a later terminal query, so a
  worker and a connected `auto` client can no longer both answer it. See
  [Sessions](concepts/sessions.md).

### 2026-12-02, provider error condition, #2656

- A turn that ended on a provider error is a session condition instead of a
  finished turn. Pi reports it on OSC 7501 (`state=error` with the error's first
  line as `msg`); the daemon maps that line to the closed reason classes
  `credential`, `rate_limit`, `overloaded` and `other`, keeps the activity at the
  closest existing state (`idle`: the program is at its prompt), reports
  `agent_error` (`class` and `at_ms`), and never puts the program's own text on
  the wire, in a log or in an error. The failure's HTTP status decides the class
  first, whether it leads the line (`Error: 401 …`) or sits in parentheses
  before a colon (`Azure OpenAI API error (401): …`, the shape Pi writes
  whenever a provider passes a prefix, also when it wraps the failure again in
  a context or compaction step); the provider's error names decide only when no
  status is named, and a number in the message is prose. A restated record keeps
  the time the class was first reported, so `agent_error_age` does not reset; a
  record the program reports again after another recorded state cleared the
  condition carries a new time, while a dialog only the screen sees hides the
  condition and returns the same one. `session.list`, `session.inspect`, the
  `agent_state` event and the `session.wait` turn progress carry the condition,
  and the client-side condition reads `error` instead of `running`, so a
  manager, a board or a tray notices without reading screens. It clears on the
  next turn and a completed turn after it keeps no stale error. The failed turn
  is a `turn_error` turn event, not a `turn_completed` one, so a watcher that
  waits on it wakes. The fields are additive, so no protocol version changes.
  Pi reports the condition in this release. Claude Code has a structured
  failure signal too, its `StopFailure` hook's typed `error`
  (`rate_limit`, `overloaded`, `authentication_failed`, `billing_error`,
  `server_error`, `max_output_tokens`, `unknown`), which already becomes a
  `turn_error`; mapping it to `agent_error` is follow-up work. See
  [Sessions](concepts/sessions.md) and the [Pi package](guides/pi-package.md).

### 2026-12-02, Claude StopFailure condition, #2668

- The managed Claude `StopFailure` hook maps the payload's typed `error` to the
  same closed `agent_error` classes Pi reports: `rate_limit` to `rate_limit`,
  `overloaded` to `overloaded`, `authentication_failed` and `billing_error` to
  `credential`, and every other value to `other`. A payload with no `error`
  sends no class, so the session shows no condition rather than a guessed
  `other`. The hook never reads `error_details` or `last_assistant_message`, so
  provider text and key material never reach the daemon, a log, an error or the
  wire. The condition follows Pi's lifecycle: present from the report until the
  next turn, cleared by a `working` edge, never stored, and
  `SessionInfo::condition()` reads `error` while it is set. The integration
  asset is version 18; `pohunek service upgrade`, or `integration install` on a
  home with installed hooks, refreshes an older reporter. See
  [Sessions](concepts/sessions.md), the [Claude package](guides/claude-package.md)
  and the `agent_error` field in `docs/public-api.md`.

### 2026-12-02, Codex pre-release probe, #2674

- The Codex package 1.10.0 declares `parser = "semver-prerelease-line-v1"` and
  lists `version-probe-prerelease-v1` in `requires`, so the build channel the
  ChatGPT desktop app bundles (`codex-cli 0.171.0-alpha.13.2`) passes the
  version check of `[0.164.0, 1.0.0)`. The parser reads the same `line`
  templates as `semver-line-v1` with a release token of
  `MAJOR.MINOR.PATCH-<prerelease>` and orders it by ordinary semver precedence:
  a pre-release sorts before the release it leads to, so `0.164.0-alpha.1` is
  below `min = "0.164.0"` and `1.0.0-alpha.1` is outside the range because
  `1.0.0` is, while the range is never widened for a pre-release of an older
  release. `min` and `below` are releases: a pre-release bound is rejected as
  an invalid descriptor. A pre-release of a supported release that sorts below
  `min` is refused with `agent_runtime_unsupported` and a message that names
  the suffix, the release it leads to and the minimum
  (`VersionRefusal::PrereleaseBelowMin`, reported by `pohunek doctor` with the
  same wording), so the operator is not sent after a broken wrapper; the
  `recover` hint says the release itself is supported. A pre-release that
  `host.inspect` reports is also read by a profile option choice's
  `min_runtime` floor, which stays a release or a revision.
  `semver-v1`, `semver-line-v1` and `semver-revision-line-v1` keep refusing
  every suffix, and `AgentRuntime.version` still reports the version as
  printed. See [the runtime package guide](guides/runtime-packages.md) and the
  version probe sections of `docs/public-api.md`.

### 2026-12-01, runtime features for a PTY-only OpenCode package, #1950

- `[placement] owned_helpers` (runtime feature `placement-owned-helper-v1`)
  declares 1 to 4 helper processes an agent starts that leave the PTY's POSIX
  session on their own, each an exact executable file name and an exact first
  argument. The worker's placement escape check leaves a declared helper, and
  any process below it, unreported while its parent chain still reaches the PTY
  child's session, and re-reads the matched process identities after its walk so
  a reused process id never excuses a process. A helper whose owner ended is
  reparented away from the generation and is reported again. See
  [Session placement](guides/runtime-packages.md#session-placement).
- `[native_reference] assigned_prefix` (runtime feature
  `assigned-reference-prefix-v1`) puts 1 to 8 bytes of `[a-z_]` in front of the
  generated reference tail, so an agent that accepts only its own id shape
  resumes with `<prefix><hyphenated uuid>`; core stores and passes the whole
  value as one argv token. The key is valid only with `strategy = "assigned"`.
  See [Generated session references](guides/runtime-packages.md#generated-session-references).

### 2026-12-01, remote attach detects a half-open overlay connection, #2539

- A remote `pohunek attach` no longer hangs when the overlay connection dies
  silently. The client sets TCP keepalive on the raw attach stream: idle and
  probe interval come from `attach_liveness_interval_seconds` and the probe
  count from `attach_liveness_timeout_seconds`, so a peer that vanished without
  a close fails the socket after about the timeout. Two new `attach.conf` keys
  carry the bounds (defaults 10 s and 30 s; the file is the one the reconnect
  settings already live in, and `pohunek setup config` installs them commented
  at their defaults). The timeout must be at least twice the interval, both are
  whole seconds of at most 32767, the pair may not ask for more than 127
  keepalive probes, and `0` turns the detection off.
- A transport failure of the attach stream now reconnects instead of ending the
  attach with an I/O error: a timeout prints
  `[pohunek] attach connection for session <id> stopped responding; reconnecting`
  on stderr, a reset or an unreachable route prints
  `[pohunek] attach connection for session <id> was reset; reconnecting`. The
  reconnect uses the existing window, interval and attempt cap, and it skips
  the detach query, which would travel the same dead path. The classification
  is scoped to the overlay transport's stream read and write errors: a framing
  or stdout failure, and a reset or a broken pipe of the local Unix socket,
  stay the fatal errors they were.
- A reattach that delivered session output starts a fresh reconnect window and
  attempt count, so a second outage later in the same attach is retried on its
  own budget instead of ending at the leftover count of the first one. At most
  eight such resets may follow each other: the daemon answers every reattach
  with a repaint, so a path that delivers the repaint and dies at once would
  otherwise reset the budget forever. A stream that outlived the liveness
  timeout (the reconnect window when the detection is off) proves the path
  forwards traffic and clears the count, so a long-running attach reconnects
  for as long as it runs instead of ending at its ninth outage.
- The client deliberately sets no Linux `TCP_USER_TIMEOUT`: it also aborts a
  peer that only advertises a zero window, which a program that does not read
  its input produces, so it would tear down a live session. The bound covers an
  idle stream; a stream whose input the daemon has not acknowledged is reported
  only when the kernel stops retransmitting (roughly fifteen minutes). The
  local unix-socket attach has no keepalive and is unchanged.
- Regression coverage: `crates/cli/tests/attach_liveness.rs` runs the built CLI
  over the overlay transport against a loopback fixture daemon; the module is
  Linux-only, because every overlay row needs the `LD_PRELOAD` interposer. One
  scenario resets the stream instead of closing it and expects a reconnect, one
  gives a reattached stream a fresh budget under a one-attempt cap and expects
  both outages retried, one delivers the repaint and resets every stream and
  expects the attach to end at `giving up` instead of reconnecting forever, one
  spends the cap with nine flaps and then keeps the stream up past the recovery
  bound and expects the attach to reconnect past it, one runs a local
  Unix-socket attach whose stream resets and expects the plain I/O error
  without a reconnect, one validates the keys (the pair, the whole-second rule
  and the `0` off switch), one keeps a receive window closed past the timeout
  and expects no teardown, and one runs in a user and network namespace with a
  packet drop on loopback and expects the kernel keepalive to report the loss
  and the attach to reattach. The row takes the unprivileged `unshare -rn`
  route, where the mapped uid keeps the run's own filesystem identity and owns
  the user namespace that grants `CAP_NET_ADMIN`, so `ip` and `nft` work and the
  hermetic fixtures stay in the runner-owned `TMPDIR` base. Ubuntu 24.04 and
  later, including the 26.04 CI runner, default to
  `kernel.apparmor_restrict_unprivileged_userns=1`, which refuses that call with
  `write failed /proc/self/uid_map: Operation not permitted`, so both workflows
  that run the shard lift the knob for their ephemeral runner before it runs;
  the `fast-tests` job of `ci.yml` and the `tests` job of `gate-tests.yml`,
  because the release gate runs the same shard. A CI run refuses the
  `sudo -n unshare -n` fallback, which runs the scenario as real root and is
  nothing a developer host exercises, so a workflow that loses the step fails
  naming it; on a developer host that fallback stays available, and a host where
  neither route works fails the row instead of skipping it, with a message
  naming both commands and the sysctl. The prerequisites (iproute2, `nftables`,
  the capability, loopback) and the wait for the client's first session byte
  each assert with the step that did not happen instead of waiting for the hang
  guard.

### 2026-12-01, Claude launch-time hooks, #2553

- The `integration-claude-launch-hook-v1` runtime feature (since 0.46.0) adds
  the `claude-launch-hook-v1` handler, and the Claude package 2.4.0 names it.
  Every create and resume places `launch-input.claude-state.sh`,
  `launch-input.claude-notify.sh` (0500) and `launch-input.claude-hooks.json`
  (0600, the only key is `hooks`) in the session's private state directory and
  launches Claude with `--settings <document>` after the profile arguments and
  before `--resume`. Claude merges hook entries across settings layers, so the
  user's own `settings.json` hooks keep running (row C3, real Claude 2.1.309,
  `a_real_claude_runs_the_user_hooks_beside_the_injected_ones`). See
  [Claude package: hook delivery](guides/claude-package.md#hook-delivery).
- For this handler `integration install` writes no hooks (with `--skill` only
  the skill), `status` reports `current` with no asset paths, and the doctor
  never reports `hooks_not_installed` or `install_drift`. `uninstall` removes
  the hooks an earlier install registered, through the v1 removal rules.
- While the launch's config home still registers a command the v1 installer
  owned, the launch injects nothing (the two sets would fire every event
  twice), carries a `hook` session warning naming `pohunek integration
  uninstall --agent claude` (`--profile <name>` for a profile home), and the
  doctor reports `legacy_hooks_installed` with the new severity `warning`,
  which never makes `ok` false. A user's `disableAllHooks: true` is never
  overridden: the launch warns and the doctor reports `claude_hooks_disabled`
  (warning: the user's choice to undo). A `settings.json` the bounded inspection cannot read or parse gets a
  warning naming the file (doctor: `provider_config_invalid`, severity
  `warning`) and the injection, unless the earlier installer's scripts are
  still in `hooks/`, in which case the launch injects nothing.
- `daemon.doctor` (`pohunek doctor`) reports those three states in
  `agent_integration_claude` as `warn` with their own remedy (the uninstall,
  removing `disableAllHooks`, repairing `settings.json`), never as `ok`
  "current" or with an `integration install` remedy.
- Profile arguments `--settings x` or `--settings=x` refuse the launch with the
  existing `runtime/integration_launch_arg_conflict` before a worker starts.
- `IntegrationFindingSeverity::Warning`, `IntegrationFindingCode::LegacyHooksInstalled`
  and `IntegrationFindingCode::ClaudeHooksDisabled` are additive; an older
  client reads them as `unknown`.
- Package versions that name `claude-hook-v1` (2.3.1 and older, pinned in a
  host profile) keep the install path and its outdated-asset warning.

### 2026-12-01, attach emits the attached session's state as OSC 7501, #2625

- `pohunek attach` writes the attached session's live agent state to its own
  (outer) terminal as OSC 7501 program-status records. The mapping is the
  daemon's detection translated one-to-one: `working` → `state=working`,
  `blocked` with a reported wait → `state=blocked:kind=…` (a blocked without a
  reported wait sends no `kind`), the first idle → `state=idle`, an idle after
  a turn → `state=done`, a session that exited or was lost → `state=error`, a
  purposeful detach → `state=clear`. Every record carries `app=pohunek` and
  the runtime id (the worker instance id) as a `runtime=` pair — a custom pair
  the protocol ignores today, because no record key can hold a runtime id: an
  `id` segment is capped at 32 bytes. Provider subagents are reported as child
  records `id=sub/<subagent-id>` with a `title` label when the provider names
  one.
- The records are the attach client's own output: they are queued with its
  other terminal output and never written into the attach stream, so they
  cannot reach the session's PTY input, and they do not touch the worker's
  OSC 7501 probe answers or the reply order of #2622. While the session
  runs, a record waits until the forwarded session output is between
  sequences (no escape sequence or UTF-8 character left open), so it never
  splits one of the agent's own sequences; only the newest pending body per
  record is kept, and one that returns to the last written body is dropped.
  The final `error` or `clear` of an ending attach is written at once. While
  the attach menu is open, records go out ahead of the session output the
  menu holds back. Records are
  written only when the client's stdout is a terminal, and a runtime id
  outside the worker identifier grammar is left out of the record. The state source is the
  control-plane subscription the client already holds (`agent_state`,
  `subagent_state`, `session_*` events) plus a `session.inspect` snapshot
  taken after the subscription is up (an `agent_state` older than the newest
  applied activity is skipped; session events carry no activity cursor, so
  once the client has one the activity of that runtime, while it is live,
  comes only from `agent_state`; a lagged subscription re-inspects) — the client never reads the
  screen. The worker does not strip OSC 7501 reports the agent itself prints:
  they pass through to the outer terminal next to the attach client's
  records.
- The emission is on by default (`attach_program_status=false` in
  `attach.conf` turns it off) because a terminal that does not implement the
  protocol ignores unknown OSCs; the off switch exists for terminals that
  misbehave.
- Regression coverage: `crates/cli/tests/attach_program_status.rs` runs a real
  session behind the real daemon and a real attach client on a pseudo
  terminal. One scenario starts from an idle shell, drives
  `working → blocked → idle` through the terminal title and checks the whole
  record stream (exact bytes, `idle` first, the driven states in order, no
  repeated record, `state=clear` on detach last); one starts a raw-mode
  recorder inside the session and proves the typed bytes arrive exactly and
  no 7501 opener reaches the session's PTY input while the records flow; one
  runs a fake agent that reports its own records, so a reported blocked kind
  rides onto the record and a missing one stays off; one stops the session
  while attached and expects exactly one `state=error`, last; one sets
  `attach_program_status=false` and sees no record at all; one runs a fake
  agent that reports working and leaves a CSI sequence open in the same
  write, and the record never lands inside that sequence. Subagent child
  records have no end-to-end scenario yet (#2646).

### 2026-12-01, replay scan widening, #2630

- A framed resume falls back to the snapshot repaint when its replay range
  holds one of the listed query shapes, matched structurally rather than as
  literal bytes: an OSC payload ending `?`, a CSI final byte `c` or `n`, a
  DECRQM `$p`, the kitty `?u` query, XTVERSION `>q`, the XTWINOPS report
  queries `11`/`13`/`14`/`15`/`16`/`18`/`19`/`20`/`21` t, a DECRQSS `$q` or an
  XTGETTCAP `+q`, beside the side-effect OSCs `52`/`9`/`777`. It replaces the
  literal scan list of #2617, so the OSC color and palette queries, the
  `OSC 7501;?` probe, `CSI ? 6 n`, the window size queries and the DCS queries
  are caught. Answerable shapes outside the list (DECID, DECRQTSR, DECRQPSR,
  XTQMODKEYS, XTSMGRAPHICS reads, DECRQCRA, kitty graphics queries) replay.
  See [Sessions](concepts/sessions.md).
- The scan starts at the escape sequence that straddles the resume point: the
  reattaching client kept its terminal, so a query whose head it received
  before the disconnect would complete from replayed tail bytes and answer a
  second time. The backward look reaches the ring start, so a head of any
  length is found; a boundary the retained bytes cannot prove clean of an
  evicted sequence head falls back to the snapshot.
- The scan reads the ring in place, so the hub lock never copies the replay
  range (up to the ring's whole history budget before this change).

### 2026-12-01, Pi launch-time hooks, #2643

- The `integration-pi-launch-hook-v1` runtime feature (since 0.46.0) adds the
  `pi-launch-hook-v1` handler, and the Pi package 1.5.0 names it with the
  `identity-prompt-v1` hook schema. Every create and resume places
  `launch-input.pi-pohunek.js` (0600) in the session's private state directory
  and launches Pi with `-e <extension>` after the profile arguments and before
  `--session-id`/`--session`. The extension is compiled into the daemon, so the
  package keeps its two descriptor files (`crates/daemon/src/integration/pi/`).
  Pi loads explicit `-e` paths beside discovered extensions and
  `--no-extensions` does not drop them, so the user's own extensions keep
  running (real Pi 1.4.0,
  `a_real_pi_loads_the_user_extension_beside_the_injected_one`). See
  [Pi package: hook delivery](guides/pi-package.md#hook-delivery).
- The extension reports from the Pi root process itself: `session_start` sends
  the native id, `input` from an interactive or RPC prompt (including the
  positional initial prompt) sends `prompt_accepted`, and `session_shutdown`
  releases the claim except on `/reload`. A `/reload` starts the extension
  runtime again and reports `session_start reload`; the old reload shutdown
  does not release, so the identity survives the reload. The worker
  verifies each report with `RootInProcess` (`identity-prompt-v1`): only the PTY
  root, only while it keeps the generation the worker started, and only when
  the kernel peer of the report is that root. The extension draws nothing and
  reports no activity, so Pi's program-status records and screen rules keep
  deciding `working`, `idle` and `blocked`.
- A repeated active-agent report that carries the same detector configuration
  no longer reconfigures the detector
  (`a_repeated_detector_config_does_not_reconfigure_the_detector`). Pi reports
  its first idle OSC 7501 record before its `session_start` identity report;
  the reconfigure that the identity report used to trigger dropped that record
  and left the session on the screen. A report that changes the agent or the
  configuration still reconfigures as before.
- For this handler `integration install` writes no hooks (`--skill` still
  installs the skill), `status` reports `current` with no asset paths,
  `uninstall` reports `not_installed`, and the doctor never reports
  `hooks_not_installed` or `install_drift`. Pi declarations add
  `[config_home] env = "PI_CODING_AGENT_DIR"`, `default = ".pi/agent"`. The
  launch handler never reads that home, so a missing or symlinked one is not a
  setup gap (`a_symlinked_launch_only_config_home_is_not_a_gap`) and a `~`
  value does not refuse a launch
  (`a_tilde_config_home_is_not_refused_at_launch`).
- A handler that injects at launch is compatible with a retained version that
  declares no integration
  (`a_pi_launch_hook_coexists_with_a_retained_version_without_an_integration`).
  A live 1.4.0 Pi session or profile pin therefore keeps its version while
  1.5.0 is selected for new sessions; `adding_or_dropping_an_integration` still
  holds for install handlers.
- Package 1.5.0 requires `integration-pi-launch-hook-v1`, so a 0.45 daemon
  refuses it through the existing feature gate; package 1.4.0 stays installable
  for pinned profiles.

### 2026-12-01, launch-process rule, #2643

- The worker's launch-process rules gain `RootInProcess` and the registry gains
  the schema `identity-prompt-v1`. Only the PTY root establishes the launch
  identity, only while it keeps the PID and kernel start identity the worker
  started, and only from a report whose kernel peer is the root itself; a
  descendant is refused (`not_root_peer`). Unlike `FrozenRootEntrypoint`, the
  rule pins no image and no command line, so an `exec` inside the root keeps
  the launch identity. The identity-and-prompt schema admits `identity_report`,
  `identity_release` and `prompt_accepted`, declares no subagent or
  notification surface, and carries provider lists of its own: `pi` for prompt
  acceptance, and the six agents every identity schema admits as a foreground
  identity, which a `pi` session may still host. `identity-v1` and
  `identity-subagent-v1` keep their rule, actions and provider lists exactly as
  they were: no shipped runtime gains a provider, `identity-subagent-v1` does
  not admit `pi` prompt acceptance, and no running session changes rule. A
  report under this rule may omit the
  kernel start identity, which the worker fills from the kernel peer; under any
  other rule an omission is refused as `start_identity_missing`. The Pi
  package 1.5.0's `pi-launch-hook-v1` handler drives the schema and its
  `-e` extension, so the daemon registry pairs it with that handler.
  See
  [hooks and launch rules](concepts/sessions.md#which-process-may-report-the-conversation-id).

### 2026-12-01, attach duration refusal, #2655

- A duration in `attach.conf` that is too large is refused with the usual
  configuration diagnostic naming the key, the offending text and the accepted
  ceiling of 9007199254740991 seconds. That covers both the values that used to
  abort the parser (`1e20`, `1e400`, `inf`) and the huge ones that fit a
  duration but used to abort the attach at its first unexpected stream close
  (`1e19`), where the retry window becomes the reconnect deadline. See
  [Sessions](concepts/sessions.md).

### 2026-12-01, double take owner, #2661

- A `take` whose token never redeems still restores the owner it displaced, and
  that now holds for a second `take` minted before the first one redeems:
  ownership keeps the displaced owners in order instead of one slot, so a
  released token cannot leave behind an owner with neither an attached client
  nor a pending token. The session keeps the still-connected owner instead of
  silently demoting every later `auto` attach to a viewer. See
  [Sessions](concepts/sessions.md).

### 2026-11-30, detached reply order is a contract, #2622

- While detached, the worker writes every reply it owes the program — the OSC
  7501 probe reply and the basic-query replies (DA1/DSR 5/CPR, #2535) — in
  the order the requests arrived in the output stream, from one queue and one
  writer task. A real terminal answers in arrival order; the order matters to
  real programs.
- The measured case: pi 1.4.0 sends `ESC]7501;? ESC\` and `ESC[c` in one
  startup burst, and never announces `OSC 7501;state=idle` when the DA1 reply
  is processed before the probe reply (raw-PTY trace, 3/3 runs, 30 s window;
  probe-first or probe-only announces at ~0.2 s). With the old
  queries-first queue the DA1 reply always overtook the probe reply, pi
  skipped the announcement, and the detached session's first idle was decided
  by screen heuristics (`state_source=screen`) instead of `osc_progress` —
  the red Pi/Claude locked-release package jobs on the first push of #2622.
- Regression coverage without the real agent: one input chunk with probe+DA1,
  DA1+probe, and probe+DSR5+DA1 must produce replies in request order
  (`crates/session-worker/tests/terminal_queries.rs`); the probe-first rows
  fail on the pre-fix head, the DA1-first row passes on both.

### 2026-11-30, remote read deadlines, #2626

- A single-shot read-only call now runs on a short budget from `overlays.toml`:
  `read_connect_timeout_ms` (default 1500) for connection setup and remote
  resolution and `read_deadline_ms` (default 3000) per daemon request. This
  covers `session list`, `session inspect`, `session screen`, `session
  detection`, `host inspect`, `host governance inspect`, `notifications list`,
  `health`/`status` and `project list`; waiting and streaming calls keep their
  existing budgets. The name lookup `session inspect`, `session screen` and
  `session detection` run before the read resolves on the read connection too,
  so a black-holed peer ends at the read deadline instead of the 5 s defaults. A paged read spends the deadline per page, never as one
  total. Every other command keeps the client defaults, and its
  own-overlay-name check too: a provider slower than the read budget never cuts
  a mutation (`stop`, `rm`, `input`, `resume`, `resize`, `metadata`, `rename`,
  `adopt`, `session new --host`, `host command run`) or a waiting call. A local
  command, read or mutation, never loads `overlays.toml` and keeps the 5 s
  client defaults, so an invalid file cannot break it. A peer that
  accepts a connection and never answers ends with `request_timeout` at the read
  deadline; a provider that outlasts the connect budget during resolution fails
  under its own `<provider>_state_unavailable` code naming the budget, not with
  a daemon response timeout.
- A peer whose overlay state is `Disconnected`, or `Connecting` for longer than
  `connecting_stale_secs` (default 10, measured on the provider's
  `lastStatusUpdate`/`lastSeen` against the time the snapshot was taken), fails
  before dialing with `host_unreachable` and the observed state in the message.
  `Idle` peers stay dialable.
- One CLI invocation reads `netbird status` once and shares the stamped snapshot
  across every host it resolves; a command that outlives
  `connecting_stale_secs` (a long `attach` or `wait`) reads the provider again
  instead of holding a frozen view. The refresh age is judged on a monotonic
  clock (`SharedStatus::with_clock`), so a wall clock that steps backwards
  cannot freeze the snapshot; only the peer-state age stays on the wall clock,
  because it compares the provider's own timestamps. The snapshot and the
  direct spawn live in the CLI layer: a registry built from `OverlayConfig` alone
  (the daemon, the SDK) has no snapshot, observes every provider read, and keeps
  the `/bin/sh` supervisor that the daemon's probes and Tailscale use. A CLI
  killed abruptly while its probe runs leaves that one provider process to end
  on its own.
- `pohunek session list --all-hosts` queries `local` and every discovered peer
  in one process, each under the per-request read deadline, and reports one
  `ok.hosts` entry per host: `host_id`, `transport_target`, `ok`, `elapsed_ms`,
  then `sessions` or `error_code`/`last_error` (one value, not three optional
  fields). One unreachable host never fails the command.
- The three new keys are additive: `deny_unknown_fields` makes a binary from an
  older release refuse an `overlays.toml` that sets one of them, and its daemon
  will not start, so a rollback must drop them from the file first (same
  precedent as `status_timeout_secs`).

### 2026-11-29, ratchets, #2181

The fourth timing ratchet, `crates/xtask/tests/production_deadline_ratchet.rs`,
flags a test that arms a named production deadline on the real clock. Its
registry holds the budget-named `Duration`/`_ms` constants of `crates/*/src`
below the hang guard (harvested automatically, never `crates/test-support`)
plus every item a `// production-deadline: #<issue> <reason>` comment marks: a
constant the harvest cannot see, or a carrier `fn` that takes a marked
deadline to the ambient clock, so a test that calls the carrier runs it. A valid
marker that names no item (a doc comment or an attribute line in between) is
itself a failure, like a malformed one. A finding is a registered constant in a
`tokio::time::timeout` first argument, in a `sleep(..)`/`sleep_until(..)`
argument, on the right-hand side of a budget-named field, assignment,
`const`/`static` or `let` binding, in the argument position of a budget-named
parameter of a call to a same-file `fn` (the `capabilities.rs` probe shape
`run_semver_probe(&tool, VERSION_PROBE_TIMEOUT, .., &Instant::now)`; exempted by
`start_paused` unless the call also hands that fn's clock parameter the ambient
`Instant::now`, and not a finding at all when it hands an injected clock), or a
registered carrier in call position — plus every call in test code of a
test-local `fn` whose own body holds such a finding, chains included (the call
inherits the helper's clock: only an all-tokio-timer helper body is virtualized
by the caller's `start_paused`). A budget-named field, parameter or argument
counts only where the same file arms a clock (`Duration::from_*`, an `Instant`,
`tokio::time::timeout`/`sleep`, `sleep_until`, `thread::sleep`); a config-only
budget a test only serializes or validates, in a file that never arms a clock,
is not a finding (the fixture
`a_config_only_budget_field_is_not_flagged_but_the_armed_one_is`).
A `start_paused = true` item exempts tokio
timers and such deadline arguments, but never a carrier (the real carrier runs
on the std clock with a blocking run) and never `thread::sleep`.
The per-file baseline may only go down; a test that legitimately arms a
production deadline on the real clock takes the usual
`// timing-allowed: #<issue> <reason>` escape.

Inside test code the marker still registers the `const`/`static` it names, but
never an `fn`. That is what makes the named-constant timer shape governable:
the record-only `RECORD_WINDOW` of `crates/cli/tests/claude_package.rs` — the
constant that slipped past the literal deadline ratchets because a timer
argument names no literal — opts itself into the registry by marker, and its
one real-clock arming takes the `timing-allowed` escape (#495). An unmarked
test-defined budget stays outside the registry: the test chose that budget,
and marking it is the deliberate step that puts its timer and budget uses
under the ratchet.

Names and calls resolve to what the file itself defines, so a lexical scan
does not count a namesake: a name the file defines itself (a `const`/`static`/`fn`
anywhere in it) shadows the cross-file registry unless that same file
registers the name (its own marker, or its own production harvest) — the local
`SWEEP_GRACE` of `crates/daemon/tests/systemd_durable_worker.rs` is not the
`SWEEP_GRACE` of `crates/cli/src/service/settings.rs`. A call resolves to the
defining item: an associated `fn` counts only through its own impl block
(`Fixture::new` never makes `Vec::new`/`Command::new` count), and a method
call `.name(` only when the file defines or imports no other item of that name.

What the ratchet flags and what it does not, per the two #2181 shapes. A
test-local `fn` whose body arms a real-clock deadline is a helper and its
callers are flagged (chains included, the call inheriting the helper's clock;
the `Rig::start` -> `Rig::start_with` fixture mirrors the chain of
`crates/daemon/tests/health_socket/project_candidates.rs`). The pre-existing
call sites are flagged: a test that calls the marked carrier by name (the
`validate_definition_launch` call sites, from daaf6049a) and one that hands the
constant to a budget-named parameter of a same-file `fn` (the
`capabilities.rs:1576` probe call, from b26d8edf1). The #2111 shape — the
indirect reach through `session.new` — is not flagged.
Not flagged, as known gaps filed as design questions on #2181: the #2169
shape, where the deadline reaches the test through a `Default` config
(`..SessionRegistryConfig::default()` -> `CandidateConfig::default()` ->
`DEFAULT_DEADLINE`, the real pre-fix `Rig::start_with`) and the test file names
no registered constant — no lexical rule follows the `..T::default()` reach —
and the indirect RPC reach of #2111, where `package_methods.rs` sends
`session.new` over a real socket and the daemon's handler reaches the carrier.
Flagging either needs syn/rust-analyzer resolution or an opt-in carrier marker.

Test-code classification is the layer that decides whether a line is test code
at all, and a defect there misclassifies production lines as test-code hits: a
field-level `#[cfg(test)]` inside a struct literal must not extend the test span
over the following production fields. The classifier rejects a path prefix (`::`)
when it reads a field (`pohunek_test_support::hold_image!();` is not an
`ident :` field) and terminates the span at a depth-0 `;` as a safety net
(`a_cfg_test_field_does_not_extend_over_the_following_struct_fields`); the two
production lines in `crates/daemon/src/session/mod.rs` that the defect had
counted are no longer findings.

### 2026-11-29, plugin kit publication, #2466

- Publication of the kit bundles is live: the owner-side setup of #2465
  (the kit repository `pohunekd/pohunek-plugin-kit`, the GitHub App
  `pohunek-kit-publisher` and the `plugin-kit-publish` environment with the
  `PLUGIN_KIT_APP_ID` variable and the private-key secret) exists, so the
  `plugin-kit-publish` job no longer skips. The first nightly prerelease
  `nightly-20261127-fb689975ea89` was created as a draft with
  `SHA256SUMS`, uploaded and published by publish run 45948025900 from the
  scheduled CI run 45944045960; both bundles verify with
  `gh attestation verify` against the `release-evidence.yml` signer
  workflow on `refs/heads/main`. Re-verified at this head: the scheduled
  CI run 46227831602 published the prerelease
  `nightly-20261129-99501c11b5b0` (publish run 46230179743), both
  bundles pass `gh attestation verify` against the same signer
  workflow on `refs/heads/main` with `--deny-self-hosted-runners`, and
  a deliberate wrong `--source-ref` fails the check.
- The kit-bundle section of
  [plugin repositories](guides/plugin-repositories.md) states the live gate
  (the job skips while `vars.PLUGIN_KIT_APP_ID` is empty) instead of the
  stale "publication stays gated until the setup" sentence.

### 2026-11-29, changelog contract, #2479

Changelog contract section 2 (version 2): a folded entry carries its own
issue link exactly once — the fold appends `([#N](url))` only when the entry
text does not already contain it, wherever that link sits (end, mid-sentence,
inside a multi-issue citation). `scripts/changelog` has rendered it this way
since #2478, and the shared fixture set carries a fragment that ends with its
own link (`scripts/tests/fixtures/changelog/single/input/changelog.d/21-self-linked.md`)
with regenerated byte-exact expected outputs, so every implementation's
byte-exact test now sees the rule. A repository may additionally refuse own
links in fragments at check time; the shared fixtures cover only the
rendering rule. The sibling repositories (pohunek-companion,
pohunek-companion-android, pohunek-work) adopt the amended section and the
fixture in their own PRs linked on #2479.

### 2026-11-29, attach ownership and offset reattach, #2533

- One attached client is the session's owner: the owner's size drives the PTY
  and only the owner's input is written; viewers are dropped (input) or refused
  (`session.resize` with `attach`, `not_attach_owner`). `session.inspect`
  reports the owner and the attached clients in `attach_ownership`. A CLI
  attach prints a notice when it attached as a viewer. See [Sessions](concepts/sessions.md).
- A reattaching client may ask for the framed attach stream
  (`stream_format: "framed"`) and present a resume point, so a short outage
  replays only the missing bytes instead of a full repaint; the fallback stays
  the snapshot repaint. See [Sessions](concepts/sessions.md).

### Review round 2 (PR #2617, Opus review of the 2617 head)

- A framed resume at the ring end (`after_offset == next_offset`) is an empty
  replay range and starts the stream: the daemon treats a framed resume as
  started, so the first live `output` frame is accepted instead of failing
  with "live output before its repaint". (finding 1, R12)
- The CLI never writes the terminal mode cleanup before a resume: a framed
  stream that ends closed with a resume point keeps the screen and modes
  across the reconnect, and no retry line is printed between the streams; the
  cleanup is written lazily only when the reattach falls back to a snapshot
  repaint, which then lands on a reset terminal exactly like a fresh attach.
  (finding 2, R19/R20)
- The resume point is recorded only after a complete repaint: `snapshot`
  frames carry their fragment position (`fragment { offset, total_bytes }`,
  additive in the public window 5..=5, v9 worker wire), and a cut inside the
  repaint leaves no resume point, so the next attach starts from a snapshot.
  (finding 3, R14/R25)
- The CLI decodes frames through `tolerant::from_slice`: a frame kind a newer
  daemon added maps to `unknown` and is ignored whole while later frames still
  apply. (finding 4, R24)
- Ownership: a returning owner re-claims within the grace window through its
  stable `client_label`; when the grace lapses, the oldest connected viewer is
  promoted; `pohunek attach --take` is the explicit override; a `take` whose
  token never redeems restores the displaced owner; clients are recorded at
  redeem, not mint; ownership entries are pruned on release and on session
  removal. (finding 5 + LOWs, O7/O8/R28/R29/R30)
- Resume safety: an offset ahead of the ring, a geometry change (a resize
  after the resume point or the attach's own dimensions), or a replay range
  holding `CSI 5 n` / `CSI 6 n` / `CSI c` / `OSC 11;?` / `OSC 52` / `OSC 9` /
  `OSC 777` falls back to the snapshot seed; the list is the query set the
  terminal tracker answers, so a query answered while detached is never
  answered again from replayed bytes (#2622 merge); the scan runs over the
  contiguous ring range so split sequences are seen whole; resume never
  replays terminal-side-effect sequences. (findings 6/7, R6-R11)
- The resume identity is re-checked at redeem (mint AND redeem), and framing
  is decided once at mint: the echo appears only with a live runtime identity
  and a resume-capable (v9) worker; a framed token that lost either at redeem
  is refused with `session_runtime_changed`, never silently raw. (LOWs, R26/R27)
- A terminal shorter than the menu rows sends no resume point on the next
  attach (the stderr retry line stays as today). (R21)

### Worker protocol window 8..=10 (main at #2611, worker protocol 10 and session search)

- The private worker protocol moved to version ten for retained-output search,
  with the window at `8..=10` (`PREVIOUS_VERSION` 8, `CURRENT_VERSION` 10).
  Attach ownership and the offset resume stay gated on
  `ATTACH_RESUME_VERSION` (9): a version-nine-or-newer worker carries the
  `owner` field on `AttachStart` and the `AttachOwnership` stream frame, a
  version-eight worker gets neither and counts every attach stream as its
  owner, and the daemon clears the role on a connection that negotiated below
  nine. The search capability gate is untouched and stays on
  `OUTPUT_SEARCH_VERSION` (10).

### 2026-11-29, the worker answers basic terminal queries while detached, #2535

- A program running with no client attached used to wait out its own timeout
  for every basic terminal query it asked (`CSI c`, `CSI 5 n`, `CSI 6 n`):
  measured at the program's full wait before the change (5.0 s per query for a
  naive waiter; ~106 ms of nvim's startup), ~0 ms after it.
- The worker now answers exactly those three, while no attach stream is live:
  DA1 with the conservative identity `CSI ?62 c` (VT200-class, no optional
  feature — a program reads its finer capabilities from `TERM`), DSR 5 with
  `CSI 0 n`, and CPR from the tracked cursor at the query. Each query is
  answered once; replies are written between input plans and attach frames.
- The worker answers none while a client is attached: the attached terminal
  answers its own queries and the pass-through rule is unchanged, so a silent
  attached terminal behaves as before. The DEC private forms are not answered.
- Measured with Ghostty 1.4.0 as the reference terminal: it answers DA1 with
  `CSI ?62;22;52 c` and DSR 5 with `CSI 0 n`, promptly.

### 2026-11-29, pohunek attach reports itself through OSC 7577, #2541

- `pohunek attach` now reports itself to the terminal through OSC 7577, the
  Program Resume Protocol (rev 0.5): when the terminal set `OSC7577_TOKEN`, the
  client sends one report naming its own absolute path, `attach` and the
  session target as the resume command right after the stream is up, and
  `clear=1` when the user detaches on purpose (Ctrl-] or the menu detach).
- Without the token the attach sends nothing; the token never leaves the
  environment, only the mac proves it was read. A stream that ends for any
  other reason sends nothing — the terminal ending is when the record is still
  needed.
- The mac computation is pinned against the specification's four published
  test vectors (token `dummy-token-replace-me`), and the emitted bytes are
  pinned end to end: a real `pohunek attach` on a pseudo terminal is captured
  and its report's mac recomputed in the test from the specification's
  formula. Terminal-side acceptance and resume are not verified here — no
  installed terminal implements the protocol yet (Ghostty 1.4.0 sets no
  `OSC7577_TOKEN`) — so the issue stays open for that confirmation.
- Pohunek's native resume binding stays the source of truth for sessions; the
  report only brings the attach client back.

### 2026-11-28, snapshot model id + format_version, #2538 P3a

- Every `TerminalSnapshot` that crosses a wire now carries `model` /
  `format_version` (issue #2538 P3a), on all three layers:
  `pohunek_terminal::TerminalSnapshot` (`model: ScreenModelId`,
  `format_version: u32`, both `#[serde(default)]`, decoding old JSON as
  `vt100`/1), `worker_protocol::TerminalSnapshot` (`model`/`format_version`
  as `Option`, `skip_serializing_if` when absent), and the public
  `protocol::SessionScreenResult` (`screen_model`/`format_version` as
  `Option` with `ts(optional)`). `ScreenModelId` is `vt100` or `libghostty`
  (snake_case on the wire) and `CURRENT_FORMAT_VERSION = 1` in
  `crates/terminal/src/snapshot.rs`; the worker wire stays at version 9
  (window 8..=9) and the public protocol at 5..=5 — the fields are additive
  in both directions (no `deny_unknown_fields` on any receiving derive in
  either window), so no version bump. `wire_terminal`
  (`crates/session-worker/src/server.rs`) copies both fields into the wire
  snapshot, and the daemon (`crates/daemon/src/session/observation.rs`)
  copies them into `session.screen`, omitting them when the worker did not
  send them, so an N-1 worker produces exactly today's reply shape.
- The case table (plan `a-31d1b862e65e` §4) is pinned: the 12 behaviour rows
  in `crates/terminal/tests/screen_backend.rs`, `tests/links.rs` and
  `crates/session-worker/tests/output_snapshot.rs` each assert the two new
  fields, and the 5 wire rows (new/old worker x new/old daemon, restart,
  vt100 reattach) live in `output_snapshot.rs`.
- Golden fixtures are keyed by `(model, format_version)`:
  `crates/terminal/tests/fixtures/<trace>.<model>.v<N>.{json,ansi}`, with one
  ignored `regenerate_golden_*` test per model (run with
  `cargo test --test screen_backend -- --ignored regenerate_golden`, review
  the diff, commit; #2596 carries the regen doc).
- The default model is NOT flipped in this slice: `crates/terminal/Cargo.toml`
  keeps `default = []`, so `TerminalTracker::new` still runs vt100 and the
  case-table row expecting `new` to report libghostty stays
  `#[ignore = "flipped in P3b ..."]` until the P3b flip.
- Source map: `crates/terminal/src/snapshot.rs`,
  `crates/worker-protocol/src/data.rs` + `lib.rs`,
  `crates/protocol/src/session.rs` + `lib.rs`,
  `crates/session-worker/src/server.rs`,
  `crates/daemon/src/session/observation.rs`,
  `crates/terminal/tests/{screen_backend.rs,links.rs}` + `tests/fixtures/`,
  `crates/session-worker/tests/output_snapshot.rs`, `sdk/ts` regenerated,
  `docs/public-api.md`, `docs/architecture.md`, `changelog.d/`.

### 2026-11-28, libghostty-vt becomes the default screen model, #2538 P3b

- The default screen model is now libghostty-vt: `crates/terminal` builds with
  `default = ["libghostty"]`, and `crates/cli`, `crates/daemon`,
  `crates/session-worker` and `crates/xtask` forward it in their own
  `default`, so `TerminalTracker::new` runs libghostty in every default build.
  The case-table row that pins this (`new_reports_libghostty_in_its_snapshot_after_the_p3b_flip`)
  is live again.
- The vt100 product is the `--no-default-features` fallback build: no Zig on
  PATH, no ghostty crate in the worker tree, no C library linked. The new
  `terminal-vt100-fallback` lane of `ci.yml` proves it
  (`cargo test -p pohunek-terminal --no-default-features` plus a
  `cargo tree -p pohunek-session-worker --no-default-features -e normal`
  assertion) and must never carry the `libghostty-vt` action step; the guard
  test classifies it as `FALLBACK_LANES`.
- Every cargo lane of every workflow now provides the pinned library through
  the `libghostty-vt` / `libghostty-vt-macos` actions; `PENDING_LANES` in
  `scripts/tests/test_libghostty_vt.py` is empty. The macOS lanes download the
  cross-built `aarch64-apple-darwin` library as a run artifact from a
  `libghostty-darwin` producer job (`ci.yml`, `release-evidence.yml`, and one
  per row of `plugin-ci.yml`).
- No protocol bump: `screen_model`/`format_version` stay optional on all
  three wire layers (worker stays 9 with window 8..=9, public stays 5).
- The seam's red-on-old row S4 (default-build selection) is red on the merge
  base only by hand, because the base tree does not compile the dual-backend
  scenario; the concrete mutation its manual how names is the Ghostty
  backend taking title/progress from `HeadlessTerminal::title()/progress()`
  instead of the shared byte-driven OSC tracker, which makes the model
  selection observable in the snapshot (#2593 finding 7).
- The fallback is the whole product, not just the terminal crate: the root
  workspace dependency on `pohunek-session-worker` and plugin-kit's
  `pohunek-daemon` dependency now carry `default-features = false`, and the
  CLI/daemon forward `pohunek-session-worker/libghostty` in their `libghostty`
  feature, so `cargo build --workspace --no-default-features` (and per crate
  cli/daemon/session-worker) succeeds with `LIBGHOSTTY_VT_DIR` unset. The
  `terminal-vt100-fallback` lane proves it for terminal, session-worker, cli,
  daemon and the kit: the fallback CLI builds with
  `--no-default-features --features embed-agent-skill` (the embedded agent
  skill is not tied to the screen model, #2604 round 3) and the kit with
  `--no-default-features --features daemon` (its own `libghostty` feature,
  not hard-wired into `daemon`).
- Rollback is six manifest lines, not one (the consumers forward the feature
  in their own defaults): drop `"libghostty"` from `default` in
  `crates/terminal/Cargo.toml`, `crates/cli`, `crates/daemon`,
  `crates/session-worker`, `crates/xtask` and `crates/plugin-kit`. Proven by
  applying exactly those six lines: with `LIBGHOSTTY_VT_DIR` unset the trees
  of `pohunek-session-worker`, `pohunek-cli` and `pohunek-plugin-kit` (default
  features) hold no ghostty crate and `pohunek-sessiond` plus the kit build
  rc=0 with no Zig on PATH.
- #2602: `gate-tests.yml` (the release gate and the nightly) runs
  `--all-features`, so it now carries the `Provide libghostty-vt` step right
  after the checkout, before the first cargo command; the pin lives in
  `test_libghostty_vt.py`
  (`test_the_release_gate_provides_the_library_before_its_first_cargo_step`).
- Source map: `crates/terminal/Cargo.toml` (+ the four consumer manifests),
  `scripts/tests/test_libghostty_vt.py`, `.github/workflows/{ci,gate-tests,plugin-ci,plugin-release,release-evidence,release}.yml`,
  `crates/terminal/tests/screen_backend.rs`, `docs/development.md`,
  `docs/architecture.md`, `docs/public-api.md`, `changelog.d/2538-p3b-default-flip.md`.

### 2026-11-28, session search across output rings, #2556

- `session.search` searches the retained output rings of live sessions with a
  bounded regex: hit cap (per session and overall), deadline, and a
  serialized-result ceiling, and a result of per-hit session target, match
  cursor and line excerpt (clipped at a UTF-8 character boundary), so a
  client jumps to the cursor with `session output`. Each scan runs on the
  session's own worker over a snapshot of its ring — one transient ring copy
  per scan, at most eight in flight — on a dedicated data stream off the
  worker's control connection (worker protocol 10 adds the capability-gated
  `SearchOutput` open and the `Search` stream mode, window `8..=10`; version 9
  never shipped, and the shipped release's workers negotiating at most 8 must
  stay adoptable), so input, resize and event forwarding never wait behind a
  search. The daemon fans out over the selected sessions — an empty target
  list searches every live managed session — skipping a worker that predates
  the method (`search_unsupported`) or whose scan would start after the
  deadline (`deadline_truncated`) instead of failing the call. The skip-reason
  enum is tolerant on clients: an unknown value from a newer daemon decodes as
  `unknown` and displays as `unknown`. The CLI command is `pohunek session
  search <regex> [--session <target>]... [--all-hosts] --json`; with targets on
  several hosts, `--json` prints one `{hosts: [...]}` document. Scrollback
  stays owner-private: excerpts are returned to the caller only, never logged
  or persisted.

### 2026-11-28, Linux Arm64 release archives, #2557

- The release publishes `pohunek-cli-*` and `pohunek-daemon-*` archives for
  `aarch64-unknown-linux-gnu` and `aarch64-unknown-linux-musl`, alongside the
  x86_64 and Apple Silicon ones. The Arm64 builds run natively on the
  `ubuntu-24.04-arm` image (still the glibc floor of the shipped binaries, so
  the `glibc-check` reasoning is unchanged) in a new `binaries-arm` job of
  `release-build.yml`, kept separate from `binaries` because a job whose
  `runs-on` is an expression may not use the rust cache and because the arm
  cache must never restore the x86_64 `ci-` entry. mold and sccache ship
  x86_64 binaries only, so the arm job links with the default linker and
  builds without sccache; the rust cache key `release-linux-arm` covers it.
- The libghostty-vt pin gains the `aarch64-linux-gnu.2.39` and
  `aarch64-linux-musl` Zig targets. Each workflow's cross-build producer job
  (`libghostty-cross`, renamed from `libghostty-darwin` in `release-build.yml`
  and `release-evidence.yml`) cross-builds the Arm64 Linux libraries with the
  pinned x86_64 Zig and hands them to the arm64 jobs through the new
  `.github/actions/libghostty-vt-linux-arm` action, which mirrors
  `libghostty-vt-macos`: download, native `--probe-native`, `--verify`, export
  `LIBGHOSTTY_VT_DIR`. The ci.yml producer keeps its `libghostty-darwin` id
  (the reuse machinery pins it) and now runs on every pull request, so the
  Arm64 lane always has its library.
- The compatibility machinery declares the two targets: `DECLARED_TARGETS`
  gains them (`crates/xtask/src/attestation.rs`), `compat/matrix.json` gains
  the eight rows (four runtimes × two targets), and
  `scripts/release-workflow/row-matrix` maps them to `ubuntu-24.04-arm` with
  per-architecture daemon patterns. The row and smoke artifacts carry the
  runner in the name (`attestation-<runner>`, `release-consumer-<runner>`,
  `row-results-<runner>`, `matrix-junit-<runner>`) because two Linux runners
  of different architectures now upload to one run and an artifact name
  collision fails the upload. The archive smoke runs one leg per daemon
  architecture, with explicit selectors, so no leg ever runs the other
  architecture's archive.
- The release policy (`packaging/release-policy.json`) lists the four new
  archive slots; everything downstream (assembly, catalog, inventory,
  attestation) is data-driven from it.
- CI runs the worker and platform contract tests on an Arm64 Linux runner: the
  new `worker-contracts-arm` lane runs clippy and nextest for
  `pohunek-platform`, `pohunek-paths`, `pohunek-worker-protocol` and
  `pohunek-session-worker`, plus `-p pohunek-cli --test all daemon_packaging` (the
  `install-daemon.sh` acceptance, exercised natively on the target
  architecture). It uploads no JUnit report: the same tests already report
  from the x86_64 lanes, and the duplicate check reads those. The
  `test-selection-verdict` gates the lane; it never skips but on the docs-only
  path, and it is not a reuse consumer.
- `scripts/provision-hermes-compat` gains the pinned CPython
  (`3.12.13+20260807`, `install_only_stripped`) for `Linux/aarch64`, so the
  release-mode Hermes verification of the Arm64 archives runs on the arm64
  builder.
- The Hermes operator guide (and with it the operator skill of
  `pohunek.runtime.hermes`, bumped to 1.3.1 so the version gate accepts the
  changed payload) names the Arm64 Linux attestation targets next to Linux
  x86_64 and Apple Silicon.
- The Linux plugin kit bundle stays x86_64-only (`kit-linux`); the tap and
  Homebrew side is untouched (the issue does not name it).

### 2026-11-28, owner holds in one assistant decision, #2558

- `pohunek setup` and `pohunek service upgrade` take one decision about the
  assistant package that also honours your hold: a version you selected and
  disabled, or an installed package with no selected version, is left as it is
  by both, with a hold (`setup_incomplete`) naming the `plugin enable` (and,
  where a selection must move, `plugin select`) steps. With no selection the
  hold names the newest healthy installed version; when every installed
  version is revoked or faulted it stands only with the listing known and
  names the undo the listed digest's record gives. Setup used to replace such a selection with the
  version the index lists; it no longer does, so the promise of
  [the install guide](guides/setup.md) holds and a launch that finds the
  package held names the same steps instead of installing. Whether the upgrade
  step asks the index at all is still decided by the package's status against
  the core (a current package asks no index); the hold itself lives in the one
  shared decision. The hold stands only for a healthy listed digest: a listed
  digest the daemon holds revoked is refused, and a faulted one installed
  again, even under your hold, because a revoked digest is never something to
  enable and a faulted install is repaired, not held. Your disable wins even
  over a revoked or faulted selected version: nothing installs enabled and
  selected over it, and the hold names an install and select of the healthy
  listed version, never an `plugin enable` of a revoked digest. When an
  install restores a faulted root under your hold, both commands re-read the
  daemon and re-decide, so the upgrade reports the same `held` outcome with
  the hold's command instead of a failure.

### 2026-11-28, socket endpoint check on TrustedDir validation, #2563

- The local socket resolver's private-endpoint check now reuses the
  `pohunek-platform` `TrustedDir` validation (one implementation), so it also
  covers ancestor directories and extended ACLs, not just the entry's own
  symlink, owner and mode bits. The typed client errors are unchanged;
  `UnsafeEndpointReason` gains `UnsafeAncestor` and `UnsafeAcl`.

### 2026-11-28, project name cap, #2580

- A custom project display name (`project add --name`, `project rename`) is
  capped at `MAX_PROJECT_NAME_BYTES` (128 UTF-8 bytes, `crates/protocol`); an
  over-cap name is refused with `bad_request` naming the cap and the given
  length, on the daemon and in the CLI before dialing. One maximal record can no
  longer push a `project.list` reply over the 1 MiB control line.

### 2026-11-28, protocol wording after the 8..=9 window, #2583

- Docs, test names and comments no longer describe a connection that negotiated
  worker protocol 7: with the window at 8..=9 that cannot happen. The
  revision-less snapshot shape is now named the journal-snapshot (offline
  journal) case everywhere, and "worker protocol 8" in prose reads "protocol 8
  or newer", since a v9 worker negotiates 9.

### 2026-11-27, list count bounds, #1110

- `project.actions` resolves at most 3200 actions (`MAX_PROJECT_ACTIONS` in
  `crates/daemon/src/project/config.rs`); above the bound, or when the reply
  would exceed one control line, the daemon answers
  `runtime/project_actions_too_large` instead of an unframeable line. All
  config names (action, template, prompt, agent, profile, …) are capped at 128
  bytes (`MAX_CONFIG_NAME_BYTES` in the same file); an over-cap name is
  refused with `runtime/invalid_name` and never echoed or truncated, so even
  a name longer than a control line gets a frameable error reply.
- The daemon's `host.discover` reply is bounded at 1500 peer records
  (`MAX_HOST_DISCOVER_RECORDS` in `crates/daemon/src/api/handler/host.rs`) and
  checked against the control-line limit; above either bound it answers
  `runtime/host_discover_too_large`. Peer records cap their supplied fields at
  build time (`MAX_HOST_NAME_BYTES` 63, `MAX_HOST_FQDN_BYTES` 253,
  `MAX_HOST_PEER_ID_BYTES` 64, `MAX_HOST_DAEMON_VERSION_BYTES` 32 in
  `crates/protocol/src/discovery.rs`): an over-cap field is omitted and named by
  the record's bounded `reason` (`identity_too_large`,
  `daemon_version_too_large`), never echoed, so one hostile peer cannot
  inflate the reply. The local record's `reason` is a probe code instead
  (`local_probe_timeout`, `local_probe_failed`, `local_daemon_error`; the
  probe's error detail stays in the daemon's WARN log). Discovery itself, its
  cache and its range forwarding are unchanged. Both codes are additive and
  need no protocol bump.
- `package.list` keeps its existing registry bound: at most `MAX_PACKAGES`
  (1024) installed packages (`crates/package/src/registry.rs`), whose records
  are text-free, so a full registry lists in one control line.
  `session.runtime_inventory` is not a wire method and stays removed.
  See [Projects](concepts/projects.md) and [Remote hosts](guides/remote-hosts.md).

### 2026-11-27, worker protocol window 8..=10, #2536

- The private worker protocol window changes: `PREVIOUS_VERSION` is now 8 (was 7)
  and `CURRENT_VERSION` is now 10 (was 8). Protocol 9 adds the framed attach
  stream, its resume point, the attach-role fields and the `snapshot` fragment
  split of #2533 and #2536; protocol 10 adds the capability-gated retained-output
  search of #2556. A worker whose newest protocol is 7 (started by a 0.35-or-older
  daemon and still running) is outside the window: the daemon does not adopt it,
  and the upgrade preflight reports its session as `would_not_be_adopted` with
  `worker_protocol_incompatible`, so the upgrade refuses without
  `--accept-runtime-loss`; the session must be relaunched.
  A worker started by 0.36 through 0.45 speaks `7..=8`, so it negotiates protocol
  8 and stays adoptable.
- Protocol 8 is the floor, so the daemon always sends `RecordActiveIdentity` and
  `ReleaseActiveIdentity`, and the worker snapshot always carries the forwarded
  claim's label, origin and reported session, the active identity revision, the
  write acknowledgement's `submit_mark_ns` and the `prompt_accepted_sequence`.
  The `session.active_identity.not_durable` cause `worker_protocol_v7` is gone.

### 2026-11-27, libghostty-vt screen-model seam, #2538

- `pohunek-terminal`'s `TerminalTracker` now runs one of two screen backends:
  vt100 (the default in this slice) or libghostty-vt, selected per build with
  the `libghostty` cargo feature and per tracker with
  `TerminalTracker::with_model(ModelKind, ..)`; the running model is read back
  with the public `TerminalTracker::model()`, which the plan accepts:
  `TerminalTracker::snapshot` fills `TerminalSnapshot::model` from it (#2593
  finding 10). The FFI moved from the spike
  into the new `crates/terminal-ghostty-sys` crate, the only crate that may use
  `unsafe`; `pohunek-terminal` keeps `#![forbid(unsafe_code)]`. OSC title,
  progress and OSC 7501 probes stay byte-driven and shared between the models,
  so the worker protocol's snapshot and probe contract does not depend on the
  screen model. No CLI, protocol or config change: the feature is off by
  default and no shipped binary links the library yet.
- Source map: `crates/terminal-ghostty-sys/src/lib.rs` added.
- `TerminalSnapshot::visible_text` (and therefore `session.screen`'s
  `visible_lines`) now means the active screen rows only, on both backends:
  the libghostty backend reads them cell by cell through the sys crate's
  `HeadlessTerminal::visible_text`, so the scrollback the library retains can
  no longer grow a snapshot past the screen (the `format_plain` history view
  stays available to the spike only). Stated for embedders in
  `docs/public-api.md` under `session.screen`.

### 2026-11-26, project.list paging, #1110

- `project.list` accepts `limit` and `cursor`; a page is ordered by id and `cursor` is
  the id of its last project, so a rename between pages cannot move a project across
  the cursor. The client sorts the walked set by label, then id. A result that does not fit one control line answers `runtime/project_list_too_large`
  instead of a frame the client refuses; the parameters and the code are additive and
  need no protocol bump.
- The Rust SDK `Client::project_list` and `pohunek project list` page through the whole
  set, 200 projects at a time, and halve the page when the daemon reports it too
  large. The TypeScript SDK does not page yet (tracked in #2570).
  See [Projects](concepts/projects.md).

### 2026-11-26, session.list paging, #1110

- `session.list` accepts `limit` and `cursor` (the id of the last session of the
  previous page) and orders sessions by id. A result that does not fit one control
  line answers `runtime/session_list_too_large` instead of a frame the client
  refuses; both parameters and the code are additive and need no protocol bump.
- The Rust SDK `Client::session_list` and `pohunek session list` page through the whole set,
  200 sessions at a time, and halve the page when the daemon reports it too large.
  The TypeScript SDK does not page yet (tracked in #2570).
  See [Sessions](concepts/sessions.md).

### 2026-11-26, external-client contract: subscription lag, heartbeat, local socket resolver, #1314

- `subscribe` streams now send `subscription_lagged {channel, skipped}` before any
  later event of that channel when a slow subscriber lost events; the client
  re-seeds with `session.list` (session channel) or `notification.list`
  (notification channel). A lag is per channel, never per connection.
- `subscribe` accepts optional `{heartbeat_ms}`; the daemon then sends `heartbeat`
  events while the stream is quiet. `host.inspect` carries `subscribe_heartbeat
  {min_ms, max_ms}` on a daemon that serves it; an out-of-range value is
  `heartbeat_out_of_range`. The new `[subscriptions]` table of `service.toml` holds
  the channel capacities and the heartbeat bounds.
- `pohunek-client` exports `local_socket_path()` with typed `local_socket_*` errors
  and `Client::subscribe_with_options`; `pohunek-paths` checks that an existing
  runtime directory and socket are private. All changes are additive within the
  current protocol version.
- Source map: `concepts/` need no change; `assistant/source-map.md` lists the three
  new files (`crates/protocol/src/subscription.rs`,
  `crates/daemon/src/api/handler/subscribe.rs`, `crates/client/src/local_socket.rs`).

### 2026-11-26, service check and assistant upgrade consistency, #2501

- `pohunek service check` refuses a pending `refresh-path` record over a `service.toml` of
  an earlier schema with `service_refresh_config_schema` and the hint `service upgrade`
  gives, instead of planning a clean roll back. Both read the file through
  `refresh::load_installed_config`; the check does so last in `finish_check`, after the
  adoption preflight, as the upgrade does.
- `setup_assistant::decide` is the one decision about the listed assistant package for
  `pohunek setup` and `pohunek service upgrade`. A listed digest the daemon holds revoked
  is refused by both with the same text (the upgrade reports `failed`), a faulted one is
  installed again by both, and an enabled but unselected one is held with `plugin select`
  only; a disabled one names `plugin enable` and `plugin select`. A `package.list` error
  is a gap in setup, as it is a `failed` result in the upgrade step.
- The release upgrade harness asserts the `assistant` object of the real
  `service upgrade --from --no-assistant-package` run. The test-only `upgrade_assistant`
  library module stays public: the harness stages neither an older selected package, nor a
  revoked or faulted digest, nor a stopped daemon, nor a loopback index.

### 2026-11-26, operator messages, #2508 #2509 #2540

- `session_cwd_missing` (runtime) carries the recovery hint `the working directory <abs path>
  does not exist; nothing was started`. When the directory is the assistant working
  directory (`<data_dir>/assistant`, shared through `pohunek_paths::ASSISTANT_WORKDIR_SUBDIR`),
  the hint adds that `pohunek assistant` creates it. The error code and JSON shape are unchanged.
- The `session_input_not_ready` message reads the activity once: a `blocked` agent is a kept
  create, so the "raise input.initial_startup_grace_ms" sentence never sits next to
  `last activity: blocked`.
- `pohunek session new` (human output) prints a `waiting on a dialog` line when the kept session
  is `blocked` and the daemon reports the initial input as not delivered, with or without
  `--input-ack-timeout-ms`; it names `pohunek session screen <id>` and `pohunek attach <id>`
  (`<host>/<id>` for a session on another host).
- Claude package 2.3.1: `claude-accounts add <name>` reports `<name>` in its success message, and
  `claude-accounts add` runs on macOS: its wrapper step passes `--` before the mode (`chmod -- 755 file`),
  because BSD `chmod` reads a `--` after the mode as a file name.

### 2026-11-26, usage-limit sighting budget split by marker class, #2527

- The usage-limit screen journal (`session.program_status.limit_screen`) keeps a separate
  budget of 16 sightings per runtime launch for the bare phrases (`usage limit`, `weekly
  limit`) and for the specific phrases. A transcript that quotes a bare phrase can no
  longer spend the budget a real limit hit needs.
- The `further usage-limit screen sightings suppressed` line now carries `marker_class`
  (`generic` or `specific`) and is written once per class.
- A screen that names a bare phrase and later a specific one is sighted once more, as
  the specific sighting; a screen that falls back to a bare phrase is not sighted again.
- The sighting and unmapped-record bounds are per runtime launch, not per session: the
  detector is rebuilt on create, recover and reconcile. `guides/claude-package.md`,
  `architecture.md` and `runbooks/claude-canary.md` say so.

### 2026-11-26, libghostty-vt build infrastructure, #2538

- The release and CI builds can provision the pinned libghostty-vt static
  library (`scripts/libghostty-vt.pin.toml`, built by `scripts/build-libghostty-vt`
  with the pinned Zig) through the `libghostty-vt` and `libghostty-vt-macos`
  actions; no Pohunek binary links it yet, so no CLI, protocol or concept
  changes.
- The release evidence attests the pin (library version and commit, both
  tarball sha256, Zig version and sha256, signing key) as
  `libghostty-vt-evidence`, next to the archive checksums.
- Source map: no assistant-visible path changed.

### 2026-11-26, session.screen links, #2542

- `session.screen` and `pohunek session screen --json` carry an optional `links`
  array: `http(s)` URLs matched in the visible text (including a URL wrapped at
  the right margin) and OSC 8 hyperlinks, each as `{url, source, row, col}`.
  `host.inspect` reports `session_screen_links_supported`. The links are data
  only; a URL over the configured length is omitted, and an OSC 8 anchor is
  dropped once its text scrolls away or is overwritten. See
  [Sessions](concepts/sessions.md).

### 2026-11-26, session rm of a failed session with split runtime identity, #2543

- `runbooks/debug-session-runtime.md` says that a repeated
  `session_runtime_commit_stale` from `session rm` on a `failed` session with a `lost`
  runtime is not a concurrent commit; the daemon now accepts the rewrite when the
  stored record's two runtime instance copies disagree.

### 2026-11-26, onboarding guide does not probe the disk or git, #2545

- `guides/onboarding.md` (Profiles) takes a second Claude or Codex config home only
  from the user; `pohunek integration status --all-profiles --json` only excludes
  homes that a profile already uses. The agent no longer loops over
  `~/.claude-*` and `~/.codex-*` to test for settings files.
- `guides/onboarding.md` (Projects, step 5) adds `--base-branch` only when the user
  names one; the agent no longer runs `git symbolic-ref` for it.
- Both commands are outside the automatic-mode allowlist and stopped the session on a
  permission prompt (pohunekd/omarchy#40).

## 0.45.0

### 2026-11-26, shell-session agents are not attributed through the transcript store, #2531

- `docs/public-api.md` and `docs/knowledge/guides/runtime-packages.md` (Muse
  and Cline transcript sections) state that only an agent outside any Pohunek
  session is attributed through a `[transcripts]` store. A foreground agent
  inside a shell session is not: the session reports its own active agent, and
  `rescan_external_agents` in `crates/daemon/src/session/mod.rs` skips every
  process a live session owns before it reaches the transcript match.

### 2026-11-25, Cline session manifests as transcripts, #1954

- The runtime feature `transcripts-cline-session-v1` adds the transcript parser
  `cline-session-v1`: it reads `<id>/<id>.json` below `[transcripts] dir`, takes the
  id from `session_id` (equal to the directory name, no `__`) and the working
  directory from an absolute `cwd`, within 64 KiB, and never opens
  `*.messages.json`. The walk lists the highest directory names first (the
  `dated_depth` of the tree is 1). File watchers pass a path on when any compiled
  parser reads its shape (`TranscriptParser::any_reads`) and the owning root decides
  with `TranscriptParser::reads`, so `.json` manifests reach a Cline root without
  `.json` files entering a `jsonl-head-v1` root. See
  [runtime packages](guides/runtime-packages.md#cline-session-manifests).

### 2026-11-25, passive usage-limit capture, #2101

- A provider usage limit cannot be triggered on demand, so the daemon journals
  the screen instead. A usage-limit screen the detector sees once logs an info
  line under `session.program_status.limit_screen` with the matched marker, the
  held OSC 7501 record in canonical form, its age and staleness, the latest
  unmapped record's bounded tokens and the published activity. The line is
  written at most a bounded number of times per detector; after the cap the
  detector queues one `further usage-limit screen sightings suppressed` line. The sighting
  changes no activity, attention or input readiness, and no screen or message
  text is logged.
- A record the daemon cannot map is journaled at info, not debug, so the
  evidence reaches the daemon's default `info` filter. The journal runs only
  when the runtime opted in to program status and carries one line per distinct
  `(reason, state, kind, app)` tuple, up to a bounded set per session; after the
  set is full it writes one suppression line, so a program that repeats or
  varies the tokens cannot flood the log. See
  [Program status](guides/claude-package.md#program-status-osc-7501); the
  canary runbook (`docs/runbooks/claude-canary.md`, "Usage-limit evidence")
  says how to collect the evidence of a real hit.

### 2026-11-25, existence check for reported ids of assigned runtimes, #2528

- `reference_existence` in `crates/daemon/src/session/resume.rs` returns the
  frozen assigned existence check for a `reported` reference of an `assigned`
  runtime, falling back to the hook runtime's declared check. Resume, the
  stored-binding preflight, the activity lookup and the upgrade preflight
  share it, so a reported id whose conversation file is gone is refused with
  `agent_native_reference_missing`. The upgrade preflight judges such a
  missing file `already_not_resumable`, because the running release only
  starts an empty conversation under it (`reported_check_identity` in
  `reconcile/upgrade_preflight.rs`). Covered by
  `recovery_checks_an_assigned_reference_and_a_reported_one`
  in `crates/daemon/src/session/tests/native_supersede.rs`. Docs: the
  `sessions.md` assigned-reference paragraph and the `runtime-packages.md`
  integration paragraph.

### 2026-11-23, Claude subscription accounts and package setup entries, #1562

- Runtime descriptors can export `[setup.<name>]` entries behind the new
  `package-setup-v1` feature: interactive programs of the package that the owner
  runs with `pohunek plugin run <package> <setup> [args...]` on a terminal. The
  daemon only resolves the verified program (`package.setup_resolve`, local and
  owner only) and never runs it. Install review and `plugin inspect` list them.
  See [runtime packages](guides/runtime-packages.md#declaring-package-setup-entries).
- `pohunek plugin profile create --program <abs-path>` attaches an owner-written
  launch wrapper to a host profile; the daemon checks the executable's path,
  owner and permissions before it writes the profile. See
  [agent profiles](concepts/agent-profiles.md#creating-a-profile).
- The Claude package (2.3.0) ships `claude-accounts`, which registers one
  subscription per account (`add <name>`, `--login` for the stored login) and
  creates a `claude-<name>` preset per account, so a session starts under its own
  subscription with `pohunek session new --agent claude-<name>`. See
  [Claude package](guides/claude-package.md#one-claude-subscription-per-session).
- `docs/knowledge/safety/secrets.md`: subscription tokens live in an owner file
  read by the launch wrapper, never in a profile environment.

### 2026-11-22, signed index accepted design, #2467

- The [plugin index guide](guides/plugin-repositories.md#admission-through-the-index)
  records the six remaining signed-index items as the accepted design: one
  `official` scope with no verified tier (deferred to #1619), key records as
  their own type, entry fields as admission-only, no core cap, compiled index
  URLs beside a channel file that names only the endorser, and mirrors only
  through `--index-url`. The release skill admits the assistant through the
  index after each release: a `CORE_TAG` pull request first, then the
  `pohunek.context.assistant/X.Y.Z` entry.

### 2026-11-22, assistant installs its missing package, #2511

- `pohunek assistant` recovers from the daemon's `assistant_package_missing`
  refusal instead of printing the old placeholder install command. A local
  launch runs the shared `setup_assistant` plan against the daemon's core
  version: an `Install` step previews the version and digest, asks once
  (`--yes` skips the question; with `--json` or without a TTY and without
  `--yes` it prints the preview and stops), installs through the daemon's
  signed plugin index verification, and retries the launch once. A `Gap` or
  `Present` step prints the plan's outcome with the error, and the returned
  error carries that outcome as its recovery hint, so the stale daemon remedy
  never reaches the output. A remote launch prints
  `pohunek assistant setup` for that host and installs nothing remotely,
  because `plugin install` is local-only. When the official index lists no
  assistant package the daemon's core can use (the id is absent or no entry
  supports that core), the message names the core version and says to rerun
  `pohunek assistant setup` after admission; a platform-only gap keeps the
  resolver's message and never claims a core reason. The daemon's own refusal
  names `pohunek assistant setup` (or `pohunek setup`) with no core claim and
  no `<placeholder>`, as do the not-selected, disabled and rejected arms. The
  match keys on the stable error code alone, never on the message or remedy,
  so an older daemon's placeholder hint cannot leak through. Covered by
  `crates/cli/tests/assistant_setup_install.rs` (S1-S4, S6 end to end; S5 by
  unit tests of the stable-code match and remedy replacement plus an
  integration run over the no-package plan). A daemon version that cannot be
  parsed as semantic stops the recovery before anything installs:
  `host_cap_probe_failed` (configuration class), since the index entries
  cannot be matched against it.

### 2026-11-21, one credential per account over a shared config home, #1562

- [Agent profiles](concepts/agent-profiles.md) gains "Choosing a credential with
  a launch option": a launch option whose choices set a non-secret selector, over
  a wrapper program that reads the credential from an owner file. Pohunek stores
  only the selector; a resume re-reads whatever the wrapper reads, so a replaced
  credential file switches identity without `agent_profile_changed`.
- The `config_home_id` entry now says an equal value means the same config
  directory, not the same account; clients show `display_name` and the session's
  `agent_options` for the account.
- [Claude Code runtime package](guides/claude-package.md) gains "One Claude
  subscription per session": `claude setup-token` and `CLAUDE_CODE_OAUTH_TOKEN`,
  the credential precedence, bare mode ignoring the token, no Remote Control or
  claude.ai connectors, the token inherited by subprocesses and the scrub
  trade-off, and the rule to choose the account by whose work it is, never by
  quota. Automatic switching on limits, quota strategies, capacity routing and a
  token-swapping proxy are not supported.
- [Secrets](safety/secrets.md) states where such a token lives and that
  hand-written profile `[env]` entries are not refused for credential names.
- A core launch-time credential reference is tracked in
  [#2504](https://github.com/zajca/pohunek/issues/2504).

### 2026-11-21, plugin compat report, #1659

- `pohunek plugin compat [--json]` prints the local core's side of the runtime
  package contract: the core version (the daemon's `daemon_version`), the
  protocol version, the `runtime_api` generation and every runtime feature id.
  `host.inspect` carries `runtime_api` and `runtime_features` as optional
  fields, also with `skip_runtime_probes`; a daemon that omits them is
  unknown, and the command fails with `plugin_compat_unsupported` instead of
  printing an empty list. See [Compatibility
  report](guides/runtime-packages.md#compatibility-report).

### 2026-11-21, macOS kit build audit, #2407

- The `kit-macos` job of `release-build.yml` builds the kit binaries with
  `packaging/macos/build-release kit`, the same locked, deployment-target-pinned,
  path-remapped build as the core macOS archives, and runs `audit-macho` on the
  staged kit tree before archiving it. The kit bundle is attested, not signed,
  so `verify-signed` does not apply.

### 2026-11-21, configurable session temporary root, #2454

- `service.toml` is schema 8 with a required `namespace.session_tmp_root`, the
  root of every session's private `TMPDIR` (`<root>/<store key>/<session id>`). An
  upgrade from schema 7 and a fresh install record `<cache_dir>/session-tmp`; the
  installer creates only that default root, the daemon never creates a configured
  one. A missing root fails the launch with `session_tmpdir_failed`, an unsafe one
  with `session_tmpdir_unsafe`, both naming the root; the daemon keeps serving and
  logs one `session.tmp_root_unusable` warning at start. See
  [Temporary directory](concepts/sessions.md#temporary-directory) and
  [Setup](guides/setup.md).

### 2026-11-21, docs-check feature-table fact, #2484

- `cargo xtask docs check` holds the runtime feature table of
  `guides/runtime-packages.md` to the committed registry snapshot
  (`crates/daemon/src/agent/host/fixtures/features.txt`): the `feature-table`
  fact fails on a missing, extra or differently dated feature id.

### 2026-11-21, assistant package after an upgrade, #2487

- The release archive does not carry the assistant context package, so
  `pohunek service upgrade` leaves it at its old version. The upgrade report
  now carries `assistant` (`current`, `outdated`, `absent`, `unselected`,
  `unchecked`) and an `outdated` package is reported with `pohunek setup`, which
  installs the version the plugin index lists. `pohunek assistant` prints a note
  (`knowledge_bundle_note` in `--json`) when the launched bundle is older than
  the daemon that serves it.

### 2026-11-21, daemon follows the manager PATH, #2488

- A daemon that runs as its systemd user unit with an empty `search_path` and a
  unit that sets no `PATH` re-reads the user manager's `PATH` when it inspects the host, runs a doctor or
  starts or resumes a session, and uses it for executable lookup, the doctor's agent checks, hooks
  and the environment of new agents; see
  [environment resolution](guides/environment-resolution.md). Other variables
  keep their start value, and `refresh-path` still has nothing to refresh there.

### 2026-11-21, stale needs-you records, #2489

- Open `agent_blocked` / `approval_required` records are acknowledged when the
  session is removed (`session_removed` in the notification projector) and once
  after startup reconciliation (`resolve_stale_attention`, called from
  `main.rs` after `reconcile_workers`) for every session that is absent,
  stopped, done, failed or on a lost runtime. A live session keeps its record
  whatever its stored activity. The clear signal for a notifier is the
  existing `notification_updated` event with status `acknowledged`.

### 2026-11-21, one owner for assistant package currency, #2493

- `setup_assistant::selected_package` is the single place that finds the
  selected assistant context package and decides whether it is older than the
  version a core or the plugin index lists. `pohunek setup` and the
  `pohunek service upgrade` report both call it; their behaviour is unchanged.
  The test-only `upgrade_assistant` library module states why it exists.

### 2026-11-21, the registry owns the manager PATH, #2494

- The search path a daemon follows from its service manager now belongs to the
  session registry that reads it, and the registry refreshes it where it
  resolves or launches an agent (`host.inspect`, the doctors, `session.new`,
  `session.resume`), not from a method list in the request dispatcher. Two
  registries in one process no longer share it.
- One `session.new` takes the search path once and uses that value for the agent
  probe, the worktree bind and its hooks, `git`, the checkout-trust check, the
  `SessionStart` hook and the launch; `session.resume` does the same for its
  probe, checkout-trust check and launch. The `git` and
  hook-interpreter lookups and the `PATH` hooks run with no longer read a
  process-wide copy, so `host.inspect` reports `git_available` and a worktree
  hook sees the `PATH` of the registry it belongs to, whichever registry read its
  manager last.

### 2026-11-21, assistant package installed by the upgrade, #2500

- `pohunek service upgrade` installs the assistant context package after a
  committed upgrade to a newer version: it asks the signed plugin index for the
  version listed for the new core and installs and selects it through the daemon,
  and `install-daemon.sh` does the same through the upgrade. The report carries
  `assistant.install` (`installed`, `not_published`, `held`, `failed`, `skipped`);
  none of them fails the upgrade. A disabled or unselected package stays as set,
  and `--no-assistant-package` skips the step. The release upgrade harness passes
  the flag, so it stays offline (also closes #2497). A fresh install still gets
  the package from `pohunek setup`, which the installer names.

## 0.44.0

### 2026-11-20, push reuse wording, #2321

- Correction to the push-reuse entry of #2204: the `ci-reuse` record is written
  on every path, a fail-open run included (it then names no job), and it names
  only legs that were green in their source run. A delta dispatch reads its
  sources from pull request, push and dispatch runs, one source run per reused
  job, not from a single pull request run.

### 2026-11-20, bounded per-run smoke script timeout, #2446

- `pohunek-plugin-kit smoke --script-timeout <seconds>` bounds only the
  smoke script: an integer `1..=900`, absent keeps the 60 s default. Outside
  the range, with no `--script`, or for a commands-only package, the smoke
  refuses with a named error before the rig starts. A script that outlives
  its bound fails the smoke with an error naming the script and the bound
  (`smoke script <path> did not exit within <N> s`); the passing `--json`
  report carries the effective bound as `script_timeout_s`. Every other kit
  child keeps its own bound: CLI commands, `pohunekd --version` and external
  programs keep `COMMAND_TIMEOUT` (60 s), the daemon start keeps
  `READY_TIMEOUT` (30 s).
- The reusable `plugin-ci.yml` takes an optional `smoke-script-timeout`
  input (string, default empty = kit default), validated to `1..=900` in the
  `Set up the package inputs` step, refused for a context or commands-only
  package like `smoke-script`, and passed as `--script-timeout` only when
  set. The smoke step's `timeout-minutes: 30` (inside the `check` job's 60) still covers the 900 s bound
  with setup headroom. See
  `docs/knowledge/guides/plugin-repositories.md`.

### 2026-11-20, a visible dialog stays blocked under screen-neutral output, #2447

- A screen rule with `visible_blocker = true` that wins the visible screen
  keeps the session `blocked` (source `screen`) while the agent writes output
  that changes no screen text: cursor moves, cursor show/hide, SGR-only
  writes, a redraw of the same characters. Before, such a chunk skipped the
  screen rules and the bytes-mean-working fallback published `working`
  (source `process`) over the dialog, so a program with no 7501 record (Mistral
  Vibe, Hermes, Claude or Codex below their authority gates, Pi below 1.1.0)
  never read `blocked` under a blinking cursor, and its attention record
  flickered.
- `Detector::feed` re-evaluates the whole screen for a chunk that has process
  bytes, no evidence and no screen-text change, and keeps the result only when
  it is a screen-sourced `visible_blocker` `blocked`; `tick` runs the same
  evaluation, so live detection agrees with `detect-check` replay. Weak
  blockers (rules without `visible_blocker`), a title-sourced blocker alone
  and every other state keep the byte fallback. A `visible_blocker` title or
  progress winner that outranks a screen dialog (Codex "Action Required" over
  its approval prompt, below the authority gate) is kept as the held reading
  when the screen alone, evaluated without titles and progress, still yields a
  `visible_blocker` dialog; the published source is then `osc_title` or
  `osc_progress`. A screen-only dialog still carries no `blocked_kind`.
- No protocol, store, package-format or SDK change; older cores keep the gap.
  See "Agent state detection" in `docs/architecture.md` and the
  `visible_blocker` paragraph of `docs/knowledge/guides/runtime-packages.md`.

### 2026-11-20, smoke detection timeout, #2455

- `pohunek-plugin-kit smoke --detection-timeout <seconds>` bounds the wait
  for the detector to leave `unknown`: an integer `1..=60`, absent keeps the
  60 s default. The range tops out at the default, so the option can only
  tighten the bounded-detection contract. Outside the range, or for a
  commands-only package, the smoke refuses with a named error before the rig
  starts. A runtime that stays `unknown` past the bound fails the smoke with
  an error naming the bound (the detector stayed `unknown` for `<N>s` after
  start); the passing `--json` report carries the effective bound as
  `detection_timeout_s`, absent for a commands-only package. The failing-
  detection scenario in `crates/plugin-kit/tests/kit.rs` runs with a 1 s
  bound instead of waiting out 60 s. See
  `docs/knowledge/guides/plugin-repositories.md`.

### 2026-11-19, remote TCP_NODELAY, #1796

- Every connection the daemon accepts on an overlay (NetBird or Tailscale)
  address now has `TCP_NODELAY` set next to the TCP keepalive from the
  `service.toml` `[waits]` keys, so small daemon replies leave without
  waiting for the previous ACK instead of leaving in RTT-spaced bursts on a
  real link. A failure to set the option is logged as a warning
  (`remote TCP_NODELAY setup failed`, with the peer and the errno) and the
  connection is still served. See [setup](guides/setup.md).

### 2026-11-19, kit and plugin-ci for commands-only packages, #2415

- `pohunek-plugin-kit lint` accepts a commands-only package
  (`package-commands-v1`, no runtime, no context) through the install-time
  descriptor loader and reports `"kind": "commands"` (line
  `plugin lint ok: <package_id> <version> commands`). `smoke` installs such a
  package on an isolated `--local-only` daemon with `plugin install --sha256`
  and runs each exported command once with `host command run local`; a
  non-zero exit fails the smoke, and `--upstream` and `--script` are refused.
  The report carries `commands` instead of `activity` and `screen_lines`.
- The reusable `plugin-ci.yml` refuses `corpus-dir`, `upstream-install` and
  `smoke-script` for a context or commands-only package right after the lint,
  before any build, and runs the smoke for a commands-only package. See
  `docs/knowledge/guides/plugin-repositories.md`.

### 2026-11-19, canary theme picker through attach, #2419

- The Claude canary `login_screen` scenario answers the first-run theme
  picker through `pohunek attach` (one Enter on standard input, then
  detach) once the session activity is `blocked`, instead of plain
  `session input`, which the daemon refuses while a dialog blocks the
  session. The capture no longer depends on beating the activity
  transition. No daemon, protocol or CLI change.

### 2026-11-19, a first prompt that starts with `-` is pasted, #2426

- For a runtime with `prompt_arg = true`, a first prompt of `session.new` that
  starts with `-` (for example `--version` or `-p x`) is no longer appended to
  the launch argv, where an agent CLI could read it as an option. It is pasted
  after readiness like the first prompt of a `prompt_arg = false` runtime, and
  its turn is counted as a pasted prompt. A prompt that does not start with `-`
  stays the last argv element.
- New runtime feature `prompt-arg-dash-paste-v1` (0.44.0): a package that sets
  `prompt_arg = true` can list it in `requires`, so an older core refuses the
  package. See `docs/knowledge/guides/runtime-packages.md` ("First prompt
  delivery") and `docs/public-api.md` (`PackageRuntimeInfo`).

### 2026-11-19, canary capture first-screen budget, #2431

- `cargo xtask claude canary capture` takes `--first-screen-timeout-secs`,
  the bound of the wait for the first screen of a session (the step timeout
  when absent, refused when zero like it). It bounds only that setup wait:
  a loaded host no longer stops the run at an earlier screen than the step
  the scenario tests; the record and the first notification waits keep
  `--step-timeout-secs`, and a first-screen timeout names `wait for the
  first screen` with its own budget. No daemon, protocol or CLI change.

### 2026-11-19, a one-word first prompt is pasted, #2433

- For a runtime with `prompt_arg = true`, a first prompt of `session.new` that
  is a single bare word (non-empty, only ASCII letters, digits, `-`, `_`, `.`
  and `:`; for example `logout`, `e` or `completion`) is no longer appended to
  the launch argv, where an agent CLI could dispatch it as a subcommand. It is
  pasted after readiness like a dash prompt, and its turn is counted as a
  pasted prompt. Composer-special words (`/compact`, `!make`, `@file`) hold a
  character outside the set and stay the last argv element, as does any
  multi-word prompt.
- New runtime feature `prompt-arg-word-paste-v1` (0.44.0): a package that sets
  `prompt_arg = true` lists it together with `prompt-arg-dash-paste-v1` in
  `requires`, so an older core refuses the package. See
  `docs/knowledge/guides/runtime-packages.md` ("First prompt delivery") and
  `docs/public-api.md` (`PackageRuntimeInfo`).

### 2026-11-18, kit bundle and gated publishing, #1613

- The release build ships the owner-side plugin kit bundle
  `pohunek-plugin-kit-<version>-<target>.tar.zst` for
  `x86_64-unknown-linux-gnu` and `aarch64-apple-darwin` (the `kit-linux` and
  `kit-macos` jobs of `release-build.yml`, on tag releases and the nightly
  tier only — the schedule or a `tier=nightly` dispatch — never on pull
  request or push runs). The bundle
  holds `pohunek`, `pohunekd`, `pohunek-sessiond` and `pohunek-plugin-kit`
  plus the descriptor schema note; it carries no release MANIFEST and never
  enters the release bundle. The `attest` job of `release-evidence.yml`
  attests it with the other producer artifacts in a release, and the
  `attest-kit` job attests it on the nightly tier, so a downloaded bundle
  verifies with the same signer workflow identity as the existing release
  assets.
- The new `plugin-kit-publish` workflow publishes the bundles as releases of
  `pohunekd/pohunek-plugin-kit`: a core release tag `vX.Y.Z` becomes
  `core-vX.Y.Z`, a scheduled nightly CI run becomes the prerelease
  `nightly-YYYYMMDD-<sha12>`; the release is created as a draft with
  `SHA256SUMS`, uploaded, then published, and nightlies older than 30 days
  are pruned. The job checks out nothing, runs no release-asset code, and
  stays gated on `vars.PLUGIN_KIT_APP_ID` until the owner has created the kit
  repository, its GitHub App and the `plugin-kit-publish` environment.

### 2026-11-18, reusable plugin CI, #1613

- The reusable `.github/workflows/plugin-ci.yml` runs the plugin kit per row
  and platform in one `contents: read` job (Linux on `ubuntu-24.04`, macOS on
  the pinned `macos-15` label): lint, a double
  build with a byte compare, verify, detect-check when `corpus-dir` is set,
  smoke, and a version-bump check. The `release` row builds the kit from
  `zajca/pohunek` at `core-tag` and smokes against that tag's attested daemon
  archive, `nightly` builds from `main`, and `previous-minor` builds from the
  newest release of the previous minor (usable from core 0.45); the optional
  `smoke-script` runs inside
  the generic smoke on the same live isolated root only after every generic
  check passed, in the smoke's own cwd (the workflow runs the step from the
  plugin repository), with the isolated `prefix` (holding `pohunek`) first
  on the script `PATH`, bare `pohunek` routed through the isolated
  `XDG_RUNTIME_DIR` (`POHUNEK_SOCKET_PATH` is only information for
  hook-style clients), `POHUNEK_SMOKE_SESSION` exporting the live session
  id, the script's stdout and stderr both on the kit's stderr so `--json`
  stdout stays one JSON document, and the script's process group killed
  after exit on every path.
  The "Required CI" section of the plugin repository guide lists every input,
  every row and the tag scheme ([Plugin
  repositories](guides/plugin-repositories.md#required-ci)).

### 2026-11-18, index-host follow-ups, #2384

- `package_runtime_conflict` carries `details.holder`: the installed package
  id that serves the runtime id (absent when a built-in runtime serves it),
  so the refusal names the holder on the wire instead of only in `msg`. The
  CLI prints the holder in the human error; JSON clients already see the typed
  `ProtocolError.details`.
- A stored index copy below only the revocation high-water mark is refreshed
  before an install by id, like a copy below the index sequence mark: the CLI
  compares both marks in `read_stored`, and a daemon-side refusal stays the
  backstop (`package_index_rollback`).

### 2026-11-18, daemon flake batch, #2401

- #2401: the idle-backoff procwatch tests no longer measure scheduler delay.
  The paused clock sections run under `AutoAdvanceInhibitor`, so the clock
  moves only through explicit `advance`, and each `advance_settling` step
  overshoots the tick by `TIMER_TICK`, so a scan timer armed for the tick
  boundary fires without relying on auto-advance. Too-frequent scans fail
  the count bound, executor-thread scans fail the executor-thread counter,
  and scans slower than the backoff stall the paused clock and fail the
  due-scan hang guard.
- #2018: not reproduced (15/15 local stress iterations green); the
  best-effort `rollback_failed_initial_input` design stands, and the
  leftover-session instrumentation from #2331 already on this head waits for
  the next occurrence. No code change.
- #2021: not reproduced (30/30 local stress iterations green); the shutdown
  `ShutdownReport` instrumentation from #2331 already on this head waits for
  the next occurrence, and the 5 s shutdown bound is unchanged. No code
  change.

### 2026-11-18, blocked initial-input hint, #2404

- A `session.new --input` timeout while the session activity is `blocked`
  names the blocked state and says the session was not kept: start the
  session without `--input`, answer the agent's dialog in it
  (`pohunek attach <session-id>`) and then send the input, instead of raising
  `input.initial_startup_grace_ms`; a merely slow start keeps the grace hint.
  The code stays `session_input_not_ready` and no protocol field changes.

### 2026-11-17, plugin kit commands, #1613

- The `pohunek-plugin-kit` binary covers all six plugin kit operations over
  one package directory: `lint`, `build`, `verify`, `detect-check`, `smoke`
  and `prove`. `smoke --release-dir <dir> [--upstream <path>]` installs the
  built package on an isolated daemon through a throwaway index, starts it,
  waits for detection past `unknown`, requires a non-empty screen, then stops
  and removes the session; `--upstream` puts a locked install in front of the
  isolated daemon's `PATH`. `cargo xtask plugin build` delegates to the kit
  logic, keeping its exact contract including exit codes.

### 2026-11-16, stored plugin index, #1614

The daemon stores the official plugin index under `<plugins>/index/` (`official-v1.json` / `official-v2.json`) with a sidecar `stored.json` recording `stored_at` per schema. The CLI refreshes on demand only when the stored copy is older than 24 hours; there is no background refresh. `pohunek plugin index refresh` stages the bytes and calls `plugin.index.apply`, which verifies signature, expiry and rollback before storing and accumulating reserved runtime ids.

Doctor detail `plugin_index` reports `not_used` / `not_refreshed` / `current` / `stale` / `package_index_expired` / `package_index_invalid` / `package_index_state_unreadable` / `package_revoked` (an unlisted index digest: fail for the selected one, warn for an unselected one a profile pin or retained session still references, not reported for an unselected unreferenced one; names id and version) / `runtime_id_reserved_by_official` (warn). A revoked or delisted digest never blocks launch.

Installed packages keep their origin: local packages whose declared runtime id is now listed as reserved get `runtime_id_reserved_by_official` and still run. The namespace guard is data-driven: a local (`--sha256` or link) install is refused (`package_runtime_not_claimable`) when its declared runtime id is in the accumulated reserved set, so the Pi `--sha256` checkout flow works before the stored index lists `pi`. Each record carries a `provenance` (`index`/`catalog`/`local`); pre-change records upgrade by source (`Official` to `catalog`, the rest to `local`) and are never treated as index-origin.

A damaged or newer-schema `index-state.json` refuses local installs, links and refreshes with `package_index_state_unreadable` (a wrong mode or owner included, never `package_registry_failed`). `pohunek plugin index refresh --repair-state` is the explicit recovery: it verifies the fetched document against the stored verified copy, commits the new state atomically and keeps the damaged bytes as `index-state.json.damaged-<unix-ts>`. The daemon codes of this lane carry the `package_` prefix (`package_index_invalid`, `package_index_expired`, `package_index_rollback`, `package_index_channel_missing`, `package_index_state_unreadable`).

### 2026-11-16, the feature-removal check, #1659

- `cargo xtask plugin features-check [--index <file>]` fails when a runtime
  feature a package requires is missing from the registry (the
  `crates/daemon/src/agent/host/fixtures/features.txt` snapshot the
  append-only guard compares `RUNTIME_FEATURES` against): a removal waits until
  nothing requires the feature. It collects `requires` from
  `runtime-packages/*/runtime.toml` and from every `runtime` entry of an index
  document, whose archive is fetched from the entry's `url`, verified against
  the entry's digest and read for its descriptor (a digest mismatch fails; a
  context entry has no runtime descriptor and is skipped; the index signature
  is not verified, the check reads requirements and authorizes nothing).
  Without `--index` the official index v2 is fetched; a failed fetch (of the
  index or of an entry archive) prints a `warn` naming the URL and the check
  continues with the other sources, so it never fails on the network alone.
  ([Plugin repositories](guides/plugin-repositories.md)).

### 2026-11-16, NetBird non-owner account, #2382

- `netbird_state_restricted` remedy now names the `[netbird.static_peers.<name>]` table, the host-id source via `pohunek host governance inspect local --json`, and `sudo netbird profile claim` with `netbird profile list --show-owner`. `overlay::OverlayError::StateRestricted` gains a required `remedy: String` field.
- Multi-overlay discovery failure keeps the restricted overlay remedy in `recover` with overlay prefix.
- Restricted error detail distinguishes a missing static-peer table, a NetBird daemon that is not Connected, and an unlisted host; the discovery path notes that static peers are used only by `--host <name>` and never appear in discovery.
- Doctor warning for restricted NetBird now includes the remedy text.
- Docs decision list explains NetBird ownership model, static-peer remedy, `profile claim` cost, `NB_DISABLE_PROFILE_OWNERSHIP` warning, and removal of NetBird downgrade suggestion.

### 2026-11-16, version-manager shims, #2383

- A profile `program` that is a version-manager shim (a symlink to the `mise`
  manager under the agent's name) is probed through the installed executable
  the manager names and launched through the shim link, so `argv[0]` keeps the
  configured name. The lookup (`mise which`, owner location variables,
  `MISE_OFFLINE=1`, `MISE_AUTO_INSTALL=0`, sandbox working directory, its own
  deadline) is read-only; the probe of the named executable keeps the private
  sandbox. A shim with no installed release reports `available: true`,
  `supported: false` and refuses the launch with `agent_runtime_unsupported`
  naming the empty install set; other `argv[0]` dispatchers behind a symlink
  are probed through their link in the private sandbox ([Agent
  profiles](concepts/agent-profiles.md#wrapper-programs-and-version-probes),
  [Version managers](guides/runtime-packages.md#version-managers)).

### 2026-11-15, attested parent and session.adopt, #2002

- `session.new` from inside a session records that session as `spawned_by`; markers naming another session are refused with `session_right_denied` (`reason=origin_mismatch`). `session.adopt` and `pohunek session adopt <child> <new-parent>` (owner only, `session_adopt_supported`) move a session under a new parent; a session gets `reason=owner_only`, and a loop, a self-parent or a session inside a running `session.remove_tree` is `session_adopt_refused`. A profile's `[rights]` table sets `spawn_profiles` (`reason=spawn_profile_not_allowed`) and `owner_equivalent` ([Agent profiles](concepts/agent-profiles.md#session-rights), [Trust model](safety/trust-model.md)).

### 2026-11-15, session rights by kernel peer, #2005

- A request from a process inside a session's tree is checked against that session's rights: it reaches only the session's `spawned_by` descendants, plus `session.input` to its parent while the parent is not blocked, and is otherwise refused with `session_right_denied` (`reason=not_descendant`, `parent_blocked` or `unknown_caller`). Owner terminals, services outside every session tree and `shell` sessions keep owner rights, and a process that leaves the tree does too: a guardrail, not a wall ([Trust model](safety/trust-model.md)). `pohunek doctor` reports `session_rights`.

### 2026-11-15, plugin prove for context entries, #2170

- `cargo xtask plugin prove` proves a `kind = "context"` index entry the way
  it proves a runtime one: the throwaway trust signs a schema 2 index
  (`index throwaway --schema-version 2`, `official-index-v2.json`), the digest
  step refuses a descriptor that carries a `[runtime]` table or no `[context]`
  table, the install must report the context package official with the entry's
  digest, enabled, and selected on the default path, and the inspect must
  report it enabled and selected without a fault and read the package back
  (`pohunek.context.assistant` also renders the assistant prompt for the
  explicit `--agent prove-assistant` name, which skips auto selection because
  the host reports no such agent, so the readback touches the installed
  package; `--print-prompt` starts no session; a `prove --no-enable` install
  stages a disabled install the inspect predicate must refuse, and a
  `prove --pre-install` newer version leaves the proved version unselected).
  The
  evidence carries `"kind": "context"`. The proof daemon always starts with
  `--local-only` (#2372), and so does the isolated Hermes package host and the
  release smoke ([Build and prove a plugin archive](runbooks/plugin-index-keys.md#6-build-and-prove-a-plugin-archive),
  [Plugin repositories](guides/plugin-repositories.md)).

### 2026-11-15, local-only daemon, #2368

- `pohunekd --local-only` starts no remote control listener: it asks no
  overlay for an address, binds no TCP socket and logs `remote control
  listener disabled by --local-only; serving local-only`. A repeated flag is
  refused at startup. The isolated daemon of `cargo xtask claude canary
  capture` runs with it and requires the log line before any session, so it
  never tries to bind the host's overlay listener; the installed service does
  not use it ([Debug the daemon](runbooks/debug-daemon.md)).

## 0.43.1

### 2026-11-15, skip the in-repo hook layer, #2366

- `session.new` takes `skip_repo_hooks` (behind
  `session_new_skip_repo_hooks_supported`; the Rust client and the TypeScript
  SDK refuse with `session_new_skip_repo_hooks_unsupported` and send nothing).
  The session then runs none of the in-repo hook layer (`.pohunek/hooks/<event>`
  and `.pohunek/setup`) for any of its seven lifecycle events, also after a
  resume, a daemon restart and in a create's rollback; the host-global layer
  still runs. `pohunek session new --no-repo-hooks` sends it. See
  [Worktrees](concepts/worktrees.md).
- Sessions record the switch (`SessionInfo.skip_repo_hooks`, on the resume
  binding and the worktree binding, store schema 21), and a keyed create
  fingerprints it. The schema step is the fail-closed choice: an older daemon
  refuses the schema-21 store instead of dropping the switch and running the
  checkout's hooks; a rollback restores the `metadata.jsonl.pre-schema-20`
  backup.
- With the switch, a `hooks.required` event the host has no script for fails
  the create with `hook_required_skipped` before anything runs.
- With the switch, the session runs none of git's own hooks and no fsmonitor
  hook: a relative `core.hooksPath`, a configured hook
  (`hook.<name>.command`, git 2.54 or newer, which runs whatever
  `core.hooksPath` says) or `core.fsmonitor` would otherwise resolve to a
  program the checkout carries for a git command run inside it (the daemon's
  `worktree add`, and `git status` of `session diff` and of the retention
  pre-removal check ran them, and so did the agent's git), and `session diff`
  ran the textconv driver the checkout's `.gitattributes` selected, and the
  daemon's checkout, `git status` and `git diff` ran the filter drivers it
  selected. Every daemon git command of the session takes `-c
  core.hooksPath=/dev/null -c core.fsmonitor=false` (the hook layer is a
  required argument of the daemon's git command constructor) and turns off
  every configured hook (`event` empty, `enabled=false`) and filter driver its
  configuration defines, listed just before it runs and passed as
  `GIT_CONFIG_COUNT` pairs (a name may hold the `=` that `git -c` splits at);
  its `session diff` adds `--no-textconv`. The agent, on create and on every
  relaunch, and the host hook scripts get the hook path and fsmonitor
  settings and the off settings of the configured hooks their own git sees,
  listed with their own environment when they start, as more
  `GIT_CONFIG_COUNT` pairs behind the existing ones; their own git still
  applies filter drivers. `GIT_CONFIG_PARAMETERS` or a non-numeric
  `GIT_CONFIG_COUNT` in the agent environment, or a listing that fails, fails
  the start with `git_hooks_env_conflict`.
- The switch is per session; a child or a later in-place session in the same
  checkout does not inherit it.
- `host.inspect` reports `host_hooks`, one boolean per event for the presence of
  a host-global hook script, also with `skip_runtime_probes`.

## 0.43.0

### 2026-11-14, activity cursor on list and inspect, #1318

- `session.list` and `session.inspect` report `activity_epoch` and
  `activity_revision` of the returned snapshot once activity was recorded, so
  a buffered `agent_state` event naming the snapshot's runtime and the same
  epoch whose revision is not greater reads as older than the snapshot. The
  Rust
  `SessionInfo::activity_cursor` and `agent_state_is_stale` helpers order one
  buffered event against a snapshot. See [Sessions](concepts/sessions.md) and
  `docs/public-api.md`.

### 2026-11-14, conflict generation record, #2145

- A `conflict` runtime on list, inspect and event responses reports
  `generation_recorded`: `true` when the record names the worker generation
  that stop and remove prove, `false` otherwise. The Rust `can_stop` and
  `can_remove` helpers are false for a conflict that reports `false`, matching
  the daemon's refusal. See [Sessions](concepts/sessions.md) and
  `docs/public-api.md`.

### 2026-11-14, profile launch options, #2150

- Host agent profiles accept `[options.<id>]` tables: closed choices with a
  label, a default and per-choice `args`, `env` and `min_runtime`. The selected
  choices' args follow the profile args in option-id order and their env joins
  the profile env; choice env keys, values and args pass the load rules of
  [Agent profiles](concepts/agent-profiles.md#launch-options).
- `session.new` takes `agent_options` (behind
  `session_new_agent_options_supported`; the Rust client and the TypeScript SDK
  refuse with `session_new_agent_options_unsupported` and send nothing) and
  refuses an undeclared option or choice (`agent_option_unknown`,
  `agent_option_choice_unknown`, `agent_options_not_declared`) or an
  unavailable floored choice (`agent_option_choice_unavailable`).
  `pohunek session new --opt OPTION=CHOICE` sends it.
- Sessions record the resolved choices (`SessionInfo.agent_options`, store
  schema 20) and resume with them; the profile revision covers only the
  selected choices, and a removed recorded choice is `agent_option_choice_missing`
  even with `--accept-profile-change`.
- `host.inspect` reports `AgentRuntime.options` with each choice's availability,
  and `pohunek plugin profile show <name> [--json]` prints them.

### 2026-11-14, profile presets and fold, #2150

- A host profile file whose root holds a `[preset]` table is a preset: it
  names a parent profile and a selection of its options (`[preset.options]`,
  optional `locked`), plus `display_name` and `audience`, and launches as the
  parent with the merged selection under its own name and labels. A selection
  sent to a locked preset is `agent_options_locked`. See
  [Agent profiles](concepts/agent-profiles.md#presets).
- A preset session's revision is the parent's followed by the parent name, so
  editing the parent's selected choice or re-parenting needs a decision, while
  the preset's labels, `locked` and choices do not. `package.bind_profile`
  (`plugin profile migrate`) refuses a preset, the release step skips it, and
  `host.inspect` lists it with its labels, its choices as defaults, and no
  options when locked.
- `pohunek plugin profile fold <name>... --into <parent> --dry-run [--json]`
  proposes a parent with `[options]` and one preset per input, with env
  values replaced by placeholders and credential-looking arguments refused.
- `pohunek plugin profile create` takes `--options-file <path>` (`options_toml`
  on `package.create_profile`, behind `package_create_profile_options_supported`)
  and `--preset-of <parent> [--opt OPTION=CHOICE]... [--locked]`, which writes a
  preset through the new local-only `package.create_preset` method (behind
  `package_create_preset_supported`). `plugin profile list` shows a preset with
  the state `preset` and `preset_of` in `--json`.

### 2026-11-14, per-session attention isolation, #2166

- `pohunek.attention.children=isolate` on a parent session withholds the attention of everything spawned under it: the attention coordinator suppresses the descendants' blocked and approval inbox records at both the defer and the post-debounce flush check (their turn signals are still recorded, `session.wait_turn` keeps working), and `session.list` annotates the affected rows with `attention_isolated_by` (nearest flagged ancestor wins; never on `session inspect`). See the protocol reference and [Sessions](concepts/sessions.md).

### 2026-11-14, stop through a pending terminal commit, #2330

- `session stop` and `session rm` right after a session ends no longer fail
  with `worker_operation_failed` "terminal journal commit is still pending;
  retry stop" when the worker's 10 s wait for its terminal commit elapses on a
  loaded host: the daemon sends the stop once more, which waits up to another
  10 s for the commit. A commit still pending after both waits fails as before,
  and the pending stop intent decides the outcome. See
  [Sessions](concepts/sessions.md).

### 2026-11-14, a repaint keeps a record-backed approval open, #2339

- After a record-backed `blocked` opened an approval, a `Working/Process` edge
  (output no detection rule names) no longer resolves it. Such output appears
  only once the record is gone (a root `clear`, a lag resync, a reconfigure),
  because a held record suppresses the process edge, and on a runtime that
  reports its own status it is a repaint, the same rule `session.input`
  already applies to process-sourced working. The approval stays unread
  until a working edge from the program's status channel or a screen rule,
  which resolves it also straight after the repaint's own `Working`. Before,
  the outcome after a root `clear` depended on how the terminal chunked the
  redraw: a single-chunk redraw left the approval unread, a split one
  acknowledged it. See the architecture section on OSC 7501 program status.

### 2026-11-14, profile option follow-ups, #2343

- A resume records the option choices its profile resolution took on the
  session (`SessionInfo.agent_options`, the resume binding): the recorded ones,
  and the default of an option the record lacks. A relaunch accepted with
  `accept_profile_change` after an option was added therefore lists that
  option's default, and the record always matches the frozen profile revision.
  New scenarios pin the recorded choices on the adopted built-in, newer-version
  and repinned resume paths. See [Agent profiles](concepts/agent-profiles.md).

### 2026-11-14, Onboarding guide, #2344

- New [Onboarding](guides/onboarding.md) guide (`guide/onboarding`, intents
  `setup` and `project`) for an assistant session marked with `onboard.mode`:
  the host checks with their pass condition and fix owner, project proposals
  from `project candidates` (exists, not registered, used within 90 days or
  with at least 3 sessions), session groups through `companion.group`, profiles
  only through `plugin profile create`, the guided and automatic mode rules
  with the grant ids and the non-grantable floor, the hand-over wording, the
  `onboard.state=done` end marker, and the Claude allow and deny rules and the
  Codex arguments of the `pohunek-onboard` launch profile.

### 2026-11-14, plugin profile rm, #2346

- `pohunek plugin profile rm <name> --digest <file digest> [--json]` and the
  local-only `package.remove_profile` method (behind
  `package_remove_profile_supported`) remove a host profile or preset file only
  while it still has the `file_digest` that `plugin profile list --json --all`
  reports; the removal is daemon-mediated and bound to the inode it read. New
  error codes: `package_profile_builtin`, `package_profile_package_runtime`,
  `package_profile_in_use`, `package_profile_has_presets` (both follow the file a
  name opens, including in-tree links and case-folded spellings); a changed file
  is `package_profile_digest_mismatch`. A create that resolved a profile removed
  before it took the launch guard fails with `agent_profile_not_found`. See
  [Agent profiles](concepts/agent-profiles.md) and
  [Runtime packages](guides/runtime-packages.md).

### 2026-11-14, onboarding removal floor, #2349

- The [Onboarding](guides/onboarding.md) floor names
  `pohunek session retention sweep` with `--apply` and
  `pohunek plugin profile rm`. The Claude deny table has
  `Bash(pohunek session retention sweep *--apply*)` and
  `Bash(pohunek plugin profile rm *)` (always). Like the other `Bash` deny
  rules, they refuse the usual spellings of these commands and are not a
  security boundary.
- `cargo xtask docs check` fails (`onboarding-floor`) in three cases:
  - a `pohunek` command of the floor has no always-on deny rule;
  - a `--flag` the floor names for a command has no always-on rule carrying
    that flag;
  - a `Bash(pohunek ...)` deny rule names no floor command and is not one of
    the listed gap rules.

### 2026-11-14, retried stop keeps its connection, #2352

- A stop the worker refuses because its terminal commit is still pending is
  sent once more on the control connection the stop still holds, so the
  retried stop never waits for the connection again: a stop waits for the
  connection once and for the worker's answer at most twice, the bound the SDK
  stop budget covers. See [Sessions](concepts/sessions.md).

### 2026-11-14, worker logs why a runtime faulted, #2354

- The worker logs a `worker.runtime.faulted` ERROR event with `error.message`
  whenever a session runtime faults, so the cause of a stop or removal that
  fails with `worker_operation_failed` "runtime faulted before its terminal
  journal commit" is in the session's worker log. See
  [Debug a durable session runtime](runbooks/debug-session-runtime.md).

### 2026-11-13, stale program-status record fallback, #2138

- A `[program_status]` manifest may declare `stale_after_ms` (1..=3600000
  milliseconds). A held OSC 7501 record that disagrees with the screen for
  that long (a `blocked` record over an idle or working screen with no
  dialog, a `working` record over a weak blocker, an `idle`/`done`/`error`
  record over a working spinner) arbitrates as absent until the next record,
  so the screen rules decide. A visible dialog still wins at once; the
  staleness clock runs on no other disagreement. Only the Claude manifest
  declares the key (`stale_after_ms = 30000`); the feature
  `program-status-staleness-v1` owns it and the Claude package 2.2.0 requires
  it, so an older core refuses the package. Each fallback start and end is
  logged at info level under `session.program_status.gate` with the record
  state, the record age, the winning rule and the screen state; the
  `agent_state` event and `session.detection` carry the same frozen values
  as `fallback`, and `session detection` prints them. An idle under the
  fallback resolves a record-backed blocked attention, the way an idle
  record closes it after a dismissed dialog. See
  [Program status (OSC 7501)](guides/claude-package.md#program-status-osc-7501)
  and the architecture section on OSC 7501 program status.

### 2026-11-13, profile display name and audience, #2150

- Host agent profiles accept two optional presentation-only top-level keys:
  `display_name` (trimmed free text, at most 128 bytes, no hidden or separator
  characters) and `audience` (`owner`, `agent` or `hidden`; absent means
  `owner`). An invalid value is `invalid_profile` at launch. Neither key enters
  the profile revision, so label edits never trigger `agent_profile_changed`.
  `host.inspect` reports them on each resolvable profile's `runtimes` entry and
  `session list`/`session inspect` carry the live label as `agent_display_name`;
  the human `host inspect` table, `session list` (as `<agent> (<display_name>)`)
  and `inspect`, and `plugin profile list` (owner profiles by default, `--all`
  reveals the rest; new `DISPLAY NAME`/`AUDIENCE` columns) show them. See
  [Agent profiles](concepts/agent-profiles.md#presentation-labels).

### 2026-11-13, session remove_tree cascade, #2167

- `pohunek session rm <id> --with-children` runs the `session.remove_tree` cascade: the root plus every session whose `spawned_by` chain leads to it, enumerated from a snapshot, removed deepest first, bounded at 64 sessions (`bad_request` beyond). An unknown root is `session_not_found`, an external root `session_external_read_only`, both before anything is removed.
- Every descendant goes through the normal `session.remove` safety with one exception: a live descendant is kept with reason `live` and is never stopped. Only the named root follows `session.remove` exactly, including stopping a live root. A dirty-worktree descendant is kept with `worktree_held` (never waived by `accept_unconfirmed_cleanup`), an `external` descendant with `external`, a generationless `conflict` with `not_removable` without consent and removed with `identity_proof_skipped` under `accept_unconfirmed_cleanup: true`; a kept or refused node keeps its ancestors with `descendant_kept`, and a child that appears mid-cascade is kept with `descendant_added`.
- Origin-session guard: `session.remove_tree` is denied with `plugin_self_target_denied` when the target is the caller's origin session, exactly like `session.remove`. See the public API reference and [Sessions](concepts/sessions.md#removing-a-session-and-its-children).

### 2026-11-13, push reuse, #2204

- A `main` push of `ci.yml` while the workflow-level `CI_REUSE_PUSH` kill switch is `"true"` reuses the green legs of the previous runs of the same tree from this repository (pull request runs, prior main pushes, tier=main delta dispatches, within 24 hours, fork runs never). `scripts/ci-reuse` reads the consumer event: a delta dispatch only accepts a source on the same commit (`head_sha == GITHUB_SHA`), a `main` push may match by recorded tested tree; it decides per job the newest green leg among the candidates, writes per-job `run_id`s and a `source_runs` output, and writes the reuse record only on success. `scripts/ci-evidence` accepts dispatch evidence only from a same-commit source and push evidence from same-tree sources, verifies each reused job against its own source run (age per leg, `success` conclusion, required steps by display name) and names all of them. `test-duplicates` downloads each reused job's JUnit
reports from the source run its record entry names, then the run's own
reports. `cargo-audit` is never reused, the advisory database changes independently of the tree; nightly and schedule runs never reuse; the delta dispatch is unchanged.

### 2026-11-13, protocol window wording, #2215

- The session-metadata predicates and the protocol window docs state the one-version window (`5..=5`); a peer of another version fails with `daemon/version_mismatch`.

### 2026-11-13, fetch_ref tracking refs, #2263

- The `session.new` `fetch_ref` fetch moves no remote-tracking ref, even one a
  configured `remote.origin.fetch` refspec maps; the daemon's own base and
  branch fetches still move `refs/remotes/origin/*` like an owner's fetch. See
  [Worktrees](concepts/worktrees.md#fetching-one-extra-ref).

### 2026-11-12, Skill refusal for a profile over a runtime without hooks, #2187

- `pohunek integration install --skill` and `integration uninstall --skill` (also `skill_only`) for a host profile whose runtime has no daemon-managed hook integration (a profile over Pi) answer `integration_agent_skill_unsupported` instead of `agent_not_installable`, as `--agent pi` already did; the message is `<runtime id or profile NAME> has no daemon-managed hook integration, so the daemon cannot install its agent skill` with the hint to drop `--skill`; a runtime with hooks but no skill location keeps the hint to install a package version that declares one. See [Runtime packages](guides/runtime-packages.md#agent-skill-location).

### 2026-11-12, delta dispatch reuse, #2203

- A `workflow_dispatch` run of `ci.yml` with `tier=main` accepts `delta: true`: the `delta reuse` job finds the newest pull request run of the same tree (within 24 hours) and reuses its green legs; the reusable jobs those legs name skip instead of running again. `scripts/ci-reuse` decides the skip list from `scripts/ci-reuse.json` (21 jobs, `mode == "full"` required for the selection-dependent ones, ambiguous sources run everything). A full dispatch (`delta: false`) stays the default and `scripts/release` keeps dispatching full runs. `scripts/ci-evidence` accepts the union of the evidence run and the recorded source run as evidence for the commit and names both runs in its report.

### 2026-11-12, session new fetch_ref CLI, #2216

- `pohunek session new --fetch-ref <ref> --fetch-commit <sha>` (requires `--branch`) fetches one extra ref from `origin` into the worktree's repository without checking it out (a GitHub pull-request head is `refs/pull/<n>/head`); the commit is a full lowercase hex id the ref must peel to, the `--json` output carries it as a top-level `fetched_ref` and the human output prints `fetched: <source> -> <ref> at <commit>`. The capability refusal lives in the Rust client gate (`session_new_fetch_ref_unsupported`, class `daemon`, before anything is sent); a first response without the outcome from an advertised daemon fails with `fetch_ref_outcome_missing` (the session keeps running, its id in `details.session_id`), and a `--request-id` replay answers `replayed: true` with no `fetched_ref`; the fetch itself needs git 2.29 or newer on the host and fails with `fetch_ref_failed` on older hosts. `pohunek assistant` takes no such flag. See the CLI reference and [Worktrees](concepts/worktrees.md#fetching-one-extra-ref).

### 2026-11-12, session new fetch_ref, #2216

- `session.new` with `branch` accepts an optional `fetch_ref` (`source_ref` plus
  `commit`): the daemon fetches one extra ref from `origin` into the worktree's
  repository without checking it out, after base resolution and before any hook
  runs, and promotes it to `refs/pohunek/sessions/<session_id>/fetched` once
  the checkout stands, which lives for as long as the worktree binding (a
  failed or refused request leaves nothing behind; `FETCH_HEAD` gains no entry
  from it (which needs git 2.29 or newer) and no submodule is recursed
  into). A GitHub pull-request head is
  `refs/pull/<n>/head`; the daemon has no forge-specific knowledge. The commit
  is a full lowercase hex id the fetched ref must peel to. The first response
  reports `fetched_ref` (`ref`, `source_ref`, `commit`); a replay and the
  stored session never carry it. Clients check
  `HostCapabilities.session_new_fetch_ref_supported` first (the Rust client and
  the TypeScript SDK refuse with `session_new_fetch_ref_unsupported` without
  sending). See [Worktrees](concepts/worktrees.md#fetching-one-extra-ref).

## 0.42.0

### 2026-11-11, conflict session removal, #1362

- `SessionInfo::can_stop()` and `can_remove()` are true for a `conflict` runtime that names its worker and worker instance (the daemon proves the identity before it acts, so a refusal is still possible, and a conflict that names no generation is refused without the consent) and false for one that does not; the retention sweep still never selects a conflict. `session rm --accept-unconfirmed-cleanup` also removes a conflict that names no worker generation and reports `identity_proof_skipped`. See [Debug session runtime](runbooks/debug-session-runtime.md).

### 2026-11-11, Muse handshake across /clear, #1924

- The Muse reporter keeps the Pohunek route after `/clear`: the session worker writes a `0600` handshake file (`launch-input.muse-handshake.json`) before it starts Muse, the overlay passes the reporter its path, the session id and the hook trace location, and the reporter reads the file only when the `POHUNEK_*` environment is absent. `Initialize` gains the optional `handshake_file`; a worker that predates it writes nothing and the reporter traces `handshake_missing`. A handshake file the reporter refuses (missing, unsafe, unreadable, too large, malformed or written for another session) reports nothing and appends one `handshake_*` trace line; a session started before the upgrade keeps the reporter of its launch and stays silent after `/clear` until it is resumed or relaunched. See [Hook schemas and integration handlers](guides/runtime-packages.md#hook-schemas-and-integration-handlers).

### 2026-11-11, version probe open range and deadline, #1963

- `version_probe` may omit `below` (an open-ended range `[min, ..)`) when the descriptor requires `version-probe-open-range-v1`; a release below `min` is refused naming the minimum. A probe that runs to its 2 second deadline is `agent_runtime_unsupported` with its own message and `recover` hint (same code); the only values forwarded into the probe's otherwise private environment are the launch `PATH` and the runtime's `[launch_env]`. See [Runtime packages](guides/runtime-packages.md#version-probe-environment-and-deadline).

### 2026-11-11, composer_absent detection matcher, #1968

- A detection manifest rule may add `composer_absent = true` (runtime feature `detect-composer-absent-v1`): the rule applies only while the screen shows no prompt box, so a dialog that replaces the composer fails closed. See [Runtime packages](guides/runtime-packages.md#dialog-rules-that-fail-closed).

### 2026-11-11, placement-v1 follow-ups, #1973

- The placement escape check documents that a generation is also reported `unobservable` when a process that carries its marker cannot be classified, in `docs/public-api.md`, `docs/architecture.md` and [runtime-packages](guides/runtime-packages.md). No behavior changed.

### 2026-11-11, Checkout trust descriptor-based read, #2025

- The trusted-checkout check opens every component below the launch directory relative to its parent without following a symbolic link, reads each declared file up to 4 MiB (64 MiB in total) in-process, and hashes all files with one git process. Updated [runtime-packages](guides/runtime-packages.md).

### 2026-11-11, Assistant context package pin, #2066

- A session launched by `pohunek assistant` pins the digest of the assistant context package it reads by path: `session.new` takes `context_package_digest` (advertised by `session_new_context_pin_supported`), and `plugin uninstall` of that digest is refused with `package_referenced` while the session is live, lost or resumable, also after a newer release was selected and after a daemon restart. `session rm` or retention releases the pin. Updated [runtime-packages](guides/runtime-packages.md). The pin is a persisted-shape change: store schema 18, a no-op migration from 17 (a resume binding may record `context_pin`; a schema 17 line reads as unpinned and is never backfilled). A daemon that predates schema 18 refuses the newer store; roll back with the `metadata.jsonl.pre-schema-<old>` backup the migration takes (`<old>` is the oldest schema found, `-17` from 0.41, `-15` from 0.40.x; sessions created since are lost) or keep the newer release.

### 2026-11-11, blocked kind in the session snapshot, #2097

- `SessionInfo` carries an optional `blocked_kind` (`permission`, `question`, `auth`, `unspecified`) while `activity` is `blocked` and the program's OSC 7501 record reported the wait, so `session list`, `session inspect`, session events and a reconnect reseed show what a blocked agent waits for. It is derived from the live detector and never stored. `session list` shows `blocked/<kind>` in the ACTIVITY column and `session inspect` a `blocked_kind` row.
- A `blocked` record that names no kind is reported as `unspecified` (the generic `agent_blocked` record), so an `idle` record after it resolves the attention record even under a dialog the screen rules read. The notification projector resyncs a lagged session from the snapshot kind instead of reading it as generic. See the `agent_state` event and the `SessionInfo` fields in `docs/public-api.md`.

### 2026-11-11, Revoked package digest follow-ups, #2099

- The `package_revocations_unreadable` repair now covers a damaged or newer-schema `revoked-digests.json`: remove it and install the latest release catalog again, which records its revocations anew; a revocation that no later catalog repeats is lost. Updated [runtime-packages](guides/runtime-packages.md) and [runtime-package-archive](concepts/runtime-package-archive.md).
- `command.run` refuses a command of a catalog-authorized package whose digest a recorded catalog revoked with `command_unavailable`. Updated [runtime-packages](guides/runtime-packages.md).

### 2026-11-11, Context pin capability check on the session.new connection, #2113

- The Rust client checks `session_new_context_pin_supported` on the connection that carries `session.new` when the request has a `context_package_digest`, and fails with `daemon/session_new_context_pin_unsupported` without sending it. This covers an assistant launch whose daemon was replaced by an older release after the launch read its capabilities. Updated [runtime-packages](guides/runtime-packages.md).

### 2026-11-11, Checkout trust stalled file system call, #2120

- A launch stops waiting for a trusted-checkout evaluation that has not finished within its 30 second deadline, for example one stalled in a file system call on a hung mount below a declared path. It withholds the trusted arguments, logs one `checkout_trust.failed` warning and no longer holds the session launch for the stalled call. Updated [runtime-packages](guides/runtime-packages.md).

### 2026-11-11, composer_absent limits, #2123

- The `composer_absent` guidance now states that the prompt-box fact counts every horizontal-rule line on the visible grid, so the matcher only suits a dialog that draws no rule line of its own; a dialog that draws one rule is defeated by a single quoted rule line. See [Runtime packages](guides/runtime-packages.md#dialog-rules-that-fail-closed).

### 2026-11-11, project candidates, #2131

- New read-only `project.candidates` method and `pohunek project candidates [--sources pohunek,history] [--json]`: it proposes repositories from the host's pohunek sessions and, only when `history` is named, from the head of the agent CLI history files the installed runtime packages declare in `[transcripts]`. Only the working directory of the first record that names one and the file's modification time are read; symlinks are never followed, paths outside the home, missing, temporary or outside a git repository are counted in `dropped`, origins lose their userinfo, and reached bounds are reported in `limits_reached`. See [Projects](concepts/projects.md#project-candidates) and the `project.candidates` entry in `docs/public-api.md`.

### 2026-11-11, plugin profile create, #2132

- `pohunek plugin profile create` and the local-only `package.create_profile` method create a validated, pinned, 0600 host agent profile; `[env]` holds only the base runtime's config home variable and secrets stay `secret_env` names. `plugin profile list` reports `file_digest`, the value `--replace` expects. New error codes: `package_profile_exists`, `package_profile_digest_mismatch`, `package_profile_credential_literal`, `package_profile_home_invalid`, `package_profile_home_unsupported`, `package_profile_dir_unsafe`; capability `package_create_profile_supported`. See [Agent profiles](concepts/agent-profiles.md) and [Runtime packages](guides/runtime-packages.md).

### 2026-11-11, setup hook selection, #2133

- `pohunek setup --hooks none|all|<agent[:profile]>,...` limits the hooks setup installs to the selected agent homes (default `all`). The preview, the `--json` result and `--dry-run --json` list only the selected homes; an unknown agent or profile is a usage error with the code `setup_hooks_unknown`. See "Host setup" in `docs/cli.md`.

### 2026-11-11, plugin index context entries, #2134

- The plugin index has a schema 2 (`official-index-v2.json`, its own signature domain) whose entries carry a `kind` of `runtime` or `context`; `context` entries authorize context packages (`pohunek.context.<name>`, no runtime or commands) under a verifier rule with no cross-kind authorization. Schema 1 and its file stay as they are for hosts that read only schema 1. `HostCapabilities` gains `package_install_index_context_supported`, `pohunek plugin install pohunek.context.<name>` resolves from the schema 2 index, and the release daemon's gaps carry an optional `profile`. See [Plugin index](concepts/runtime-catalog.md#plugin-index). A revoked context package is no longer served to the assistant launch (`assistant_package_missing` names the publisher's revocation and points at `pohunek setup`), and `pohunek setup` keeps a serving selected assistant version that is not older than the listing and replaces one that is older or does not serve.

### 2026-11-11, setup installs the assistant package, #2134

- `pohunek setup` resolves `pohunek.context.assistant` for the release through the signed plugin index (schema 2), previews it with its digest in `assistant`, installs it under the same consent and ends a run that could not install it with `setup_incomplete` and the manual command; `setup --index-url` replaces the official index (CLI reference, host setup guide, install guide).

### 2026-11-11, agent skill install, #2135

- `integration install --skill`, `update --skill`, `uninstall [--skill]` and `status` install, refresh, remove and report the bundled agent skill per agent home, with the ownership marker `.pohunek-managed`. The runtime package declares the location in `[agent_skill]` (runtime feature `agent-skill-v1`): Claude `skills` in its config home, Codex the shared `~/.agents/skills`. New error codes `integration_agent_skill_unsupported`, `_foreign`, `_modified`, `_unsafe`; capability `integration_agent_skill_supported`. The skill artifact moved to `crates/knowledge/src/agent_skill/SKILL.md`. See [Runtime packages](guides/runtime-packages.md#agent-skill-location) and [Agent skill](guides/agent-skill.md).

### 2026-11-11, input acknowledgement evidence, #2140

- `session input --until working` and `session new --input-ack-timeout-ms` (`prompt_delivered`) no longer accept process-sourced activity (terminal output such as the startup banner or the composer repainting the typed text) as proof that an input started a turn on a session whose manifest declares a program status source (Claude, Codex, Pi). Program status records, hook reports, title or screen rules after the write, and a prompt acceptance still confirm it; otherwise the call ends in `session_input_timeout`, whose recovery hint says to read the screen before resending or pressing Enter. See [Sessions](concepts/sessions.md) and [the agent skill guide](guides/agent-skill.md).

### 2026-11-11, checkout trust scratch sweep, #2141

- Daemon start removes every `pohunek-trust-*` scratch repository below `<worker state root>/checkout-trust` (the daemon is its only writer, so each one is left over from a daemon that stopped during a stalled evaluation); other entries are kept, and a removal failure logs `checkout_trust.sweep_failed` without stopping the daemon. An evaluation that recorded its answer when the launch's deadline passed keeps that answer. See [Runtime packages](guides/runtime-packages.md).

### 2026-11-11, retention ended_at, #2162

- `SessionInfo.ended_at` records when a session entered `stopped`, `done` or `failed` (store schema 19; the migration copies `updated_at` into it for a finished record). A terminal session ages for retention from it, a `lost` runtime from `last_connected_at`, and a record without it from `updated_at`. See [Sessions](concepts/sessions.md). A release that predates schema 19 refuses the store; roll back by restoring the `metadata.jsonl.pre-schema-<old>` backup the migration wrote (`-17` from 0.41, `-15` from 0.40.x), which loses the sessions created since.

### 2026-11-11, protocol window and upgrade docs, #2176, #2130

- The update runbook, the architecture notes, the Hermes operator guide and skill, and the project instructions state the public protocol window as `5..=5`: protocol 5 (since 0.41) raised the minimum, so a client, hook or plugin of 0.40.x or earlier is refused with `daemon/version_mismatch`, while 0.41 and 0.42 peers interoperate. The runbook and `docs/install.md` gain the Claude Code floor step: upgrade Claude Code to 2.1.309 or later before `pohunek service check` and `pohunek service upgrade`. Other corrections: the store schema in `public-api.md`, the removed Claude completed-turn and title rules, the notification retention text (one `record_ttl_secs`, no policy), and who reinstalls hook assets.
- The TypeScript SDK refuses `session.new` with a `context_package_digest` against a daemon that does not advertise `session_new_context_pin_supported`, with `session_new_context_pin_unsupported` (`ClientError.kind` `sessionNewContextPinUnsupported`), like the Rust client.

### 2026-11-10, Revoked package digests, #2080

- A catalog's `revoked_digests` are now persisted in `revoked-digests.json`, a sibling of `catalog-state.json` (which stays schema 1). An installed official package whose digest a later catalog revoked is refused with `package_revoked` for fresh launches, resume, relaunch, `plugin select`, enabling and profile pins; running sessions keep running and are flagged in `session list` (a `hook` warning) and `plugin doctor`. Updated [runtime-packages](guides/runtime-packages.md), [runtime-catalog](concepts/runtime-catalog.md) and [runtime-package-archive](concepts/runtime-package-archive.md).

### 2026-11-10, Claude attention from the 7501 kind, #2084

- `agent_state` events carry an optional `blocked_kind` (`permission`, `question`, `auth`) taken from the OSC 7501 `blocked` record, and the notification projector derives the attention record from it: `permission` is `approval_required`, `question` (AskUserQuestion, MCP elicitation) and `auth` are `agent_blocked` with `reason=question` / `reason=auth`. The kind applies to every program that reports 7501 records (Claude Code, Codex, Pi): a `kind=permission` dialog is `approval_required`, no longer `agent_blocked`. The Claude integration registers no `Notification` hook any more (integration version 17); reinstalling strips the earlier registrations. A record that leaves `blocked` for `idle` or `done` resolves the attention record. See [Claude package](guides/claude-package.md#program-status-osc-7501) and the `agent_state` event in `docs/public-api.md`.

### 2026-11-10, Claude floor 2.1.309, #2084

- The Claude package supports Claude Code from 2.1.309 (package version 2.0.0, range `[2.1.309, 3.0.0)`); an older release is refused at launch and resume with `agent_runtime_unsupported`. The manifest sets `authority_from = "2.1.309"`, drops the title rules and the completed-turn rule, and keeps the status-line and footer working rules marked `below_authority` as the fallback while no record is held (a lag resync, reconfigure or adoption mid-turn); the dialog rules and the prompt box stay. A shell session answers the probe of a listed program (`[process]` matchers of the runtimes with `answer_probe`) running in the PTY foreground, so a hand-started Claude reports through records (additive worker `Initialize.probe_foreground_programs`). See [Claude package](guides/claude-package.md#program-status-osc-7501).

## 0.41.0

### 2026-11-09, notification lifecycle cut, #2046, #2043, #2058

- Protocol 5 is the only served version (announced break): the notification update, delete, policy and retention methods are gone, `pohunek notifications` has `list` and `watch` only, and sessions launched before the upgrade must be relaunched because their hooks announce protocol 4.
- The inbox holds `agent_blocked` and `approval_required` only. Wait for a turn end with `pohunek session wait` (`turn_completed`, or the new `turn_error`); see [agent skill](guides/agent-skill.md) and [sessions](concepts/sessions.md).
- Resolved attention records expire after the `[notifications]` `record_ttl_secs` of `service.toml` (default 14 days); the store is `notifications.jsonl` format 3.
- A terminal approval notice (`OSC 9`, `OSC 777 notify`, `OSC 99`) is a fallback attention source when neither a program-status record nor a hook speaks for the session.

### 2026-11-09, assistant context package, #2049

- The assistant knowledge bundle is no longer embedded in the binaries. `pohunek assistant` reads it from the selected, enabled context package `pohunek.context.assistant` (`[context]` in `runtime.toml`, feature `package-context-v1`), and the launch fails with `assistant_package_missing` and a remedy when the package is absent, unselected, disabled or modified. The launch snapshot records `pohunek_version` (the launching client); the prompt names the package version. `pohunek assistant --degraded` is gone, and a remote repeat under a request id replays instead of answering `session_request_conflict`. See [runtime-packages.md](guides/runtime-packages.md) (Declaring a context package).

### 2026-11-09, relay extraction, #2053, #2054, #2055

- The team relay (server, HTTPS API, client library, CLI command group and design documents) moved to the separate `pohunekd/pohunek-relay` repository with its history and open issues. [Team relay](concepts/team-relay.md) now states what core keeps: stable host identity, host-local governance, the `RelayId`, relay principal and team types, and the `LaunchSource::RelayProfile` seam. Core release archives no longer contain `pohunek-relayd`, and the relay PostgreSQL CI shard is gone.

### 2026-11-08, OSC 9;4 progress parser, #2040

- The detector reads `OSC 9 ; 4 ; <state> [; <percent>]` as typed progress (states 0 to 4, percent 0 to 100) and exposes it to manifests as the `osc_progress` region text `4;<state>`. A plain `OSC 9 ; <text>` notification and a malformed `9;4` sequence are no longer progress evidence, so approval notices no longer flip a session to blocked or working. The generic shell manifest maps `4;0` to idle and `4;3` to working; states 1, 2 and 4 map to no activity. See `docs/public-api.md` (`state_source`).

### 2026-11-08, program status release gate, #2041

- A detection manifest may declare `[program_status] authority_from`. OSC 7501 records are authoritative only for a runtime release at or above it, as probed by the session's launch; below it, or with the release unknown, the worker answers no probe and the title and screen rules decide. The official Claude (2.1.309), Codex (0.163.0) and Pi (1.1.0) manifests declare it. A visible dialog over a `blocked` record is reported with `state_source = screen`. See [runtime packages](guides/runtime-packages.md#declaring-program-status) and [Claude package](guides/claude-package.md#program-status-osc-7501).

### 2026-11-08, retire covered screen rules, #2042

- A detection rule may set `below_authority = true`: it serves runtime releases below the `[program_status] authority_from` gate and is skipped for activity while the gate is open and a record is held, while input readiness still evaluates it. The Claude working and idle screen rules (`live_status_spinner`, `live_turn_footer`, `live_prompt_box`, `completed_turn_status`) and the Pi `working_rule` and `idle_editor_rule` carry it; Codex keeps every rule, since its non-title rules are dialog, blocked or record-correcting. See [runtime packages](guides/runtime-packages.md#declaring-program-status).

### 2026-11-08, detection status, #2044

- `session.detection` gains an optional additive `status` object and `pohunek session detection` prints it before the region previews: the `state_source` that decided the activity, whether the OSC 7501 probe is answered, the held record and its state, the release gate (`declared`, `open`, `reason`, `runtime_version`, `authority_from`) and the age of the last applied evidence. A probe the worker does not answer under a closed gate reads `unanswered, screen only`. See `docs/public-api.md` (`session.detection`).

### 2026-11-08, prune wave 0, #2058, #2039, #2037, #2038, #2036

- Workflow plugins, daemon idle stop, session fork and the debug commands `store rejected`, `runtime-inventory` and `session policy` are gone from the CLI, the protocol (`method_not_found` on every version) and the guides. `capabilities.fork` stays on session listings and is always `false`.
- Fork data in an older runtime descriptor, host profile or stored session record is accepted and ignored (a descriptor or host profile also logs a warning); see [runtime packages](guides/runtime-packages.md#fork-data-is-ignored).
- The Hermes operator plugin no longer offers `pohunek_session_fork`; `pohunek doctor` still reports metadata-store lines no loader accepts, and the [recovery runbook](runbooks/runtime-package-recovery.md) has the manual remedy.

### 2026-11-06, plugin distribution follow-ups, #1967, #1969, #1971, #2023

The [recovery runbook](runbooks/runtime-package-recovery.md) covers `plugin_trust_required`, `plugin_archive_digest_mismatch` and the unparsable package reference of `plugin_source_invalid`, and names `service_version_lacks_index_channel` beside `service_version_conflict`. The [key ceremony runbook](runbooks/plugin-index-keys.md) stages the offline primary seed as `$d/primary.key` and destroys it with `shred -u`. [Runtime catalog](concepts/runtime-catalog.md) lists `catalog keygen`.

### 2026-11-06, plugin tooling follow-ups, #1975

The refusal names of `xtask index check-entry` are listed in [Plugin repositories](guides/plugin-repositories.md) and [Runtime catalog](concepts/runtime-catalog.md); the proof root of `plugin prove` falls back to `/tmp` when the control socket path does not fit under `$TMPDIR` ([Plugin index keys](runbooks/plugin-index-keys.md)).

### 2026-11-06, checkout trust batch, #1978, #1979, #1980

- Trusted checkout arguments follow the directory and project a session was created in (`ResumeBinding.launch_checkout`, store schema 16, an empty migration with no backfill). Resume and fork append them only when the relaunch directory equals the create-time directory; a fork copies its source's pair. A session stored before schema 16 resumes and forks without the arguments (one `checkout_trust.failed` warning each) until it is created again: fail closed. A run of `trusted_checkout_args` in a descriptor's or host profile's `args` is dropped at create too, and declared files are opened without following a final symbolic link and hashed from the opened descriptor (at most 4 MiB). See [runtime packages](guides/runtime-packages.md#trusted-checkout-arguments).

## 0.40.0

### 2026-11-06, trusted checkout arguments, #1925

- Runtime feature `checkout-trust-args-v1`: a descriptor declares `[runtime] trusted_checkout_args` and `trusted_checkout_paths`, and the daemon appends the arguments at create, resume and fork only when the checkout's origin is a GitHub repository in `service.toml` `[checkout_trust] trusted_repositories` and the declared paths equal the tree of the commit the remote `HEAD` names. See [runtime packages](guides/runtime-packages.md#trusted-checkout-arguments) and [setup](guides/setup.md).

### 2026-11-06, daemon plugin index authorization, #1931

- `package.install` accepts `{"kind":"index","index_path":...}`; `host.inspect` reports `package_install_index_supported`; `daemon.doctor` reports `plugin_index_channel`. See [Runtime packages](guides/runtime-packages.md) and [Plugin index](concepts/runtime-catalog.md#plugin-index).

### 2026-11-06, plugin install by id, #1932

- `pohunek plugin install` takes `--index <file>` and `--index-url <url>`, and installs `<package-id>[@<version>]` through the plugin index; `plugin update` takes `--index <file>`. See [Runtime packages](guides/runtime-packages.md#trust-model).

### 2026-11-06, plugin index channel file in daemon archives, #1933

- Daemon archives carry `plugin-index-channel.json` beside the trust anchor; `service install` and `upgrade` install it and treat it like the anchor, with the new codes `service_staged_index_channel_invalid` and `service_version_lacks_index_channel`. See [Runtime catalog](concepts/runtime-catalog.md) and [Update after release](runbooks/update-after-release.md#plugin-index-channel-file-from-040).

### 2026-11-06, plugin index owner ceremony commands, #1934

- New runbook [Plugin index key ceremony and compromise procedure](runbooks/plugin-index-keys.md) for the `catalog keygen`, `index endorse`, `index revoke` and `index channel` xtask commands. No daemon, CLI or protocol surface changes.

### 2026-11-06, plugin index tooling, #1935

- New `cargo xtask index build|message|attach|verify|throwaway` commands and the entry file schema in [Plugin index](concepts/runtime-catalog.md#plugin-index); the runbook [Plugin index key ceremony and compromise procedure](runbooks/plugin-index-keys.md) gains the signing flow. The package crate exports `index_document_signing_message`, `verify_key_record_document`, `verify_revocation_document` and `check_index_body`, which the daemon's verifier shares. No daemon, CLI or protocol surface changes.

### 2026-11-06, plugin build, prove and release workflow, #1936

- New `cargo xtask plugin build|prove` commands and the reusable `.github/workflows/plugin-release.yml`; the attestation identity that index admission checks is in [Plugin repositories](guides/plugin-repositories.md#admission-through-the-index) and the proof steps and evidence in the [index runbook](runbooks/plugin-index-keys.md#6-build-and-prove-a-plugin-archive). No daemon, CLI or protocol surface changes.

### 2026-11-06, session placement, #1947

- Runtime descriptors declare how a session stays out of a shared host daemon with `[placement]` (runtime feature `placement-v1`); see [Runtime packages](guides/runtime-packages.md#session-placement) and the `SessionInfo.placement` field in the public API. `session.inspect` of a live session and `daemon.doctor` (`placement_escape`) report a process of the generation that left the PTY's POSIX session as a daemon; the check never signals a process. The official Claude Code, Codex, Pi and Hermes packages declare `in_process` placement.

### 2026-11-06, Cline hook handler, #1953

- Runtime feature `integration-cline-hook-v1` adds the `cline-hook-v1` handler, which keeps a Cline session local: it contributes `CLINE_SANDBOX=1` and `CLINE_SANDBOX_DATA_DIR` to every launch (refusals `cline_launch_arg_refused`, `cline_launch_env_refused`, `cline_data_root_invalid`, `cline_config_home_missing`) and installs a stateless reporter as six hook files in `<CLINE_DIR>/hooks/` (`integration_hook_path_conflict` for a file it does not own). See [Runtime packages](guides/runtime-packages.md) and the integration handler section of the public API.

### 2026-11-06, control connection deadlock, #1983

- The daemon reads each worker control connection continuously and the worker writes events without pausing its request loop, so a large request after an output burst no longer wedges `session screen`, `session input` and `session stop`. New optional `service.toml` `[deadlines]` keys `worker_send_ms` (15000) and `worker_answer_ms` (60000) close a control connection whose request write or answer does not finish; the watcher reconnects. `session stop` of a worker that does not answer ends its supervised job after the recorded identity is proven, and the session ends `stopped`. Documented in `docs/public-api.md` and `docs/architecture.md`.

### 2026-11-06, checkout trust refusals, #1985

- The [runtime packages guide](guides/runtime-packages.md#trusted-checkout-arguments) and `docs/public-api.md` list the on-disk checks that withhold trusted checkout arguments (case-folded entries, a declared path opened under another spelling) and state that the git calls and the on-disk walk share one 30 second deadline.

### 2026-11-05, package authority extraction, #1627

- The `package.*` operations moved from `crates/daemon/src/session/package_lifecycle/` to `crates/daemon/src/packages/`; the source map and the package recovery runbook name the new paths. No behavior, wire or CLI change.

### 2026-11-05, signed plugin index verifier, #1929

- `crates/package/src/plugin_index.rs` adds the pure `verify_index`, `parse_index_envelope` and `VerifiedIndex::authorize`; see [Plugin index](concepts/runtime-catalog.md#plugin-index). No daemon, CLI or protocol surface changes.

### 2026-11-05, plugin index state and channel parser, #1930

- `crates/package/src/index_state.rs` adds `Registry::index_state` and `Registry::record_index`; `crates/package/src/index_channel.rs` adds `parse_index_channel`; see [Plugin index](concepts/runtime-catalog.md#plugin-index) and [Index state](concepts/runtime-package-archive.md#index-state). No daemon, CLI or protocol surface changes.

## 0.39.0

### 2026-11-02, one state for a crashed session, #422

- `SessionInfo::condition()`, `recovery()` and `loss_message()` in `crates/protocol` derive the one client-side state, the recovery outlook and the readable cause from fields every protocol 4 daemon already sends; nothing is added on the wire or in the store. The TypeScript SDK mirrors the rule as `sessionCondition()`.
- The CLI `STATE` column, a `lost <id>: <cause>; <recovery>` footer line and the `inspect` rows `condition` and `lost` show it. The projector turns a proven loss into the `Error` notification "Session crashed" and an unproven one into "Session runtime lost", once per loss (a runtime that answers again and is lost again within its generation is reported again); the notification format is unchanged (the cause rides in the free metadata map).
- A `runtime_lost` loss discharged by `loss_cause=user_manager_lost` resumes without the fresh sweep that `runtime_lost_cleanup_unconfirmed` requires (documented at the resume row and in the sessions concept page).
- The projector also reads `session_runtime_lost` events: a loss that startup reconciliation or a running-session classification commits is announced by that event alone, so before this change the projector never saw it. The notification metadata allowlist gains `cause`, `oom_killer`, `memory_peak_bytes` and `loss_cause`.
- A record that was lost in the same generation and state when the daemon starts is announced again to the event stream and to the notification projector as a baseline (`ProducedEvent.origin = Replayed`): it is never news, whatever the notification store holds. Every other change reaches the projector as a live event, and the projector dedupes an unproven loss against the store: a `u<ordinal>_<generation>` record of that generation created at or after the runtime's `last_connected_at` (the time of its latest cure) covers the loss, so a proof of a reported loss, a retry after an unclassifiable start, a snapshot and a restart add no second notification, while a runtime that answered again and is lost again is reported under the next ordinal.

### 2026-11-02, background idle hold, #495

- Idle stop no longer stops an opted-in session while its `background` snapshot lists live work of kind `subagent`, `workflow`, `shell`, `monitor` or `mcp_task`. `activity` keeps its turn meaning; teammates, provider-internal kinds and bare `running` subagent rows (Codex) do not hold. See [Idle stop](concepts/sessions.md#idle-stop).
- When the last live item disappears the idle clock restarts from that moment, so the stop comes a full limit later. The hold has no age limit.
- No protocol, store or worker change; clients render `background` next to `activity`.

### 2026-11-02, Claude package session name, #979

- Claude package 1.2.0 declares `[naming] launch_args = ["--name={session_name}"]` (`requires = ["naming-launch-args-v1"]`), so a named pohunek session runs `claude --name=<name>` at launch, resume and fork. The package needs a 0.39 core.
- Recorded on Claude Code 2.1.289 and 2.1.309: the name is shown in the prompt box rule and the terminal title (2.1.309 sets the bare name as title, 2.1.289 keeps its state glyph), resume shows the current name, a fork its own, and a colliding name is renamed by Claude to `<name>-<adjective>-<noun>`. See [Claude package](guides/claude-package.md#session-name).

### 2026-11-02, launch-name echo discount, #979

- The detector keeps the session name the runtime generation was launched with (`[naming]`) and withholds an OSC title that equals it, or starts with it followed by `-`, from manifest evaluation. Screen regions are never filtered, and `session.detection` previews keep the raw title. See [Claude package](guides/claude-package.md#session-name).

### 2026-11-02, Pi package session name, #979

- Pi package 1.1.0 declares the pair form (see [Runtime packages](guides/runtime-packages.md#session-name-arguments)); Pi reads the name only as the next element of `--name`. Checked from the Pi 1.0.0 and 1.4.0 sources without any model request. See [Pi package](guides/pi-package.md#session-name).

### 2026-11-02, Pi session across a daemon restart, #1115

- The real-Pi lane gains `a_real_pi_session_resumes_after_a_daemon_restart`: with the locked Pi 1.4.0 a launched session survives a daemon restart (the new daemon adopts the live worker and the earlier turn is still on screen) and, after a stop and a second restart, resumes from Pi's session file under the same reference. Only the first turn reaches a model, and that model is the loopback stub; adoption and resume make no request. See [pi-package.md](guides/pi-package.md).

### 2026-11-02, session new and assistant request ids, #1340

- `pohunek session new --request-id <id>` sends the id as `client_request_id`, so repeating a creation whose outcome is unknown returns the session the first one created (`--json` carries `replayed: true`; the prompt-delivery warnings do not apply to a replay). `pohunek assistant` sends a key on every launch against a daemon that advertises `session_new_request_id_supported` (its `--request-id`, or a generated `asst-` plus 32 hex digits) and repeats an unanswered `session.new` once: one budget is measured from the first send, the first attempt gets it less a reserve of five seconds (at most half), the retry the rest. Only a deadline or a failed or dropped connection is retried, never a typed daemon error. An outcome that stays unknown names the id in the error message and recovery; on a local host the launch renders the same opening prompt under an id (its snapshot directory is a function of the id), so rerunning the same command with `--request-id` replays. Against a daemon without the flag the launch sends no key and exactly one request, as before. Documented in `docs/public-api.md`, `docs/cli.md` and the bundled agent skill.

### 2026-11-02, launchd exit evidence, #1343

- `runtime.exit` of a lost runtime is now recorded on macOS too. The daemon arms a kernel exit watch (kqueue `EVFILT_PROC` with `NOTE_EXIT | NOTE_EXITSTATUS | NOTE_EXIT_DETAIL`) on the worker process through `Supervisor::watch_exit` when the runtime becomes live, including adoption at daemon start, and maps the wait status to the existing causes: `exit_code`, `signal`, `core_dump`, and `oom_kill` for a kernel memory-pressure (jetsam) kill. A clean exit is no evidence. A worker that ended while the daemon was down still has no exit. `launchctl print` is never parsed. No wire, protocol or store change. Documented in `docs/public-api.md` and `docs/architecture.md`.

### 2026-11-02, Claude program-status scenarios, #1554

- Real-Claude scenarios on 2.1.309 record the Esc interrupt (a root `idle` record, with `Interrupted` once the reply began) and the `id=` records of a background agent (a child `working` with a `title`, then a child `clear`; the root sequence is unchanged). See [Claude package](guides/claude-package.md#program-status-osc-7501).
- The Claude package's `live_status_spinner` rule also reads a status line whose timer the terminal width cut (`✻ Billowing… (1…`) as working. A parenthesis that opens with anything but a digit, a unit or the cut mark still does not count; the limit is stated in the guide.

### 2026-11-02, Homebrew tailscale on macOS, #1583

- The Tailscale guide and the remote hosts guide say that on Apple Silicon macOS with a stock Homebrew prefix the `tailscale` CLI of the formula is found and run (`/opt/homebrew/bin` is accepted by the executable lookup), and that the App Store and standalone builds are still refused. It was checked on a real Mac with the formula installed and no `tailscaled` running: the doctor `tailscale_cli` check reads "local tailscale state is unavailable", `host list` fails with `tailscale_state_unavailable`, and the daemon logs "overlay state unavailable; serving local-only". No part of a running `tailscaled` is verified on macOS, neither the client side nor the listener.

### 2026-11-02, session rm Linux sweep scope, #1872

- The Linux lost-runtime sweep now dismisses an unreadable-environment process that lives inside the user manager but outside the sessions slice holding the worker (`app-*.scope`, `systemd-run --user --scope`, user services such as `op daemon` or `1Password-BrowserSupport`), or in the worker unit of another session. `session rm` no longer needs `--accept-unconfirmed-cleanup` for them. A process in the worker's own unit, in another generation of the same session, or beside the unit under the sessions slice (tmux's `tmux-spawn-*.scope`) still keeps the removal refused. The rule needs the worker's journaled `worker_control_group` to be a worker unit below its namespace's sessions slice; without it only the user-manager boundary applies. Residual: a descendant that explicitly places a non-dumpable process outside the sessions slice is treated as having left supervision. See [Sessions](concepts/sessions.md), [Architecture](concepts/architecture.md) and the [session runtime runbook](runbooks/debug-session-runtime.md). Revises the 2026-10-26 #186 ruling.

### 2026-11-02, keyed create recovery text and store scan, #1877

- The outcome-unknown recovery of `pohunek session new` names the caller's `--request-id` when one was passed and otherwise offers the `--meta` lookup. The assistant launch keeps an error's own recovery and appends the request-id text; on a remote host a repeat answers `session_request_conflict`, whose `details.session_id` names the created session. The daemon's durable check for a key reads only the matching records (`Store::sessions_holding_request`).

### 2026-11-02, lone carriage return in the assistant prompt contract, #1882

- The shared prompt-contract parser refuses a line of `assistant/system.md` that holds a carriage return which is not part of a CRLF line ending, because CommonMark ends a line there and the text would render as a second item while parsing as one. Both `cargo xtask docs check` and the launch of `pohunek assistant` name the offending line. See [system.md](assistant/system.md).

### 2026-11-02, limit of the attached probe-reply scenario, #1898

- The Claude package guide states that the real-Claude scenario `an_attached_clients_probe_reply_never_reaches_a_real_claude` cannot detect an unstripped client reply: it passes with the worker's stripping disabled on Claude 2.1.309 and 2.1.310, and the guard is the session-worker test `an_attached_terminal_reply_to_an_answered_probe_is_dropped`. See [claude-package.md](guides/claude-package.md).

### 2026-11-02, catalog anchor ancestor policy, #1917

- The catalog trust anchor beside the running daemon executable is read with the executable-lookup ancestor policy: on macOS a user-owned directory chain that `admin` can write (stock Homebrew) is accepted, because whoever can rewrite that chain can already replace the daemon. The anchor file policy, root, Linux and the archive verifiers keep the strict rule. See [Environment resolution](guides/environment-resolution.md).
- The `release_runtime_catalog_unavailable` refusal of the `release-catalog` detection step names whether the trust anchor is missing or cannot be trusted (with the fixed fault text).

### 2026-11-01, why a runtime was lost: killer, peak and loss cause, #422

- `RuntimeExit` gains the optional `oom_killer` (`kernel` or `systemd_oomd`, named only when the manager's kill counters evidence exactly one killer, because a `systemd-oomd` kill also ends the unit with `Result=oom-kill`), `memory_peak_bytes` and `ended_at`. `SessionRuntime` gains the optional `loss_cause` (`user_manager_lost`, `host_restarted`): why a `lost` runtime has no manager verdict. It is set only while `exit` is absent, kept while the runtime stays `lost`, and cleared with `exit`.
- A worker started by a systemd user manager journals that manager's process identity (`worker_manager`, when `MANAGERPID` names its parent); the daemon names `user_manager_lost` when the process is gone within the recorded boot, `host_restarted` when the host booted again. A journal without the field proves neither.
- Additive on the wire (no protocol bump; protocol 3 peers receive neither field) and a persisted-shape change: store schema 15, a no-op migration from 14. A release that predates schema 15 refuses the newer store; roll back with the `metadata.jsonl.pre-schema-<previous>` backup the migration takes. Documented in `docs/public-api.md`, `docs/architecture.md` and the session runtime runbook.

### 2026-11-01, systemd exit evidence detail, #422

- `ExitEvidence` of the systemd backend gains `oom_kills`, `managed_oom_kills`, `memory_peak` and `exited_at`, read from the service interface inside the `InvocationID` bracket of `exit_evidence`. Each property is read on its own: an unknown property or the manager's `UINT64_MAX` leaves it absent and the `Result`/`ExecMain*` verdict intact.
- systemd 251+ ends a unit that `systemd-oomd` killed with `Result=oom-kill`, the same result as a kernel OOM kill. Only the counters (`OOMKills` and `ManagedOOMKills`, systemd 259+) distinguish the killer; on 255-258 the killer stays unknown while `MemoryPeak` still shows.
- The real-systemd lane installs and starts `systemd-oomd`; the scenario for an oomd-killed worker fails with a stated precondition when it is not running. No wire, store or daemon change in this step.

### 2026-11-01, the relay status in the source map matches shipped team admission, #857

- The relay status of [source-map.md](assistant/source-map.md), [architecture](concepts/architecture.md) and [team-relay](concepts/team-relay.md) lists as implemented the issues of the team-relay delivery list that are closed as completed (#69, #80, #81, #85, #91, #92 Google and GitHub team admission with bounded revalidation, #107) and as deferred the open ones (#70, #71, #72, #82, #83, #84, #86, #87, #108, #73, #88).

### 2026-11-01, a runtime's own report ranks as a hook provider, #899

- A session-scoped `notification.create` whose provider is the id of the held session's own runtime and which the runtime's hook schema admits is a hook claim: the record carries the daemon-set `hook_admitted: true`, ranks as a provider hook and upgrades the projector's attention record. A create that is not admitted is stored unmarked, not refused. The notification store is format 2 and reads format 1. See [Sessions](concepts/sessions.md) and `docs/public-api.md`.

### 2026-11-01, hook notifications for unheld sessions, #899

- `notification.create` refuses a report from a hook provider for a session id the daemon neither holds nor is launching with `hook_not_admitted`, even with `retryable_admission`; other producers and the identity reports are unchanged. See [Sessions](concepts/sessions.md) and `docs/public-api.md`.

### 2026-11-01, Codex 0.164 subagent hook sequences, #916

- `compat/codex/subagent-hook-sequences.json` records the hook events of the pinned Codex 0.164.0 for seven multi-agent flows, captured from the real `codex` against the loopback Responses stub (new flow markers in `crates/cli/tests/support/responses_stub.rs`; a probe command is the hook of each event). The opt-in test `a_real_codex_produces_the_committed_subagent_hook_sequences` compares a fresh capture with the file.
- What the capture shows: a resumed child fires no `SubagentStart` (its turn still fires `UserPromptSubmit` for `send_input` and a `SubagentStop`); an interrupted turn (`send_input` with `interrupt`, `interrupt_agent`) and `close_agent` on a running child fire no `SubagentStop`; `multi_agent_v2` tasks reach the child with no child `UserPromptSubmit`; every completed child turn fires one `SubagentStop` with the same `agent_id`. The v1 and v2 root `UserPromptSubmit` carries no `agent_id`.
- `compat/codex/subagent-hooks.json` labels the paths as Codex sends them: the start's `transcript_path` is the child's own transcript, the stop's is the parent's and `agent_transcript_path` is the child's. `codex_subagent_compatibility_fixture_crosses_only_the_lifecycle_boundary` asserts the relation and that no path or message crosses into a claim. The source is pinned to the `rust-v0.164.0` commit.

### 2026-11-01, Codex subagent turns, #916

- `identity-subagent-v1` gains `turn_stop_providers = ["codex"]` beside `stop_requires_start` (precedent #883; same schema id, no new action, field or version). A newer `SubagentStop` of such a provider for a terminal row is one more completed turn: the worker bumps the row's revision, sets `updated_at_ms` and `finished_at_ms` to the arrival time, keeps `started_at_ms`, advances the sequence, and prunes terminal history so the row counts as the newest. Claude and Muse are unchanged (a newer stop for a terminal row only advances the sequence).
- Why: Codex 0.164 sends one `SubagentStop` per completed child turn, and a follow-up (`send_input`, `followup_task`) or a resumed child fires no `SubagentStart` (capture in `compat/codex/subagent-hook-sequences.json`). Before, such a turn was invisible: the row kept its first revision and finish time.
- Not done, by ruling: a running signal for a follow-up or resumed Codex turn. No hook marks every such start in 0.160 to 0.163 (a v1 `send_input` fires a child `UserPromptSubmit`, a v2 follow-up fires nothing), and `PreModelRequest` exists only from 0.164. The scenarios replay the committed capture through the real Codex state hook and a real worker, and crafted claims for the ordering rows. An N-1 worker keeps its compiled rule until its runtime ends.

### 2026-11-01, per-provider subagent capacity, #916

- `ACTIVE_SUBAGENT_CAPACITY` (64) counts the running rows of the claim's provider in `start_subagent`; `MAX_SNAPSHOT_TASKS` (256) stays four times the one provider that lists background tasks. No schema field, version or gate changes.
- Why no safe signal ends a Codex row: 0.164 fires no `SubagentStop` for an interrupted turn (v1 `send_input` with `interrupt`, v2 `interrupt_agent`) or for `close_agent` on a running child, and Codex `Stop` carries no task list, so nothing proves such a child ended. A row left running is correct until its next stop or `lost` at runtime end; the per-provider bound keeps it from refusing another provider (capture in `compat/codex/subagent-hook-sequences.json`).
- Worst case: 3 providers x 64 running rows with the longest accepted id, parent and type (quotes, the widest accepted character once JSON-escaped), 32 terminal rows and a 64-item background snapshot of subagent tasks with the longest label and agent type measure about 0.42 MiB in the journal and 0.39 MiB in the `inspect` response, against the 1 MiB journal and control-line limits (`the_largest_subagent_state_fits_the_journal_and_the_inspect_line`, a real worker).

### 2026-11-01, naming launch args, #979

- Runtime feature `naming-launch-args-v1` (0.39.0): a descriptor's `[naming] launch_args` (for example `--name={session_name}`) hands the pohunek session name to the agent at every launch. The placeholder is valid in two places only: at the end of a joined `-<flag>=` token, or as the bare `{session_name}` token right after a flag token (the pair form, for example `["--name", "{session_name}"]`). In the pair form a name that starts with `-` omits the whole group, with a WARN that names the session id and never the name, because the agent would read it as an option.
- The arguments are rendered per launch (create, resume, fork) from the name that launch uses and are never stored in the resume snapshot, so there is no store or protocol change and `runtime_api` stays 1. See [runtime packages](guides/runtime-packages.md#session-name-arguments).
- The official Claude package (`--name={session_name}`, 1.2.0) and Pi package (`--name`, `{session_name}`, 1.1.0) declare the table; sessions pinned to an earlier package digest launch without the name.

### 2026-11-01, a failing required job cancels the pull request or dispatch run, #1075

- A required job of `ci.yml` that fails in a `pull_request` or `workflow_dispatch` run ends with a step that cancels the run (`.github/actions/cancel-run`), so the macOS and other runners of the jobs still running are freed; the five jobs that call reusable workflows are covered by a `cancel-after-<job>` job per call, and the reusable workflows and `release.yml` are unchanged. Push runs (main drains), scheduled runs, the advisory `cargo-audit` job and cancelled jobs never trigger it, and `actions: write` is granted only at job level on the jobs that carry the step or watcher. A probe run showed that the failing job and the run end as `cancelled` (the failed step stays red) and that the `always()` aggregate `test selection verdict` still runs and fails, so a cancelled job can mean that another job failed first (the two fail-open selector jobs, the audit and the verdict do not carry the step); the step writes an `::error` annotation naming that job. A fork or Dependabot pull request has a read-only token, the cancel call fails soft and the real failure stays the result. Documented in `docs/development.md` and `.agents/instructions/verification.md`; the shape is pinned by `FailFastTests` in `scripts/tests/test_ci_tiers.py`.

### 2026-11-01, FSEvents stream kept across passes, #1151

- `Watcher::reconcile` no longer calls `unregister_all()` on every pass: it calls the new `WatchBackend::retain_roots(roots)`, whose default is `unregister_all()` (inotify keeps its per-pass rewalk) and which `FsEventsBackend` overrides to `unwatch` only the registered roots that left the set, except after a full event queue (or a callback error, which `notify` 8.2.0 never reports), when every registration is dropped. `notify` shares one `FSEventStream` for all watched paths and every `watch`/`unwatch` restarts it for every root, so adding, removing or retargeting one root briefly interrupts live delivery for all of them; an unchanged pass now makes no such call. `register_root` already returned early for an unchanged root, and now also forgets a root that vanished so a root created again is watched afresh. Because `notify` discards the result of starting the stream, a stream that never started or silently stopped is healed only by a rebuild: the watcher calls `unregister_all()` once every `STREAM_REBUILD_INTERVAL` (10 minutes, 20 timer-driven passes), so a dead stream costs at most that long of pass-only latency. Scenarios: six on the `WatchBackend` boundary in `external/watch/tests.rs` (unchanged set, rescan and tree change, added root, removed root, the periodic rebuild of a silent stream, and the trait default that inotify keeps), and `FsEventsBackend` tests that count the `watch`/`unwatch` calls (no call on an unchanged pass, only the removed root unwatched, a vanished root forgotten and watched again, a retargeted symlink watched at its new target, a full event queue recreating the stream). The live test `a_transcript_written_right_after_a_pass_is_indexed_by_a_live_event` passes with and without the fix on zajcaair (the window after a stream start is too short to observe), so it is a regression guard for the acceptance behaviour and the guarantee is pinned by the call counts. The live tests keep their 30 s bound for waits after a pass, which the inotify rewalk still needs.

### 2026-11-01, Stop repeats the identity report and SessionStart traces its run, #1194

- The Claude state hook's `stop` action sends `identity_report` before its `subagent_snapshot` when the Stop input names a `session_id` (with its `transcript_path`); the report goes to the worker only, is ordered by `sequence`, and does not depend on the task list (an unusable list still sends the identity). `Stop` was chosen as the only carrier because `UserPromptSubmit` drains its input undecoded on purpose. The `session` action writes `hook_started` as soon as the interpreter runs its script and `hook_finished` at its normal exit. The shell part cannot append a trace line (a POSIX shell cannot open the trace without following a symlink), so for a hook killed during the interpreter's own start, the Xcode-shim case of #1192, it creates a `pohunek-hooks.jsonl.start.<suffix>` marker with `mktemp` (an exclusive create under a random name, so a planted symlink or FIFO is never opened; only in a directory the user owns, at most 16, owner-private) before it starts the interpreter; the interpreter removes its own marker and those older than an hour. The pinned interpreter that would remove the cause is #1810. `EXPECTED_INTEGRATION_VERSION` and `POHUNEK_INTEGRATION_VERSION` go 15 -> 16 for every managed asset (the version marker is shared), so existing installs heal only after a reinstall. The Stop payload's `session_id` and `transcript_path` are Claude's common hook input fields as for `UserPromptSubmit`; the recorded Stop sequences are sanitized and do not show them, so a live Claude Stop was not re-recorded here. `daemon.doctor` names the lost-identity recovery in the `agent_integration_claude` text of an outdated install. Scenarios: a real worker with the real hooks (the SessionStart hook killed, then Stop gives the reference, a repeat keeps it, a conversation switch moves it); the scripted-worker claims of a Stop with a session id, with an unusable task list and without a session id; a Stop without a worker socket; the start/finish/killed trace lines of a SessionStart run; the start marker (killed before the interpreter, bound, planted names, foreign directory).

### 2026-11-01, the assistant prompt contract matches the launched prompt, #1292

- [system.md](assistant/system.md) now holds the `## Safety` rules and `## Navigation` steps that `pohunek assistant` renders into the opening prompt (normal and degraded launches carry the safety rules; only the normal launch carries the navigation steps), and a scenario at the launch boundary fails when one is missing from the rendered prompt. The prompt no longer prints a `daemon=unknown` orientation; its snapshot heading is `Launch Snapshot`. The `since`, `changed_in` and `deprecated` instruction is dropped from the navigation: the table of contents prints none of them, so the assistant compares the bundle version in the snapshot with the binary instead. [source-map.md](assistant/source-map.md) lists the knowledge crate, the thin workspace crates and the prompt-contract scenario, and `cargo xtask docs check` fails (`source-map-crates`) when a workspace crate has no entry in it.

### 2026-11-01, the live snapshot, redaction and hook quarantine promise is dropped, #1296

- The assistant knowledge ([system.md](assistant/system.md), [architecture](concepts/architecture.md), [repo-pohunek](safety/repo-pohunek.md), [trust-model](safety/trust-model.md), [update-after-release](runbooks/update-after-release.md)) describes the launch snapshot as launch metadata only: no doctor, host, project or session state, and no redaction (the request is written verbatim). The hook quarantine paths (`.pohunek/quarantine/hooks/<event>.pending`, `~/.config/pohunek/quarantine/hooks/<event>.pending`) are removed: they had no reader or writer. The rule that remains is that the assistant never creates or modifies hooks in a non-interactive context and describes the proposed content to the user; per-file confirmation independent of `--yes` is unchanged. Owner decision 2026-10-26.

### 2026-11-01, the session that spawned a session is recorded, #1300

- `session.new` and `session.fork` record the request origin pair (`POHUNEK_SESSION_ID` and `POHUNEK_DAEMON_ID`) as the immutable `spawned_by` (`session_id`, `daemon_id`) of the new session; `SessionInfo` reports it and the session record and resume binding persist it (store schema 13, which reads a schema 12 line as having no spawner). A request without an origin records nothing, a foreign `daemon_id` is stored as received, and a fork never inherits the source session's value. `pohunek session list --spawned-by <session-id>` and the `spawned_by` variant of the tagged list filter return exactly the sessions that session spawned; a daemon that predates the variant refuses it. The link is host-recorded attribution, not a security boundary. Documented in [Sessions](concepts/sessions.md), `docs/public-api.md` and `docs/cli.md`. A release that predates schema 13 refuses the newer store; roll back with the `metadata.jsonl.pre-schema-<previous>` backup the migration takes (sessions created since are lost) or keep the newer release.

### 2026-11-01, idempotent session.new, #1340

- `session.new` accepts an optional `client_request_id` that makes the create idempotent. The daemon persists the key and a fingerprint of the request on the session's record (store schema 14, which reads a schema 13 line as having no key) and never reports them on `SessionInfo`. A repeated key with the same request returns the session with `replayed: true` (no hook runs, no input is injected, `worktree_source` and `prompt_delivered` are absent); another request under the key is `session_request_conflict`; a create that has not settled is `session_request_in_progress`; both errors carry `details.session_id`. A rolled-back create, `session remove` and retention free the key. The fingerprint leaves out the key, `cols`, `rows` and every `secret_env` value. A client checks `HostCapabilities.session_new_request_id_supported` first; the Rust client and the TypeScript SDK raise `session_new_request_id_unsupported` without sending the key, and protocol 3 peers refuse it. Documented in `docs/public-api.md` and `docs/architecture.md`. A release that predates schema 14 refuses the newer store; roll back with the `metadata.jsonl.pre-schema-<previous>` backup the migration takes (sessions created since are lost) or keep the newer release.

### 2026-11-01, overlay status probe deadline and shared peer addresses, #1565

- Every provider status command (`netbird status --json`, `tailscale status --json`) runs under one deadline, `status_timeout_secs` in `overlays.toml` (default 10, `1..=120`). A command still running at the deadline is killed and reaped with the processes of its group (three `SIGKILL` passes; on macOS a process forking at the instant of a signal can escape) and the probe fails as `<overlay>_state_unavailable`, so a wedged overlay daemon no longer hangs host listing, discovery, `--host` resolution or the daemon's listener retry.
- A peer address that the status lists for another peer or for this machine (for Tailscale, any address of a node) is not used for routing. Selecting those peers or the address is `overlay_host_ambiguous` naming every peer that lists it, and `host list` / `host discover` show them as `candidate` records without an address and with `reason = "address_ambiguous"`.

### 2026-11-01, stock Homebrew directories are trusted on macOS, #1583

- On macOS the executable lookup (service `PATH`, agent and overlay CLIs, `git`, the doctor probes) accepts a directory that the user owns, that belongs to the `admin` group (gid 80), and that others cannot write, so the stock `/opt/homebrew/bin` and `Cellar` are no longer refused. Root-owned directories, other groups, world write and group-writable executable files stay refused. A second admin account can swap entries the user owns there; `chmod g-w` on the Homebrew directories removes the exposure (see the environment resolution guide).
- An existing service keeps its recorded `PATH` until `pohunek service refresh-path` runs. After that, a Homebrew `git` earlier in the `PATH` shadows `/usr/bin/git`, as in the shell.

### 2026-11-01, an untrusted executable is named in diagnostics, #1583

- A program that is found but refused by the executable trust policy is no longer reported as missing. `host list` and `pohunek doctor` name the first refused candidate and the failed check (`found <path> but not trusted: <reason>`) for the `tailscale` and `netbird` CLIs, and the agent runtime checks of `pohunek doctor` do the same for an agent executable. The error codes (`tailscale_cli_missing`, `netbird_cli_missing`) are unchanged; a program that exists nowhere still reads "not installed" or "not found on PATH". The recovery hint of a refused CLI points at the permissions instead of at installing it. On macOS a directory dropped from the recorded service `PATH` says whether others, a group other than `admin`, or an `admin`-group directory the effective user does not own (or any such directory for root) made it unsafe.

### 2026-11-01, outside pull requests: the run that produces rehearsal and nightly evidence, #1608

- The instructions for an outside pull request no longer say the release rehearsal and the nightly-only jobs are covered by "the post-merge `main` run". The post-merge `main` run is the main tier (it includes `cargo-udeps`); the release rehearsal, the release gate, `test selection audit (G3)` and `tests (relay DB, PostgreSQL)` get their evidence only from the scheduled nightly run or a `tier=nightly` dispatch of `main` or of a maintainer branch, and `scripts/release` requires that evidence on the release commit. The fork-head rule is unchanged: a fork head is never dispatched, never run through `refs/pull/<N>/head` and never rerun by an agent. Changed in `docs/development.md`, `.agents/instructions/verification.md`, `.agents/skills/{contribute,deliver-issue,coordinate}` and `.github/agent-workflow.json`.

### 2026-11-01, bounded mold install and attributed fail-fast cancels, #1811, #1823

- #1811: the 85-minute hang of run 41255080136 (attempt 1) was an inline `sudo apt-get update && sudo apt-get install -y mold` in `release-build.yml`, which no curl bound covered and which had no step timeout. `release-build.yml`, `release.yml` and `gate-tests.yml` now use the sha256-verified `setup-mold` composite, every caller sets `timeout-minutes` on the step, the composite runs `sha256sum`, `tar` and `mold --version` under `timeout`, and the `musl-tools` apt step has a step timeout and apt network timeouts. Pinned by `scripts/tests/test_ci_step_bounds.py`.
- #1823: run 41282258518 was cancelled by the fail-fast step of `tests (cli, fast)` (a flaky `overlay_tailscale` test, #1826); the failed job itself ended `cancelled`, and its annotation named only the matrix-shared job id `fast-tests`. Every cancel step of a job now runs one shared script (`cancel-run.sh`, also for the jobs with a sparse or relocated checkout) that names the job's display name, job id, link (`job.check_run_id`) and failed step in the annotation and the job summary. Documented in `docs/development.md`.

### 2026-11-01, Hermes identity report owned by the worker, #1816

- The Hermes hook reporter (`_pohunek_reporter.py`) sends an identity report to the session worker only. Hermes sessions run under a frozen-root hook schema, so the daemon refused the public `session.report_native_id` fallback as unattested and logged a false `session.native_report.unattested` warning after every worker timeout or refusal.
- A report whose request was fully written to the worker is applied whether or not its reply arrives in time, so a deadline that passes after that point is recorded as `unanswered` and is not counted as a failure. A worker that closes the connection without a reply is a rejected report and is counted, like a refusal or a failure to connect or write. `release()` keeps its `session.release_agent` fallback.

### 2026-11-01, attach resync timeout report, #1830

- The attach scenario `keystrokes_reach_the_child_while_the_attach_stream_reads_no_output_and_resyncs_after` reports, when its final wait times out or the stream reports an error, close or exit frame, the frames read, the gaps and the repaint seen, whether the post-repaint keystroke was sent, the snapshot, output and live byte counts, and the last twelve frame kinds. Test code only; no production behavior changes.

### 2026-11-01, fail-fast cancel independent of the job lookup, #1831

- #1831: `cancel-run.sh` guarded `JOB_ID` (`job.check_run_id`, documented only for the workflow `job` context) and ran its jobs API lookup without a time bound, so an empty id aborted the script before `gh run cancel` and a hanging call delayed the cancel until the job timeout. The script now requires only `GH_TOKEN`, `RUN_ID`, `REPOSITORY` and `FAILED_JOB`; an empty `JOB_ID` skips the lookup and the `/job/` link, and the lookup is cut off after `LOOKUP_TIMEOUT_SECONDS` by a bash watchdog (no GNU `timeout` on the macOS callers) and falls back like an API error. Pinned by `scripts/tests/test_ci_step_bounds.py`; documented in `docs/development.md`.

### 2026-11-01, knowledge validation checks the shape of the assistant prompt contract, #1860

- `cargo xtask docs check` (knowledge validation) now refuses an `assistant/system.md` whose `## Safety` or `## Navigation` section holds prose, a sub-heading, a nested or `*` list item, an orphan continuation line or no item at all, naming the line. The launch of `pohunek assistant` and the `prompt_contract` scenario parse the contract with the same `PromptContract::parse` of the knowledge crate, so a malformed contract fails knowledge validation (`cargo xtask docs check`) instead of every launch. See [system.md](assistant/system.md).

### 2026-11-01, tab- and other white-space-indented lines in the assistant prompt contract, #1865

- The shared prompt-contract parser treats a tab- or other white-space-indented line in `assistant/system.md` like a space-indented one: a continuation line is joined into its item and a bullet nested by such indentation is refused as a nested list, in both `cargo xtask docs check` and the launch of `pohunek assistant`. See [system.md](assistant/system.md).

### 2026-10-31, runtime input policy can refuse plain text while blocked, #911

- A runtime descriptor declares `[input] refuse_while_blocked = true` (feature `input-refuse-while-blocked-v1`, since 0.39.0). Fire-and-forget `session.input` then returns `session_input_blocked` while the session reads `blocked`, and the error's `recover` hint names `session.attach`; there is no caller option that targets a dialog.
- The Pi package (1.0.5) declares it. Claude and Codex do not: their blocked rules (`legacy_no_prompt_blocker`, `weak_blocker`) match text anywhere in the recent screen, so a refusal could block legitimate input outside a dialog.
- Store schema 12, a no-op migration from 11: a recovery snapshot's `input_rules` gains `refuse_while_blocked` (default false), so a session whose runtime definition cannot be resolved keeps the refusal. A release that predates schema 12 refuses the newer store; roll back with the `metadata.jsonl.pre-schema-11` backup the migration takes (sessions created since are lost) or keep the newer release.

### 2026-10-31, test isolation batch, #1117 #1089 #1635

- Test-side `git` is built in one place, `pohunek_test_support::git::command()` (and `TestEnv::git_command()`): no global or system Git configuration, a private `HOME` and `XDG_CONFIG_HOME`, a fixed author and committer, no terminal prompt. A scenario runs init, commit, an annotated tag and a rewritten URL under a hostile global configuration. `git::command_with_inherited_environment()` is for the scenarios whose subject is how `git` reacts to `GIT_*` settings the test puts in place. Product code keeps inheriting the user's configuration (#1117).
- `ScopeReaper::new` and `ScopedHost::new` panic when the test process's working directory lies inside the scope, naming both, so a child spawned without `current_dir` can never be taken for a scenario's own process; the hermetic scan forbids `std::env::set_current_dir` in test code (calls, imports, `as` aliases, module aliases, globs), and a test of its own process uses `pohunek_test_support::process_env::set_current_dir` (#1089).
- The record-only session fixture keeps the deleted worker journals so a scenario can put one back as a late write would; the candidate scenarios that start from it (the record-only half of the contrast scenario included; its journaled half keeps a non-live candidate on purpose) use `UnreadableCandidateHost::live()`, so a sweep keeps the candidate whether or not a journal reappears. In-process tests that run product `git` still inherit the developer's Git files, as product code does (#1117). With the journals forced back, the old form fails 10 of 13 candidate scenarios and the new form passes 13 of 13 (#1635).

### 2026-10-31, setup install gaps and conditional profile bind, #1159, #1784

- The install engine's runtime step takes accepted gaps: `pohunekd ensure-official-runtimes [--dry-run] --accept-gap <runtime>:<code>` (repeatable, a usage error with `--detect`, and a mistyped flag never starts the daemon) reports exactly that refusal (runtime and refusal code, which is not always the code of the resulting gap) as the gap the detection reports for it. `Engine::with_accepted_gaps` hands the set to the plan and the apply of the install; only `pohunek setup` sets it, from the `official_package_unavailable_for_platform` gaps of its preview, per invocation and not journaled, so a resumed install without the set refuses as before.
- A catalog that lists a runtime more than once for this platform has its own codes: `official_package_listed_more_than_once` (the runtime is used; a refusal, a gap under `--detect`) and `catalog_lists_runtime_more_than_once` (only the detection found it; a gap, never planned by the apply). Setup refuses only the first.
- `package.bind_profile` takes `expected_previous` (`"unpinned"` or `{"pinned": {"digest": ...}}`) and refuses a different current pin with `package_profile_pin_changed` before the target is resolved, in a preview too. The check compares the text the write replaces. `HostCapabilities.package_bind_profile_expected_supported` advertises it and a client sends the parameter only to a daemon that reports it, the `accept_commands` pattern; an older daemon keeps the unconditional bind and setup prints a note for that run. `pohunek setup` and `plugin profile migrate` share one bind helper that probes the capability once and names the pin the plan or the preview showed; against an older daemon the bind is plain and a note says the race remains (setup prints it among the applied lines, migrate on stderr).
- A resumed stale-path at-risk refusal is covered by a harness scenario instead of a hand-built error.

### 2026-10-31, uv is installed without the version manifest, #1182

- Every CI and release job installs uv through `.github/actions/setup-uv`. The composite downloads the pinned uv 0.9.28 archive from its GitHub release, verifies it against a SHA-256 committed in the action (the values of the release's `.sha256` files, which the `astral-sh/setup-uv` table of known checksums repeats), places it in the runner tool cache, and runs the commit-pinned `astral-sh/setup-uv` with the exact version, which then finds uv in the tool cache and fetches no manifest. A step fails the job if setup-uv installed any other uv. The seven install sites no longer fail a release-evidence row on a `raw.githubusercontent.com` timeout; the download retries like the other pinned tool downloads (`setup-zig`).

### 2026-10-31, slow-test shards and the observer straggler scenario, #1227 #1154 #1791

- The slowest CPU- and grace-bound tests are split into independent tests that nextest runs in parallel, with the assertions unchanged: the Pi hostile-text and transcript-overlay sweeps (6 shards per screen set, plus tests that the shards partition every combination), the Codex captured startup-dialog scenarios (one test per dialog, width and way out; each waits its own 8 s grace), the holder contract table (per runtime and half), the program-status detector record-state and captured-screen sweeps, and the disabled-release case tables of the holder runtimes (3 shards per runtime; 5.9-8.7 s to at most 3.4 s locally, 20-34 s on the macOS lane). The unread-output attach tests flood four times the subscriber queue the fixture grants instead of sixteen, and the child starts printing only after the test opened the attach stream (2.4 s / 3.2 s to 0.7 s / 1.4 s locally, 25.7 s / 44.7 s on the macOS lane); a flood of 64 KiB makes the resync test fail. Local per-test times drop from 12.8 s / 8.9 s (Pi sweeps), 20.2 s (Codex dialogs), 22.1 s (holder table), 11.2 s / 10.8 s (detector sweeps) to at most 2.2 s, 8.4 s, 5.2 s and 4.9 s. The macOS-lane figures of the same tests (44 s, 30 s, 22 s, 62 s, 28 s) shrink in proportion (#1227).
- A scenario shows `SessionRegistry::shutdown` naming an external observer that outlives the deadline (`external_observer` in `still_running`, report not quiescent) and that the observer ends once released (#1791 follow-up).
- #1154: the remaining item (narrowing the forced-close sweep for a foreign non-dumpable process) is a security decision; the #1154 ruling keeps the sweep fail-closed, and the cgroup proof and the operator dismissal are tracked in #1794. No code changes here.

### 2026-10-31, supervised lifecycle cycle test, #1227

- `repeated_start_stop_recover_cycles_leave_no_orphans` creates the two sessions of a round together, stops and removes the round's sessions concurrently, and removes the remaining sessions concurrently at the end, each over its own connection; the assertions and the number of rounds are unchanged. On the macOS host the test takes 22.3 s instead of 28.1 s (26.5 s to 20.8 s inside the whole file). The other long lifecycle tests are bound by policy: `late_worker_is_retired_and_every_path_converges_to_one_generation` waits out two successive 6 s worker-initialize deadlines (the late and cancelled generations overlap) and a 4 s stability window by design (#1227).

### 2026-10-31, Codex rollout head and program-status follow-ups, #1548 #870

- A runtime descriptor can name where its transcript head keeps the native session id and working directory: `[transcripts] id_path` and `cwd_path`, lists of one to three plain object keys read from the first line of a `jsonl-head-v1` transcript (runtime feature `transcripts-head-paths-v1`, since 0.39.0). The Codex package (1.4.0) declares `["payload", "id"]` and `["payload", "cwd"]`, so a Codex rollout is attributed with its id and cwd; before, the observer read only top-level keys and never enriched a Codex session. See [runtime packages](guides/runtime-packages.md).
- A rule with `overrides_program_status` is evaluated only while a program-status record is held, and the Codex `background_terminals_idle` rule now outranks `weak_blocker`: a background-only Codex with a `[y/n]`-style phrase on screen reads idle while its record says working. With no record the screen reads as it would without the rule, and readiness never reads the rule (#1548).
- Codex package notes (#1548): the 30-column approval gap is line wrapping, not scroll-out; the committed `alternate-screen.fact` records that the capture run saw Codex enter the alternate screen; the dropped rules' strings appear in neither the 0.160.0 nor the 0.164.0 source (no other release was read); the 0.161.x and 0.162.x "no records" statement comes from the Codex source, not a recording; a turn sent before the server acknowledges it reads working (real-Codex scenario). The capture procedure reproduces the committed tree (layout, `background/`), and the capture tests serialise on a lock beside their fixed recording root. See the [Codex package guide](guides/codex-package.md).

### 2026-10-31, attach input ack contract and blocked-write disconnect, #1568 #1160

- The daemon uses the attach `InputAck` only to end a stream whose client finished its input; the raw public stream carries none, so an attach input write stays unacknowledged to the client. The ack means the program's terminal accepted the bytes (#1568).
- A daemon attach bridge whose send to the program waits, or that drains a finished input, ends when the client closes a Unix socket connection completely; TCP connections (a remote host, a relay with a TCP upstream) keep the attach while the program neither reads input nor writes output, until it reads, the session stops or the lease is released (#1160).
- The `pohunek attach` client reads up to 1 MiB of typed input ahead while the program does not read, so the detach shortcut is seen behind a paste. The detach drops the bytes still queued in the client and prints their count (#1160).
- At the end of piped stdin the client closes only its write half and shows output until the daemon closed the stream once the terminal accepted the input; a complete close is a disconnect, so a previous-release CLI that pipes into a slow program, and the TS SDK, which cannot half-close, lose the input the terminal had not accepted at that point (#1160).

### 2026-10-31, detached spawn ratchet, #1601

- The external session observer and the transcript watcher it starts run on a `TaskTracker` owned by `ExternalSessions`, and `SessionRegistry::shutdown` waits for both within its shutdown deadline after cancelling them; an observer that outlives the deadline is named in the `ShutdownReport` (`external_observer`). A blocking transcript walk the watcher has already handed to the blocking pool can still finish after that. `detached_spawn_ratchet` drops from 11 to 9 production sites; the remaining sites are shield spawns whose handle is awaited at once, handles their caller owns, the process-lifetime signal task and the two accept loops' per-connection tasks (#1790). The discarded-lifecycle-result half of #1601 was finished by #1624, #1663 and #1664 (`lifecycle_result_ratchet` baseline has no entries). The hermetic-git control scenario now asserts that the commit step is the one the hostile configuration stops (#1779).

### 2026-10-31, doctor reports agents only the login-shell path resolves, #1761

- New CLI-only doctor check `service_search_path_agents` (macOS): it resolves `claude` and `codex` against the recorded `service.toml` search path and against a fresh bounded login-shell discovery (`refresh::discover`, no transaction lock, no service manager) and warns for each program only the login shell's path resolves. It gives no verdict, and so adds no check, for a host that records no path, a missing, unloadable or unverifiable installation, a pending transaction record, an empty recorded path, or a failed or hung login shell. Documented in `docs/knowledge/guides/setup.md`.
- `docs/cli.md` states that a `service_daemon_job_missing` message names no effect when a file cannot be read or holds bytes the run cannot account for (#1768).

### 2026-10-31, daemon job rollback and pending upgrade guidance, #1763

- A search-path refresh rolling back from `registering` on registers a vanished daemon job again from the previous definition, after the same rollback adoption gate and with a readiness check that needs a new daemon process. The run that found the job missing still returns `service_daemon_job_missing`, now with the record cleared and a message that says the rollback registered the job again; a rolling-back record that a rerun finds without a job is finished by that rerun. `service_rollback_failed` no longer carries a missing job.
- `DAEMON_JOB_MISSING_HINT` names `pohunek service upgrade --from <prefix>/libexec/pohunek/<active version>` (row 7 of the repair design), which registers the job again from `service.toml`; `service uninstall` stays as the alternative.
- `PendingReport.previous_version` carries the version a pending upgrade started from. `status` text shows `pending upgrade <to> from <previous>`; `status --json` adds `pending_transaction.previous_version`, omitted for install and refresh records. The at-risk refusal of a resumed upgrade and `service_refresh_blocked_by_transaction` name `pohunek service upgrade --from <prefix>/libexec/pohunek/<previous version>` as the way to abandon the pending upgrade, and the runbooks and `docs/cli.md` describe it.

### 2026-10-31, service repair for a refused version directory, #1763

- `pohunek service upgrade --repair` and the `pohunek service install --repair` resume replace a refused or missing version directory of the version they install: the refused entry is renamed to `.pohunek_refused-<version>-<random>` in the versions directory (never followed, kept, never swept, never a version or a `--from` source), the staged and probed release copy is published with the no-replace move, and `service.toml` and the worker jobs are not touched. An upgrade of the active version then starts, registers again or restarts the daemon job, after the adoption preflight judged the release when a running daemon is replaced; the rollback and resume paths publish the directory before they run. The trust claim is that of `service install --from`; running processes are not attested. Reports carry an additive `repair` object and `refused_entries`; no error code or record schema is added. See the [debug daemon runbook](runbooks/debug-daemon.md#active-version-directory-refused).
- `pohunek service uninstall` over an untrusted or missing active version directory with live worker jobs fails with `service_version_untrusted`, a message naming the active version and a hint with the `service upgrade --repair` command and the `--stop-sessions` rerun. The hints of `service_version_untrusted` and of `pohunek daemon start` name `service upgrade --repair`.
- A `refresh-path` stopped at `registering`, or rolling back from `registering` on, over a refused or missing active version directory raises `service_version_untrusted` with a hint naming two steps: `pohunek service upgrade --repair --from <release of the active version>` restores the directory before it refuses with `service_refresh_pending` (no daemon effect, no gate, `service.toml` and the record untouched), then `pohunek service refresh-path` finishes the refresh or its rollback.

### 2026-10-31, doctor and setup follow-ups, #1771 #1159

- The agent programs doctor probes by name are one list (`hostcheck::AGENT_PROGRAMS`); the macOS and Linux probe lists and the CLI's `service_search_path_agents` check read it. The check is covered by a scenario that runs the built `pohunek doctor --json` over a hermetic installation with a fixture login shell: on macOS it reports the finding, the clean verdict and, for a failing shell, nothing; elsewhere it adds no check.
- A release directory with neither `MANIFEST` nor `packaging/` (a development build, or Homebrew's layout) is not verified by `pohunek setup`, and docs/cli.md and the setup guide say so: the download's attestation or the package manager's checksum is what rules out tampering. Setup keeps accepting it (#1159 item 4, ruled: a flag every Homebrew user must pass protects nothing); tap issue #1775 asks the formula to ship `MANIFEST` so a later refusal becomes possible.
- The update runbook has a section for installs under an isolated HOME on macOS: set `XDG_RUNTIME_DIR` to a private directory and check that the daemon job carries it before creating sessions (#1159 item 5).
- The at-risk refusal counts only the groups that are present: a stopped-only refusal reads "N stopped session(s) have unverified runtime or recovery" (#1159 item 6).

### 2026-10-31, git isolation follow-ups, #1779 #1780

- The script tests (`scripts/tests`) run `git` without the developer's Git configuration: a test module that runs `git` imports `hermetic_git`, which sets `GIT_CONFIG_GLOBAL=/dev/null`, `GIT_CONFIG_NOSYSTEM=1`, a private empty `HOME` (the real toolchain stays reachable through `CARGO_HOME` and `RUSTUP_HOME`), no `-c` parameters, no repository-selecting variable and a fixed identity for the whole test process. Under a hostile global and system configuration (`commit.gpgsign`, a failing `gpg.ssh.program`, an https-to-SSH `insteadOf`, a failing `core.hooksPath` hook, a missing `init.templateDir`) 75 script tests failed in four modules before and none after; a guard test fails when a module that runs `git` does not import the helper before its first non-import statement (#1779).
- The in-process worktree and branch-source tests that install a native hook pin the repository's `core.hooksPath` to its own `.git/hooks` with `pohunek_test_support::git::pin_hooks`, so a global `core.hooksPath` no longer replaces the hook under test; 9 hook tests failed under such a configuration before and none after, and a scenario shows a pinned repository runs its own hook while an unpinned one is stopped by the global hook (#1780).

### 2026-10-31, delayed Enter re-checks blocked for refusing runtimes, #1786 #544

- A fire-and-forget `session.input` with a nonzero submit delay checked the activity before the body only. It now re-checks under the session lock before Enter and, for a runtime whose rules refuse input while blocked (Hermes, Pi), withholds Enter and fails with `session_input_not_submitted` (the waited path already did). Claude and Codex keep delivering while blocked.
- #544 is resolved without a new activity value: the folder-trust, login, theme, API-key and permission dialogs read `blocked`, `idle` is the prompt shown and ready, and the first-input readiness is the `[input] ready` gate. A daemon-boundary scenario pins the order (trust dialog blocked, then the prompt box idle, initial input written only after it).

### 2026-10-31, connection tasks stop with the daemon, #1790

- `ControlServer::serve` and `RemoteServer::serve` spawned an untracked task per connection. A `ConnectionTasks` per transport now owns them: its token is a child of the signal token, and its shutdown step in `Stage::Driver` cancels the token, closes the tracker and waits under `driver_shutdown_ms`. No new deadlines key. Stragglers are named `control_connections` / `remote_connections` and the log lists each open connection with its state.
- At the signal an idle connection refuses buffered lines with a typed `daemon_shutting_down` and closes; no line is dispatched afterwards. The connection-level arm in `dispatch_until_hangup` is only a backstop for `CANCEL_ON_HANGUP` methods (the registry-side arm answers first). It is never extended to a method outside that set. A mutating request runs to completion. An attach bridge ends with `finish_attach(stream_id, None)`: a stored failure would break the CLI auto-reattach.
- Scenarios: B2/B3/B4 run in process (`health_socket/connection_shutdown.rs`); B2 orders the signal behind the parked wait through the debug log; B4 parks `project.add` on a FIFO that git opens (the opener returns once git is blocked) and advances the paused clock past the drivers bound. B1 runs the real `pohunekd` with a raw attach stream and asserts EOF and `attach_closed` in the event log.
- An event subscription races each forward against the stop signal (`forward_until_stopped`): a subscriber that stopped reading holds the write open and would otherwise use up the shared `driver_shutdown_ms`, leaving the consumer and sink stages not awaited. The scenario floods an unread subscriber (1000 events of 4 KB) and asserts a quiescent report with a consumer-stage step run.

### 2026-10-31, bounded waits answer the daemon shutdown, #1790

- `SessionRegistry::wait` selected on `event_log_shutdown`, which only a test harness cancels; the production signal cancels `daemon_shutdown`. The wait arm now watches `daemon_shutdown`, and `session.output` with `wait_ms` races the worker read against it, so both reply `daemon_shutting_down` at the signal instead of ending as EOF at runtime drop. `event_log_shutdown` stays the event-log drain's token.
- Scenarios run the real `pohunekd` with a session whose program prints one marker and goes quiet: a SIGTERM during `session.wait` and during `session.output` with `wait_ms` is answered with `daemon_shutting_down` before the process exits. The signal is sent only after the daemon's debug log shows the wait parked (`session wait parked`, `session output wait parked`), so the reply comes from the wait and not from a request read after the signal. PR B of #1790 tracks the connection tasks themselves.

### 2026-10-31, transcript scans skip non-UTF-8 lines, #1802

- The external observer's `jsonl-head-v1` parser reads each line of the scan window as bytes. A line that is not valid UTF-8, or that the 64 KiB limit cuts inside a multibyte character, is skipped like an unparseable line; before, it failed the whole file and the transcript got no attribution.
- The `muse-session-v1` parser reads its lines the same way: a non-UTF-8 line before the metadata record no longer drops the session.

### 2026-10-30, service refresh-path, #319, #1758

- New `pohunek service refresh-path [--dry-run] [--accept-runtime-loss] [--json]`: runs the install-time login-shell discovery again (before it takes the transaction lock, so a slow shell never blocks another service command), prints the directories added and removed, and records the path in `service.toml` (typed write: atomic, unknown keys kept, hand-written comments not) and replaces the daemon job with it in one journaled transaction, so the running daemon gets the new `PATH`; worker jobs keep running. `service check` and `service upgrade` read the recorded path and use the new one at once.
- Refusals: `service_search_path_refresh_failed` when the login shell fails, hangs or prints junk (the fallback list never replaces a recorded path), `service_search_path_unmanaged` on a host that records no path, `service_refresh_blocked_by_transaction` while an install or upgrade record is pending, `service_refresh_config_schema` for a `service.toml` of another schema (never rewritten), `service_daemon_job_missing` without a registered daemon job, and `service_not_installed`.

### 2026-10-30, notification store format marker, #1333

- The notification store has a format marker (`notifications/format.json`, format 1). A store written in a newer format, an action line the daemon cannot decode or a rejected `policy.json` makes the notification service unavailable instead of stopping the daemon: the RPCs answer `notifications_unavailable`, the files stay as they were, and the recovery is to upgrade or to move the `notifications` directory aside. `governance.json` and `identity.json` stay fail-closed.

### 2026-10-30, daemon start verifies the active version, #1360

- `pohunek daemon start` in service mode verifies the active version directory (`layout::verify_installed`) before it runs that version's `pohunekd`, and refuses an untrusted one with `service_version_untrusted`, the code the service engine uses; a missing active version directory gets the same code. `--dev-subprocess` is unchanged.
- `pohunek service uninstall` verifies the active version directory before it starts a stopped daemon to list sessions, and treats a refusal as an unreachable daemon. The refusal of `daemon start` tells the operator that nothing must run from the directory and points to the [debug daemon runbook](runbooks/debug-daemon.md#active-version-directory-refused); `pohunek service upgrade --repair` is the recovery.

### 2026-10-30, session list resolves recovery off the async executor, #1367

- `session list` and `session inspect` resolve each listed session's recovery definition, which reads the registry record and verifies the package root, on the blocking pool together with the transcript walk. A listing still verifies each distinct package root once and remembers nothing between calls, so a package root changed after one list is refused by the next list and by resume.

### 2026-10-30, delayed submit releases the worker, #1369

- A delayed `session.input` submit is two worker plans (body, then Enter) with the submit delay waited in the daemon, for waited and plain input alike. The worker control connection is free during the delay, so resize, stop and observation requests are served meanwhile, and attach input may land between the two plans; the input gate still keeps other input to the session out. The worker holds its PTY lock per fragment write and releases it across a plan's `delay_after`, while control plans never interleave with each other.

### 2026-10-30, rejected metadata-store lines, #1651 #1652

- `pohunek store rejected list` and `pohunek store rejected set-aside <content-hash>` (RPC `store.rejected_list`, `store.rejected_set_aside`, local-only) list the `metadata.jsonl` lines no loader accepts and move them into the owner-private `metadata.rejected.jsonl` with an audit record. A line that may belong to a live runtime needs `--accept-pin-loss`. New error codes: `store_rejected_line_not_found`, `store_rejected_line_live`, `store_quarantine_failed`, `store_read_failed`.
- `pohunek doctor` reports `metadata_store_rejected_lines` with the count and the command, never a line's text.
- The offline runtime step (`ensure`) no longer drops the pin of a kept rejected line: it judges every installed version while a line that may pin a package cannot be read, and its refusals name `pohunek store rejected list`.

### 2026-10-30, Nix hosts: installer and stale search path, #1682 #1683

- `packaging/verify-archive`, and so `packaging/install-daemon.sh`, finds `id` in `/usr/bin`, `/bin` or `/run/current-system/sw/bin` (the NixOS system profile) instead of the fixed `/usr/bin/id`, and still never takes it from `PATH`. A directory counts only when it is closed to group and others and owned by root or by the user. A host with none of them is refused with `no trusted id found` and nothing changed.
- On macOS, a `service_upgrade_sessions_at_risk` refusal now carries a static warning that names the search path the upgrade judged with (recorded in `service.toml`, possibly a Nix profile path pinned to an older generation) and points to `pohunek service refresh-path --dry-run` and `refresh-path` instead of `--accept-runtime-loss`; run them with the `pohunek` of the release being installed (an installed v0.38 has no such command), then rerun the upgrade. The refusal runs no login shell. The recorded path is still the validated canonical path; see the update runbook.

### 2026-10-30, package command follow-ups, #1708

- `pohunek host command run` exits 52 for a `command_*` error code it does not know, so a script can tell a newer daemon's refusal from an unreachable host (exit 1). Every known command error keeps its own status in 40 to 51.
- A descriptor with several faults reports the schema or runtime API fault before a missing `requires` entry, as it did before packages could export commands.
- Unicode format characters in a command's arguments are accepted by the descriptor checks; a client that shows the arguments for consent escapes them.

### 2026-10-30, boot proof for lost runtimes and Hermes skip, #1723 #1724

- A worker journals `boot_session_id` (boot session UUID on macOS, kernel boot id on Linux; additive, no schema bump). A daemon whose host names another boot treats the lost runtime as proven ended without sweeping, so the session no longer stays `running` after a reboot. Journals of earlier workers lack the field and keep the unconfirmed-cleanup outcome.
- The upgrade's integration reinstall reports a host without `~/.hermes` as skipped (`gap`, "Hermes is not installed ... skipped") instead of resolving the missing path into "Hermes target is unsafe".

### 2026-10-30, daemon runtime drop bound, #1725

- `pohunekd` now drops its async runtime through a 500 ms bound after the last shutdown phase. A blocking store write that never returned used to keep the process alive past `daemon_exit_timeout_ms` because tokio waits for blocking threads without a bound; the daemon now logs a warning and exits, abandoning the uncommitted write. The 500 ms is part of the existing 2000 ms shutdown margin, so no `service.toml` key and no schema changed.
- A blocking store write the session registry tracks is named in the registry shutdown log while it has not returned.

### 2026-10-30, pre-field journals and the accept cap, #1741

- A worker journal without `boot_session_id` falls back to its `boot_identity` when that is a canonical UUID (the Linux kernel boot id); the macOS `kern.boottime` value never proves a reboot.
- `session.remove_accepting_unconfirmed` accepts up to 1024 unreadable-marker processes (never signalled, one `warn` line each); the result lists the first 64 and gives the full count in the optional `accepted_unconfirmed_total`.

### 2026-10-30, store set-aside refusal text and setup guide, #1752

- `store_rejected_line_live` names the refused line kind: a `resume` line whose package pin cannot be read, or a line that may be a session record. The `store rejected set-aside` help states the unreadable-pin `resume` rule. The error code is unchanged.
- The setup guide documents the optional `[inventory]` table of `service.toml`.
- The architecture concept and the durable-workers RFC name a same-user server in a logind session scope next to `at(1)` as a way for a marked process to run outside the worker's user-manager subtree.
- The daemon logs `inventory probe joined in-flight` at debug level when a `host.inspect` inventory waits for another inventory's version probes instead of starting its own.

### 2026-10-30, service refresh-path replaces the daemon job, #1758

- `pohunek service refresh-path` is its own transaction kind (`Operation::RefreshPath`, record schema 6, `refresh` journal with the path before and after, the digests of `service.toml` before and after the write, and the daemon's main process before the replacement). Order: early adoption gate with the new `PATH`, `service.toml` write, definition check, late gate, `DaemonSupervisor::replace`, restart-proven readiness (the job's main process identity must differ from the journaled one; the old process answers the same version). The accepted-risk ledger, the runtimes, the CLI copy and version collection are not touched.
- Failure before `registering` restores the previous path with no daemon effect; from `registering` on it restores the path and replaces the job with the previous definition, behind the rollback gate judged with the previous path. A refused rollback gate keeps the record `rolling_back`; only `refresh-path` (with `--accept-runtime-loss` when needed) or `uninstall` resolves it; the refusal and the `service_refresh_pending` hint both name `pohunek service refresh-path --accept-runtime-loss`. A resume uses the journaled path and never a fresh discovery; `service.toml` must equal the journaled digest before or after the write (or the previous path's own rendering during a rollback), otherwise `service_refresh_config_changed` and nothing is written. A refresh at `ready` only clears its record: the file is still read and verified (schema, user, roots, namespace) but not compared with the refresh. And `uninstall` falls through to its session-checked flow when the rollback cannot account for the file (`service_refresh_config_changed` or `service_refresh_config_schema`). A failed login-shell discovery does not block resuming or rolling back a pending refresh; it is carried as a warning.
- `install` and `upgrade` roll a refresh back before `registering` and refuse it with `service_refresh_pending` from `registering` on (`upgrade_plan` and `install_plan` match it before their same-version resume arm); `uninstall` rolls it back before `registering` and takes the session-checked flow after it. The CLI entry classifies the pending record before it reads the schema of `service.toml`, as the engine does: a record of another operation gives `service_refresh_blocked_by_transaction`, an unreadable one its record error, and only a refresh record reaches the schema judgement. A daemon job that vanished after the record exists rolls the refresh back: before `registering` the file is restored, the record cleared and the run returns `service_daemon_job_missing`; from `registering` on the rollback registers the job again from the previous definition after the rollback gate and the run still returns `service_daemon_job_missing` with the record cleared, as does a missing job found before any record exists. Each such message states the effects the run had on `service.toml` and the record, computed from the files after it ended (a dry run states none changed without reading); the hint names `pohunek service upgrade --from <prefix>/libexec/pohunek/<active version>`, which registers the job again, with `pohunek service uninstall` as the alternative. `status` and `check` show it as `refresh_path`, with `rolling_back` once its rollback began.
- Production behaviour is macOS/launchd only (a Linux install records no path and is refused as `service_search_path_unmanaged`); the shared engine code drives `DaemonSupervisor::replace` on both managers and is tested over the in-memory supervisor. The launchd start identity is the kernel process start time, so a reused PID cannot pass as a restart.
- A refresh-path adoption refusal keeps the code `service_upgrade_sessions_at_risk` but is its own error: its hint says `pohunek service refresh-path --accept-runtime-loss` accepts the loss and records nothing, and it carries no stale-path warning. An unusable store and a preflight that gives no report are refused as `RefreshStoreUnusable` and `RefreshPreflightFailed`, with the codes of the upgrade errors and texts that name the installed release's daemon instead of a staged one. A pending refresh before `registering` is judged by the early upgrade gate and by `service check` with the path the rollback restores, not the refresh target the file may still hold; the stale-path warning of that refusal says so and sends the operator to `refresh-path` without `--dry-run`, which is refused over any pending refresh. The `service_refresh_pending` hint and the `status` and `setup host` texts say to rerun the same `pohunek` (the release's `./pohunek` if it was used), and a record of an unsupported schema names the `pohunek` that started the transaction.

### 2026-10-29, tolerant runtime state, #1336

- A client of an older build reads a runtime state that a newer daemon adds as `unknown`. The session may own a live runtime: `may_own_runtime` is true, `can_stop` and `can_remove` are false, `service uninstall` counts it as live (with `--stop-sessions` it waits until the stop timeout), and `session stop` and `session rm` refuse it locally. The daemon never holds `unknown`; its store decode, params and daemon-side `match` arms stay conservative.

### 2026-10-29, tolerant session result enums, #1337

- A client of an older build reads a runtime inventory status, retention reason, retention hold, turn-wait reason and read source that a newer daemon adds as `unknown`, drops an unknown detection region from `supported_regions`, and exits `session wait` non-zero when the wait reason is unknown. An unknown retention hold stays a hold, never "free to remove". The daemon's params stay strict and none of these enums is persisted.

### 2026-10-29, tolerant package enums, #1338

- A client of an older build reads a package origin, fault, selection block reason, install status, profile bind status and doctor finding kind that a newer daemon adds as `unknown`. An unknown origin keeps the official-downgrade guard of `plugin update` engaged, an unknown bind status never skips the consent prompt of `plugin profile migrate`, and an unknown finding kind is kept so `plugin doctor` still exits non-zero. `PackageTrust` and the package registry stay strict.

### 2026-10-28, tolerant notification, project, assistant and quarantine enums, #1339

- A client of an older build reads a notification severity or status, a project source, an action provider, a prompt layer, a concept type and a quarantine reason that a newer daemon adds as `unknown`, and drops an unknown concept intent. `notifications watch` keeps streaming past such a record, and an `unknown` status matches no watch filter. The daemon's params, notification store, project store and governance record stay strict.

### 2026-10-28, daemon shutdown tree, #1625

- Daemon shutdown runs through one tree of ordered phases (creates, drivers, registry, event logs) instead of nine separately bounded steps whose worst case (47 s) exceeded the 30 s service stop timeout. The event-log flush is now the last phase and always gets its own bound. A phase that outlives its bound is named in the log; drivers are stopped cooperatively and never aborted mid-write.
- New optional `[deadlines]` keys in `service.toml`: `create_drain_ms` (10000), `driver_shutdown_ms` (5000) and `event_log_flush_ms` (5000), beside `registry_shutdown_ms` (5000). Their sum plus a 2000 ms margin should fit inside `daemon_exit_timeout_ms` (the defaults fit the default 30000 ms). A file that does not fit stays valid: `pohunekd` warns at start and shortens the bounds in proportion, and `pohunek doctor` reports the `service_config_shutdown_budget` check as `warn` with the least exit timeout that fits.
- `SessionRegistry::shutdown` now drains in-flight creates itself.

## 0.38.1

### 2026-10-28, host command run CLI, #1690

- `pohunek host command run <host> <package> <command> [--timeout-ms <MS>] [--max-output-bytes <N>] [--json]` calls `command.run` on a named host. It prints the program's stdout verbatim (or the full reply with `--json`) and exits 0; each `command_*` error exits with its own status (40 to 51), and the CLI offers no argument, environment, working-directory or input option. See [Runtime Packages](guides/runtime-packages.md#calling-a-command).

### 2026-10-28, package commands run, #1690

- `command.run` runs a command an installed package declared in `[commands.<name>]`: `{package, command, timeout_ms?, max_output_bytes?}` returns the program's stdout, verbatim UTF-8, with the package identity and digest. A call carries no argument, environment, working directory or input; the program is a file of the re-verified package root and runs with a cleared environment, a private scratch directory and a closed stdin. Limits: 60 s, 128 KiB, one run per command and four per host, no queue. The local socket may call every declared command; an overlay peer only a `peers` command. See [Runtime Packages](guides/runtime-packages.md#calling-a-command).
- Errors are `command_*` codes with fixed text; `command_failed` alone carries the new `details` object (`process_exit.exit_code` or `signal`). A client of an older daemon reports `command_unsupported`.
- `package.inspect` and `plugin inspect` list a package's commands, and carry an explicit `commands_only` marker for a package that exports commands only.
- The TypeScript SDK has `runCommand` (a dedicated connection, `ClientError.details`, `command_unsupported`) and sends `accept_commands` on `package.install` and `package.link` only to a daemon that reports `package_install_commands_supported`, else `package_install_commands_unsupported` (see [TypeScript SDK](guides/ts-sdk.md#package-commands)). The testkit fixture daemon serves `command.run` through its `commands` option.

## 0.38.0

### 2026-10-28, package commands descriptor, #1690

- A package descriptor can export named commands (`[commands.<name>]` with `program`, `args` and `expose = "local" | "peers"`) next to a runtime or on its own. The export is gated by the `package-commands-v1` runtime feature, so `requires = ["package-commands-v1"]` is mandatory and an older core refuses the archive with `runtime_feature_unsupported`. A package that exports commands only serves no runtime: `package.install` and `package.link` report `runtime` absent and the new `commands` list, the install review prints every command's program, arguments and exposure (a `peers` command is shown as callable by every overlay peer the overlay policy admits), and nothing runs yet. See [Declaring package commands](guides/runtime-packages.md#declaring-package-commands). A request must opt in with `accept_commands` (advertised as the `package_install_commands_supported` host capability) for a descriptor that declares commands; otherwise it is refused with `package_commands_client_unsupported` before any write, a dry run included. A command-only package under catalog trust is refused with `package_untrusted`.

### 2026-10-28, session.new secret_env, #1691

- `session.new` accepts `secret_env`, a map of variable name to value for the agent process. The host profile declares the names (`secret_env = ["NAME"]`), the request supplies only the values, and every declared name is required on every launch. The values are never persisted, listed or logged, so resume, fork and relay launches of such a profile fail with `secret_env_missing`. Clients check `HostCapabilities.session_new_secret_env_supported` first. See [Agent profiles](concepts/agent-profiles.md) and [secrets](safety/secrets.md).

### 2026-10-27, runtime features for out-of-tree runtimes, #1645

- A runtime descriptor can read a numeric `1.4.13-R2` release (`semver-revision-line-v1`, feature `version-probe-revision-v1`), set literal launch and probe environment variables (`[launch_env]`, feature `launch-env-v1`) and name its config home below a variable's value (`[config_home] subdir`, feature `config-home-subdir-v1`). Each is listed in the descriptor's `requires`; core refuses a descriptor that uses one without it with `runtime_feature_unsupported`. See [Runtime features](guides/runtime-packages.md#runtime-features), [Launch environment](guides/runtime-packages.md#launch-environment) and [Declaring a version probe](guides/runtime-packages.md#declaring-a-version-probe).

### 2026-10-27, per-launch input seam, #1648

- An integration handler can contribute per-launch input (environment pairs, root-position arguments, private files) that core validates, places in the session's worker state directory as `launch-input.<name>`, and applies to every create, resume and fork without storing it in the resume snapshot. A refused contribution fails the launch with `runtime/launch_input_invalid` or `runtime/launch_input_unavailable`. No handler contributes yet. See [Per-launch input](guides/runtime-packages.md#per-launch-input).

### 2026-10-27, Muse Code hook handler, #1648

- The `integration-muse-hook-v1` runtime feature adds the `muse-hook-v1` handler: every Muse launch gets a session-private managed hooks overlay and the `-c managed_hooks_env_vars` argument as per-launch input, `integration install`, `status` and `uninstall` write nothing into the Muse config home, and a stateless reporter reports the root session and provider subagents to the worker. New refusals: `runtime/integration_overlay_unavailable` (an unreadable, oversized or unparsable managed hooks file) and `runtime/integration_launch_arg_conflict`. The payload fixtures are derived from the Muse documentation and the MIT SDK and are marked unverified. See [Hook schemas and integration handlers](guides/runtime-packages.md#hook-schemas-and-integration-handlers).

### 2026-10-27, transcripts below a data root, #1649

- A runtime descriptor can keep its session logs outside the config home (`[transcripts] root_env`, `root_home`, `max_depth`), read dated session logs with the `muse-session-v1` parser, and verify a hook reference through a directory named after it (`[native_reference.existence] dir_name`). All three are feature `transcripts-data-root-v1`; core refuses a descriptor that uses one without it in `requires` with `runtime_feature_unsupported`. See [Transcripts outside the config home](guides/runtime-packages.md#transcripts-outside-the-config-home).

### 2026-10-27, launch_env key policy, #1667

- `[launch_env]` values are a closed set of flag literals (`0`, `1`, `true`, `false`); widening the set needs a new feature id. Names inside the runtime's namespace are refused when any `_`-separated word is secret-, location-, identity- or code-shaped (a second layer behind the value rule), and the refused runtime namespaces cover the C library, toolchains, TLS, container, cloud and version-manager families; a runtime such as `goose` keeps a usable table because only `GO_` and the exact Go variable names are refused. See [Launch environment](guides/runtime-packages.md#launch-environment).

### 2026-10-26, Linux cgroup containment of the lost-runtime sweep, #186

- On Linux the worker journals its unified cgroup path as the optional `worker_control_group` (no schema bump). The sweep of a lost runtime ignores an unreadable-marker process whose cgroup lies outside the `user@<uid>.service` subtree of that path (Docker scopes, logind session scopes), so such bystanders no longer make `session rm` refuse with `runtime_supervision_ambiguous`. Processes inside the user manager still keep the cleanup unconfirmed, as does a journal without the field. The evidence only excludes; it adds no kill path. See [sessions](concepts/sessions.md) and [architecture](concepts/architecture.md).

### 2026-10-26, contributor path, #1587

- `scripts/dev-bootstrap` reads the Hermes test interpreter pins from the `hermes-test-python` composite action that `ci.yml` calls. Unreadable pins fail only the `hermes-test-python` row (`config-error`) and never abort the other rows or paths. A new `docs` path covers a documentation-only change (`cargo xtask docs check`).
- The contributor docs list the required CI checks. The review gate is an `opus-pr-review:v1` marker comment authored by `zajca` at the exact head; an outside contribution also needs the maintainer's explicit approval.

### 2026-10-26, plugins live outside core, #1611

- New plugins (runtime packages and workflow plugins) are never added to this repository: an official plugin lives in `pohunekd/plugin-<name>`, a third-party plugin in its author's account, and a plugin becomes installable by id through a pull request to `pohunekd/pohunek-plugin-index`. The rule, naming, required CI, compatibility declaration, index admission, release snapshot and documentation split are in the [plugin repositories guide](guides/plugin-repositories.md). The kit, template and index are available from a later release.
- `cargo xtask docs check` fails a new top-level directory under `runtime-packages/` or `compat/` (`plugin-directories`); the four official runtimes pass until they move.

### 2026-10-26, runtime feature registry, #1612

- A runtime descriptor can list core capabilities in a top-level `requires` array. An id the core does not implement, or a gated key or compiled id used without its feature, is refused with `runtime_feature_unsupported`. The core keeps an append-only table of features; the table starts empty and each Muse core change adds its own row. See [Runtime features](guides/runtime-packages.md#runtime-features).

### 2026-10-26, 0.38 boundary rulings, #1626

- The architecture records that plugins live outside core, that herd orchestration stays outside the daemon (core keeps only the `spawned_by` attribution and durable session metadata, neither shipped yet), and the full list of crates a Rust client links (`netbird`, `overlay` and `overlay-tailscale` included).
- The unknown-enum policy gains the same-release rule: a release adds values only to enums the previous release already decodes tolerantly in both the Rust client and the TypeScript SDK; the other enums need a protocol bump and an N-1 adapter, and the bump-only enums get no new value. The rule is in "Unknown enum values from a newer daemon" of `docs/architecture.md`.

### 2026-10-25, changelog, #1588

- `scripts/release` folds the `changelog.d/` fragments into the committed `CHANGELOG.md` in the release commit, next to the knowledge-log fold. It refuses a candidate that still holds fragments or has no folded section for its version, and `--dry-run` prints the section the release body will carry.

## 0.37.1

### 2026-10-27, 0.37.1 upgrade and rollback notes, #1642, #1388

- 0.37.1 is a patch release of 0.37.0 for `host.inspect` latency (#1388) and daemon memory growth (#1642). It changes none of `STORE_SCHEMA_VERSION`, `PROTOCOL_VERSION`, `MIN_PROTOCOL_VERSION`, the worker protocol versions, `WORKER_JOURNAL_SCHEMA_VERSION` or `EXPECTED_INTEGRATION_VERSION`, and keeps the `service.toml` `schema_version` at 7.
- New optional `service.toml` keys, all additive and omitted by the writer while they equal their defaults: the `[inventory]` table (`probe_cache_ttl_ms`, `probe_failure_ttl_ms`, `probe_cache_max_entries`, `probe_parallelism`) and `[worker_journals] max_age_days` (default 7, `1..=365`). A 0.37.0 daemon ignores both. `host.inspect` also takes the optional parameter `skip_runtime_probes`, which a 0.37.0 daemon ignores.
- Upgrade from 0.37.0 as usual. Rollback to 0.37.0 is supported: the store and the worker journals keep their formats, so 0.37.0 reads everything 0.37.1 wrote. The worker journal directories 0.37.1 already deleted with their session or collected as orphans do not come back.

### 2026-10-27, worker journal retention, #1642

- `pohunek session rm` now deletes the session's worker journal directory (`<state>/workers/<session>/`) after the session record is deleted; a removal that proceeded past an unconfirmed process keeps it.
- The daemon collects, at start, the journal directories of sessions that no longer exist when their workers are gone and nothing in them changed within `[worker_journals] max_age_days` (optional table of `service.toml`, default 7 days, `1..=365`). Journals of sessions that have a record are never deleted. See [setup](guides/setup.md).

### 2026-10-26, host.inspect probe cache, #1388

- `host.inspect` reads its runtime version probes through a daemon-wide cache keyed by the program's file identity, probe arguments and launch `PATH`; each distinct program is probed once per inventory, in parallel, off the async runtime. The optional `[inventory]` table of `service.toml` sets the lifetimes (`probe_cache_ttl_ms`, `probe_failure_ttl_ms`), the entry cap and the parallelism. A result can therefore be as old as the cache lifetime; a replaced, relinked or touched program is probed again at once.
- `host.inspect` accepts the optional parameter `skip_runtime_probes: true`, which answers only the feature flags, `daemon_version` and `git_available` (empty `supported_agents` and `runtimes`). `pohunek session new --cwd`, `--from-remote` and `--input-ack-timeout-ms` send it for their capability check; an older daemon ignores it and answers the full inventory.

## 0.37.0

### 2026-10-24, acceptance harness starts D4 sessions on a project, #1112

- A remote `pohunek session new` needs `--project` (or `--repo`), and a project
  needs a git repository, which the Debian genericcloud image does not have.
  The acceptance harness now stages `git` and the part of its dependency closure
  the image lacks, with `dbus-user-session`, as pinned offline packages
  (sha256-verified, snapshot.debian.org primary), creates a throwaway repository
  with one commit on each VM, registers it with `pohunek project add` and starts
  the D4 session on the peer's project. The zajcaair command shell session
  is started under a project the operator names with `--macos-project` (no
  default, so the owner's working checkout is never chosen implicitly).
- The evidence helper tolerates IPv6 endpoint addresses in a status recording
  (they used to leave invalid JSON and crash `assemble`) and reports an
  unparsable recording as an error; the D7 hint check also reads the `recover`
  text; the D7/D5 extras resolve the concrete daemon unit name before stopping
  it. No product code changes.
- The zajcaair control shell session is named `ph1112-<run time>`, its id is
  read from the `session new` output or looked up by that exact name, and
  teardown stops and removes it on every exit path (`session rm`); a session
  whose id cannot be found makes the macOS leg inconclusive and prints the name
  for manual cleanup. `--project` bumping that project's `last_used_at` is the
  one known side effect on the owner's daemon.

### 2026-10-24, acceptance harness stages dbus-user-session, #1112

- The Debian 13 genericcloud image has no `dbus-user-session`, so its systemd
  user manager has no session bus and `pohunek service install` fails with
  `supervisor operation connect is unavailable`. The acceptance harness now
  stages the pinned package offline (sha256-verified, snapshot.debian.org
  primary), restarts the user manager and waits for `dbus.socket` before
  installing the service; `docs/install.md` names the prerequisite for minimal
  Debian and cloud images. No product code changes.

### 2026-10-24, Tailscale overlay acceptance harness, #1112

- `scripts/acceptance/tailscale-overlay` is the manual D9 acceptance run of the
  Tailscale overlay provider: two qemu VMs with Headscale and a kernel-TUN
  `tailscaled` (D4 in both directions over the CLI, attach and the SDK control
  path), the absent-`overlays.toml` NetBird default on a throwaway daemon, and a
  non-root macOS leg (D6 trusted-CLI lookup and the userspace-networking
  fail-closed path). `scripts/acceptance/overlay_evidence.py` interprets the
  recorded steps into `docs/acceptance/1112-tailscale-overlay.json`; the
  procedure, pins, resource budget and network exposure are in
  `docs/acceptance/README.md`. Nothing here changes product behaviour.
- `crates/client/examples/overlay_probe.rs` is a public-API consumer of
  `pohunek-client` (registry from configuration, `resolve_host_target_in`,
  `Client::connect_with_registry`, handshake, `session.list`, `daemon_doctor`,
  `session_screen`). The harness builds it static for
  `x86_64-unknown-linux-musl`; it is not shipped in a release archive.
- The harness never removes a macOS root it did not create (one flag per root,
  set only after that root's own `mkdir`), runs Homebrew without auto-update or
  cleanup, treats an unexpected `brew list` answer, a Mac step timeout or a
  different Tailscale version as inconclusive, and records the `netbird` and
  `macos` legs through an allow-list so the public evidence carries no owner
  peer names, domains or Mac paths.

### 2026-10-24, tailscale docs, #1112

- New guide [Tailscale overlay](guides/tailscale.md): enabling the provider,
  installing the client on Linux (macOS is not supported in 0.37, see #1583),
  the selectors that name a peer, the `ShareeNode` rule, an ACL example and
  troubleshooting by error code.
- Tailscale is supported on Linux in this release; **macOS is not**. The stock
  Apple-Silicon Homebrew directory `/opt/homebrew/bin` is admin group-writable
  and the trusted-executable policy refuses a `tailscale` binary there
  (`tailscale_cli_missing`). Tracked in
  [#1583](https://github.com/zajca/pohunek/issues/1583).
- Acceptance evidence: two Linux nodes on a Headscale v0.29.5 tailnet ran the
  direct owner path in both directions, and the NetBird default with an absent
  `overlays.toml` was checked unchanged. The redacted run is
  `docs/acceptance/1112-tailscale-overlay.json`; the macOS leg is recorded
  as failed under the limitation above, and its userspace sub-step did not run.
- NetBird is the default overlay and Tailscale a supported opt-in overlay in
  the product constraints, the architecture and the public API. The listener
  authenticates nothing beyond overlay reachability, so the overlay's policy
  (NetBird policies, tailnet ACLs) is the access control. A host runs one
  overlay.
- `pohunek doctor` names why a Tailscale node has no usable address
  (userspace networking, a backend that is not running, or no IPv4 address) in
  `tailscale_cli` and `overlay_tailscale_listener`; the
  `tailscale_listener_address_missing` message carries the same reason.
- The TypeScript SDK `hostUnreachable` message reads "could not open an overlay
  connection to host '<host>'" instead of naming NetBird, matching the Rust
  client and the protocol. Match on the `hostUnreachable` kind, not the text.
- Rust API: `OverlayError::ListenerAddressMissing` is a struct variant with
  `overlay` and an optional `reason`; code matching the old tuple form needs
  `ListenerAddressMissing { .. }`.

### 2026-10-24, audit exception RUSTSEC-2026-0387, #1574

- `.cargo/audit.toml` ignores RUSTSEC-2026-0387 (crypto-bigint 0.5.5, tracked
  in #1575). The crate is locked only through `pohunek-relay` ->
  `openidconnect` 4.0.1 -> p256/p384 0.13, which the relay uses solely to
  verify ID-token ECDSA signatures over public keys and public data; no secret
  EC scalar, signing or ECDH path is reachable. No other shipped binary links it.
- `xtask`'s `dependency_policy` test pins the exact parent edges into
  crypto-bigint 0.5 and the curve stack, and reports the ignore as removable
  once no 0.5 release is locked. `.clippy.toml` bans the p256/p384 secret-key,
  secret-scalar, signing-key and ECDH APIs, so the relay cannot start using
  them.
- Remove the ignore, the policy test and the clippy bans once `openidconnect`
  moves to p256/p384 0.14 (crypto-bigint >= 0.7.6).

### 2026-10-23, overlay diagnostics, #1112

- `pohunek doctor` checks the configured overlay instead of NetBird
  unconditionally: one `<overlay>_cli` check per configured overlay, in the place
  `netbird_cli` held, so `netbird_cli` keeps its name. A provider CLI that is
  missing or untrusted is a `fail` with a fix hint when `overlays.toml` lists the
  provider; for the NetBird default of an absent file it stays a `warn`. The CLI
  doctor adds `overlay_config`, which fails on an unusable `overlays.toml` and
  warns "restart the daemon to apply" when the running daemon serves another
  overlay or port.
- `daemon.doctor` reports one `overlay_<overlay>_listener` check per configured
  overlay: its port and the listener address the provider reports. Checks are
  `{name, status, detail}`, so the wire shape is unchanged; a daemon of an
  earlier release reports none, and the CLI then does not compare.
- `host_unreachable` names the overlay, the address and the port that were
  dialled and, when the overlay is known, hints that the remote host's
  `overlays.toml` must list it. `ClientError::HostUnreachable` of
  `pohunek-client` gains `overlay`, `address` and `port` (a pinned Rust client
  adopts the change when it bumps its tag).
- `pohunek-hostcheck` no longer depends on `pohunek-netbird`; the doctor probes
  the configured overlay through the same provider transport the daemon and the
  client use, bounded by the overlay probe budget that now counts toward the
  `daemon.doctor` request timeout.
- `pohunek doctor` also flags a present `overlays.toml` when the daemon answers
  without any overlay check, as a daemon that predates the file does.
  `DaemonState::new` and `new_with_discovery` of `pohunek-daemon` take an
  `OverlaySource` argument.

### 2026-10-23, overlays.toml, #1112

- A host's overlay provider and remote control port come from the optional
  owner-private file `<config>/pohunek/overlays.toml` (`providers`, `port`).
  Without it the host works over NetBird on port 18722, as before. The CLI, the
  daemon and external Rust clients share one loader in `pohunek-client`; the
  daemon validates the file before it takes a lock, migrates its store or adopts
  a worker. The guide [Remote hosts](guides/remote-hosts.md) describes the
  file.
- One overlay per host: `providers` takes exactly one known id (`netbird`), and
  several entries fail with `overlay_configuration_invalid`, pointing to #1113.
- CLI `--json` error code change: an unusable `POHUNEK_REMOTE_PORT` reports
  `overlay_configuration_invalid` instead of `netbird_configuration_invalid`,
  and every problem with `overlays.toml` or its directory (permissions, owner,
  symlink, size, encoding, syntax, unknown key, port range) reports the same
  code. `netbird_configuration_invalid` is no longer emitted.
- A service-started daemon never received `POHUNEK_REMOTE_PORT`, so it bound
  port 18722 whatever the CLI dialed; the port in `overlays.toml` reaches both.
  Upgrade the daemon of a remote host and restart it before setting `port`
  there: an older daemon ignores the file.
- Help text of `host` and `--host` names the configured overlay instead of
  NetBird, and `host_unreachable` of the CLI client reads "could not open an
  overlay connection".

### 2026-10-23, tailscale provider, #1112

- `overlays.toml` accepts `providers = ["tailscale"]`. The new compiled crate
  `pohunek-overlay-tailscale` reads `tailscale status --json` through the
  trusted executable lookup, listens on the node's IPv4 address and routes to
  tailnet peers on IPv4 or IPv6. See [Remote hosts](guides/remote-hosts.md).
- The listener has no address, and discovery and resolution fail with
  `tailscale_state_unavailable`, unless Tailscale is `Running` on a kernel
  interface; userspace networking is not supported. Peers that are expired,
  outside the network map or flagged `ShareeNode` (nodes of users this tailnet
  shared a machine to) are not selectable. A machine another tailnet shared into
  this one carries no flag and is selectable like any other peer.
- The daemon refuses to bind an overlay address that is not a unicast address
  or differs from the address its provider reports at bind time.
- A provider listed in `overlays.toml` whose CLI is missing is retried by the
  daemon with its listener backoff instead of staying disabled until a restart.
  Without the file, the NetBird default is still disabled, as before.
- New error codes: `tailscale_cli_missing`, `tailscale_state_unavailable`,
  `tailscale_listener_address_missing`.

## 0.36.0

### 2026-10-23, zbus 6 and unmaintained dependencies, #1406

- A session bus address with the `unixexec:` transport (for example in
  `DBUS_SESSION_BUS_ADDRESS`) is now rejected as an unusable address: the
  systemd supervisor is built on zbus 6, which compiles that transport only
  behind a feature the build leaves off. Before, the address ran the named
  program. `pohunek service` reports the condition without quoting the address.
- The embedded agent `SKILL.md` is regenerated: its frontmatter `description`
  is double-quoted instead of single-quoted (same value), so the embedded bytes
  and the `content_sha256` that `agent-skill` reports change.
- `.cargo/audit.toml` carries four dated (2026-10-23) ignores for
  unmaintained-crate advisories: RUSTSEC-2026-0370, -0371 and -0372 (zvariant,
  zbus_names, zvariant_derive; only through `keyring` 3 and its `secret-service`
  4, tracked in #1504) and RUSTSEC-2026-0249 (smartstring; only through the
  optional `ts` bindings feature, tracked in #1505).

### 2026-10-23, rejected forwarded agent operations, #1418

- A forwarded `session.report_agent` or `session.release_agent` whose answer was
  lost or timed out stays pending until the daemon knows what the worker did with
  it. When the worker rejected it after the bound (a stale sequence, a process
  outside the PTY tree, a release that matches no claim, a journal write fault),
  the daemon now drops the operation as soon as it reads a snapshot taken after
  the worker handled the request that still shows the identity revision the
  request was sent at. Until then the operation held the journal, so a
  `session.report_agent` for the claim the worker really holds was answered
  `recorded: false`; it is now admitted once the rejection is read, which is
  at the next periodic worker sync after the worker answered. A snapshot
  read earlier, or one that shows a newer revision, still leaves the operation
  pending. No protocol, store or worker change.

### 2026-10-23, macOS rollback PATH after a reboot, #1447

On macOS a rollback of an interrupted upgrade is no longer refused after a reboot when the upgrade journaled the launchd default `PATH` of the unloaded daemon job but the persisted configuration (`user.plist`) cannot be shown to be the active one. A forward gate (upgrade, resume, `service check`) still refuses with `service_manager_environment_unavailable`; a rollback goes on with the persisted `PATH` (launchd's standard `PATH` when the file's content cannot be read) and prints one `warning:` line saying that the `PATH` is a stand-in. A persisted configuration that is provably the active one (older than the boot) no longer prints the warning. See the [upgrade runbook](runbooks/update-after-release.md#the-journal-of-an-interrupted-upgrade) and `docs/public-api.md`.

### 2026-10-23, identity report timing, #1475

The Hermes hook reporter now records, per worker message type, the elapsed time and outcome of its last private send (`Reporter.worker_sends`), and the Hermes package test child prints it when the worker did not answer an identity report. The worker logs one `worker.identity.answered` event per identity report with `identity.lock_wait_us`, `identity.persist_us` (durable journal write) and `identity.answer_us`. The hook deadline (0.25 s default, 1.0 s maximum) and the worker protocol are unchanged; the numbers decide whether the deadline or the worker's answer path needs a product change.

### 2026-10-23, detector working latch, #1486

A turn whose working title or working frame is replaced by an idle one inside a
single output chunk now publishes `working` before the idle state, so
`session input --until working` and `session new --input-ack-timeout-ms` see a
fast turn. The detector evaluates an agent manifest at each OSC title or
progress event and at each ordered screen observation point of the chunk; the
generic shell manifest is unchanged. Under an agent manifest the terminal
observer now stays armed after startup (`ScreenTracker::resume_observation`).

The Hermes package (1.0.2) reads the bare staff prompt as working only on the
last non-empty line, so an old transcript prompt exposed by a partial idle
redraw does not latch.
The Codex package (1.2.2) reads a working title only when the spinner is
followed by a thread or project name, so the `<spinner> | <project>` title of an
idle unnamed thread's title generation no longer reads as a turn.

### 2026-10-23, prompt-submit delivery evidence, #1486

- A Claude session now reports each submitted prompt to its worker from a
  `UserPromptSubmit` hook (state hook action `prompt-submit`). The report is
  delivery evidence for a waited `session.input`, never activity: it moves no
  activity revision, emits no `agent_state` event and opens or closes no turn.
  The hook drains the prompt without decoding it, prints nothing, exits 0 on
  every path and makes one worker attempt with no daemon fallback. The worker
  applies it only from the session's launch process (a nested `claude -p`, other
  providers and a shell-hosted Claude are refused) and only with a sequence
  ahead of the last applied one; the sequence stays in memory.
- `session.input` gains the optional `wait.allow_prompt_accepted` and the
  result field `prompt_accepted`. An opted-in `working` wait is answered by an
  acceptance that started after the worker wrote Enter, for the same runtime and
  before the deadline, when the agent was not `working` at the boundary; the
  result then carries `prompt_accepted: true` and no activity, source or
  revision. An acceptance never answers `idle`. `session new
  --input-ack-timeout-ms` counts it as the acknowledgement. The CLI always opts
  in and prints `prompt_accepted=true source=prompt-submit-hook`. A daemon that
  predates the field answers on activity alone; a protocol 3 connection drops
  the option. Only Claude sessions on worker protocol 8 or later with the admitted hook schema carry the field. A parallel user hook that
  blocks the prompt can still discard it after the report. Without any evidence the wait ends in `session_input_timeout`
  whose message names both kinds of evidence.
- Worker protocol 8 adds `WriteAck.submit_mark_ns` and
  `InspectSnapshot.prompt_accepted_sequence`; a version-7 connection sees
  neither. Hook schema `identity-subagent-v1` gains the `prompt_accepted`
  action for Claude. The integration version is 15 for every managed hook asset:
  reinstall the Claude and Codex hooks (`pohunek integration install`, or
  `pohunek service upgrade`); until then `integration.status` reports them
  `outdated` and waits get no acceptance.

### 2026-10-23, projector inputs ordered by production, #1507

An input that ends a notification condition now acts on the records that
existed when the registry produced it, not when the projector got to it. An
approval a provider hook created while the projector was blocked in a slow or
failing session seed is no longer cancelled by the resume produced before it.

### 2026-10-23, Hermes working screen, #1524

The Hermes package (1.0.3) reads the staff prompt followed by the interrupt
placeholder (`⚕ ❯ msg=interrupt · /queue · /bg · /steer · Ctrl+C cancel`, the
line Hermes 0.20.0 paints into an empty composer while a turn runs) as
`working`, as the last non-empty line apart from the rule chrome. Before, only
the bare staff prompt matched, so a real working screen was not read as
`working` by the screen rule. The compact layout, which drops the arrow, is
read the same way.

### 2026-10-23, Claude Code 2.1.309 and program status, #1525

The Claude package verifies Claude Code 2.1.309 (lock, npm tree, captures and
the UserPromptSubmit golden) and keeps the 2.1.289 captures as the previous
verified release in `compat/claude/screens/n-1/`. Its manifest opts in to OSC
7501 program-status records (`app = "claude-code"`, `answer_probe = true`): a
Claude session reports working, blocked and idle from Claude's own records,
a visible dialog still wins, and the API-key dialog is a visible blocker. The
spinner rule needs one verb word and an optional timer, so a transcript bullet
no longer reads as a running turn, and the process matchers accept the native
installer's `claude/versions/<release>` image. Package version 1.1.0.

### 2026-10-23, Codex 0.164.0 and OSC 7501 opt-in, #1525

The Codex package is verified on Codex 0.164.0 and opts in to OSC 7501 program
status (`app = "codex"`, no probe answer: Codex reports on its own). Codex
0.163.0 and later therefore report working, idle and blocked through the
record; a background terminal that outlives its turn reads idle
(`background_terminals_idle`). The captures of 0.160.0, the supported minimum,
stay as the previous set. The package drops the rules for strings no Codex
release draws (`workspace_trust_prompt`, `allow command?`, `yes (y)`). See the
[Codex package guide](guides/codex-package.md).

### 2026-10-23, Pi 1.4.0 and program status, #1525

The Pi package (1.0.4) is verified on Pi 1.4.0 and opts in to OSC 7501 program
status: the session worker answers Pi's probe, and Pi's records decide the
activity while a visible dialog still reads `blocked`. Pi 1.0.x keeps working
from the screen alone; its captures stay as the previous release in
`compat/pi/screens/n-1/`.

A session no longer keeps an `osc_progress` activity after the agent that
reported it leaves or is replaced: the activity is cleared (`state_source`
`process`) and the new manifest's reading replaces it (#1550).

### 2026-10-23, OSC 7501 program-status engine, #1525

A detection manifest can opt in to OSC 7501 program-status records with a
`[program_status]` table (`app`, optional `answer_probe`) and the rule flag
`overrides_program_status`. The detector holds the latest root record of that
app and arbitrates it with the screen rules; the evidence is reported as
`state_source = osc_progress`. With `answer_probe = true` the session worker
answers the program's 7501 probe (the daemon sets the new additive
`Initialize` field `answers_program_status_probe`) and drops the attached
terminal's duplicate reply. `session.detection` does not show the record
yet, because older clients cannot decode a new region kind. The Pi, Codex and Claude packages opt in
(see their own entries); the other official runtimes behave as
before. See [runtime packages](guides/runtime-packages.md) and
[sessions](concepts/sessions.md).

### 2026-10-23, resize after a daemon restart, #1529

A resize of a session whose worker survived a daemon restart (crash, `service upgrade`, manual restart) could be silently ignored: the PTY kept its old size, so an attached agent TUI rendered for the wrong width and height, and `pohunek session resize` still printed the requested size. The daemon numbered its resizes from 1 again under one constant source id while the worker kept the highest sequence it had accepted, and dropped every resize at or below it until the new daemon's counter caught up. The daemon now sends resizes under a source id bound to its controller lease (`daemon-resize-<lease id>`), which a 0.35.x worker accepts unchanged, so the fix applies to live workers without restarting them. A new worker also clears its recorded resize sequences when it grants a lease. The daemon logs a warning when the dimensions a worker reports differ from the requested ones, and `pohunek session resize` prints the applied size. Until a build with the fix runs, detach (`Ctrl-]`) and reattach once the terminal has its final size; the attach dimensions are always applied. See `docs/architecture.md`.

### 2026-10-23, ctutils advisory RUSTSEC-2026-0385, #1530

- `Cargo.lock` moves `ctutils` from 0.4.2 to 0.4.5, the patched release for
  RUSTSEC-2026-0385. The crate is reached only through `digest` from the
  `sqlx-postgres` stack used by `pohunek-relay`. No manifest, protocol, store or
  report change.

### 2026-10-23, native-installer launch agent, #1537

The `NamedForProvider` launch-agent rule also designates a process whose
symlink-resolved executable is a release image of the provider's native
installer, `<provider>/versions/<release>` (Claude Code's
`~/.local/share/claude/versions/2.1.309`). Before, only an executable file name
containing the provider name qualified, so `SessionStart` identity binding
failed for a native-layout Claude.

### 2026-10-23, rollback after a completed 0.36 upgrade, #1549

Rolling back from a completed 0.36 upgrade to 0.35.2 is not supported: 0.36
writes `service.toml` schema 7, store schema 11 and a newer runtime catalog, and
selects official packages that 0.35.2 cannot read (Codex 1.3.0, Pi 1.0.4 and
Claude 1.1.0). A failed `service upgrade` still
rolls back automatically. When going back is unavoidable, restore the older
packages and profile pins under 0.36 first; the ordered procedure is in
[update after release](runbooks/update-after-release.md#roll-back-after-a-completed-036-upgrade).

### 2026-10-22, required post-create hook, #670

`service.toml` `[hooks] required = ["post-create"]` makes a failing `post-create`
hook abort `session.new` with the new error code `hook_required_failed`
instead of leaving a `hook` warning. The failing script ends the hook (a later
repository script does not run), the create is rolled back with the remove
hooks, and the error names the event, the layer, the script, how it ended, the
scripts that did not run, the stderr tail and, after a `--from-remote` reset,
the backup ref. The key is optional and omitted while empty, so the schema does
not change; an invalid, unsupported or repeated entry fails the configuration
load, and `pohunek service check` reports it. See the hooks guide in
[worktrees](concepts/worktrees.md), [setup](guides/setup.md) and
`docs/public-api.md`.

### 2026-10-22, overlay TCP keepalive frees long-wait slots, #862

Every connection the daemon accepts on an overlay (NetBird) address now has TCP keepalive set from three optional `service.toml` `[waits]` keys: `keepalive_idle_ms` (default 30000), `keepalive_interval_ms` (10000) and `keepalive_count` (3). A client host that vanishes without closing its connection fails its read and releases the waiter slot of an in-flight `session.wait_turn`, `session.wait` or `session.output` wait within `idle + interval x count` (60 s by default) instead of at the wait's deadline. The two times are whole seconds in `1000..=600000` ms and the count is `1..=10`; the installer omits a key that equals its default, so `schema_version` stays 7. A failed socket option is logged as a warning (`remote keepalive setup failed`, with the peer and the errno) and the connection is still served. See [setup](guides/setup.md) and `docs/public-api.md` (`session.wait_turn`).

### 2026-10-22, waited input on delayed-submit agents, #953

`session input --until` no longer fails with `session_input_wait_unsupported`
for Codex, Claude Code, and Hermes. The daemon types the text, waits out the
submit delay, re-checks the agent, and only then writes Enter. A success reports
`submitted: true`; `--until working` confirms the agent started on the input,
and an `idle` target counts only after `working` followed the submit. A blocked
agent, an elapsed deadline, or a shutdown before Enter fails with the new
`session_input_not_submitted`; the typed text may remain in the input box.

### 2026-10-22, session new prompt delivery, #953

`pohunek session new --input-ack-timeout-ms <1..8000>` (with `--input` or
`--input-stdin`) reports whether the agent started working on the initial
input: `--json` gains a top-level `prompt_delivered`, the human output prints
`prompt delivered: yes/no`, and the session is kept either way. The daemon
advertises `session_new_input_ack_supported` in `host.inspect`; a host without
it is refused before the session is created. The Rust and TypeScript clients
extend the `session.new` response budget by the window.

### 2026-10-22, session new from the remote branch, #954

`pohunek session new --branch <b> --from-remote` (`SessionNewParams.branch_source:
remote`) fetches `origin/<b>` and starts the worktree from it: a local branch that
is behind is fast-forwarded, one that is ahead is used with a
`branch_ahead_of_remote` warning, and a diverged one is refused with
`branch_diverged` unless `--reset-diverged` (`on_diverged: backup_reset`) keeps it
as `backup/<b>-<short-sha>` and resets it. The result carries `worktree_source`.
`pohunek assistant` takes the same flags, and a host whose daemon does not advertise
`session_new_branch_source_supported` is refused with
`session_new_branch_source_unsupported`. New errors: `branch_fetch_failed`, `remote_branch_not_found`, `branch_diverged`,
`backup_ref_exists`. See [Worktrees](concepts/worktrees.md).

### 2026-10-22, idle stop of opted-in sessions, #956

A session whose metadata carries `pohunek.idle_stop_after_secs` (`default` or a number of seconds, at least 60) is stopped once its agent has been idle that long; the worktree is kept and the `session-stop` hook fires. The host default behind `default` is set with `pohunek session policy set --idle-stop-after <seconds>` and lives in its own record, `session-idle-stop.json`, served by `session.idle_stop.get` and `session.idle_stop.set`; the retention policy keeps its shape. Pending `agent_blocked` or `approval_required` notifications and waiting callers hold a stop. The stop is logged at INFO (`session.idle_stop.stopped`) and recorded as a `system` notification only when the notification policy keeps `system` records. See [sessions](concepts/sessions.md#idle-stop) and `docs/public-api.md`.

### 2026-10-22, failed-exec terminal recovery on macOS, #1289

After a failed `pohunek service lock` exec, the terminal goes back to the
shell when the child's foreground group has no live member. On macOS the
liveness probe `killpg(group, 0)` ends in `killpg1` (`bsd/kern/kern_sig.c`),
which skips zombies and system processes and answers `EPERM` for a group it
found but counted no member of; that is also the answer for a live group of
another user. The recovery used to treat only `ESRCH` as an empty group, so a
group left with only a zombie kept the terminal. On macOS an `EPERM` probe now
lists the group's members (`libproc`) and the terminal is taken back only when
none is alive; a zombie is not alive, a membership query that fails keeps the
terminal where it is, and a live group is never taken from. On Linux `EPERM`
means a live member of another user, so the terminal stays. The failure
message gains `live_members=` and `group_members=` (each member with its
state), which show what a group still held when the recovery did not reclaim.
The member the macOS CI run actually saw is not established: the reclaim
covers a group with zombie members, and any other member kind still keeps the
terminal and is reported in `group_members=`.

### 2026-10-22, bounded event journal, #1364

- The event journal `<data>/events/events.jsonl` is bounded. `service.toml`
  schema 7 adds the required `[events]` table (`max_file_bytes` 33554432,
  `max_files` 8, `max_age_days` 14): the journal rotates to `events.jsonl.N`
  before a write would cross `max_file_bytes`, keeps at most `max_files` files
  and deletes rotated files older than `max_age_days`; an `events.jsonl` last
  written longer ago than that is removed at start. `pohunek service
  upgrade` migrates schemas 2 to 6 and writes these values; a daemon without
  `service.toml` uses them.
- The first start removes an `events.jsonl` above `max_file_bytes` without
  reading it and logs one WARN with its path and size to `pohunekd.jsonl`. The
  history in that file is not kept; nothing in the daemon reads the journal.
- `agent_state` events that restate a session's last journaled activity,
  source, runtime and epoch (only `revision` changed) are no longer journaled.
- A dedicated writer thread owns the journal files, so event logging no longer
  runs filesystem writes on a tokio worker. When the writer cannot keep up, the
  drain waits and the broadcast lag is recorded as an `events_dropped` line.

### 2026-10-22, ambiguous host hint, #1379

The `overlay_host_ambiguous` hint offers a per-overlay `fqdn~` selector when only
another overlay carries the same name, and a provider collision that lists no
candidates reads `matches multiple hosts` instead of a count of one. See
[remote hosts](guides/remote-hosts.md).

### 2026-10-22, Hermes gap hint, #1386

The Hermes gap hint of `service upgrade` and `setup` names the install command
`pohunek integration install --agent hermes`, which parses. See
[setup](guides/setup.md).

### 2026-10-22, session commands pin the host, #1391

Every `session <action> <name>` command (`inspect`, `stop`, `fork`, `rm`,
`input`, `screen`, `detection`, `read`, `resume`, `resize`, `metadata`, `rename`,
`diff`) looks the remote peer up once, so the session-name lookup and the action
reach the same peer; a peer that cannot be pinned fails with
`host_identity_unpinnable`. See [remote hosts](guides/remote-hosts.md).

### 2026-10-22, session new --cwd, #1399

`session new --cwd` takes effect for a project-bound session: with `--project`
or `--repo` the session starts in the requested directory, inside the checkout or
anywhere else on the target host, and keeps the project association of the
reference. A missing or non-directory path, a relative remote path and `--cwd`
with `--branch` are refused before a session is created, and a host whose daemon
does not advertise `session_new_cwd_supported` is refused with
`session_new_cwd_unsupported` for every explicit `--cwd`. The daemon stores the
canonical launch directory. A by-reference session started outside every
repository holds its create-time association (the project) in memory while its observed cwd
provably lies outside every repository (`git` reports no repository), also after following another repository
and returning; unreadable evidence, a daemon restart and every other session
follow the cwd as before. See [sessions](concepts/sessions.md).
Without `--project`/`--repo`, an explicit `--cwd` below a checkout now starts the
session in that directory; the CLI sends the work-tree root itself for a start
without `--cwd`. An older CLI with this daemon sends its own directory for such
a start, which now starts in that directory instead of the checkout root.
An older CLI sends its own directory as `cwd` for every start on the same host,
also with `--project` or `--repo`, and sends no `cwd` to a remote host. After a
partial upgrade, an older CLI against this daemon on the same host therefore
starts a `--project` session in the caller's directory instead of the project
checkout. `pohunek service upgrade` updates both.

### 2026-10-22, stop terminal commit failure, #1402

- A `session stop` or `session rm` whose worker ended the session but whose
  terminal commit failed (a store outage) no longer leaves the session
  paused: the error is returned, the session stays monitored, the stop or
  removal intent stays pending, and the daemon commits `stopped` as soon as
  the store accepts the write, without a restart. See
  [sessions](concepts/sessions.md).

### 2026-10-22, release forward failure log, #1439

- One failed forward of `session.release_agent` logs one
  `session.active_identity.forward_failed` WARN, and its text holds for both
  claim kinds: the daemon ends a memory claim and leaves a claim the worker
  journaled to the worker's journal. See [sessions](concepts/sessions.md).

### 2026-10-22, release package under the same version and another digest, #1445

- `pohunek service upgrade`, `service check` and `pohunekd ensure-official-runtimes`
  no longer plan an install that the registry refuses with
  `package_identity_installed`. When the registry records the release package's id
  and version under another digest and an enabled, loadable selection serves the
  runtime, the plan and the apply keep that selection, write nothing and report the
  gap `plugin_update_same_version_other_digest`. Its detail names the uninstall
  command of the recorded package only where that is proven to work (the selected
  package of a reserved runtime that a profile, session or hook makes the plain upgrade
  plan, that no profile or session pins and that the upgrade does not bind to a profile),
  and otherwise says the fix is a release with a new version. A newer Pi selection is
  kept silently, with no gap. The gap code is additive: an older client reads it as an unknown
  string.
- Docs: `install.md`, `public-api.md` and the update runbook.

### 2026-10-22, projector epoch seed retry, #1446

- When the notification projector cannot read a session's stored records on
  its first input, it keeps that input and the ones after it in order and
  projects them after a retry (every second, and once more when the daemon
  shuts down), instead of dropping the derived notification. A session that
  keeps failing holds at most 256 inputs. See [sessions](concepts/sessions.md).

### 2026-10-22, worktree lock wait bound, #1449

A worktree operation that takes the repository's admin lock waits for it for up to the git command timeout and then runs its git command under its own timeout; finding the lock is a third bounded git step (see #1471), so one operation can take up to about three times that bound. A base-branch fetch also runs a few unlocked git steps, each with its own bound. See [worktrees](concepts/worktrees.md) and `docs/public-api.md`.

### 2026-10-22, release package identity recorded beside no serving selection, #1452, #1455, #1480

- `pohunek service upgrade`, `service check` and `pohunekd ensure-official-runtimes`
  no longer plan an install that fails with `package_identity_installed` when the
  registry records the release package's id and version under another digest and no
  enabled, loadable official selection serves the runtime. Nothing selected, a selected
  package whose root is missing or does not load, or a non-official selection leaves the
  runtime with the gap `official_package_not_serving` (exit 0, nothing written); a selected
  package with an altered root is refused with `plugin uninstall --remove-modified`. One
  renderer builds every hint, for Pi's managed-runtime check too (#1480): it names the
  release of a profile or session pin on the obstacle, the removal of the obstacle and
  what follows (the next upgrade, or for a Pi that keeps no enabled official selection
  `plugin install`, `plugin update` when another Pi version is installed). No wire type
  changes.
- Docs: `public-api.md` (the holder table), `install.md` and the update runbook.

### 2026-10-22, projector backlog resolve, #1463

- An input the projector kept while its epoch seed failed acts on what existed
  when the input arrived. When the retry replays it, the turn that opens, the
  agent that resumes or the session that stops no longer acknowledges or
  cancels a record a provider hook created in between, such as the report of the
  turn that just ended or a newer approval request. See
  [sessions](concepts/sessions.md).

### 2026-10-22, macOS on Apple Silicon is supported, #1464

macOS on Apple Silicon is a supported platform (deployment target 14.0, tested on macOS 15); install, upgrade, and removal are in [install on macOS](runbooks/install-on-macos.md).

### 2026-10-22, session metadata edits survive a restart, #1469

`session.set_metadata` writes the edited metadata to the session's durable record for every session, also one without a native id, before the session shows it. A daemon restart therefore adopts the session with the edited metadata, and a write the store refuses fails the call with `session_store_failed` and leaves the metadata unchanged. See [sessions](concepts/sessions.md) and `docs/public-api.md`.

### 2026-10-22, worktree lock bound includes the lock lookup, #1471

A worktree add, remove, or prune takes three bounded steps: the `git rev-parse --git-common-dir` that finds the repository's admin lock, the wait for that lock, and the git command itself. Each is bounded by the git command timeout, so one operation can take up to about three times that bound (about 90 seconds). A base-branch fetch takes the same lock for its fetch command and also runs a few unlocked git steps. See [worktrees](concepts/worktrees.md) and `docs/public-api.md`.

### 2026-10-22, idle-stop upgrade hint names the daemon version, #1472

`pohunek session policy set --idle-stop-after` against a daemon that predates the idle-stop default fails with `method_not_found`; its upgrade hint now names the connected daemon's version, read from the `daemon.health` answer of the same connection. See `docs/cli.md`.

### 2026-10-22, overlay keepalive release bound, #1483

The sessions concept page states the release bound of a waiter slot held by an overlay (TCP) client that vanishes without closing its connection: TCP keepalive releases it within `idle + interval x count` (60 s by default), and the wait's timeout stays the bound only for a client that pipelines another request behind the wait. See [sessions](concepts/sessions.md).

### 2026-10-22, session record writers and idle-stop upgrade hint, #1484

The removal intent and the native-recovery rollback now write the session record under the lock a `session.set_metadata` edit holds, so a metadata edit cannot be overwritten by an older snapshot of the record. The upgrade hint of `pohunek session policy set --idle-stop-after` against a daemon without the idle-stop default names this CLI's release as the upgrade target instead of a fixed release number. See `docs/cli.md`.

### 2026-10-22, session record writers keep metadata edits, #1484

Every unconditional write of a session record, including the relaunch of a resume and the supervision retry that classifies a runtime, takes the lock a `session.set_metadata` edit holds and carries the metadata of the session's registered entry into the record and the entry it installs. A metadata edit acknowledged while such a write is in flight is therefore no longer lost to an older snapshot of the record. The same holds for the worker's projection of its own snapshot into the record: a metadata edit committed while a worker snapshot is being applied is kept, and the projection retries against the edited record instead of overwriting it. The upgrade hint of `pohunek session policy set --idle-stop-after` names a release that includes the default, without a number, when the connected daemon's version is not older than the CLI's. See `docs/cli.md`.

### 2026-10-22, session new from remote edge cases, #1488

`session.new` with `branch_source: "remote"` now also refuses with
`worktree_branch_in_use` when another worktree (or the main checkout) is in the
middle of a rebase or bisect that started on the branch, or when the branch is
listed in the `update-refs` of a rebase in another worktree (`git rebase
--update-refs` moves the other branches of its stack when it ends);
`git worktree list` shows such a worktree as detached, so the per-worktree
rebase and bisect state is read as well. A `branch` value that git expands, such as `@{-1}`, is an
`invalid_branch`. The in-use check stays in two places on purpose: before the
pre-create hook, so a doomed request has no hook side effects, and under the
repository's worktree lock, which excludes the daemon's own concurrent worktree
adds; a `git worktree add` run in a terminal is not excluded, and a branch it
checks out in that window is still moved, though no commit becomes
unreachable. See [worktrees](concepts/worktrees.md).

### 2026-10-22, bounded Hermes provisioning, #1494

`scripts/provision-hermes-compat` bounds its network phases: the locked-tag
`git fetch` retries up to three times with a stall bound (below 1 KiB/s for
60 s), the pinned CPython download has connect, stall and total timeouts and a
bounded retry, and each phase prints a progress line and fails with a message
naming it. The `Provision locked Hermes runtime` steps of both pinned Hermes
compatibility jobs carry a 15 minute step timeout.

### 2026-10-22, required hook documentation, #1496

The `service.toml` schema paragraph of `docs/public-api.md` now lists the
optional `[hooks] required` key (additive, omitted while empty, ignored by a
previous release), and the stderr-tail section of the hooks design note names
the `hook_required_failed` error `msg` as the second place the `session.new`
response carries the tail.

### 2026-10-22, session new from remote with prompt acknowledgement, #1497

A CLI scenario now runs `pohunek session new --from-remote
--input-ack-timeout-ms` together against a fixture daemon: the JSON document
carries both `worktree_source` and `prompt_delivered`, the human output prints
both lines, the two capability checks share one `host.inspect`, and a host
lacking either capability is refused before a session is created.

### 2026-10-21, upgrade preflight repairs native recovery, #1100

- The upgrade preflight runs reconciliation's native-recovery repair on every
  record and its resume binding before it merges them, over the profiles and
  runtimes the new daemon will have (the planned profile texts included). The
  repair is read-only. A binding that waits for the runtime registry is no
  longer reported at risk when startup would complete it, so the upgrade stops
  asking for `--accept-runtime-loss` where resume would succeed.
- A binding the repair cannot complete is reported `would_lose_recovery` with the
  new code `native_recovery_unrepairable`, whose `detail` names the reason. It
  has no acceptance scope, so accepting it is one-time.
  `native_recovery_unverified` is reported only by a daemon older than this
  change, when it judges a rollback; the CLI does not match on either code.
- No store, journal or report schema change.

### 2026-10-21, hook report identity and retryable admission, #1128, #1150

- Two sessions that fired the same hook event in the same millisecond lost one
  notification, because the managed Claude and Codex hooks keyed it by event
  and timestamp only. The key is now
  `hook:<agent>:<session id>:<event>:<event id>`, and an event without a payload
  id gets a random per-invocation id that the worker route, the daemon fallback
  and every retry share. The store's merge rule is unchanged; the fix ships in
  the scripts, which `pohunek service upgrade` reinstalls.
- A hook report refused only because the session's worker was unreachable is no
  longer lost. `notification.create`, `session.report_agent`,
  `session.release_agent` and `session.report_native_id` accept an optional
  `retryable_admission`; with it the daemon waits 250 ms instead of the worker
  connect deadline and answers `hook_schema_unavailable`, and the managed hooks
  retry for up to the hook timeout minus 2 s. Daemons announce it with
  `POHUNEK_HOOK_ADMISSION_RETRY` in a session's environment; reports of an
  older session carry no new field. The hooks' `daemon_refused` trace now
  fires for a daemon error (it checked the wrong key before), and
  `daemon_retry` and `daemon_retry_exhausted` are new.

### 2026-10-21, service upgrade updates the Pi package, #1222

- `pohunek service upgrade` and `service check` keep an installed official Pi
  package current. When the official Pi package is installed from the official
  catalog, selected and enabled, and the release catalog lists a package of the
  same id for this platform, the plan installs and selects the release's version
  (use reason `installed`, a new value) and keeps the older version installed.
  Host profiles pinned to the older official version are repinned; unpinned
  profiles stay unpinned.
- The upgrade never installs an absent Pi package, never enables or selects one
  the operator turned off, and never downgrades a selected version newer than the
  release's: the plan reports it as `kept`, with the new `release_version` field
  naming the release's version. A selected version that cannot be ordered against
  the release's (not semver) is kept too, with the gap
  `plugin_update_version_unordered`, the code `plugin update` reports.
- An official package of a non-reserved runtime that the release does not list,
  or that is installed but not serving, is a gap (`official_package_unavailable_for_platform`,
  the new `official_package_not_serving`) with the `pohunek plugin update`
  command. `service check` and `service upgrade` print gaps. The report layout
  stays at `report_version` 2; both additions are additive.
- Docs: `install.md`, the Pi package guide and the update runbook state the Pi
  behaviour and the manual command.

### 2026-10-21, a lost runtime reports how its worker ended, #1330

- `SessionRuntime` gains an optional `exit` (`RuntimeExit`: an open `cause`
  string, `signal`, `code`). On Linux the daemon reads the failed worker job's
  verdict from the systemd user manager before it retires the job, so a worker
  killed for memory shows `cause=oom_kill`. The field is absent after a host
  restart, on macOS (#1343) and when the read fails. It is an additive optional
  field: no protocol version or worker-protocol change, hidden from protocol 3
  peers. Store schema 11, a no-op migration from 10: a runtime written before
  it records no exit. A release that predates schema 11 refuses the newer
  store; roll back with the `metadata.jsonl.pre-schema-10` backup the migration
  takes (sessions created since are lost) or keep the newer release; see
  [debugging session runtime](runbooks/debug-session-runtime.md) and
  [update after release](runbooks/update-after-release.md).

### 2026-10-21, clients recover from a timed-out request, #1371

- A TypeScript SDK `Client` is no longer unusable for good after one request
  timeout. The failed call still rejects (`requestTimeout`, and never resent,
  reads included), and the next call opens a fresh control connection, learns
  the daemon's protocol version again and sends only its own request; a late
  reply of the old connection is never delivered, concurrent callers share one
  reconnect, and the version probe of a fresh connection has its own
  `requestTimeoutMs`. The Rust `Client` does the same. Closed clients, consumed
  subscriptions and incompatible protocol versions stay refused.

### 2026-10-21, daemon unit environment, #1383

On Linux the daemon job is judged with what its unit's drop-ins give it, also when `service.toml` records a `PATH`: a drop-in `Environment=PATH=` replaces the recorded one (with a warning), a drop-in `Environment=` replaces the user manager's value of an allowlisted store variable (#1384), and a drop-in or `EnvironmentFile=` that sets, resets or removes a bootstrap key (`HOME`, `XDG_*`) is refused with `service_manager_environment_unavailable` (#1394). An `EnvironmentFile=` that assigns a judged variable is refused ("move it to a drop-in `Environment=` line"). An unreachable user manager now refuses a recorded `PATH` as it refuses an unrecorded one, so `service_manager_variables_unread` is macOS only. A run of backslashes at the end of a drop-in line continues it only when its length is odd, as systemd reads it, so such lines are no longer refused (#1434). On macOS a job that is not loaded and has no journaled default uses the persisted launchd configuration only when `user.plist` is older than the boot; a forward gate refuses otherwise and a rollback continues with a warning (#1093). See the [upgrade runbook](runbooks/update-after-release.md#the-journal-of-an-interrupted-upgrade) and `docs/public-api.md`.

### 2026-10-21, tolerant service.toml, #1401

`service.toml` accepts keys and tables this version does not know instead of
failing the load, so an additive setting no longer forces a schema bump and a
daemon older than the file still starts. The daemon logs one
`service_config.unknown_key` warning per key (path, line and file, never the
value); `pohunek service status`, `service check`, `service upgrade` and the new
`service_config_unknown_keys` doctor check report them with a "did you mean"
hint. The installer keeps them when it rewrites the file. Unknown keys in
`[namespace]` and `[environment]` stay hard errors, `schema_version` stays 6,
and the schema 2 to 5 upgrade sources stay strict.
An interrupted schema 2 to 5 migration resumes when the rewritten target differs from the expected one only in its header comment; a different body is still refused with `service_config_backup_invalid`.

A rewrite renders the kept unknown keys from the parsed items in their original order and checks that the result parses again; a file whose unknown part cannot be written back is refused at load with a fixed message. `service upgrade` refuses a rendering above the 64 KiB load bound before it starts a transaction, and a rollback leaves a file that never left the previous version untouched.

### 2026-10-21, unordered selected versions are kept for every runtime, #1425

- `pohunek service upgrade` and `service check` keep the selected official
  version of `claude`, `codex` and `hermes` when it cannot be ordered against the
  release's (for example `2.0` against `1.0.3`), as they do for Pi. The plan
  reports the gap `plugin_update_version_unordered` and the retained package
  with the version the release offers. A selected version that is newer and
  ordered keeps its behaviour: for a reserved runtime the release's package
  replaces it and the plan warns.
- A host profile pinned to a digest other than a kept selection stays as it is
  and is reported `kept` with the new reason `pinned_differs_from_kept_selection`.
- A disabled unordered selection, or an enabled one whose package does not
  load, is left untouched (gap `official_package_not_serving`, with the repair
  step for the second), never replaced or enabled. `pohunek setup`
  prints the retained-package line as `service check` does.
- The profile scan behind the upgrade plan is sorted by name, independent of the
  order the filesystem returns the agents directory in (#1413).
- Docs: `install.md`, `public-api.md` and the update runbook.

### 2026-10-21, disabled packages are never re-enabled by an upgrade, #1427

- Before: `pohunek service upgrade` and `service check` installed, selected and
  enabled the release's package for `claude`, `codex` and `hermes` when the
  selected official version had been disabled with `plugin disable` and was older
  or newer than the release's (a newer one was downgraded), or was the release's
  own package. They also enabled and selected the release's own package when it
  was recorded and disabled (`plugin install --no-enable`, `plugin disable`) while
  another enabled version was selected (#1432).
- After: a selected package you disabled, or the release's own package
  recorded as disabled, is left as set, whatever its version, for every
  runtime. When an enabled version still serves the runtime, it keeps serving
  (package entry and integrations stay, nothing is downgraded) and the gap says
  so. The plan reports the gap `official_package_not_serving` with
  `pohunek plugin enable <package> --digest <digest>`, lists no package, no
  integration and no profile change for the runtime, and the next upgrade
  proceeds as for any enabled package once you enable it. For an official Pi
  package the hint is the same instead of `plugin update`, which refuses a newer
  selection as a downgrade. The operator is the one who leaves a package
  selected and disabled: an install records the enabled flag and the selection
  in one registry commit (the one other writer, the loader-rejection disable of
  a fresh install, is reported by the state of its root like any disabled
  package). A disabled package whose root is missing is hinted with
  `plugin install` of its archive before the enable; one whose root is altered
  is refused with `plugin uninstall --remove-modified`.
- `pohunek setup` (the detecting plan) no longer reports
  `official_package_not_serving` for a runtime it drops: one nothing uses, that
  no profile has as its base, and whose program is off the search path,
  whatever the state of its package (an unselected Pi package's `plugin update`
  gap included).
- A host profile pinned elsewhere beside a kept unordered selection is reported
  with the precise reason (`pinned_version_unknown`, `pinned_to_non_official_package`,
  `pinned_to_other_package`); `pinned_differs_from_kept_selection` remains for an
  official version of the same package (#1431).
- Docs: `install.md`, `cli.md`, `public-api.md`, the update runbook and the Pi
  package guide.

### 2026-10-21, disabled release package case table, #1443

- Docs: the prose sentence that said when the altered root of a disabled release
  package is refused is replaced by one case table in `public-api.md` ("Disabled
  release package: case table"), derived from the upgrade plan's selection logic.
  Each row is a state of the selected version (enabled and loading, enabled and
  unloadable, unordered, disabled, none) crossed with the state of the release
  package's root and with the class of runtime (`claude`/`codex`/`hermes`, Pi) and
  `--detect`. `install.md` and the update runbook point to it. No behavior changed.
- Scenarios assert every row for a reserved runtime and for Pi, and the refusal of
  a disabled release package that a third-party package shadows beside an
  unloadable Pi selection.

### 2026-10-20, session rm hook warnings, #747

`session.remove` returns an optional `warnings` list. A failing or timed-out
worktree `pre-remove` or `post-remove` hook no longer vanishes with the removed
session record: `pohunek session rm` prints it as `warning [hook]: ...` and
`--json` carries it in `warnings`. The removal itself is unchanged and is never
blocked by a hook. The hooks guide in [worktrees](concepts/worktrees.md)
documents the `post-create` / `pre-remove` pair and that both must be
idempotent. See `docs/public-api.md`.

### 2026-10-20, daemon-emitted turn_completed, #955

- The projector reports a `turn_completed` when a session's activity goes
  `working` to `idle`, held for `attention_debounce_secs`, so runtimes without
  managed hooks report finished turns and complete `session.wait_turn` on
  `turn_completed`. A hook report and the projector's report of one turn are one
  event; a turn that ends `blocked` reports nothing.
- `NotificationRecord` gains the optional, daemon-set fields `turn_started_at`,
  `turn_duration_ms` and `session_metadata`. They are additive: an older client
  ignores them, and a producer cannot send them.
- The kind stays disabled for the inbox by default; see
  [sessions](concepts/sessions.md).
- Each turn has a daemon-side identity and owner; the projector reports a turn
  from an internal edge, and a turn whose agent or runtime leaves while it
  works is never reported. `session.wait_turn` is at-least-once for turns the daemon did not
  observe.
- A `working` inferred from terminal output opens a turn only while the
  session's runtime holds input evidence (delivered input, never an agent
  report). The turn takes the evidence and gives it back when abandoned, with
  its start; a new runtime generation or the end of the session discards it.
  The repeat window of an unstamped hook report is anchored at the inbox commit
  of the newest turn.

### 2026-10-20, TypeScript SDK host resolution, #961

The daemon answers `host.resolve`, which maps a host route to this machine or to
one pinned overlay peer with the selector rules of the CLI and the Rust client;
it is served on the local Unix socket only. The TypeScript SDK exposes
`resolveHost` and `connectHost`, and `attachRaw` reaches remote hosts through
them.

### 2026-10-20, daemon job PATH overrides, #1091 #1092

On Linux (`ExecSearchPath=` included) the PATH of a daemon job that records none is the systemd user manager's,
replaced by an `ExecSearchPath=` or an `Environment=PATH=` of a drop-in of the daemon unit (the install replaces the unit file itself, so a `PATH` set only there does not count). Drop-ins of a unit with no file (before the first install, or after a rollback or migration removed it) are read from disk the way systemd reads them: file-name order across directories, a higher-priority directory first for a shared name, a `/dev/null` link disabling its name, hidden and backup files skipped. An
`EnvironmentFile=` that sets `PATH`, `PassEnvironment=PATH`, `UnsetEnvironment=PATH`,
a masked or broken unit and a drop-in line of a unit with no file that the CLI cannot read are refused with
`service_manager_environment_unavailable` and a message naming the file or directive
to change. On macOS the upgrade journal records the boot identity next to the launchd
default (`launchd_boot_identity`, the boot session UUID); after a reboot the persisted configuration is used only when `user.plist` was last modified before the current boot,
and a journal without the marker also needs the persisted value to equal the journaled default.
See the [upgrade runbook](runbooks/update-after-release.md) and `docs/public-api.md`.

### 2026-10-20, session annotation with a transcript path, #1101

- The session annotation a forwarded claim carries (`reported_session`) gains the
  optional `transcript_path`, which rides beside an id annotation and is omitted
  when unset. The worker bounds and journals it with the annotation, and the
  daemon's projection of a forwarded claim sets both `active_agent_session_id`
  and `active_agent_session_path` from it, so a report that names a provider
  session id and its transcript keeps both public fields. A path annotation
  carries no second path. The journal schema stays 4 and an older reader or
  writer ignores or omits the field.

### 2026-10-20, host pin and local host record, #1111

A remote `--host` is resolved once per operation that opens several connections
(`attach` with its re-attach, status line and menu actions, `session output`,
`session wait`, `assistant`) and pinned to the peer identity it selected; a peer
with no peer id and no FQDN fails with `host_identity_unpinnable`. `host list
--json` and `host discover --json` list this machine as a record with `local:
true`, and `pohunek_client::Client::connect` maps this machine's own overlay
name to the local daemon. See [remote hosts](guides/remote-hosts.md).

### 2026-10-20, installed version directories verified before they run, #1141

`pohunek service upgrade`, `service install`, a rollback, `service check` and
`pohunek setup` on an installed host verify an installed version directory used as a
source (`--from`, or the directory holding the CLI) or as a rollback or setup
target, with its three binaries, catalog trust anchor and `runtime/` tree,
before anything from it runs or is copied: owned by you, correct modes, no
symbolic links, single-linked and present. A version directory that stopped
being exactly what publishing creates, for example one made group-writable
afterwards, fails with `service_version_untrusted` naming the offending entry
before the daemon, its preflight or the runtime step runs.

### 2026-10-20, ambiguous host message, #1164

`overlay_host_ambiguous` now lists the hosts a selector matched, for example
`host 'build' matches 2 hosts on overlay netbird: this machine (build.a.test),
peer build.b.test`, instead of the overlay list in debug formatting. The
`recover` text names the selector of each host: `<overlay>:<selector>` for a peer, `local` for this machine.
The error code is unchanged. See [sessions](concepts/sessions.md).

### 2026-10-20, session new stdin confirmation, #1168

`pohunek session new --input-stdin` on a remote `--host` without `--yes` now
fails with `confirmation_required` before it reads stdin or contacts the
daemon. Stdin already holds the input, so the confirmation prompt used to read
EOF and report `confirmation_declined`. The rule matches
`pohunek assistant --request-stdin`. See [sessions](concepts/sessions.md).

### 2026-10-20, release runs the docs check on the folded tree, #1191

`scripts/release` runs `cargo xtask docs check`, which includes the
knowledge-log check, on the folded and bumped tree before it commits or pushes
the release commit. A failure stops the release, restores the tree and leaves
nothing pushed. `scripts/release --dry-run` folds and bumps a temporary export
of `HEAD` and runs the same check, so a fold that removes a path a page cites,
such as `docs/knowledge/log.d`, shows up before the release.

### 2026-10-20, update-after-release runbook describes the hook reinstall, #1197

The "Managed hook assets after an upgrade" section of the
[update after release](runbooks/update-after-release.md) runbook describes what
`pohunek service upgrade` does: it reinstalls the integration hooks of every
listed config home once the new daemon is ready, reports each home as
`installed`, `failed` or `gap`, and never rolls the upgrade back for a failure.
The installer wrapper and daemon start do not rewrite hooks, so
`pohunek integration doctor` (with `--profile` or `--all-profiles`) remains the
check for homes reported as a gap, homes without hooks before the upgrade, and
installs that bypassed `service upgrade`.

### 2026-10-20, newer-version adoption trust and single resolution, #1203, #1204

A release package whose digest the registry records under another trust source
(for example `explicit_digest`) is no longer treated as the official newer pin
or adopter: the upgrade preflight now agrees with resume, which refuses such a
profile with `agent_profile_changed`. Resume and fork resolve the recovery
definition once and build the profile check on it, so a profile repinned
while an operation runs cannot record a revision that describes another
package version than the one launched. See
[update after release](runbooks/update-after-release.md).

### 2026-10-20, CLI reference checked against the command tree, #1290

`cargo xtask docs check` holds the command examples of `README.md`,
`AGENTS.md`, `docs/` and `.agents/` to the clap tree (`doc-commands`), requires
`docs/cli.md` to show every leaf command (`cli-reference-coverage`), and
compares its list of commands without `--json` with the tree
(`json-exceptions`). `docs/cli.md` documents the `relay`, `migration`,
`subscribe`, `session read|resize|metadata|runtime-inventory|policy|retention`
and `assistant project|update` commands, and the Hermes install command is
`pohunek integration install --agent hermes` in
[setup](guides/setup.md) and the CLI guide.

### 2026-10-20, hand-maintained user doc facts checked, #1294

`cargo xtask docs check` compares the crate table of `docs/development.md` with
the workspace members (`crate-table`), the package list and any stated package
count of `README.md`, `docs/install.md` and `docs/features.md` with
`runtime-packages/` (`package-lists`), and requires every `docs/*.md` page and
knowledge page to be reachable from `docs/README.md` or
[the index](index.md) (`doc-index`). The Apple Silicon daemon archive carries
the runtime catalog and the four official packages, as the Linux daemon
archives do.

### 2026-10-20, a lost runtime with an observed end is a failed session, #1330

- A session whose runtime was lost with an end the daemon observed (the worker's
  job ended and was retired, a host restart, or an answering worker whose child process is gone)
  is `failed` with no activity and still reports `runtime.state=lost` with its
  `loss_reason`. `session wait-turn` ends with `exited`, `session stop` returns
  `stopped: false`, and `session resume` still recovers it. A loss without that
  proof keeps the session state and clears only the activity. Operations that
  need a running session still answer `session_runtime_lost`. No protocol,
  store or worker-protocol version changes; see
  [debugging session runtime](runbooks/debug-session-runtime.md).

### 2026-10-20, idle session load, #1365 #1366

The daemon publishes `agent_state` only when a session's activity or its source
changes, so an idle session no longer produces an event and a revision every
800 ms; a session with a pending `session.input` wait still gets
its unchanged activity restated as newer evidence. Input and session waiters
ignore events that name another session before they lock the registry, and the
detector skips the manifest evaluation on a tick over unchanged terminal
context. Procwatch scans each session's process tree on a blocking thread and
waits up to `procwatch_idle_poll_max` (5 s) between scans of a quiet session
whose tree has not changed.

### 2026-10-20, fork, stop and remove response budgets, #1381

- `session.fork`, `session.stop`, `session.remove` and
  `session.remove_accepting_unconfirmed` no longer run under the clients' 5 s
  default response timeout. The Rust client, the CLI (including the attach
  menu) and the TypeScript SDK wait on a dedicated connection for 30 minutes
  (fork), 90 minutes (stop) and 110 minutes (remove: the stop plus the worktree
  hooks at their 5 minute timeout). An elapsed deadline is the transport error
  `session_fork_outcome_unknown`, `session_stop_outcome_unknown` or
  `session_remove_outcome_unknown` (a retried fork creates a second child; a
  repeated stop is harmless). The CLI prints a waiting notice on stderr after
  5 s, never with `--json`. An explicit request timeout still overrides the
  budgets. The TypeScript SDK also gives `session.resume` its budget and the
  `sessionResume/Fork/Stop/RemoveOutcomeUnknown` error kinds.
- The daemon bounds its wait for a worker's stop answer (four stop graces, the
  kill reap deadline, the worker's terminal-commit wait and a margin); a worker
  that stays silent ends the stop or removal with `worker_operation_failed`.

### 2026-10-19, durable knowledge materialization, #287

Knowledge bundle materialization synchronizes the extracted files and directories
before publication and the cache directory after the atomic rename. Failed
synchronization is reported and retryable. Incomplete versions are moved aside
within the private cache and rebuilt, while cache cleanup preserves active
extractions and collects abandoned temporary directories. Legacy temporary
directories use a conservative age bound under the shared materialization lock.
See [the assistant architecture](concepts/architecture.md).

### 2026-10-19, observation stream cancellation, #303

Documented why a cancelled worker observation frame read cannot desynchronize
its one-shot stream: competing wakes finish the stream instead of resuming a
partial frame. Runtime behavior is unchanged.

### 2026-10-19, Purge session-derived artifact copies, #548

- Service uninstall with `--purge` also removes recognized crashed metadata-store
  write copies and imported legacy-manifest archives. Writers and purge share
  the artifact-name grammar. Recognized temp/archive symlinks are unlinked
  without following their targets; unrelated data entries and pending manifests
  remain and are reported as byte-escaped display strings in `kept_purge_entries`,
  including Unix filenames that are not valid UTF-8.

### 2026-10-19, durable public agent reports, #1101

- A bound `session.report_agent` or `session.release_agent` (it carries `pid` and
  `monotonic_sequence`) for a live session whose worker negotiated protocol 8 is
  forwarded into the worker, which validates the subject, journals the claim and
  acknowledges after the journal write. The daemon then commits the claim through
  the projection of the worker's snapshot, so the identity, its detector
  configuration and the record survive a restart without any other record write.
  The managed Claude and Codex hooks send the bound fields on their daemon-socket
  fallback, so their fallback reports become durable too.
- `recorded: false` now also answers a report the worker refused. A report that is
  unbound, that meets a protocol 7 worker, or whose forward failed keeps today's
  memory-only behavior and answers `recorded: true` when the daemon accepts it; a
  failed forward logs `session.active_identity.forward_failed` at WARN, and each
  memory-only cause logs `session.active_identity.not_durable` once per session.
  An accepted forward whose snapshot was not read or applied in time logs
  `session.active_identity.commit_deferred` at WARN; the next sync commits it.
- A per-session commit guard and a fence on the worker's identity revision order a
  worker snapshot against a forwarded commit: a snapshot read before the commit can
  no longer replace the forwarded identity or its release. Sessions of workers
  that predate protocol 8 keep the old, unordered behavior until they end.
- A forwarded report keeps both public session fields: a report that names a
  session id and a transcript path journals both, and the activity it carries is
  applied once the worker has acknowledged the claim, and only while that claim is
  still the session's. A claim is identified by provider, pid, process start
  identity and sequence; the worker's journal is the truth for a journaled claim.
- A release that cannot be forwarded never ends a claim the worker journaled
  (`released: false`, WARN `session.active_identity.forward_failed`): the journal
  and the exit watch of the reporting process end it. A memory report replaces a
  journaled claim only from the same process (pid and start identity) with a newer
  public sequence. A release of a process that already exited is forwarded with
  the start identity its hook claimed.
- A report that names its pid but not its start identity contends with a
  journaled claim under the start identity the host reports for the pid, so a
  reporter that predates the bound fields keeps reporting. The Hermes reporter
  now sends `pid_start_identity` and `monotonic_sequence` with its activity
  reports and its release fallback. The public order of a forwarded report whose
  identity commit was deferred is kept until the sync that adopts the claim, and a
  snapshot that re-projects an unchanged claim updates the agent label the report
  carries.
- A release a worker snapshot carries for another provider or process ends nothing
  the daemon holds: a memory claim, its activity, a memory release and an observed
  claim stay. A forwardable report or release is ordered against a memory claim or a
  memory release of the same source before it is forwarded, so a delayed older one
  cannot reach the worker's journal and win. procwatch tells two journaled claims of
  one process apart by their claim key, and a forwarded report records its public
  order on the active claim and on the last report alike. A worker without identity
  revisions (protocol 7) cannot be forwarded to: its journaled claim is not held by
  the journal, and a newer public report of the same process stays the active claim
  across syncs. A replacing claim that inherits the replaced claim's reported
  activity is tracked in #1377.
- Every claim-changing public operation is checked, forwarded and committed under
  the per-session identity-commit guard, so an operation made while another one is
  in flight is ordered against the result instead of against a stale claim. The
  public order of a claim (source, label, sequence) is recorded when the claim is
  adopted, also for the release tombstone, and a claim waiting for its commit is
  held for the memory-report and release rules. The worker call of a forward and
  the snapshot read of its commit are bounded by `worker_connect_ms`; a worker
  that does not answer leaves the report memory-only. A protocol 7 snapshot of
  another process generation behind the same pid replaces a memory report.
- A memory report or release recorded while a forwarded operation waits for its
  commit is ordered after that operation: it carries the newest accepted worker
  revision as its floor, so the adoption of the operation and later projections
  of the same identity do not replace or clear it. A waiting release holds the
  journal empty for the admission of reports, and a memory claim above a waiting
  report can be released. A request that timed out before it was written leaves nothing pending. An operation whose answer timed out or was lost after the request was sent stays pending with
  an unknown revision until a newer revision is committed, and a memory claim
  recorded after it holds against the snapshot that carries it. Pending
  operations and memory claims are in memory only.

### 2026-10-19, bound agent reports on the public socket, #1101

- `session.report_agent` accepts the optional `pid_start_identity` and
  `monotonic_sequence`, and `session.release_agent` the optional `pid`,
  `pid_start_identity` and `monotonic_sequence`. Both identities are decimal
  strings; the sequence is on the session host's `CLOCK_MONOTONIC` clock and is
  separate from the wall-clock `seq`. The change is additive: a client that
  sends none of them is served as before.
- The daemon checks a claimed `pid_start_identity` against the process the host
  reads for the `pid`. A report that names an identity without a `pid`, a
  process that no longer runs, or a process that started differently answers
  `recorded: false` and changes nothing. A confirmed identity binds the active
  claim to that process directly. A release whose process already exited is not
  checked and still applies; one whose identity the host contradicts answers
  `released: false`.
- The managed Claude and Codex state hooks send the new fields on their
  daemon-socket fallback. The daemon forwards a report that carries them into the
  worker (see the entry on durable public agent reports).

### 2026-10-19, worker-side forwarded active identity, #1101

- Worker protocol 8 adds `RecordActiveIdentity` and `ReleaseActiveIdentity`: the
  controller forwards a public agent report or release into the worker, which
  validates the subject like a hook claim (hook schema, claim expiry, PTY-tree
  membership and start identity of the process, ordering against every earlier
  claim of that process), journals it and acknowledges after the journal write.
  A refusal is an answer, not an error; a journal write failure is a
  non-retryable runtime fault. The daemon sends them for a bound public agent
  report or release (see the entry on durable public agent reports).
- The journal gains the optional claim fields `agent`, `origin` and
  `reported_session` and the optional `active_identity_revision`, which counts
  every change of the active identity or its release, hook or forwarded. The
  journal schema stays 4. A forwarded claim keeps no native reference, so an
  older reader sees a provider-only active claim. A connection that negotiated
  protocol 7 gets a snapshot without the new fields.
- The daemon's projection of a worker's active identity gives a forwarded claim
  the profile label it was reported under when the label resolves to a profile
  of the claim's provider, and otherwise keeps the provider and logs
  `session.active_identity.label_unresolved`. The claim's session annotation
  becomes the active agent's session id or path and never a native reference.
- A forwarded release that names the exact pid and start identity of the
  journaled owner is accepted although that process has exited; any other
  subject must still be a live member of the PTY tree.

### 2026-10-19, worker protocol window 7..=8, #1101

- The private worker protocol window changes: `PREVIOUS_VERSION` is now 7 (was 6)
  and `CURRENT_VERSION` is now 8 (was 7). Protocol 8 adds no wire change yet; it opens the
  window for the forwarded active identity of #1101. A worker that negotiated
  protocol 6 (started by a 0.34.x daemon and still running) is outside the
  window: the daemon does not adopt it, and the upgrade preflight reports its
  session as `would_not_be_adopted` with `worker_protocol_incompatible`, so the
  upgrade refuses without `--accept-runtime-loss`.
- Protocol 7 is the floor, so `Initialize` always carries the base environment
  and the input stall bound, a stalled write is always `session_input_stalled`
  and a missing launch directory is always `session_cwd_missing`. The
  inherit-the-worker-environment launch mode of protocol 5 is gone.

### 2026-10-19, descendant agent claims, #1107

Procwatch keeps a hook-reported agent PID and active native reference when the
reporter is not an observed agent itself, such as the Codex binary below its
`node` wrapper, or is an observed agent below the agent the foreground selects
or below an agent launch root. A scan that proves the reporter (it runs, keeps
the claim's start identity, is not owned by another session, and descends from
an observed same-runtime agent or an agent launch root without another runtime
in between) binds the claim to that process generation. A bound claim ends only
with the exit of that generation: failed collections, failed probes, a reporter
missing from a scan and the exit of other agents leave it in place, and a hook
refresh keeps the binding. A claim whose probe is inconclusive stays up to the
claim TTL. A scan that began before a claim was admitted neither binds nor refutes it;
the rescan the admission requests decides, and a claim projected from the
worker's journal requests that rescan.
See [session identity](concepts/sessions.md).

### 2026-10-19, durable acceptance of upgrade risk, #1221

`pohunek service upgrade --accept-runtime-loss` now records what it accepted.
The new daemon's preflight binds each at-risk verdict of a loaded record to an
`acceptance_scope` (`v1:` and a digest of the session, generation, worker
instance, launch pin, native reference and capabilities), and the completed
upgrade writes the scoped verdicts of its final gate to
`<state>/pohunek/service-accepted-risks.json`. At the next upgrade the identical
session, list, verdict, code and scope is reported as previously accepted and no
longer blocks; a new session, a changed scope or a verdict without a scope still
needs the flag. Accepting never changes a session or retires its recovery.
`service check` reads the file and writes nothing; a ledger for another version,
namespace, store, scheme or schema is ignored with a warning, and an unsafe or
corrupt one fails with `service_accepted_risks_invalid`. The install transaction
record is schema 5 and schema 4 records still load. See
[the update runbook](runbooks/update-after-release.md#upgrade-preflight) and
`docs/public-api.md`.

### 2026-10-19, Codex visible startup dialogs, #1267

- Codex package 1.2.1 adds precise visible login-selection, API-key-entry and
  incompatible-background-settings blockers, and extends folder trust to the
  captured 20-column wrapping. Full headings and choices/entry hints are
  required; quoted transcript and partial-dialog cases do not match.
- Real daemon API scenarios install the official package and replay captured
  Codex 0.160.0 bytes through a real PTY at 80/160 columns and 20/30 for folder
  trust. Held dialogs outrank stale idle titles, refuse and roll back without
  task bytes; explicit dismissal plus fresh idle evidence delivers once.
- Descriptor schema, readiness enum and `manifest_idle` semantics stay
  unchanged. Positive initialized-screen readiness remains the unscheduled
  proposal [#1298](https://github.com/zajca/pohunek/issues/1298).
- This changes the `pohunek.runtime.codex` package digest; after release, host
  profiles pinned to its old digest are repinned during upgrade. See the
  [Codex package guide](guides/codex-package.md).

### 2026-10-19, Hook trace acknowledgement fixture, #1273

- The hook trace success scenario checks explicit Unix-socket acknowledgements
  without depending on worker journal fsync latency; real-worker replay
  scenarios continue to check admission and persisted subagent state.
- The runtime debugging guide clarifies that a hook timeout means no answer
  arrived within the deadline, not that the worker rejected the claim.

### 2026-10-19, controller lease cleanup, #1282

Worker control-connection cleanup releases only the exact owner and lease ID
still held by that connection. A released controller finishing its response
cannot revoke a replacement controller from the same daemon process, and stale
cleanup no longer advances the data-stream lease epoch.

### 2026-10-19, unlimited descriptor limits, #1285

Worker launch accepts an unlimited soft descriptor limit when the platform
provides a finite descriptor maximum. The pre-exec isolation sweep still covers
that maximum and any already-open descriptor above it, and fails closed when
no finite bound can be obtained.

### 2026-10-19, failed-exec terminal recovery evidence, #1289

A failed `pohunek service lock` exec retains the original spawn error and the
`service_io_failed` error code, with the terminal owner PGID, initial ownership,
foreground PGIDs before/after recovery, and the result or numeric errno of
recovery operations. A skipped operation is identified rather than presented
as success. The existing ownership checks, single handback attempt, and command
exit behavior are unchanged; this records evidence for the intermittent macOS
recovery failure rather than claiming it fixed. See `docs/cli.md`.

### 2026-10-18, subprocess worker descriptor isolation, #302

The development/test subprocess worker launcher preserves only its explicit
standard streams across exec. Inheritable harness descriptors are marked
close-on-exec before the real worker starts, using Linux close_range with a
bounded fallback on older kernels and macOS. The parent captures both the
soft descriptor limit and existing descriptors above a lowered limit. The real-daemon
startup scenario checks an inheritable sentinel is present in the daemon but
absent from its live worker, while retaining session removal and worker cleanup.

### 2026-10-18, bounded git output drain, #556

Git commands used by worktree binding and session diff drain inherited output
pipes for at most 250 ms after git exits, retaining at most 8 MiB per stream.
Worktree admin commands release the repository lock as soon as git exits and
may use its exit status with partial diagnostics, logging one warning when
capture is incomplete. Commands that parse or return git output fail explicitly
on an expired drain deadline or capture overflow; `session.diff` returns
`session_diff_failed`. No reader threads survive the call and no process group
is signalled after its leader is reaped. See `docs/public-api.md`.

Incomplete diagnostics redact credential-bearing URLs before escaping capture,
including a trailing authority cut before its `@`. Successful fetches use their
exit status despite incomplete diagnostics, so the fetched tip stays pinned
until binding completes and the owned temporary fetch ref is then removed.

### 2026-10-18, strict manifest-idle input readiness for Codex, #1114

- The `[input] ready` descriptor key accepts `manifest_idle` next to
  `screen_idle`: the session's initial input is written only when the
  detection manifest's current winning evidence is idle from a screen region
  or the terminal title. OSC progress, debounced activity, process bytes,
  hooks, a bracketed-paste enable and the elapsed grace never release a
  `manifest_idle` prompt; the wait runs the full configured grace and its
  timeout still fails `session.new` with `session_input_not_ready` and rolls
  the session back.
- The Codex package (now 1.2.0) declares `ready = "manifest_idle"`, with a
  `startup_update_prompt` blocker rule in
  [the Codex guide](guides/codex-package.md): Codex enables bracketed paste
  long before its composer reads input, and its startup update popup
  (`Update available` with `1. Update now` / `2. Skip` / `3. Skip until next
  version`) would have taken a prompt released by the paste signal or a stale
  title. The rule matches the measured popup at 80, 100 and 160 columns
  (repository captures under `compat/codex/screens/update-popup/`)
  and outranks the title's idle rule.
- Old descriptors stay compatible: `bracketed_paste` (the default) and
  `screen_idle` behave exactly as before, and a host profile over a
  `manifest_idle` base whose override manifest has no idle rule on a screen or
  title region keeps the strict readiness instead of downgrading to
  `bracketed_paste`, so the input is refused rather than released by a signal
  the runtime did not declare.
- A `manifest_idle` wait stays latched closed once a visible blocker is
  sighted: only idle evidence that arrives after that sighting releases the
  prompt. OSC title arrivals are ordered against screen updates inside each
  PTY chunk, so a title received before a clear cannot be mistaken for a
  later ready signal. The sighting happens while the output chunk is still
  being consumed: the screen context is observed before completed VT controls
  or potential character wrapping can erase a blocker, and again after the
  final byte. A complete popup drawn and cleared inside one chunk is therefore
  recorded before its clear. Sighting the blocker again (a partial repaint
  that keeps it on screen, or a full-context observation before new bytes after a
  reconfigure or resize) raises the barrier anew, so a fresh title received
  while the blocker holds cannot arm future readiness. A repeated reception
  of the same idle title counts as a fresh arrival for readiness only; the
  activity classification keeps its title-change semantics, and an eligible
  fresh screen idle rule releases the same way.
- Screen freshness includes identical character redraws, observed with the
  same `vte` state machine as the terminal grid. A clear and identical composer
  repaint count as fresh screen evidence whether received together or split
  into PTY chunks. Control-only output, incomplete UTF-8 and characters ignored
  by `vt100` cannot refresh stale screen evidence. Zero-width callbacks do not
  count as redraws; actual combining changes still count through the text diff.
  The blocker barrier still
  rejects screen output received while a title blocker holds. Screen text
  changes and character redraws affect strict input freshness; the debounced
  activity classifier retains its existing final-text-change semantics.
- This changes the `pohunek.runtime.codex` package digest; after release,
  service upgrade repins host profiles from the old digest to the released
  package digest.
- Ordered screen observation runs only while initial input is pending. Sessions
  without initial input and adopted sessions never enable it; readiness success,
  timeout, shutdown or cancellation ends it before delivery or rollback, and
  reconfiguration cannot re-arm it. Formatting-only chunks do not trigger
  per-control screen scraping, and SGR between printable fragments does not
  split observations.
  Pending text still gets observed before cursor movement, erasure or scrolling
  can hide a popup within one chunk; relying only on the final frame would miss
  the coalesced popup regression.

### 2026-10-18, terminal notification compaction, #1138

Deleted daemon-projected `error` and `session_finished` notifications stay deleted
after compaction and daemon restart. Compaction preserves at most one invisible
deleted snapshot per terminal kind for each durable session's current runtime
generation, including the timestamp needed for older epoch-keyed records. A later
eligible compaction drops evidence when its session is removed or advances
generation. While session metadata is unreadable or contains rejected or torn
records, compaction keeps every terminal tombstone and warns once, but still
compacts action history and unrelated deleted records. Complete metadata restores
the per-generation bound. Public protocol and persisted record shapes are unchanged.

### 2026-10-18, Linux empty-environ exec window never reads as unmarked, #1176

- The Linux process reader no longer decides a zero-byte
  `/proc/<pid>/environ` read on its own. The kernel returns end-of-file both
  for a task without a memory map and while a freshly exec'd image has not
  published its environment region yet, so an agent seen inside that exec
  window previously read as a process with no ownership markers, and the
  runtime sweep treated a live worker child as foreign. A lost runtime's
  cleanup could therefore be confirmed while the child survived.
- An empty environ read is now decided by the `/proc/<pid>/stat`
  environment-region bounds (fields 50 and 51, `env_start`/`env_end`): an
  ended or vanished task reads as unmarked as before. Kernel threads are
  positively identified by `PF_KTHREAD` in stat field 9 and remain unmarked,
  so a newer kernel thread cannot block cleanup when running as UID 0. A published zero-length
  region on a live task is a genuinely empty environment and reads as
  unmarked, and every other live task — an unpublished region, a reversed or
  half-published one, or a published nonempty region that contradicts the
  empty read — is `Unobservable`, never unmarked. A contradictory pair is
  reread a bounded number of times, which usually recovers the markers;
  exhaustion stays unobservable. The runtime sweep classifies such a process
  as unreadable, so cleanup stays unconfirmed until the markers say
  otherwise.
- Regression scenarios in `pohunek-platform` drive the production reader and
  the actual sweep selection together against controlled procfs observations
  (unpublished, contradictory, recovered, genuinely empty, ended and
  vanished), so a future change cannot reintroduce the window.

### 2026-10-18, wrapper version-probe guidance, #1196

Launch refusals and doctor now explain that a wrapper program must answer its
runtime package's version-probe arguments without the profile's fixed arguments.
Unparseable output, failed probes and releases outside the supported range keep
their distinct diagnostics; raw probe output is never included. Probe execution,
isolation, limits and executable resolution are unchanged. The
[profile guide](concepts/agent-profiles.md#wrapper-programs-and-version-probes)
shows conforming direnv-style and Python bridge wrappers for new launches and
resumes.

### 2026-10-18, upgrade preflight session risk, #1198

Upgrade and rollback refusals count live and stopped at-risk sessions separately
and label each listed session. The upgrade and check help describe both groups.
An owner-requested stop or removal is not itself an adoption loss, whether the
runtime is alive or dead (#1221 D1+D2); retained native recovery of a stop is
still judged, and process identity and foreign-runtime protections remain
conservative. See [the upgrade preflight runbook](runbooks/update-after-release.md#upgrade-preflight).

### 2026-10-18, a response budget for plugin install and update, #1205

- `pohunek plugin install` and `pohunek plugin update` now give one daemon
  response up to 30 s (named `INSTALL_RESPONSE_TIMEOUT` in the plugin command
  module) instead of the SDK's 5 s default: validating and unpacking a whole
  package archive can exceed 5 s on a slow host, which failed the command with
  `request_timeout` while the daemon went on installing. `plugin link`,
  `list`, `inspect` and every other command keep the default, there is no
  retry, and the SDK default is unchanged. The budget is the CLI's tolerance
  for a slower install, not a daemon install deadline; a timed-out command may
  still have installed server-side, so reconcile with `pohunek plugin list`.
- [Runtime packages](guides/runtime-packages.md) documents the budget, and the
  release consumer suite gains a regression guard that drives the real CLI and
  daemon through a transparent Unix-socket relay holding the daemon's real
  `package.install` responses for 6 s: install and update succeed past the
  former 5 s budget, and without the budget the delayed preview response
  times out.

### 2026-10-18, parallel macOS archive smoke phases, #1259

The macOS synthetic-archive scenarios run in a separate job from the real
archive smoke. CI starts the scenarios alongside the rehearsal build, before
bundle assembly. The evidence verdict requires their result and the real
archive smoke; nightly evidence lists both jobs. Isolation remains mandatory.
A rehearsal now starts four macOS jobs instead of three. Rows retain their
producer barrier because their inputs cross the reusable build workflow boundary.

### 2026-10-17, release build runs one job per target, #1208

- `release-build.yml` builds the Linux archives in one job per target,
  `Build x86_64-unknown-linux-gnu (cli daemon relay)` and
  `Build x86_64-unknown-linux-musl (cli daemon)`, instead of one job per
  component. Each component keeps its own `cargo build` invocation and is
  staged and archived before the next one builds, so the components share the
  compiled dependencies without changing each other's binaries. The artifact
  names `build-<component>-<target>` are unchanged, and the release path
  (`release.yml`) uses the same jobs.
- The runtime package job also packs the TypeScript SDK tarballs, after it has
  uploaded the package archives and their evidence. The artifact
  `sdk-release-assets` is unchanged.
- A rehearsal builds and signs both macOS components in one job, each with the
  same `packaging/macos/build-release <component>` invocation as the release's
  `stage-macos` job. A rehearsal now runs 12 runner jobs.

### 2026-10-17, pushes to main drain instead of cancelling, #1209

- The `ci.yml` concurrency group for pushes to `main` no longer cancels the
  run in progress. Each started main run completes, and GitHub keeps only the
  newest push pending behind it, replacing an older pending push. Merges that
  land during one main run are tested together by the next run, on the newest
  of them.
- A new push to a pull request still cancels that PR's run in progress.
  Schedule and dispatch runs keep their own groups.
- This revises #477 decision 4 ("a newer merge cancels the post-merge run in
  progress"). The coordinator no longer pauses merges twice a day for a
  `main` checkpoint.

### 2026-10-17, one macOS release daemon build per CI run, #1210

- A new `macos-release-build` job in `ci.yml` builds the `aarch64-apple-darwin`
  release daemon binaries (`pohunek`, `pohunekd`, `pohunek-sessiond`) with
  `packaging/macos/build-release daemon` once per run and uploads them as the
  `macos-release-daemon` artifact. It runs whenever `macos-package` or
  `hermes-compatibility-macos` runs.
- `macos-package` packages version A and `hermes-compatibility-macos` packages
  its daemon archive from the downloaded binaries; neither compiles them. A
  main run builds the release daemon twice (version A once, version B once)
  instead of three times.
- The nightly cold rebuild in `macos-package` now compares its rebuild with the
  builder's binaries, which were built on another runner at the same checkout
  path.
- `scripts/ci-evidence.json` requires the builder in main and nightly evidence.
  `scripts/tests/test_ci_tiers.py` checks that the builder runs exactly when one
  of its consumers runs, and that the consumers download its artifact and
  never build version A themselves.

### 2026-10-17, docs-only pull requests skip the build gates, #1218

- A pull request whose every changed file is prose (no Rust tests and no gate
  but `docs check`) skips `fmt + clippy`, `darwin-check`, `doctests`,
  `build bins`, `SDK workspace`, `cargo-audit` and `cargo-shear`. A failed or
  skipped selection runs them all, and the `test selection verdict` job fails
  a run where one of them was skipped any other way. `build tests` and
  `real systemd supervision` still run on such a pull request.

### 2026-10-17, pull request CI runs the affected tests, #1218

- Pull request CI runs only the Linux tests a change can affect. A
  `test selection` job judges the change with the selector of the merge base
  (`cargo xtask affected ci`), and the fast shards, the heavy job, and the
  relay DB job run their shard narrowed to the selected packages. A run
  narrows only when the test pipeline (`.github/`, `.config/nextest.toml`,
  and `scripts/`) equals the merge base's.
  Pushes to `main`, the nightly run, dispatch runs, and any change to the
  pipeline or an unmapped path still run every test. The
  `test selection check` job proves that the planned shards hold every
  selected test, and the `test selection verdict` job fails a run that
  skipped a test job without a narrowed selection.

### 2026-10-17, the nightly run checks the test selection's file map, #1218

- The nightly CI run includes a test selection audit. It runs every
  package's tests in a checkout that holds only the files whose change
  selects that package. A test that reads any other file fails the audit, and
  so does a package that runs fewer tests than in the full checkout. The audit
  is required nightly evidence for a release.

### 2026-10-17, the macOS lane follows the pull request's test selection, #1225

- On a pull request, the macOS lane runs only the lane tests the change can
  affect, and the knowledge bundle under `docs/knowledge/` no longer starts or
  selects the lane: its readers all run on Linux, where the selection still
  closes over them. A pull request whose lane selection holds no lane package
  starts no macOS lane job. Any dependency input, a failed selection, and
  every push, nightly and dispatch run still run the whole lane.

### 2026-10-17, each test runs at most once per OS in a CI run, #1226

- The `macOS tier packages (arm64)` job leaves out the xtask Hermes harness
  tests (`kind(lib) and test(hermes)`), which the Hermes macOS job runs in every
  run that starts the tier. That is 115 tests, 208 s of macOS test time per
  main run.
- The macOS lane leaves out the `hermes_package` binary whenever the Hermes
  macOS job runs in the same run: always on `main` and nightly, and on a pull
  request when its `hermes_macos` filter matches. The Hermes job runs that
  binary with the ignored real-Hermes tests.
  Under that condition the `test selection verdict` fails a run whose Hermes
  macOS job did not pass.
- `scripts/test-partitions run-macos|run-macos-tier --skip-owned-by
  hermes-macos` implements both, from one `OWNED_ELSEWHERE` selection.
- A new `test duplicates (same OS)` job in the main and nightly tiers runs
  `scripts/test-duplicates` over every JUnit report of `ci.yml`'s own test
  jobs; the release rehearsal's reports are not read. It fails on an
  unlisted same-OS duplicate. The four Linux runtime-package duplicates are
  listed in `scripts/test-duplicates.json` until their per-test environment
  audit is done.

### 2026-10-17, the cli integration tests build as one test binary, #1228

- The integration tests of `pohunek-cli` are modules of one test binary, `all`
  (`crates/cli/tests/all.rs`), instead of one binary per file. The dependency
  graph links once for the crate: a `src/lib.rs` edit relinks 4 binaries
  instead of 51, and the crate's nextest archive shrinks from about 549 MB to
  97 MB. Editing a test file now recompiles the whole test crate (about 6.5 s
  instead of 0.2-1.3 s). `release_consumer` and `release_upgrade` stay their
  own test binaries.
- The nextest overrides, the `test-partitions` buckets, the CI jobs and
  `dev-bootstrap` select a former binary's tests as `binary(=all) and
  test(/^<file>::/)`; the selected tests are unchanged.
- Tests that re-run their own binary build the `--exact` filter with
  `pohunek_test_support::exact_test_filter(module_path!(), ..)`, and the
  `exact_filter_guard` xtask test refuses a literal `--exact` in integration
  test code.

### 2026-10-17, ci-evidence reads its config from the checked commit, #1243

- `scripts/ci-evidence --sha S` takes its required jobs and steps from
  `scripts/ci-evidence.json` in the tree of S, read from the local checkout when
  it holds S and otherwise from the contents API, instead of the copy next to
  the script. A check run from a branch whose config differs from S's now
  applies S's own requirements in both directions. A commit whose config cannot
  be read refuses the evidence; `--config` still names a file to use instead.

### 2026-10-17, row launchd guard leaves Spotlight application workers out, #1246

- `scripts/release-workflow/run-rows` leaves the Spotlight metadata workers of
  the shared and the application kind (`com.apple.mdworker.shared.<UUID>`,
  `com.apple.mdworker.application.<UUID>`) out of the launchd comparison, in
  both directions. A macOS row no longer fails when Spotlight starts or retires
  such a worker during the row; any other added or removed job still fails it.
- The program of an added launchd job is looked up in the process's, the login
  session's (`gui/<uid>`) and the user's (`user/<uid>`) domain, and the job log
  names every added job with its label and program path, or "not described",
  never another field of `launchctl print`.

### 2026-10-17, pinned tool downloads back off between retries, #1248

- `setup-mold`, `setup-sccache` and `setup-zig` no longer pass `--retry-delay`
  to curl, so curl backs off exponentially between retries (1, 2, 4 ... s).
  Six retries span 63 s, so a short outage of the release CDN (504) no longer
  fails a required job. A fixed 2 s delay spent all retries in about 10 s.

### 2026-10-17, script tests no longer race git's background maintenance, #1251

- The repository's script tests create their throwaway git repositories with
  git's automatic maintenance turned off. The background maintenance that
  `git commit` starts could otherwise still be writing into `.git` while a
  test removed the repository, which failed the test intermittently with
  "Directory not empty".

### 2026-10-17, CI test jobs install the Rust toolchain before their tests, #1256

- The fast test shards and the relay database job install the pinned Rust
  toolchain before they run tests from the nextest archive. A test that runs
  `cargo` no longer makes rustup install the toolchain while tests run, which
  failed tests intermittently when several of them started the install at once.

### 2026-10-16, the release rehearsal runs in the nightly tier, not on push to main, #1207

- The release rehearsal (`release-rehearsal-build` and `release-rehearsal` in
  `ci.yml`) runs on the daily schedule, on a `tier=nightly` dispatch, and on a
  pull request that changes a `release_rehearsal` filter input. Push to `main`
  and a `tier=main` dispatch no longer run it, which takes about 30 jobs, 7-8 of
  them on macOS, out of every main run.
- `scripts/ci-evidence.json` requires the rehearsal jobs only in the nightly
  tier. A release still carries them: `scripts/release` requires both main and
  nightly evidence on the release commit.
- The `release_rehearsal` filter also lists `scripts/provision-hermes-compat`,
  `scripts/smoke-hermes-plugin-release`, `scripts/tests/test_smoke_archive.py`,
  `.cargo/**`, `package.json` and `bun.lock`. `scripts/tests/test_ci_tiers.py`
  checks that every path the rehearsal workflows and their scripts read matches
  the filter or is a named exception: the product crates, `docs/knowledge/**`,
  the documents copied into every archive, and the SDK package sources. A
  rehearsal-only failure in those surfaces in the nightly tier.

### 2026-10-16, release evidence rows run in one job per runner, #1208

- The release evidence workflow runs its compatibility rows in one job per
  runner, `Rows on ubuntu-latest` and `Rows on macos-15`, instead of one job per
  (runtime x target) row plus a separate consumer build per OS. Each job builds
  the release consumer and xtask once and runs its rows in sequence through
  `scripts/release-workflow/run-rows`. The release path (`release.yml`) uses the
  same workflow.
- Each row runs in a fresh, owner-only root. After each row `run-rows` fails it
  for a process, root, user service, launchd job or keychain item it left
  behind. It stops the job when the row changed the account or anything a later
  row trusts, or when the guards could not check it; any other failing row does
  not stop the next one. A row over its 15-minute limit has its process group
  killed.
- The attestation and JUnit file names and the `attestation-*` pattern are
  unchanged. The artifacts are per runner: `attestation-<os>`,
  `matrix-junit-<os>` and the new `row-results-<os>`, from which the evidence
  verdict names every planned row that did not pass or sent no result. See
  [the release bundle](concepts/release-bundle.md).

### 2026-10-16, CI evidence by tested tree, #1215

- Every `ci.yml` run records the git tree its jobs check out as a
  `tested-tree-<tree>` artifact. `scripts/ci-evidence`, and with it
  `scripts/release`, accept a `workflow_dispatch` run of this repository as
  main or nightly evidence for another commit with the same tree, when the
  recorded tree matches and every required job passed. A completed run on the
  commit itself still decides, and pull-request, push, and schedule runs never
  match by tree. The report says whether the evidence matched by `sha` or by
  `tree`.

### 2026-10-16, macOS 14 or newer, tested on macOS 15, #1224

- Native macOS archives support macOS 14 or newer on Apple Silicon and are
  tested on macOS 15. The deployment target stays 14.0, and the daemon
  installer refuses an older macOS. CI and release acceptance run on
  macOS 15 only; there is no macOS 14 test runner. See
  [the macOS install runbook](runbooks/install-on-macos.md).

### 2026-10-16, ci-timings tiers measures completion, push vs dispatch and runner platforms, #1234

- `scripts/ci-timings tiers` reports five tiers:
  - `pr`;
  - `main_push` and `main_dispatch` (`tier=main`);
  - `nightly_schedule` and `nightly_dispatch` (`tier=nightly`).
- A run counts as complete only when it reached a verdict: `success`,
  `failure`, `timed_out` or `startup_failure`. Cancelled runs no longer count.
  Each tier reports its conclusions and its completion share among finished
  runs.
- Each tier also reports, from the runner labels of the REST jobs stored in
  the snapshot:
  - started jobs and macOS jobs per complete run;
  - job queue p50/p90 per runner platform.

  An all-runs job queue covers every selected run.
- `--window` also takes UTC timestamps, for example
  `2026-10-15T06:39Z..2026-10-16T13:42Z`, and the end covers its whole minute.
- `gh` server errors and secondary rate limits are retried
  (`--gh-attempts`, `--gh-retry-delay`).
- A fetch that fails part way keeps what it fetched in the snapshot, so the
  next run resumes there. A failed REST job lookup is reported, and the jobs
  it concerns count as `unknown` platform.

## 0.35.2

### 2026-10-16, official runtime packages accept every release up to the next major, #1195

- Each official runtime package now accepts every upstream release from its
  verified minimum up to the next major release, and no longer one minor:
  codex `[0.160.0, 1.0.0)` (package 1.1.1), claude `[2.1.289, 3.0.0)` (package
  1.0.2), hermes `[0.20.0, 1.0.0)` (package 1.0.1) and pi `[1.0.0, 2.0.0)`
  (package 1.0.3). Hosts update the agent CLIs independently of pohunek, and a
  Codex auto-update to `codex-cli 0.162.1` refused every Codex launch with
  `agent_runtime_unsupported`. `min` stays the tested minimum (the verified
  release for codex, claude and hermes; pi accepts from 1.0.0 and was verified
  on 1.0.2), and releases above the verified one are accepted by policy, not
  verified. Each compatibility lock's
  `supported` range equals its descriptor's range. See
  [the Codex package guide](guides/codex-package.md),
  [the Claude package guide](guides/claude-package.md),
  [the Hermes package guide](guides/hermes-package.md) and
  [the Pi package guide](guides/pi-package.md).
- A refused launch (`session.new`, resume, fork) and the upgrade preflight
  keep the code `agent_runtime_unsupported`, but the message now names the
  parsed release and the supported `[min, below)` for a release outside the
  range, or says that the output does not match the runtime's declared format,
  with a `recover` hint. `pohunek doctor` reports the same in the profile and
  optional-runtime checks. Probe output is never echoed. A failing or
  timed-out probe keeps the generic message. See
  [agent profiles](concepts/agent-profiles.md).
- The Hermes integration (`pohunek integration install|update|doctor --agent
  hermes`, and setup) reads `hermes --version` through the selected Hermes
  package's `version_probe`, with the grammar the daemon's launch gate uses,
  instead of comparing it with one banner. Every build of a supported release
  is accepted, and the CLI accepts exactly the releases a Hermes launch
  accepts. See [the Hermes operator guide](guides/hermes-operator.md).
- A profile or a stopped session pinned to the digest of an older official
  package keeps that package's range. Repin a profile with
  `pohunek plugin profile migrate <name> --yes`. Carrying pinned profiles and
  stopped sessions over to the new package automatically is tracked in #1199.

### 2026-10-16, pinned profiles and stopped sessions move to a newer official package version, #1199

- `service upgrade` repins every host profile that is pinned to an older version
  of the release's official package. The plan lists it as `repin`, and the
  applied report as `repinned`, with both versions and digests. A pinned profile
  it does not move is listed as `kept` with a reason, and does not refuse the
  plan. The reasons are a newer version, a non-official package, another
  package, or an unknown version. See
  [the update runbook](runbooks/update-after-release.md).
- A stopped session launched from an official package resumes and forks through
  a strictly newer, selected official version of the same package. The newer
  version must keep the integration, the native reference check and the
  launch the session froze. A session launched from a profile moves only when
  that profile pins the newer version. Otherwise the session stays on its exact
  digest, and a live session is never moved. This covers Pi as well. A Pi
  profile is not repinned by `service upgrade`; move it with `plugin profile
  migrate`. A package installed by explicit digest or linked never adopts a
  session. The relaunch records the newer digest. The upgrade preflight reports
  such a session as `adoptable` with code `adoptable_by_newer_package`.
- A stopped session that the newer version does not adopt still resumes from
  its frozen digest after the upgrade repinned its profile.
- `plugin update` refuses an official archive whose version is lower than the
  selected official version (`plugin_update_downgrade`, naming both versions)
  before anything is written. It also refuses a version that cannot be ordered
  (`plugin_update_version_unordered`). An archive counts as official by its
  catalog, or when the registry records its digest as official. `plugin select`
  stays the explicit rollback.
- When the selected official package is newer than the release's, the upgrade
  plan says that the upgrade re-selects the release's version.
- "Official" means a record from a catalog that the host's single trust anchor
  verified; which root or key authorized it is not recorded yet (#1200).

## 0.35.1

### 2026-10-16, macOS archive smoke warms python3 before the consumers, #1192

- On macOS, `packaging/smoke-archive` starts `python3` as the throwaway user,
  in the sandbox and with the consumer's `PATH`, before each consumer runs,
  prints how long it took and fails the smoke when it cannot start. A fresh macOS user's first start of the
  `/usr/bin/python3` shim took 17 s on macos-15, longer than the agents' 10 s
  hook timeout. Claude killed its first `SessionStart` hook before that hook
  reported the identity, so the session never got a native reference, and the
  v0.35.0 release smoke failed twice. Later starts take about 0.1 s.
- When a release consumer fails, the dump prints every hook line of each agent
  transcript, so a hook the agent killed is visible even outside the log tail.

## 0.35.0

### 2026-10-16, release evidence names the archive smoke matrix legs, #929

- `scripts/ci-evidence.json` requires both legs of the archive smoke matrix,
  `Archive smoke (network-isolated, ubuntu-latest)` and
  `Archive smoke (network-isolated, macos-15)`, in the main and nightly tiers.
  With the single pre-matrix name, `scripts/release` refused every release
  commit with `missing required job` after pushing it.
- `scripts/tests/test_ci_evidence` checks every required job name against the
  job names Actions can show. It covers the called job of a local reusable
  workflow (the part after ` / `) as well as the caller. A literal matrix
  expands to its exact names: each `${{ matrix.<key> }}` takes the
  combination's value, and a name without an expression gets the values
  appended in parentheses. Only a `fromJSON` matrix leaves an expression open.
  A required name that a matrix rename left behind, or a leg the workflow does
  not run, fails this test.

### 2026-10-15, SDK test request timeouts, #494

- The TS SDK relay suite (`sdk/ts/sdk/test/ws-transport.test.ts`) gives its
  clients a 2 s request timeout, `RELAY_REQUEST_TIMEOUT_MS`, instead of 20 ms.
  A round trip through the in-process relay exceeded 20 ms on a loaded macOS
  runner. Only the scenario that asserts the timeout passes a tiny value.
- The dedicated-routing scenarios in `request-response.test.ts` use a 1 s
  shared timeout, and daemon replies delayed 1.5 s. The dedicated deadlines
  are 4 s for the generic `session.wait` and `session.output` calls and 9 s
  for the input wait (its default 8 s plus 1 s headroom). The direct call the
  scenarios also make no longer has to finish in 20 ms.
- SDK behaviour is unchanged.

### 2026-10-15, an ignored base branch is reported, #515

- `session new --branch H --base-branch B` checks out an existing local `H` as
  it is, so `B` did not decide the worktree's commit, and nothing said so. When
  `--base-branch` is explicit and the existing branch is at another commit than
  the base (for a remote base, its fetched commit), the result now carries a
  `base_branch_fallback` warning whose `detail` names both commits. The kind is
  the existing one, so released clients still read the session.
- A branch a worktree creates from a base gets no upstream, as before; this is
  now documented, with `git push -u origin <branch>` as the way to set one.

### 2026-10-15, own overlay name selects the local daemon, #540

- `--host <name>` and `<name>/<session-id>` targets resolve this machine's own
  overlay name to the local daemon, like `local`, without dialing the mesh.
  The identity comes from the overlay client's own status (`NetBird` root `fqdn`
  and `netbirdIp`), never from the OS hostname. Exact fqdn, own IP, and short
  name match. A short name shared with a peer is `overlay_host_ambiguous`.
- The CLI resolves the hosts a command selects once, before any host check, so
  confirmations, project path rules, workflow and assistant checks treat the
  own name as local. Those hosts are each target's effective host, a positional
  host (`host inspect`, `host governance inspect`), and `--host` where the
  command reads it; a `--host` the command ignores or an explicit target host
  overrides is never resolved. Literal `local` never runs `netbird`. Each
  distinct selected host other than `local` costs one extra `netbird status`
  read, usually one per command.
- Dynamic completion treats the own name as local too: session targets list
  the local sessions, and workflow lines complete the local store.
- `pohunek host list` and `host discover` show this machine first, routed as
  `local`. The own-identity lookup is bounded by the 5 s connect timeout; past
  it the row is left out and the records print. The `--json` records are
  unchanged.
- The overlay provider contract gains `resolve_selector` and `local_identity`,
  with defaults that keep providers without self-knowledge peer-only.
  `OverlayRegistry::resolve_target` and `local_identities` aggregate them.
  `pohunek_client::names_this_machine` exposes the check. `Client::connect`
  and the TS SDK are unchanged.

### 2026-10-15, service lock terminal handoff before exec, #554

- `pohunek service lock` run in the foreground of a terminal makes its child
  take the terminal for the child's process group before it executes the
  command, as the child of a job-control shell does, and makes the same
  handoff from the lock process after the spawn. A command that reads the
  terminal at once is no longer stopped by `SIGTTIN` before the handoff. The
  lock process took that stop for a job stop, gave the terminal back to its
  own group and stopped itself. A caller without job control, such as a
  script run in a terminal, never continued it, so the lock hung. This was
  the CI timeout of
  `service_lock_terminal::ctrl_z_stops_the_job_and_sigcont_resumes_it_with_the_terminal`.
- When the command cannot be executed, the lock process takes the terminal
  back from the child's group, which has no member left.
- The `test-util` build holds the lock process between the spawn and its own
  handoff while `POHUNEK_TEST_SERVICE_LOCK_HANDOFF_HOLD` names a FIFO.
  Release builds do not contain that hold.

### 2026-10-15, shorter xtask Hermes harness tests, #643

- The controlled fixtures of the xtask Hermes harness tests pause 50 ms
  between typing a prompt and submitting it instead of one second; the fake
  front end needs no settle time. The production `INPUT_SETTLE_WAIT` is
  unchanged.
- The race-window fixtures (a split terminal command line, an unterminated
  panel border, a busy window after Ctrl-C) hold their remaining output for
  0.3 s, fifteen harness polls. The stalled-fixture tests and their
  one-second negative controls keep the 1.5 s stall.
- One healthy refresh carries the sanitized-golden, compatibility-check and
  PTY-descendant-cleanup assertions that three refreshes carried.
- The three TUI diagnosis cases are three tests, so they run in parallel in
  the heavy partition and none is its tail. Under the macOS profile the
  `hermes-pty` test group still runs them one at a time.
- The isolated `rsa-policy` Clippy check is not cached in CI: its target is
  268 MB, and restoring it would add more to the heavy step than the check
  costs in one of its four test threads.

### 2026-10-15, assistant request from stdin, #769

- `pohunek assistant --request-stdin` reads the free-form request from stdin,
  so a caller such as a terminal UI keeps it out of the process argv. The text
  is bounded UTF-8 under the `session new --input-stdin` rules, with
  surrounding whitespace trimmed. It lands in the opening prompt where
  positional words go, so both forms print the same `--json` result. An empty
  or invalid request fails with `cli_usage` before any daemon is started or
  dialed. Request words and the flag are mutually exclusive.
- A remote launch with a stdin request needs `--yes`
  (`confirmation_required`), since stdin cannot also answer the prompt. A
  launch that needs `--yes` (`--json` or a stdin request) is now refused
  before the CLI starts or dials any daemon; `--print-prompt` still needs no
  confirmation.
- `pohunek assistant --request-timeout-ms` and `--meta key=value` work as on
  `session new`: the deadline applies to the creation request only, and the
  metadata is written with the session.
- `docs/public-api.md` documents the creation outcome. The CLI sends one
  `session.new` and never resends it. Only the CLI's own refusals before that
  request prove that nothing was created. `request_timeout`, transport errors
  and typed daemon errors leave the outcome unknown. A caller-chosen `--meta`
  key with `session list --meta-eq` finds the session, or the duplicates of a
  retry, since `session.new` has no idempotency key.

### 2026-10-15, session new waits for the daemon's bounded create, #1014

- Behaviour change in the Rust and TypeScript SDKs: a typed `session.new`
  without an explicit response deadline now waits up to the SDK's creation
  budget, 60 minutes plus 1 second of transport headroom
  (`SESSION_NEW_REQUEST_BUDGET_MS`), on a dedicated connection, instead of the
  5-second default. The budget is a constant derived from the daemon's own
  bounds: worker connection and initialization, up to 10 minutes each, the
  `pre-create` and `post-create` hooks, a host and a repository layer of 5
  minutes each, and, with initial input, the reader grace. Before, only a
  creation with initial input got it. A caller that wants a shorter wait still
  passes one: `--request-timeout-ms`, `with_request_timeout` or
  `requestTimeoutMs`.
- The daemon answers `session.new` only after the project's create hooks, so
  with the 5-second deadline a slow hook turned into `request_timeout` for a
  create the daemon then finished.
- A `session new` that still times out reports the unknown outcome in its
  recovery hint: look the session up by a caller `--meta` key with
  `session list --meta-eq` before retrying, since an empty list does not prove
  that nothing was created and a retry can create a second session.
- The daemon logs `hook started` and `hook finished` at INFO for every hook
  run, with the session id, event, layer, script, timeout, duration and
  outcome.

### 2026-10-15, attach output while the stream's own input is pending, #1021

- An attached terminal froze while its own input waited for the program to
  read it, for example a paste larger than the terminal's input queue into a
  program that does not read. The worker waited for the PTY write inside the
  attach stream's loop and forwarded no output meanwhile. A paste larger than
  the socket buffers made it permanent: the daemon's attach bridge and the
  CLI attach client both waited on their own input write inside the loop that
  forwards output, so each side blocked writing to the other.
- The worker, the daemon bridge and the CLI attach client now keep their
  input write pending across loop iterations and forward output meanwhile.
  Each reads further input only once its pending write completed, which
  keeps the input in order and bounded. An attach write runs in a task of its
  own, so it keeps the PTY execution lock until every byte is accepted even
  if its stream ends first, and a control input waiting behind it keeps its
  stall bound. The CLI sends the detach request for a detach shortcut once
  the input typed before it is written, showing output meanwhile.

### 2026-10-15, preflight profile warnings, #1040

- `pohunekd upgrade-preflight` reports `profile_warnings`: each host profile
  whose detection-manifest override lacks the screen idle rule its `screen_idle`
  base declares. Each profile is judged as the new release loads it, the planned
  pinned text when the release plan rewrites it, else the profile on disk.
- `pohunek service check` and the upgrade print the warnings next to the plan
  and the session verdicts, and `--json` carries the field. A warning never
  refuses the upgrade and needs no `--accept-runtime-loss`.
- The public API document and the update runbook describe the field and the
  code.

### 2026-10-15, hook stderr survives a daemon restart, #1046

- A process a lifecycle hook leaves running with the hook's stderr inherited
  keeps a readable stderr across a daemon restart. Two seconds after the hook
  ended, the daemon hands the stderr pipe to a drain process, `/bin/cat` run by
  absolute path with the pipe as stdin and `/dev/null` as stdout and stderr, in
  its own process group, with a cleared environment and no other inherited
  descriptor. The daemon closes its read end, reaps the drain when the last
  writer is gone, and logs the hand-off at DEBUG with the hook's event and
  script and the drain's PID.
- A restart while the hook runs, or within those two seconds, still gives such
  a process `SIGPIPE` on its next stderr write.
- If the drain cannot start, the daemon keeps discarding the stderr itself and
  logs a WARN naming the hook.

### 2026-10-15, upgrade preflight native reference, #1065

- `pohunekd upgrade-preflight` runs the native reference check resume runs
  before it relaunches a stopped session, and reports a refusal with resume's
  own code and message.
- A stopped session whose conversation is absent from its declared store
  (`agent_native_reference_missing`), or whose stored reference is malformed, is
  `already_not_resumable` when the upgrade keeps the check. A reported reference
  keeps its check only when it is pinned to a package digest, or when a 0.34.0 to
  0.34.2 store (schema 5) is adopted into the official package whose check equals
  the v0.34.2 golden (`V034_GOLDENS`, guarded by a test). Other reported references
  are `would_lose_recovery` with the reason. `service
  upgrade` then does not require `--accept-runtime-loss` for it, and `service
  check` still lists it.
- A relocated store (`agent_native_store_relocated`) or a store-condition
  refusal is `would_lose_recovery` with resume's code: the running release may
  detect those differently, so the preflight cannot prove it refuses too.
- A session the upgrade adopts from the built-in runtime stays
  `would_lose_recovery` when its reference check fails, unless the v0.34 identity
  above proves the check.
- The preflight budget bounds the native reference checks as well as the version
  probes. A stopped session whose reference is not checked before the budget is
  spent is `would_lose_recovery` with `reference_unverified_within_budget`; the
  detail gives the count of such sessions. `service upgrade` and `service check`
  take `--preflight-budget <SECONDS>` (1 to 300, default 20). The CLI's preflight
  deadline grows with it. The flag reaches only this release's upgrade preflight, not
  a rollback's. An installer user runs `<archive dir>/pohunek service check
  --preflight-budget <SECONDS>` and then `<archive dir>/pohunek service upgrade --from
  <archive dir> --preflight-budget <SECONDS>`; the installer script cannot pass it.
- The upgrade preflight judges with the allowlisted variables the service manager
  gives the daemon job (the systemd user manager's environment on Linux, the
  launchd domain environment on macOS), so a store variable such as
  `CLAUDE_CONFIG_DIR` is read as the job reads it. Variable values never appear in
  the report or in errors.
- A job that records its `PATH` no longer fails when its systemd user manager cannot be
  reached: the check runs without the manager's variables and reports a `warning`. A
  manager that answers unusably, or a job that takes its `PATH` from the manager, still
  fails closed.
- A runtime whose native reference is not checked (`check = "none"`) is not held by the
  preflight budget, since it reads nothing.
- Only an absent user bus (no address, or nothing listening at the socket) counts as an
  unreachable service manager. A bus that refuses the client stays an error. A degraded
  judgement's warning reaches every upgrade, rollback and check output, and a refusal that
  the judgement produced carries it too.
- A malformed session bus address is a configuration error and fails closed; only an
  absent socket (not found, or refused) means no service manager is reachable.
- Every refusal of an upgrade, rollback or check gate that a degraded judgement produced
  carries that judgement's warning.
- An upgrade or rollback whose judgement ran without the service manager's variables and
  covered a stopped session is refused with `service_manager_variables_unread` unless
  `--accept-runtime-loss` is given, since that session's reference was checked at the default
  store location. Without stopped sessions no verdict depends on those variables, so the
  gate passes with the warning. `service check` only warns.
  On macOS a missing launchd `gui/<uid>` domain (no GUI session) degrades the same way.

### 2026-10-15, hook admission waits for an unreachable worker, #1088

- A hook report (active-agent report or release, native-id report, hook
  notification) for a session whose launch pin this daemon does not serve is
  admitted by the hook schema its live worker journaled. When the worker could
  not be asked, because its inspect failed or it was reconnecting, the
  admission fell back to the schema the pin resolves to now, which for an
  unserved built-in pin is none, so a transient read failure refused every
  report. The admission now asks the worker again every
  `WORKER_CONNECT_RETRY` until `worker_connect_deadline` and is decided by
  the schema the worker reports once it is back. Only a worker that answered
  without a known schema, or a session with no worker to wait for (lost,
  conflicted or terminal), falls back to the pin.
- A worker that stays unreachable for the whole bound gets the report refused
  the way a schema refusal is: a notification gets `hook_not_admitted`, and
  the other reports are not recorded. Every refusal of a hook report is
  logged at WARN as `session.hook.report_refused` with the session, the
  operation and the denial or the bound.

### 2026-10-15, live transcript tests arm the watcher, #1131

- The live transcript scenarios in `crates/daemon/src/external/live_tests.rs`
  arm the watcher before they change the tree. A probe transcript is
  rewritten until a live event indexes it. A backend that starts delivering
  events only after it reports the root registered (seen as a macOS CI flake
  of `appending_the_identifying_record_indexes_a_transcript`) no longer makes
  a scenario depend on the periodic pass.
- A wait for the first changes after start is bounded by 10 s, a third of
  `RECONCILE_INTERVAL`, so the pass scheduled at start can never satisfy it.
  State waits, and waits for changes made after the scenario caused a pass,
  keep 30 s: such a pass restarts the stream (#1151).
- Product behaviour is unchanged: a change the backend missed is indexed by
  the next pass, at most `RECONCILE_INTERVAL` later. #1151 tracks the
  `FSEvents` stream restart on every pass.

### 2026-10-15, echo held by an attach or resize output pause, #1133

- An attach handshake and a resize suspend the session terminal's output
  (`tcflow` `TCOOFF`) while they take the terminal snapshot boundary. On
  Linux the line discipline keeps the echo of input it accepts during that
  pause in its pending echo buffer, and resuming output does not emit it. The
  echo then waited until the child itself read or wrote the terminal, which a
  child that does not read its input never does. The worker now writes zero
  bytes to the terminal after every resume, including the last-resort resume
  of an abandoned pause, which emits the held echo. The write does not block
  the resuming operation. While a child's write holds the terminal it is
  refused, and since that write processes pending echo only when it began,
  a helper thread repeats the zero-length write once the terminal is free;
  one such thread at most waits per terminal, and further releases requested
  meanwhile make it write again. A
  failure other than a hung-up terminal logs
  `worker.pty.held_echo_release.failed` at WARN.
- This was the cause of the flaky
  `worker_environment::a_stalled_attach_write_keeps_its_stream_while_control_input_fails_with_input_stalled`:
  its observer attached while the stalled attach write was being echoed.

### 2026-10-15, a stop awaits a killed root the kernel holds, #1137

- `pohunek session stop` no longer fails with `timed out waiting for managed
  process exit` when the session's root process, killed after the stop grace,
  is reaped only a little later, as a real agent CLI at a prompt can be on a
  loaded host. After `SIGKILL` the session worker awaits the root's death for
  a post-kill reap deadline of 3 s (the daemon sends it in the worker's stop
  policy) instead of one more 500 ms grace.
- A root still alive after that deadline fails the stop with the root's state,
  for example `in uninterruptible sleep (D)` or a process group it moved to.

### 2026-10-15, adapter report tests await the recorded state, #1145

- The adapter report scenarios in `crates/daemon/src/session/tests.rs` wait
  for the state the adapters reported instead of reading it once when the
  adapter script finishes. An adapter gives up on its answer after its 0.5 s
  socket timeout, so on a loaded host the script finished before the daemon
  recorded the report (a local full-gate flake of
  `the_public_socket_alone_accepts_adapter_reports_of_a_runtime_with_a_hook_schema`).
- That scenario parks every report until the adapters have given up, then
  waits for the record. It makes the loaded-host order deterministic and
  covers the product rule: the daemon still records a report whose client
  stopped waiting. `session.report_agent` is not cancelled on hangup and does
  not depend on the peer process.
- Product behaviour is unchanged.

### 2026-10-15, upgrade updates Hermes with the job's PATH, #1147

- `pohunek service upgrade` updates the plugin of each marked Hermes home with
  the `hermes` executable on the daemon job's `PATH`: the recorded
  `service.toml` search path, or the systemd user manager's or launchd's
  `PATH` for a job without one. It is the same value the upgrade's runtime
  plan runs with, so the `PATH` of the shell that runs the upgrade does not
  decide which Hermes installation is updated.

### 2026-10-15, release layout scan membership on Linux, #1152

- The Linux release-layout scan (`pohunek_processes` in
  `crates/cli/tests/support/release_layout.rs`) decides that a process
  belongs to the scenario's scope by its executable or working directory
  below the scope, or by a value of its environment below it. The
  environment alone missed a child that `spawn` had just returned:
  `/proc/<pid>/environ` reads empty between the point where `execve` closes
  the spawner's close-on-exec pipe and the point where the new image's
  environment is set up. A probe saw it empty in 553 of 3000 spawns. The miss
  showed as a local full-gate flake of
  `guards::a_running_pohunek_process_outside_the_layout_is_refused`.
- That scenario starts its impostor with an empty environment, the state a
  scan can observe during `execve`. It fails deterministically without the
  executable and working-directory membership.
- Product behaviour is unchanged.

### 2026-10-15, scripted retirement waits for the process to end, #1156

- The daemon tests' scripted supervisor ends a retired job's process the way
  a real retirement does: the call returns once the process no longer runs
  (gone, or an unreaped zombie of the test process), not once `kill -KILL`
  has been sent. `a_partial_retirement_keeps_the_remove_intent_for_reconciliation`
  failed about 1 in 10 runs because the restarted registry still saw the
  killed worker running and, correctly, kept the removal for its background
  re-check.
- Product behaviour is unchanged. A removal intent whose worker still runs at
  startup is `conflict` after `reconcile_workers()` and is finished by the
  background re-check once the worker is gone.

### 2026-10-15, daemon tests that failed under host load, #1162

- The Claude native-recovery scenarios (`health_socket` `native_recovery`)
  wait after each hook report until `session.inspect` shows the reported
  conversation as both the active conversation and the recovery target. The
  hook sends the two in separate fire-and-forget requests with a 0.5 s socket
  timeout, so on a loaded host the reference can arrive later, and a fork
  issued in between was refused as `native_identity_unverified` instead of the
  scenario's `native_identity_uncertain`.
- The 24-seed sweep of `native_supersede` runs as four tests of six seeds
  each, with the same seeds. One test took 80-110 s alone and reached the
  180 s slow timeout under load; each batch takes about 20 s and they run in
  parallel.
- The third failure, `conflict_cleanup`'s partial retirement, is #1156.
- Product behaviour is unchanged.

### 2026-10-14, workflow event reactions, #148

- Workflow plugins gain `[reactions.<name>]`: argv arrays that run once per
  matching public event. Events come from the protocol's event table minus the
  attach stream events. Reactions run without the session origin pair.
- One dispatcher unit per namespace runs the hidden `pohunek workflow
  __dispatch`. It reads the daemon's `subscribe` stream, never starts the
  daemon, and keeps one bounded queue per plugin. A full queue drops events and
  writes one `dropped` run record per overflow episode.
- `[reactions]` owner knobs: `queue_depth`, `reconnect_initial_ms`,
  `reconnect_max_ms`.

### 2026-10-14, final runtime package and workflow plugin docs, #151

- The workflow plugins guide and `docs/public-api.md` describe event reactions
  as shipped (the dispatcher unit's hidden `pohunek workflow __dispatch`), and
  the guide lists `status` among the commands whose plugin id completes.
- `docs/architecture.md` names `pohunek workflow enable`, `disable` and
  `uninstall` as the commands that drive the plugin-unit contract.
- README and roadmap: workflow plugins (#148) and the package documentation
  (#151) have landed; the open children of #139 are follow-ups.

### 2026-10-14, workflow status and service uninstall guard, #326

- `pohunek workflow status [<id>] [--json]` reports each recorded job and
  service of the installed plugins: the native state from the service manager
  (`running`, `stopped`, `failed`, or `unknown` with `state_reason`), the last
  run record, consecutive failures and, for a service, the restart backoff
  delay. It is local and read-only. The JSON shape is in `public-api.md`, the
  fields in the workflow plugins guide's Status section.
- `pohunek service uninstall` refuses with `workflow_units_installed` while any
  workflow plugin has a unit record that names units, before the service
  manager is contacted. An unreadable unit record refuses it with
  `workflow_store_failed`. The guard lives in `service::uninstall` and the
  check in `workflow::units::check_no_units`.
- Completion of `pohunek workflow status` offers the installed plugin ids.

- A supervised run refused before its manifest verified records the unit
  name it was started with, so `workflow status` counts the refusal for that
  unit; status reads the run log under the writer's lock read-only and never
  creates the lock file.

### 2026-10-14, Hermes macOS job on nextest, #361

- The `pinned Hermes compatibility (macOS arm64, model-free)` job runs the
  xtask Hermes harness tests and the real-Hermes `hermes_package` scenario
  through nextest under the `macos` profile instead of `cargo test`, keeps one
  JUnit report per run, and uploads them as `hermes-macos-junit` with a flaky
  summary.
- Under the `macos` profile the tests of xtask's `hermes::tests` run one at a
  time (test group `hermes-pty`): its PTY scenarios take turns on an
  in-process mutex that a process per test cannot share. This also applies in
  the `macOS tier packages (arm64)` job.
- The `hermes_macos` paths filter also gates `.config/nextest.toml`.

### 2026-10-14, macOS lane CI jobs, #361

- The `platform contracts (arm64)` job now lints the nine lane packages with one
  clippy run and runs their tests from one nextest archive: `check-macos --scope
  lane` proves the partition, `run-macos` runs it, the lane packages'
  doctests run natively, and the foreign-owner APFS test runs as root from the
  extracted archive. Its thread count, retries and
  launchd test group come from the `macos` profile.
- The new `macOS tier packages (arm64)` job runs `pohunek-client`,
  `pohunek-netbird`, `pohunek-package` and `xtask` on macOS, with
  `check-macos --scope all` over the 13 macOS packages. It runs on push, the
  daily schedule, and `main` or `nightly` dispatches, never on a pull request,
  and it is a required job of the main and nightly release evidence.
- The `macos` paths filter also gates `scripts/test-partitions`,
  `.config/nextest.toml`, `crates/assistant/**` and `crates/package/**`, which
  the lane's build and test binaries depend on.

### 2026-10-14, macOS test lane partitions, #361

- The macOS test selections are a single nextest archive with two runs:
  `scripts/test-partitions run-macos` runs the nine packages the pull-request
  macOS lane tests, and `run-macos-tier` runs `pohunek-client`,
  `pohunek-netbird`, `pohunek-package` and `xtask`, whose macOS-only code the
  main and nightly tiers cover. `check-macos` proves that every macOS test of
  the 13 packages is in exactly one of the lane, the tier, or a named bucket;
  `check-macos --scope lane` checks the same partition over the nine lane
  packages alone, for the PR lane's archive.
- The `macos` nextest profile sets retries for diagnosis; a flaky result still
  fails the run.

### 2026-10-14, Codex folder trust dialog is blocked, #592

- The official Codex package's detection manifest gains `folder_trust_prompt`.
  The `Trust this folder?` dialog that Codex 0.160 shows for a working
  directory with a project-local `.codex/config.toml` now reads as `blocked`
  from the screen at terminal widths of 30 columns and more. The rule needs
  the dialog's `Folder access` heading line, the question and both choices, so
  a reply quoting the dialog is not read as it. Below that width the question
  wraps and the session keeps the byte-activity fallback.
- The rule for the older first-run wording is unchanged, and the package keeps
  every rule of the v0.34.2 built-in manifest.

### 2026-10-14, stderr tail of a failing create hook, #669

- A failing `pre-create` or `post-create` hook's `hook` warning in the
  `session.new` result ends with `; stderr tail:` and the sanitized last bytes
  of the hook's stderr, marked when cut. The stored session, `session.list` and
  the logs keep the warning without the tail; stdout is never kept.
- The hook's stderr is a pipe the daemon drains. A background process the hook
  leaves holding it gets `SIGPIPE` after a daemon restart (macOS, unsupervised),
  so the daemon logs a WARN naming the hook when the pipe is still open two
  seconds after the hook ended; the runbook explains the fix. #1046 tracks a
  detached sink.
- `service.toml` schema 6 adds the required `[hooks] stderr_tail_bytes`
  (`0..=32768`, `0` disables). Fresh installs and upgrades from schemas 2 to 5
  write 4096.
- The RFC security section (B.3.2), `docs/public-api.md`, the setup guide, the
  worktrees concept and the update runbook describe the capture and its
  exposure.

### 2026-10-14, private TMPDIR per session, #845

- Every launched session gets
  `TMPDIR=<cache_dir>/session-tmp/<store key>/<session id>`,
  a private (0700) directory below the daemon's cache directory, on Linux and
  macOS. It replaces a `TMPDIR` forwarded through the environment allowlist, so
  concurrent agents no longer overwrite each other's temporary files; a profile
  `[env] TMPDIR` keeps its own value and gets no private directory.
- A stop keeps the directory and a resume reuses it; a fork gets its own. Every
  removal deletes it with its content, read-only directories included; a
  failed delete is logged with the path and does not fail the removal.
- New runtime-class errors: `session_tmpdir_unsafe` when the directory or the
  `session-tmp` directory is not a private directory of the daemon's user, and
  `session_tmpdir_failed` when it cannot be created or its path is not valid
  UTF-8. Both fail the launch before a worker starts.

### 2026-10-14, notifications list pages a long history, #854

- `pohunek notifications list` without `--limit` lists every matching record
  however long the history is: it requests pages and follows `next_cursor`,
  so it no longer fails with `protocol framing error: control line exceeded
  maximum length`.
- The daemon answers a `notification.list` result that does not fit one
  control line with `notification_list_too_large` and a hint to page with
  `limit` and `next_cursor`, instead of a response the client cannot read. A
  `--limit` too large for one response reports that error.
- A local or remote daemon of an earlier release, which sends such a result
  as one oversized line, is asked again from the first page in smaller pages
  on a new connection, so a listing never combines records from two
  connections.

### 2026-10-14, argument-conflict usage errors end with a newline, #875

- The human usage error of `--host` together with `--all-hosts` ends with a
  newline, so the shell prompt no longer lands on the same line as the
  message. The `session wait` conflict errors share the same rendering. The
  `--json` form is unchanged.

### 2026-10-14, generic SDK calls route waits to dedicated connections, #878

- `pohunek_client::Client::call` and the TypeScript SDK's `Client.call` send
  `session.wait`, and `session.output` with `wait_ms`, on a dedicated
  connection whose deadline follows the requested wait, as the typed session
  wait and output helpers do. A generic wait longer than the 5 s default
  request timeout no longer fails on the client side, and a wait no longer
  blocks the shared connection.

### 2026-10-14, session capability refusal reasons, #912

- `session list` and `session inspect` responses carry an optional
  `capability_refusals` object, `{resume?, fork?}`, whenever the daemon clears
  a frozen `true` capability. Each value is the error code `session.resume`
  or `session.fork` returns when the session's recovery resolution refuses
  it, computed by the same check that clears the flag. State-dependent or
  per-request refusals come only from the operation.
- The reason is an additive field on `SessionInfo`, which is not strict, so
  0.34 clients on protocol 4 ignore it, and the protocol 3 adapter strips it.
  The capability object stays strict and unchanged; moving the reason into
  `SessionCapabilities` is deferred to the next public protocol bump.
- Human `session list` prints `refused <id>: resume=<code> fork=<code>`, and
  `session inspect` has a `capability_refusals` row.

### 2026-10-14, network-isolated archive smoke on macOS, #929

- The `smoke` job in `.github/workflows/release-evidence.yml` becomes a matrix
  with two runners: `ubuntu-latest` (every Linux daemon archive in a network
  namespace via unprivileged user namespaces or `sudo -n unshare`) and `macos-15`
  (the aarch64-apple-darwin daemon archive under `sandbox-exec` after
  `packaging/macos/verify-signed --adhoc`). On macOS, the consumer runs under
  `sandbox-exec` as a throwaway local user created per run and deleted afterwards.
  That requires passwordless `sudo -n`; without it, the smoke fails closed after
  archive and stage validation. Unix sockets are allowed only under the run's own
  roots and the throwaway user's Codex socket directory. The macOS smoke validates
  that the Apple Silicon daemon archive and every official runtime package it
  carries (`claude`, `codex`, `hermes`, `pi`) can be installed offline and serve
  agents on the target platform. Leftover processes are checked with a weaker
  detection on macOS (#1010).
- The macOS scenarios of `scripts/tests/test_smoke_archive` that require the
  isolated run are skipped on machines without passwordless sudo, and the
  macos-15 `smoke` job runs them with `POHUNEK_SMOKE_TESTS_REQUIRE_ISOLATED_RUN=1`.
  The host probe uses a permission-protected unix socket (mode 0755) and a
  world-connectable one (mode 0777) to verify that the sandbox profile itself
  denies unix sockets, independently of file permissions.
- Documented in `guides/hermes-operator`, `runbooks/install-on-macos`.

### 2026-10-14, darwin runtime packages attested, #929

- `compat/matrix.json` declares `aarch64-apple-darwin` rows for `claude`,
  `codex`, `hermes` and `pi`. The Apple Silicon daemon archive carries
  `runtime/packages` and `runtime/attestations` alongside the signed catalog,
  built and tested natively on macOS 15. The claude lock pins the darwin-arm64
  binary by SHA-256 and enables the aarch64-apple-darwin consumer row.
- Documented in `guides/claude-package`, `guides/codex-package`,
  `guides/hermes-package`, `guides/runtime-packages`, `concepts/runtime-catalog`,
  `concepts/release-bundle`, `runbooks/runtime-package-recovery`, and
  `runbooks/update-after-release`.

### 2026-10-14, far-future subagent claims, #940

- A subagent record's journaled sequence, and a remembered orphan stop's, is
  capped at the worker's `CLOCK_MONOTONIC` reading when the claim arrives, so
  one far-future start or stop no longer freezes the record until the runtime
  ends. Claims from the host's monotonic clock keep their sequence, and
  comparisons use the claim's own sequence.
- Identity claims are ordered per reporting process since #879, so a
  far-future identity claim only orders its own process's later claims.

### 2026-10-14, attach menu rename cursor, #949

- The cursor of the attach menu's rename input sits right after the last typed
  character (after `Name: ` when the input is empty). It used to sit one cell
  to the left, on the last character. The overlay cursor column is now counted
  from the first text cell of its line, so a caller no longer has to know the
  box's padding.

### 2026-10-14, worktree owner in project show, #950

- `project.show` adds the optional `owner_session_id` to each worktree that
  pohunek owns: the session the worktree was created for. It stays after that
  session stops, while `session_id` still names only a live session running in
  the worktree. Both are omitted, never `null`, when they do not apply. The
  human `project show` output flags the owner as `owner=<id>`.

### 2026-10-14, client creates daemon directories owner-private, #962

- `pohunek host discover` creates every missing ancestor of its cache
  directory with mode 0700, so `XDG_CACHE_HOME/pohunek` no longer appears as
  0755 and the daemon no longer refuses worker starts with
  `trusted entry has mode 0o755, expected 0o700`.
- The knowledge bundle materializer (`pohunek assistant` locally, and the
  daemon's `assistant.materialize`), the assistant's runtime snapshot
  directory under `XDG_RUNTIME_DIR/pohunek`, and the worker migration manifest
  writer create their missing ancestors the same way.
- A directory an earlier release already created as 0755 is not repaired:
  the daemon still refuses it, naming the path and the expected mode.

### 2026-10-14, launch cwd check, #984

- A session whose working directory no longer exists when the worker launches
  its agent fails with the new public code `session_cwd_missing` (runtime
  class) and starts nothing. The create then runs the existing compensation:
  the worktree binding and the create record are removed once the worker is
  proven ended, so no agent runs in a directory other than its working
  directory (the process would otherwise fall back to `$HOME`).
- The daemon logs worktree binds and removals at INFO, with the removal reason.
  A hook that exits with a failure status, times out, or cannot be spawned or
  waited on is logged at WARN with its event and status; hook output is never
  logged.

### 2026-10-14, unsupported journal warning once per file, #985

- The daemon logs `worker journal schema is unsupported` at warning level
  once per journal file and schema, and every later read of that file at
  debug level. Each journal scan rereads the journals of every stored session,
  so a host with many old schema-1 journals rotated its daemon log every few
  minutes.

### 2026-10-14, a sweep's last pass can confirm the cleanup, #989

- The daemon's lost-runtime sweep decides the outcome after its last allowed
  pass from a survey that sends no signal. A runtime whose processes forked
  during the earlier passes, so that the last pass ended the last of them, is
  `lost` with its cleanup confirmed instead of
  `runtime_lost_cleanup_unconfirmed`, and its removal is no longer refused.
  Anything still attributed to the runtime, or that could belong to it, keeps
  the cleanup unconfirmed.

### 2026-10-14, agent process tree trust boundary, #1007

- The architecture trust boundary, `docs/public-api.md`, the sessions concept,
  the runtime packages guide and the trust model state that the agent's PTY
  subtree runs as the owner and is not an identity boundary: under
  `NamedForProvider` (`identity-subagent-v1`) any process the launch process
  starts can file the launch process's report, and only `FrozenRootEntrypoint`
  (`identity-v1`) binds the root's report to the root's own kernel peer.
- Authenticated agent identity is tracked in #52 and isolated runtime profiles
  in #88; an assigned Claude launch id is #1036 and the Codex evaluation #1037.

### 2026-10-14, one-step upgrade to the official runtime packages, #1011

- `pohunek service upgrade` moves a host on the built-in Claude Code and Codex
  runtimes to their official packages in one step, without
  `--accept-runtime-loss`: it installs the packages from the new release's
  `runtime/`, pins every host profile over them, adopts the live sessions,
  reinstalls the hooks, and leaves stopped sessions resumable, which relaunch
  from the package digest. `--accept-runtime-loss` now covers only a session the
  new daemon cannot adopt.
- The manual `plugin install` and `plugin profile migrate` steps remain the
  fallback for a host that upgrades without the runtime step.
- The upgrade E2E (`crates/cli/tests/release_upgrade.rs`) starts from the
  previous release's built-in profiles with a live and a stopped Claude session,
  runs the one-step upgrade, and asserts the pins, the adoption, the resume onto
  the package digest and new Claude and Codex sessions through the packages. It
  no longer takes the previous release's runtime directory
  (`POHUNEK_PREVIOUS_RUNTIME_DIR` is gone).
- `cargo xtask release test-runtime` writes a test-only runtime layout with a
  discarded key for the upgrade test; it is not a release input.

### 2026-10-14, one host setup command, #1013

- Bare `pohunek setup` is the one host setup. It installs the service from
  this release when none is installed, plans the official runtime packages
  for the runtimes this host has (`pohunekd ensure-official-runtimes --dry-run
  --detect`), previews every effect and gap, asks once, then installs the
  packages, pins the profiles, installs the hooks of the homes that exist and
  writes the missing config files. A second plan and the daemon's health and
  `doctor` form the verdict.
- `--yes` applies unattended. Without a terminal and without `--yes`, setup
  refuses with `setup_consent_required`; `--json` needs `--yes` as well. The
  refusal changes nothing.
- An installed service of another version is a gap: `pohunek service upgrade`
  runs first. Setup never upgrades.
- A Hermes home without the pohunek marker is a gap with its install command;
  setup never picks its access policy. Gaps do not fail the verdict.
- A marked Hermes home whose plugin is already the selected package's,
  unmodified and enabled, is `current` in the preview and is not written,
  unless the run selects another Hermes package. Setup plans and applies the
  Hermes homes with the `hermes` on the daemon job's `PATH`.
- On a fresh host the plan judges the packages with the `PATH` the daemon job
  will get: the search path the install records, or the user service
  manager's own `PATH` when it records none. Setup stops before any change
  when that `PATH` cannot be read.
- A plan that changes after the service install stops with the service
  installed. The stop names the changes the install engine made, and setup
  changes nothing else; a re-run converges. The install engine's own changes
  (installed packages, pinned profiles, a recorded catalog) are accepted only
  as reported by its runtime step.
- A pending interrupted install stops setup before any change.
- On a host without the service, a gap that the install engine's runtime step
  refuses (a used runtime without a package for this platform) stops setup
  before any change instead of rolling the install back.
- On an installed host, setup reads the plan again after the consent; a host
  that changed while the preview was shown stops the run before any change.
- A package the install left disabled or unselected is enabled and selected.
- The Hermes homes applied are the homes previewed; the apply does not
  rediscover them.
- `pohunek setup config` and `pohunek setup completions` are unchanged; an
  existing config file is never overwritten.
- `--json --yes` prints one result document that carries the full preview.
  A failure after the first change lists the changes made in its message.
- `pohunek service install` renders the runtime step it ran (catalog, packages,
  profiles).
- A Hermes home previewed as an update that cannot be updated at apply time
  fails the verdict. A config write that fails part way names the files it
  created. A catalog to be recorded on an installed host with no official
  package to install is a note, not an effect.
- `pohunek setup --dry-run` prints the plan a run would preview and changes
  nothing; with `--json` its `ok` is that preview object. With `--yes` or a
  setup subcommand it is a usage error. The refusal without a terminal names
  `pohunek setup --dry-run --json`.
- Setup run from an extracted release archive verifies it first with the
  archive's own `packaging/verify-archive`, as `packaging/install-daemon.sh`
  does, and stops before any change on a modified member, a removed
  manifest or verifier, a verifier that is a link or writable by another
  account, or a directory above the release that another account can write
  (a root-owned sticky directory such as `/tmp` may be shared).
- The setup plan reads the installation without side effects: no
  transaction lock probe, no change to the service manager, no file
  created. On a fresh host it reads the `PATH` the user service manager
  gives its jobs.
- Setup installs only the hooks the daemon does not report as current, so a
  run on a ready host applies nothing and a modified hook is still repaired.
- The install quick start, the setup guide and the Homebrew path in the macOS
  runbook use `pohunek setup`.
- The CI job `real systemd supervision` also runs the native setup suite,
  including a fresh host set up from a signed release by one run, and the
  setup binary runs that plan a fresh host with the user manager's `PATH`.

### 2026-10-14, persisted active-agent origin, #1034

- A session record now stores how its active agent became known:
  `active_agent_origin`, either `reported` (an agent named itself through a
  hook report) or `observed` (procwatch recognized its process). An identity
  the session's worker journaled is recorded as `reported`, and startup
  reconciliation restores the origin exactly, also after the worker's claim
  expired. An agent reported under the name of a host profile that matches its
  runtime (for example a `claude` profile with its own `manifest`) therefore
  keeps that profile's detection override after a daemon restart and through
  the next package refresh. It no longer falls back to the pinned definition's
  detector until the agent reports again.
- An agent reported only to the daemon socket, the hooks' fallback when the
  worker cannot be reached, is held in memory and reaches the record only with
  the session's next record write for another reason (a native reference
  report, a stop, a worker becoming unavailable or adopted again). Without
  such a write procwatch restores it as observed after a restart (#1101). A
  worker snapshot projected after such a report replaces it with the worker's
  journaled identity, also when the snapshot was read before the report
  arrived; #1101 tracks both.
- The field is not part of `SessionInfo`, so the client protocol is unchanged.
- Store schema 10, a no-op migration from 9. A record written before it has
  no origin and keeps the inference from the agent's name: an agent named like
  its own runtime counts as observed. That restores an observed nested agent
  of another runtime correctly, but a reported agent under a profile named
  like its runtime, nested or not, restores as observed until it reports
  again.

### 2026-10-14, override readiness fallback, #1039

- A host profile over a `screen_idle` base whose detection-manifest override
  has no idle rule on a screen region loads instead of failing with
  `invalid_profile`. Its sessions use `bracketed_paste` readiness, and
  `pohunek doctor` warns with the fix.
- The runtime packages guide, the Claude package guide and the update runbook
  describe the rule.

### 2026-10-14, agent reports follow the current pin, #1041

- An active-agent report resolves its agent against the session's pinned
  definition, or through the runtime registry for an agent of another runtime,
  and commits under the sessions lock. When a package transaction replaced that
  definition in between (an install, an uninstall or a version change), the
  report now resolves again against the current pin and registry instead of
  committing the replaced definition's detector rules and input readiness. A report that keeps meeting replaced
  pins is ignored after three attempts.
- A procwatch scan is discarded, and procwatch scans again, when a package
  change replaced a definition it matched with during the scan: the session's
  own pin, or the runtime registry that other runtimes' agents resolve
  through. When the pin changes, the
  agents procwatch already observed through the replaced definition move to
  the current one. With no current definition they are no longer attributed
  to the session.

### 2026-10-14, Hermes macOS CI on Hermes inputs only, #1050

- On a pull request, the CI job `hermes-compatibility-macos` ("pinned Hermes
  compatibility (macOS arm64, model-free)") runs only when its `hermes_macos`
  input filter matches. A runtime package selection that picks Hermes, which
  every core change does, no longer starts it. Pushes to `main`, the nightly
  schedule and `main`/`nightly` dispatch still run it, and the Linux
  `hermes-package` job keeps following the selection.

### 2026-10-14, knowledge-log fragments, #1052

- A change records its knowledge-log entry as its own file,
  `log.d/<issue>-<slug>.md`, with one `## Unreleased (<date>, <topic>, #<issue>)`
  heading and a body, instead of editing `log.md`, so independent changes never
  conflict on the log. `cargo xtask docs check` refuses an unreleased section
  in `log.md` and a fragment that breaks the rules.
- The embedded bundle and `cargo xtask docs build` show the fragments at the
  top of `log.md` as `## Unreleased` sections, newest date first, then by
  issue. `scripts/release` files them under `## X.Y.Z` with
  `cargo xtask docs log fold` in the release commit and removes them;
  `cargo xtask docs log migrate` converts a branch that still edits `log.md`.
- The unreleased sections that shipped in 0.31.0 to 0.34.0 now sit under those
  release headings; the sections added since 0.34.2 are fragments.

### 2026-10-14, macOS output of a short-lived root, #1054

- On macOS a session whose agent or shell printed its output and exited
  within about a millisecond of its launch could end with that output empty.
  The worker now starts reading the PTY before it closes its own descriptor of
  the terminal, so the whole output is retained. Linux was not affected.

### 2026-10-14, workflow reactions in the consent review, #1061

- The `pohunek workflow install` consent review and `pohunek workflow inspect`
  show every event reaction: its name, its events, its argv with `argv[0]`
  resolved, and its requested timeout (`reactions[]` in `--json`). A plugin
  that declares only reactions now shows the commands it will run before
  `--yes`.
- `pohunek service uninstall`, refused while the reaction dispatcher unit is
  recorded, names the plugins to disable (the enabled plugins with reactions,
  or every installed plugin when none keeps the dispatcher) instead of a
  `pohunek workflow disable the reaction dispatcher` command that does not
  exist.
- Under a service installation of another pohunek version, disabling or
  uninstalling a plugin with reactions succeeds and stops and removes the
  dispatcher unit, as for a plugin's own units. While another enabled plugin
  still reacts, the command warns that no reaction runs until
  `pohunek workflow enable` installs the dispatcher again from this version.

### 2026-10-14, orphaned session TMPDIR cleanup, #1063

- A session's private `TMPDIR` is `<cache_dir>/session-tmp/<store key>/<session
  id>`. The store key is the first 16 hex digits of the SHA-256 of the metadata
  store's canonical path, so daemons with different stores that share a cache
  directory never share or sweep each other's directories.
- Daemon startup deletes every entry of its own root that no startup evidence
  names. Evidence is a session record, a resume binding, a rejected store line
  that names a session, a worker runtime slot or claimed session (also an
  orphaned worker left running), a service-manager job of the session, or a
  worker journal. A crash, a failed delete
  or a store reset leaves such directories behind, and so does the
  `.pohunek-session-tmp-*` quarantine of an interrupted delete. Each deletion
  is logged at INFO.
- Startup deletes nothing when it cannot tell which directories are orphaned,
  and logs why. A WARN is logged when worker discovery, the service manager's
  job listing (strict, so a job whose inspection raced counts as unknown) or
  the journal scan failed. An INFO is logged when a rejected store line names
  no session.
- The deletion is the same descriptor-bound, identity-checked one a session
  removal uses. An entry it cannot delete, such as a symlink or a regular file,
  is never followed; it is logged as a WARN with its path and kept, and startup
  continues.

### 2026-10-14, reconciled sessions start with their active agent's detector, #1080

- A session the daemon adopts at startup now starts its detector with the
  configuration its restored active agent ran before the restart. A reported
  agent gets its profile resolved through the session's pin, including that
  profile's `manifest` override. An observed agent of the session's own
  runtime gets the pinned definition, and an observed agent of another runtime
  gets that runtime's definition. The launch default applies only when there
  is no active agent, when the session's own runtime is not served, or when
  the active agent's profile or runtime no longer resolves; that last case
  keeps the active agent and logs a WARN
  (`session.active_agent.detector_unresolved`).
  Previously the launch default ran until the client reported again or a
  package change refreshed the session.
- An active agent that a managed hook reports through the session's worker now
  switches the running detector by the same rules as soon as the daemon
  projects the worker's journal, and its release returns the session to its
  default configuration. Previously only a report to the daemon socket or a
  procwatch observation switched it.

### 2026-10-14, version probe kills its group before reaping, #1084

- On Linux and macOS, the agent version probe kills the process group it
  started while the exited probe child still holds the group id, and only
  then reaps it. The probe used to reap first and then signal the group, by
  which time the id could name an unrelated process group of the same user.
- When the probe child is no longer waitable, the daemon reports the probe
  as unavailable and sends no signal, because the pid may already belong to
  another process.

### 2026-10-14, screen readiness for Pi and Hermes, #1094

- The Pi and Hermes packages declare `[input] ready = "screen_idle"`. A
  `session.new` with initial input into either runtime (for Pi, through a host
  profile; a bare `pi` launch takes its first prompt as an argument) writes the
  input only once the agent's idle prompt renders (Pi's idle editor frame, Hermes's idle
  prompt), not when it enables bracketed paste and not when the startup grace
  of a silent agent ends.
- Hermes discards terminal input queued during its start, so an initial input
  written before its prompt rendered could be lost while `session.new`
  reported success; Pi enables bracketed paste before it draws any screen.
- When the prompt does not render within the readiness wait,
  `session.new` fails with `session_input_not_ready`, writes nothing and rolls
  the session back, as for Claude, including for clients without
  `extended_input_ready_wait`.
- A runtime descriptor's `[input]` table may declare `startup_grace_ms`, the
  shortest readiness wait the runtime needs to start. For a client that sends
  `extended_input_ready_wait` the wait lasts up to the longer of it and the
  host's `input.initial_startup_grace_ms`; an older client keeps the host's
  grace. The wait still ends as soon as readiness shows. The Hermes package
  declares 30000 ms because its first start after a `uv` install compiles its
  Python modules before the prompt renders, which takes longer than the 5000 ms
  host default. Daemons of release 0.34.x reject a descriptor with the key.
- Codex keeps bracketed-paste readiness: it reports idle only in its terminal
  title, which `screen_idle` does not count (#1114).
- The runtime packages guide lists the readiness of each official runtime and
  the grace that bounds it; the Pi and Hermes package guides, the sessions
  concept and the setup guide describe it.

### 2026-10-14, process environment writes only in a test's own process, #1119

- `pohunek_test_support::process_env::ProcessEnv::set` and `remove` panic
  unless the calling test runs in a process of its own. A process of its own
  is the child that `process_env::in_own_process()` starts with `--exact`, or
  a `cargo nextest` process per test. Under the single-process `cargo test`,
  a test that changes `PATH`, `HOME` or another variable can therefore no
  longer reach the concurrently running tests that read the environment
  without the lock, such as fixtures whose agents inherit it.
- Every test that changed the process environment starts with
  `if !in_own_process() { return; }`. The daemon agent tests' private runner
  delegates to the shared one.

### 2026-10-14, projector notifications after a daemon restart, #1129

- A daemon-projected notification (`agent_blocked`, `error`, `session_finished`
  and the other kinds the projector derives) carries the source id
  `projector:<session>:<kind>:<epoch>`. The store treats a new notification
  whose source id, provider and event match a stored record that is not
  deleted as that record, and creates nothing. The epoch restarted at 1 in
  every daemon process, so after a restart, including every upgrade, a
  session's first transitions of a kind could match records from before the
  restart that were still stored, and did not surface. The epoch of a session
  and kind now continues from the highest one the store holds; the store is
  read once per session and daemon process, off the async runtime.
- A projector epoch at the counter's limit creates nothing and logs a WARN
  instead of wrapping around to a key already in use.
- A daemon restart publishes the current state of every session again. A
  session's `error` and `session_finished` records are keyed by the runtime
  generation that ended (`projector:<session>:<kind>:g<generation>`), so a
  terminal state replayed after a restart keeps its record, a record the owner
  deleted stays deleted while the store still holds its tombstone, and a
  generation that ended while the daemon was down is reported. A terminal
  record from a daemon that keyed it by epoch reports the generation it was
  created in: it covers a replayed terminal state only when it was created
  after that generation started. A generation whose start is unknown is
  reported. A session without runtime information keeps the epoch key.
- A session that is still blocked after a restart raises no new
  `agent_blocked` record while an unread `agent_blocked` or
  `approval_required` record of the session exists; the store is checked when
  the blocked state arrives, and an idle observation before it does not
  change that. Once the owner read or acknowledged the record, the blocked
  state is raised again; inside the attention dedupe window the store merges
  it into a read record, as it merges any repeated report of one attention
  moment.

### 2026-10-13, built-in Hermes removed from the daemon, #147

- The daemon compiles no Hermes in: the official `pohunek.runtime.hermes`
  package, installed from the release catalog, is the only source of
  `hermes`, as the Codex and Claude Code packages are of `codex` and `claude`.
  The shell is the only built-in runtime. On a host without the package, a
  bare `hermes` is `agent_profile_not_found` and an unpinned `base = "hermes"`
  host profile answers `runtime_not_installed`; each recovery hint names
  `pohunek plugin install runtime/packages/hermes.tar.zst --catalog
  runtime/runtime-catalog.json` (the profile hint then names `plugin profile
  migrate <name>`). While the package serves `hermes`, an unpinned profile
  over it needs that migration.
- The release catalog lists the Hermes package for the Linux x86_64 targets
  only, so a macOS daemon has no source of Hermes (#929).
- A session launched from the built-in Hermes of an earlier release (pinned,
  or a v0.33.0 record without a launch binding) answers
  `runtime_builtin_removed` on resume, fork and every interaction (input,
  attach, resize, rename, metadata) while no package serves `hermes`; its hint
  names the install and `pohunek session new --agent hermes`. With the package
  installed the live session can be used again, resume answers
  `runtime_served_by_package` and fork `agent_fork_unsupported` (Hermes
  declares no native fork). `pohunekd upgrade-preflight` reports every live
  built-in Hermes session as `would_lose_recovery`
  (`runtime_source_not_served`) whether or not it could resume; with the
  package installed before the upgrade a non-resumable one is `adoptable`.
  No earlier release archive carries the package to install before the
  upgrade.
- Disabling or uninstalling the Hermes package leaves `hermes` unserved; no
  official alias has a built-in to fall back to.
- The compiled `hermes-v1` version-probe parser is removed. The compiled
  parsers are `semver-v1` and `semver-line-v1`; a descriptor naming any other
  parser id parses, but its runtime reports `supported: false` and a launch is
  refused with `agent_runtime_unsupported`. The probe sandbox sets no Hermes
  home or Python variables and passes the launch `PATH`.
- `daemon.doctor` checks the embedded manifest only for `shell`
  (`agent_manifest_embedded_shell`); `agent_manifest_embedded_hermes` is gone.
- `package.bind_profile` for a `hermes` base no package serves answers
  `package_profile_target_invalid`; `package_profile_base_builtin` is the
  shell's only.
- A `hermes` process outside pohunek or in the foreground of a shell session
  is recognized only through the installed package's detection manifest.
- The `no_capable_agent` hint names the official `codex`, `claude` or
  `hermes` package install from a release archive whose catalog lists the
  platform, or `--agent` with a capable host profile; a `hermes` on the
  daemon's `PATH` alone does not make the assistant capable.
- The v0.34.2 built-in Hermes descriptor and manifest are frozen as goldens in
  `compat/hermes/builtin-v0.34/`; the package tests compare the package with
  them, and a new clean-host scenario covers the refused bare launch, the
  assistant without a capable agent and the launch after the catalog install.
- `pohunek integration ... --agent hermes` stays the CLI-run Hermes operator
  plugin lifecycle; `hermes` stays a reserved runtime id. The hint of a bare
  `integration install` that answers `integration_no_managed_runtime` names
  only the official packages whose hooks the daemon installs (Codex, Claude
  Code), never `hermes`.
- Documented in `guides/hermes-package`, `guides/runtime-packages`,
  `concepts/agent-profiles`, `concepts/sessions`,
  `concepts/runtime-package-archive`, the `runtime-package-recovery` and
  `update-after-release` runbooks, the index, the source map, `README.md`,
  `runtime-packages/README.md`, `compat/hermes/README.md`, `docs/install.md`,
  `docs/architecture.md`, `docs/cli.md`, `docs/public-api.md` and
  `docs/acceptance/README.md`.

### 2026-10-13, Hermes docs match the package-only runtime, #147

- The Hermes operator guide (and the operator skill generated from it) states
  what the official package carries, the launch, resume and detection
  contract in `runtime.toml` and `detect.toml`, instead of a built-in contract
  it preserves.
- `docs/features.md`, `docs/README.md` and `docs/ROADMAP.md` describe Codex,
  Claude Code and Hermes as served only by their official runtime packages:
  only `shell` is built in, the Linux x86_64 daemon archives ship the
  packages, macOS daemons ship none until #929, and without its package a bare
  runtime is `agent_profile_not_found` and a host profile over it
  `runtime_not_installed`.

### 2026-10-13, Hermes operator plugin only from the package, #147

- The CLI installs and updates the Hermes operator plugin only from the
  installed, enabled and selected official `pohunek.runtime.hermes` package. It
  carries no copy of the operator payload; the core hook reporter stays
  compiled in and is installed beside the package payload.
- Without an installed Hermes package, `pohunek integration install|update
  --agent hermes` fails with `hermes_package_not_installed` (class
  `configuration`) and changes nothing; its recovery hint names the official
  package install. `integration status` and `doctor` report the same code in
  `package_source_error`, and doctor fails `asset_source` with that hint.
  `hermes_package_source_missing` is gone: a removed recorded package is now
  `hermes_package_not_installed` with `package_source_missing=true`.
- An install an older CLI rendered from its compiled copy (marker version 1 or
  2, or version 3 with `source=embedded`) is never migrated automatically.
  Status and doctor report `hermes_package_not_installed` while no package is
  installed, `integration uninstall` removes it without a package, and
  `integration update` after the package install rewrites it with
  `source=package`.
- A macOS host has no source for the operator plugin until darwin packages are
  attested (#929).
- The regenerated operator skill changes the package's operator digest, so a
  package-backed install reports `outdated=true` once the new package is
  installed, until `pohunek integration update --agent hermes` rewrites it.
- The `hermes-operator` guide (regenerated Hermes skill, current bare-status
  wording), the `hermes-package` guide, the source map, `docs/install.md`,
  `docs/cli.md`, `docs/runbooks/hermes-operator-plugin.md`,
  `docs/migrations/hermes-operator-plugin.md`, `docs/architecture.md`,
  `runtime-packages/README.md` and `compat/hermes/README.md` describe it.

### 2026-10-13, workflow plugin store and consent install, #148

- New `pohunek workflow install|list|inspect|enable|disable|uninstall`. A
  workflow plugin is a package archive with a strict `workflow.toml` manifest
  (schema 1, `[plugin]` and `[actions.<name>]` with argv arrays), trusted by the
  digest the owner supplies with `--sha256` and installed only with `--yes`
  after a review of every action's argv.
- The CLI keeps workflow plugins in its own registry under
  `<state>/pohunek/workflow-plugins/` with per-plugin state and config
  directories; the daemon never reads them, and no protocol method, event or
  SDK type was added. Every workflow command is local-only.
- New error codes `workflow_local_only`, `workflow_archive_invalid`,
  `workflow_digest_mismatch`, `workflow_descriptor_invalid`,
  `workflow_plugin_unknown`, `workflow_plugin_installed`,
  `workflow_root_invalid`, `workflow_root_intact`, `workflow_store_busy`,
  `workflow_purge_incomplete`, `workflow_dirs_overlap` and
  `workflow_store_failed`; install without consent returns `consent_required`.
- Changing commands hold `store.lock` in the store root. `uninstall --purge`
  also purges the kept directories of an id without a record, and
  `uninstall --remove-modified` removes installed files that fail
  verification. Config directories live under
  `<config>/pohunek/workflow-plugin-config/`.
- A committed uninstall whose files could not all be deleted, an install whose
  durability is unconfirmed, and a stuck leftover of an earlier purge are
  reported as `warnings` on success; they never decide the result. A purge
  leftover of the plugin being purged keeps the purge failing
  (`workflow_purge_incomplete`). An install whose outcome cannot be read back
  fails with `workflow_install_uncertain` and keeps the plugin directories.
- Running actions, reactions, jobs and services are not yet available.
- Documented in the new `workflow-plugins` guide, the `runtime-packages` guide,
  `safety/trust-model`, the index and the source map, and in
  `docs/architecture.md`, `docs/cli.md`, `docs/public-api.md` and `README.md`.

### 2026-10-13, workflow run, owner knobs and run log, #148 #325

- New `pohunek workflow run <plugin> <action> [-- <args>...]` runs one
  declared action of an installed, enabled plugin in text mode, after
  re-verifying its files. It runs without a shell, in the plugin's `files/`
  directory, with stdin from `/dev/null`, in its own process group, and with
  an environment of exactly `POHUNEK_PLUGIN_ID`, `POHUNEK_PLUGIN_VERSION`,
  `POHUNEK_PLUGIN_DIGEST`, `POHUNEK_PLUGIN_CONFIG_DIR`,
  `POHUNEK_PLUGIN_STATE_DIR`, `POHUNEK_PLUGIN_CONTEXT`, `POHUNEK_CLI`, the set
  `HOME`/XDG roots, and the
  `POHUNEK_SESSION_ID`/`POHUNEK_DAEMON_ID` pair when both are set, so
  `plugin_self_target_denied` still guards the hosting session.
- `POHUNEK_PLUGIN_CONTEXT` is a compact schema-1 JSON object with the plugin
  identity, the invocation (`kind`, `name`, ULID `run_id`), the output mode and
  the CLI version and protocol range.
- Deadlines, per-stream output caps and the `SIGTERM`-grace-`SIGKILL` stop come
  from the new owner knobs file `<config>/pohunek/workflow.toml` (`[limits]`,
  `[logs]`; strict, owner-only, defaults when absent). The CLI also stops the
  action's group when it receives `SIGINT`, `SIGTERM` or `SIGHUP`. Exit
  statuses: the action's own, 124 at the deadline, 125 over a cap, 128 plus
  the signal number when interrupted.
- Every run of an installed plugin, refused or not, appends a content-free
  record to `<state>/pohunek/workflow-plugin-state/<id>/logs/runs.jsonl`,
  except runs that fail before the run log is opened (for example invalid
  owner knobs, an unknown plugin, or a store or path failure).
- The action's output is delivered up to its cap whatever the speed of the
  CLI's own stdout and stderr consumer, unless the CLI is signalled, which
  ends the run as `interrupted`. An output pipe that an escaped descendant
  holds open is cut after one second not spent waiting for that consumer,
  whether the descendant writes or not, with a stderr warning.
- New error codes `workflow_config_invalid`, `workflow_plugin_disabled`,
  `workflow_action_unknown`, `workflow_action_args_refused`,
  `workflow_origin_incomplete`, `workflow_timeout_refused`,
  `workflow_context_too_large`, `workflow_run_log_failed`,
  `workflow_spawn_failed`, `workflow_run_failed`, `workflow_action_timeout`,
  `workflow_output_limit` and `workflow_action_interrupted`. No protocol
  method, event or SDK type was added; `--json` for `workflow run` is not yet
  available.
- Documented in the `workflow-plugins` guide, `safety/trust-model`, the source
  map, `docs/cli.md` and `docs/public-api.md`.

### 2026-10-13, managed hook wording, #151

- The debug-daemon runbook and the public API call the scripts that
  `integration install` writes "the managed hooks" and name the compiled Codex
  and Claude integration handlers as what registers them; neither is called an
  adapter.

### 2026-10-13, shell completion of workflow plugins, #325

- Dynamic shell completion completes installed workflow plugin ids for
  `workflow inspect`, `enable`, `disable`, `uninstall` and `run` (`run` offers
  only enabled plugins), and the actions of the typed plugin for
  `workflow run <id>`, read from its installed `workflow.toml` after its files
  verify. The lookups read the local store only, without the daemon, within the
  completion deadline; they create, lock and write nothing, and a missing,
  corrupt or unsafe store completes nothing silently. A line with a remote
  `--host` completes no workflow plugin, matching `workflow_local_only`. Static
  scripts never read the store.
- `docs/cli.md`, `docs/features.md` and the `setup` and `workflow-plugins`
  guides describe it.

### 2026-10-13, workflow run --json and verbatim arguments, #325

- `pohunek workflow run [--json] <plugin> <action> [<args>...]`: every
  argument after `<action>` reaches the action verbatim, including `--json`,
  `--`, `-h`, `--host` and empty strings, so pohunek's own options go before
  `<plugin>`. A `--` after the action is an argument for the action.
- `--json` captures the action's stdout up to its cap and prints one CLI
  envelope whose `ok` is the action's single JSON document byte for byte;
  stderr still streams. The context's `output` is `json`.
- New error codes, each an envelope without output bytes:
  `workflow_action_failed` (non-zero exit or a signal the CLI did not send;
  carries `exit_code` and `signal?`, and the CLI exits with the action's
  status), `workflow_output_invalid` (exit 0 but stdout is not exactly one
  JSON document, including arrays and objects nested deeper than 126 levels;
  exit 1) and `workflow_output_incomplete` (exit 0 but an
  escaped process held stdout open; exit 1). The run log gains the outcomes
  `output_invalid` and `output_incomplete`.
- The workflow plugins guide, `docs/public-api.md` and `docs/cli.md` describe
  it.

### 2026-10-13, workflow plugin jobs and services, #326

- `workflow.toml` accepts `[jobs.<name>]` (`argv`, `every_s`, optional
  `timeout_ms`) and `[services.<name>]` (`argv`); the consent review and
  `inspect` show them.
- `pohunek workflow enable` installs and starts one user service manager unit
  per job and service (systemd user units, launchd agents) of the
  `pohunek service` installation; `disable` and `uninstall` stop and remove
  them. New error codes: `workflow_service_not_installed`,
  `workflow_unit_refused`, `workflow_units_failed`, `workflow_unit_stale`,
  `workflow_unit_unknown`.
- Every unit runs the hidden `pohunek workflow __exec`, which refuses residue
  units, records `overlap_skipped` while a run is active, runs a job once its
  wall-clock `every_s` has passed, applies a service's restart backoff, never
  forwards the origin pair or the service manager's environment, and stops
  the run's process group on `SIGTERM`, then exits 0 so a unit its service
  manager stopped reads as stopped (the run is recorded `interrupted`).
  systemd plugin units use `KillMode=mixed`, so a stop signals only the
  trampoline; the final `SIGKILL` still reaches every remaining process.
  Uninstall applies its own refusals first, then disables the plugin and
  removes its units; it fails while a unit cannot be removed. Installing a
  recorded archive again never touches its units. An enabling install
  checks everything and takes `units.lock` before it records the plugin; a
  failure after that leaves it installed disabled
  (`workflow_installed_disabled`, with the failure's code as `cause`, and
  a message that says whether undoing the failed enable succeeded). A job outside the `[jobs]` bounds is
  refused at run time too.
- Each plugin with units keeps the names of its units in a unit record under
  the store root. `disable` and `uninstall` stop and remove the recorded units
  as well as the manifest's, so a plugin whose installed files fail
  verification no longer leaves running units behind; `uninstall` refuses to
  remove the plugin record while units are still recorded.
- `enable` refuses an installation recorded for another pohunek version
  (`workflow_service_not_installed`, naming both versions), since its units
  would run that version's trampoline.
- A stop request that arrives while the trampoline verifies a unit ends the run
  before its child starts. A stop request during a refused service's restart
  pacing ends the trampoline as stopped (exit 0), not as a refusal. Run records gain the kinds `job` and
  `service` and the field `backoff_ms`.
- New owner knobs `[jobs]` (`timeout_default_ms`, `timeout_max_ms`,
  `min_interval_s`, `check_period_s`) and `[services]`
  (`restart_initial_ms`, `restart_max_ms`, `stable_after_ms`).
- The architecture concept says which login units exist besides the daemon.
- `uninstall` of an id with no record and no store root is refused as
  `workflow_plugin_unknown` before any lock is taken, the same answer as an
  existing store without the record. With `--purge` the unit lock is taken in
  creating mode, so an enabling install cannot record the plugin between the
  check and the removal; a recorded plugin is still disabled and its units
  removed first.
- A failure while marking a fresh plugin enabled that may have written the flag
  disables it again before `workflow_installed_disabled` is reported.
- `enable` records a plugin's unit names before it marks the plugin enabled.
  When the unit record cannot be written, the command fails with
  `workflow_store_failed` and changes nothing: an enabled plugin whose units
  keep running stays enabled instead of being disabled.
- The unit record is bounded at three times the manifest limit (192 KiB), so the
  record of a manifest at its size limit with short service names is read.
- On macOS, `__exec` ignores an inherited `XDG_RUNTIME_DIR` when the
  installation records the default runtime root
  (`/private/tmp/pohunek-<uid>`), and leaves it out of the run's environment;
  before, every run of such an installation was refused after
  `launchctl setenv XDG_RUNTIME_DIR`.
- A service's restart backoff counts the child's own lifetime, from its spawn
  until it ends, so verification and output draining never make an
  immediately failing service look stable; a run that started no child is
  short.
- Without a recorded `pohunek service` installation, `disable` and `uninstall`
  fail with `workflow_units_failed` and keep the unit record when the service
  manager cannot be reached while units are recorded.
- Known limit on macOS: when `__exec` itself is killed with `SIGKILL`, the
  run's process group can survive the unit; a later start can run alongside it
  and `disable` and `uninstall` do not find it. The guide documents it; a
  reconcile mechanism is a follow-up.

### 2026-10-13, declared input readiness for Claude, #844

- A runtime descriptor's `[input]` table may declare `ready`:
  `bracketed_paste` (the default when absent) or `screen_idle`. `screen_idle`
  counts only the screen-sourced idle evidence of the detection manifest, not
  the bracketed-paste enable signal.
- The Claude package declares `ready = "screen_idle"` because Claude drops
  pastes sent between its bracketed-paste enable and the first rendered prompt
  box. Its version stays `1.0.1`; the version bump gate passes against the
  released `1.0.0`.
- A `session.new` with initial input into a `screen_idle` runtime that shows no
  readiness by the end of `input.initial_startup_grace_ms` fails with
  `session_input_not_ready` (runtime class), writes nothing, and rolls the
  session back. It uses the full grace even from clients without
  `extended_input_ready_wait`.
- A descriptor carrying `ready` is rejected by daemons of release 0.34.x, which
  parse `[input]` strictly.
- The runtime packages guide, the Claude package guide, `docs/public-api.md`,
  `docs/architecture.md`, the sessions concept and the setup guide describe it.

### 2026-10-13, bounded PTY input stall, #867

- `service.toml` schema 5 adds the required key `[input]`
  `write_stall_timeout_ms` (3000 on fresh installs). It is a whole millisecond
  count in `1..=600000`. A missing key makes the daemon refuse startup. Schema
  4 files, the layout `main` released before this change, are now an upgrade
  source like schemas 2 and 3: `pohunek service upgrade` migrates them to
  schema 5 keeping every recorded value and their `[waits]` table, and assigns
  the 3000 ms stall bound. Schemas 2 and 3 migrate straight to schema 5 with
  the same default. The value is the longest time one `session.input` or initial input
  write may wait without the agent reading a byte; it restarts after every
  accepted byte. Attached terminal input is not bounded.
- The daemon sends the bound to each worker in `Initialize`. A write that
  exceeds it fails with the new public code `session_input_stalled` (runtime
  class). Part of the plan may already have been written. `session.new` with
  initial input then removes the session it was creating; `session.input`
  leaves the session running.
- A worker that negotiated a protocol below 7 receives no bound and keeps
  unbounded writes.
- The 3000 ms default is below the client's 5 s request deadline, so a
  fire-and-forget caller receives the typed error instead of `request_timeout`.

### 2026-10-13, native-id report attestation, #868

- `session.report_native_id` on the local control socket is attested with the
  caller's kernel peer credentials before any session state is read. Only the
  session's PTY root itself is admitted; a descendant, another user, a remote
  TCP caller, or any report for an `identity-v1` (Hermes) session is refused
  with the error `native_report_unattested` (class `runtime`) and logged once as
  `session.native_report.unattested` with a `reason`.
- Shipped Claude and Codex hook fallbacks to this method are refused, because
  their hooks are children of the agent; the native reference is recorded
  through the worker hook socket. The hook scripts are unchanged.
- The rule is in the public API ("Native-id report attestation"), the sessions
  concept and the trust model.

### 2026-10-13, identity sequences ordered per process, #879

- The worker orders identity claims and releases per reported process (pid and
  kernel start identity): a report must be newer than every claim and release
  accepted for that same process, and reports of different processes are never
  compared. A descendant's report of its own process, even at
  `sequence = u64::MAX`, no longer makes the launch root's later reports stale,
  so the root still establishes the launch identity and updates its native
  reference. Across processes the latest accepted claim is the active identity.
- The worker keeps the sequence of every live reporting process and never
  evicts it, so a released process cannot become active again through its own
  older claim delivered late. Marks of exited processes are pruned when room is
  needed; the PTY root and the launch process are always kept. When live
  reporters besides those two fill the bound (16), a further process's report
  is refused with the new reason `identity_reporters_exhausted` until one
  exits; an exited process its parent has not reaped counts as exited. Before
  the launch identity exists, a launch agent's report with a native reference
  is verified as a launch claim even at the bound and kept only when it
  establishes the launch identity, so a full table cannot keep a descendant
  launch process from being pinned; a deferred verification keeps only its
  pending launch claim for the retry. A release answered `ok: false` still
  orders its process's later claims.
- A report of another process accepted as the active identity clears the
  background owner's snapshot (`agent_changed`) whatever its sequence, since
  sequences of different processes are never compared; the clear raises the
  background mark to the worker's own clock, so an owner snapshot taken before
  the report and delivered after it stays stale.
- `docs/public-api.md`, the runtime packages guide and the sessions concept
  state the per-process order; the sequence contract is a value strictly
  increasing across every hook event that reports the same process.

### 2026-10-13, package version bump gate, #894

- `cargo xtask package bump` fails a runtime package whose archive differs
  from every released archive of its runtime while its `runtime.toml` version
  is not strictly above the released versions (semver). It reuses the verdicts
  of `package baseline` and adds the decisions `pass`, `undecided` (catalog
  absent) and `fail` (`version_not_bumped`, or a catalog that does not verify).
- The `package version bump` pull request job in `ci.yml` compares with the
  last published release at or below the workspace version.
- The Codex package is bumped to `1.1.0` for its transcript tree declaration.
- The rule is in the runtime packages guide; the archive concept describes
  `version_not_bumped` and the bump decisions.

### 2026-10-13, profile list reports unserved bases, #958

- `pohunek plugin profile list` reports `builtin` only for a profile over
  `shell`, the one runtime built into the daemon. An unpinned profile whose
  base no installed package serves, such as `codex`, `claude`, `hermes` or a
  third-party runtime, is `package_not_installed`: its launches fail with
  `runtime_not_installed`. The detail names the official package install for
  an official alias, a package that serves the base otherwise, then
  `pohunek plugin profile migrate <name>`.
- When an installed package that may serve such a base cannot be loaded (its
  root or descriptor fails verification; for an official alias only that
  alias's official package, `pohunek.runtime.<alias>`, counts), the profile is `package_unavailable` and the
  detail names `pohunek plugin doctor`, which reports the fault and its
  repair.
- The `runtime-packages` guide, the `runtime-package-recovery` runbook and
  `docs/cli.md` list the state.

### 2026-10-13, package archives decoded only after digest authorization, #967

- `plugin install --catalog` looks the raw archive digest up in the verified
  catalog before it decompresses anything. Bytes the catalog does not list,
  such as a corrupted copy of a listed archive or a file that is not an
  archive, are refused with `package_untrusted` instead of
  `package_archive_invalid`; nothing reaches the zstd decoder. A listed archive
  that does not decode is still `package_archive_invalid`, and the identity,
  version, core and platform checks after decoding are unchanged.
- `package::archive_digest` computes the package digest of raw bytes without
  decoding them.
- `.cargo/audit.toml` ignores RUSTSEC-2026-0344 (ruzstd 0.9.0 decoder memory
  blow-up) until the package format migration to ruzstd >= 0.9.1 (#969).
- The `runtime-package-archive` and `runtime-catalog` concepts, the
  `runtime-packages` and `hermes-package` guides and the
  `runtime-package-recovery` runbook describe it.

### 2026-10-13, package archive format on ruzstd 0.9.1, #969

- Package archives are encoded and read with `ruzstd` 0.9.1, which fixes
  RUSTSEC-2026-0344; the `.cargo/audit.toml` ignore is gone. The encoder writes
  other bytes than 0.9.0 for package-sized inputs, so this is a format
  cut-over: 0.35 refuses archives built before it (including the 0.34.x
  release archives) and 0.34.x refuses archives built by 0.35. Installed
  packages keep working across the upgrade, because the registry never
  re-reads archive bytes. `NonCanonicalCompression` names the rebuild.
- An encoder-drift guard pins the digests of a large generated sample and of
  the released v0.34.2 Claude package's content under the current encoder, and
  a test pins that the v0.34.2 archive is refused.
- The release upgrade test takes the previous release's archive digest from
  its raw bytes and its descriptor from a plain decode, and after the upgrade
  the head links a probe package directory, so its daemon installs an archive
  of the head's format next to the pinned package.
- `concepts/runtime-package-archive.md` describes the format generations.

### 2026-10-13, verify-inventory checks package digests before decoding, #972

- `cargo xtask release verify-inventory` takes a required `--anchor <file>`
  and refuses with a trust-anchor mismatch when any daemon archive ships
  another anchor, before it verifies the catalog or reads a package. Each
  top-level package archive is then compared with the digest of the catalog
  verified under that anchor before it is decompressed, so a tampered package
  is refused as a package-archive mismatch without reaching the decoder
  (`concepts/release-bundle.md`).

### 2026-10-13, doctor hints for unloadable packages, #991

- `pohunek plugin profile list` reports a pinned profile whose pinned digest is
  installed but cannot be loaded as `package_unavailable`, when the pin names
  that digest's package. The detail names `pohunek plugin doctor` only; the
  migration is not offered because the pin already names the digest. A
  loadable package that serves another runtime, or a pin naming another
  package than the digest's, is still `needs_migration`.
- An unpinned profile over an official alias (`codex`, `claude`, `hermes`)
  whose official package (`pohunek.runtime.<alias>`, matched by package id) is
  installed but was left out of the runtime registry after a rebuild is refused with `runtime_incompatible` (it was
  `runtime_not_installed`). Its recovery names `pohunek plugin doctor` and the
  migration after the repair, not the install, which the package's root or
  identity check refuses. The refusal is decided from the package report the
  registry rebuild records; no protocol code was added.
- The runtime packages guide, the runtime package recovery runbook and
  `docs/public-api.md` list the new states and refusal.

### 2026-10-12, built-in Codex removed, #145

- The daemon compiles no Codex in: the official `pohunek.runtime.codex`
  package, installed from the release catalog, is the only source of `codex`.
  On a host without it, a bare `codex` stays `agent_profile_not_found`, an
  unpinned `base = "codex"` host profile and `integration.install` for
  `codex` answer `runtime_not_installed`, and each recovery hint names
  `pohunek plugin install runtime/packages/codex.tar.zst --catalog
  runtime/runtime-catalog.json` (the profile hint then names `plugin profile
  migrate <name>`). The `agent_profile_not_found` hint of any other name lists
  `shell` or an installed runtime (`pohunek plugin list`) instead of fixed
  runtime ids.
- New `runtime/runtime_builtin_removed`: resume, fork and every mutation
  (input, attach, resize, rename, metadata) of a session launched from the
  built-in runtime of an official alias this daemon does not compile in
  (pinned, or a record without a launch binding) while no package serves the
  alias. Its hint names the package install and a new session. With the
  package installed, the live session can be used again and resume and fork
  answer `runtime_served_by_package`.
- `pohunekd upgrade-preflight` judges every live session's runtime source with
  the mutation guard, whatever its resume and fork capabilities: a session
  whose runtime resolves nowhere is `would_lose_recovery`
  (`runtime_source_not_served`), and its detail says every interaction is
  refused until the runtime (for a removed built-in, the official package) is
  installed.
- The release catalog lists the Codex package for the Linux x86_64 targets
  only, so a macOS daemon has no source of Codex (#929).
- `integration.status`, `integration.doctor` and `integration.uninstall` that
  name `codex` work without the package: the core-owned Codex handler keeps
  the config home of the earlier built-in, so leftover pohunek hooks are
  reported and removed, in the runtime's home and, with `profile` or
  `all_profiles`, in the homes of host profiles over `codex` (found from each
  profile's `base` and `[env]`, since such a profile does not resolve). Bare
  status and doctor cover only served runtimes.
- A foreground `codex` in a shell session and an unmanaged `codex` are
  recognized only through the installed package's detection manifest and
  `[transcripts]` table; without the package they are not observed as Codex.
- `daemon.doctor` checks embedded manifests only for `shell`, `claude` and
  `hermes`. `pohunek integration --agent` offers `claude` and `hermes` as
  built-in names; `codex` is accepted as a runtime id.
- Documented in `guides/codex-package`, `guides/runtime-packages`,
  `concepts/agent-profiles`, `concepts/sessions`, the
  `runtime-package-recovery` and `update-after-release` runbooks, the source
  map, `docs/install.md`, `docs/architecture.md`, `docs/cli.md` and
  `docs/public-api.md`.

### 2026-10-12, built-in parity goldens, #145

- `compat/codex/builtin-v0.34/` and `compat/claude/builtin-v0.34/` hold golden
  copies of the built-in Codex and Claude descriptors and detection manifests
  of release 0.34.2. The package tests compare the official packages with these
  goldens; the 0.34.2 descriptors declare no transcript tree. While the daemon
  embeds the built-ins, the tests also require the built-in manifests to equal
  the goldens byte for byte and the built-in descriptors to be the goldens
  followed by the package's transcript tree. Documented in the `codex-package`
  and `claude-package` guides and the source map.

### 2026-10-12, missing program before the version probe, #145

- `session.new`, `session.resume` and `session.fork` resolve the runtime's
  program before any version probe, for every runtime but a bare host shell
  (whose configured shell command its launch resolves), and answer
  `runtime/agent_binary_missing` when it does not resolve to an executable,
  before any session, worker, worktree or recovery write. That refusal's
  message and recover hint name only the program's file name. Only an
  executable that exists but that the probe rejects (another release,
  unparseable output, a failing or timed-out probe, an unknown parser) answers
  `agent_runtime_unsupported`. A missing Hermes executable, and a missing
  executable of a package runtime that declares a probe (the official Codex
  and Claude packages), therefore answer `agent_binary_missing`. Documented in
  `concepts/agent-profiles`, `concepts/sessions`, the
  `debug-session-runtime` runbook and `docs/public-api.md`.

### 2026-10-12, notification providers by runtime id, #145/#146

- Notification source ranking follows the hook schemas: a provider ranks as a
  provider hook exactly when a registered hook schema lists it as an identity
  provider (today `shell`, `codex`, `claude`, and `hermes`, matched
  case-sensitively). Hook admission on `notification.create` checks those
  providers against the session's hook schema and additionally admits a
  session's own runtime, which does not change its rank. Hermes and shell hook
  reports therefore rank above user/external reports: inside the debounce
  window a pending Hermes attention report is kept over a later user report
  for the same session, and inside the dedupe window it upgrades a projector
  record and dedupes against an earlier provider-backed record.
- The default notification policy has no per-provider entries; every provider
  uses the base `enabled` flags until an override is set. A policy file the
  daemon already persisted keeps the entries it holds, so on such a host a
  `--provider default` toggle does not reach `codex`, `claude`, or `hermes`
  until their own entries are changed too (`policy set --provider <runtime-id>`).
  The SDK testkit fixture daemon serves the same empty default.
- `notification.create` judges a session hook claim by the provider name the
  record is stored and ranked under, and refuses with `hook_not_admitted` a
  raw provider that only normalizes to a hook provider (for example
  `"hermes\u0007"` or `" codex"`), so such a spelling cannot bypass the
  session's hook schema.
- `pohunek notifications policy set --provider` accepts `default` or any valid
  runtime id, installed or not (for example `pi`); a new override starts from
  the base flags. Documented in `concepts/sessions`, the `debug-daemon`
  runbook, `docs/cli.md`, and
  `docs/public-api.md`.

### 2026-10-12, sessions pinned to an unserved runtime source, #145/#146

- A session is observed, resumed and forked only through the runtime source its
  launch pin names. A built-in pin is served only by a built-in of the same
  package identity the registry serves now; an official package that serves the
  alias, a built-in the daemon does not ship, or a package digest that is not
  installed never stands in. Resume and fork of a built-in session of an alias
  an official package serves fail with `runtime_served_by_package`, whose hint
  names `pohunek session new --agent <runtime>` and states that no session is
  rebound. A live session adopted at startup with such a pin is observed with
  the generic shell manifest (or its host profile's manifest override), its
  persisted input framing and its journaled hook schema; hook reports and
  processes naming its runtime are not attributed through the package, and
  stay unattributed until the next restart even when the pinned source is
  served again. A worker of a release before 0.34.0 journals no hook schema, so
  such a session with a journaled active identity is not adopted
  (`worker_identity_unverified` in the preflight, a `conflict` with
  `active_identity_provider_invalid` at startup). A recovery binding whose
  launch spec the migration left unresolved is completed only from the
  definition its pin names and otherwise stays unrepaired with a
  `native_recovery` warning. The upgrade preflight reports such a session
  `would_lose_recovery` with `runtime_source_not_served`. Documented in
  `guides/runtime-packages`, `concepts/runtime-package-archive` and
  `update-after-release`.

### 2026-10-12, built-in Claude removed, #146

- The daemon compiles no Claude in: the official `pohunek.runtime.claude`
  package, installed from the release catalog, is the only source of
  `claude`, as the Codex package is of `codex`. On a host without it, a bare
  `claude` is `agent_profile_not_found`, an unpinned `base = "claude"` host
  profile and `integration.install` for `claude` answer
  `runtime_not_installed`, and each recovery hint names `pohunek plugin
  install runtime/packages/claude.tar.zst --catalog
  runtime/runtime-catalog.json` (the profile hint then names `plugin profile
  migrate <name>`). The built-in runtimes are `shell` and `hermes`.
- A session launched from the built-in Claude of an earlier release (pinned,
  or a v0.33.0 record without a launch binding) answers
  `runtime_builtin_removed` on resume, fork and every interaction (input,
  attach, resize, rename, metadata) while no package serves `claude`; with the
  package installed the live session can be used again and resume and fork
  answer `runtime_served_by_package`. `pohunekd upgrade-preflight` reports
  such a session as `would_lose_recovery` (`runtime_source_not_served`)
  whether or not it could resume.
- The release catalog lists the Claude Code package for the Linux x86_64
  targets only, so a macOS daemon has no source of Claude Code (#929).
- `integration.status`, `integration.doctor` and `integration.uninstall` that
  name `claude` work without the package: the core-owned Claude handler keeps
  the config home of the 0.34 built-in (`CLAUDE_CONFIG_DIR`, else
  `~/.claude`), in the runtime's home and, with `profile` or `all_profiles`,
  in the homes of host profiles over `claude`. Install never resolves through
  it.
- New `configuration/integration_home_ambiguous_owner`: an integration request
  without `agent` that reaches one config home through one handler for
  several runtimes (a package declaring `claude-hook-v1` and Claude's
  `[config_home]` under another runtime id) attributes the home to none of
  them. Each runtime reports the error for it: a bare install fails,
  `all_profiles` lists it in `failed`, and status and doctor report the home
  unresolved. A request naming `agent` addresses only that runtime.
- A foreground `claude` in a shell session and an unmanaged `claude` are
  recognized only through the installed package's detection manifest and
  `[transcripts]` table; without the package they are not observed as Claude
  Code.
- `daemon.doctor` checks embedded manifests only for `shell` and `hermes`.
  `pohunek integration --agent` offers only `hermes` as a built-in name;
  `claude` and `codex` are accepted as runtime ids.
- New `runtime/integration_no_managed_runtime`: a bare `integration install`
  on a host where no served runtime has daemon-managed hooks; its hint names
  the official package install and then `integration install --agent
  <runtime>`. A bare install resolves every selected home before it writes,
  so an ambiguous home refuses the request with no home written. The status
  warning of an unresolved home carries the error's hint; the integration
  doctor reports an ambiguous home as `config_root_invalid` with a remediation
  naming `--agent`, and `daemon.doctor` as a warning.
- `--all-profiles` covers host profiles over a served runtime that do not
  resolve (unpinned over a package-served alias, or pinned to a version that
  is not installed): status, doctor and uninstall reach their own `[env]`
  home, and install lists them in `failed`.
- A shell session hosting an agent whose runtime is not served (a Claude
  identity reported by leftover hooks without the package) stays mutable:
  only the session's own runtime must resolve; a nested agent is checked
  against the runtime-id grammar.
- The `no_capable_agent` hint names the official `codex` or `claude` package
  install from a release archive, a supported `hermes` on the daemon's PATH, or
  `--agent` with a capable host profile.
- Documented in `guides/claude-package`, `guides/runtime-packages`,
  `concepts/agent-profiles`, `concepts/sessions`, the
  `runtime-package-recovery` and `update-after-release` runbooks, the source
  map, `README.md`, `docs/install.md`, `docs/architecture.md`, `docs/cli.md`
  and `docs/public-api.md`.

### 2026-10-12, Claude reporter templates, #146

- The Claude reporter scripts are core-owned templates with the
  `@POHUNEK_AGENT_ID@` and `@POHUNEK_AGENT_NAME@` placeholders, rendered by
  the Claude handler from the runtime id `claude` and the name `Claude` like
  the Codex scripts. The installed bytes are unchanged (recorded in
  `crates/daemon/src/integration/reporter_golden/claude-*.sh`), so installed
  integrations stay current. Documented in the runtime packages guide.

### 2026-10-12, upgrade test through the Claude package, #146

- The release upgrade test installs the official Claude package from the
  previous release's archive under its signed catalog, pins the fake-agent
  profiles with `plugin profile migrate`, and starts its session from the
  package; it asserts the preflight judges that session `adoptable` and that
  the store keeps the same package pin across adoption and `resume`.
  `scripts/upgrade-test` refuses a previous release without
  `runtime/packages/claude.tar.zst` (older than v0.34.2) or with an expired
  catalog. The `update-after-release` runbook describes moving Claude and Codex
  work onto the official package before upgrading to a release that does not
  serve the built-in runtime.

### 2026-10-12, Hermes gate and smoke from the package, #147

- Every `pohunek integration` result for Hermes reports `provenance`: the
  source the installed plugin's ownership marker records, as
  `{"source":"package","package_id":"pohunek.runtime.hermes","package_digest":"sha256:<hex>"}`
  or `{"source":"embedded"}`, and `null` when no managed plugin is installed
  (also after `uninstall`). The human form prints a `source:` line. Documented
  in the `hermes-operator` guide (regenerated Hermes skill).
- `cargo xtask hermes compatibility` takes `--bin-dir` (the directory of
  `pohunek`, `pohunekd`, and `pohunek-sessiond`) and `--package` (the Hermes
  runtime package archive, built by `scripts/build-hermes-package`) in place of
  `--pohunek-bin`. It copies the binaries into a private prefix with a
  throwaway trust anchor, signs a catalog for exactly that archive, starts the
  copied daemon, installs the package with `pohunek plugin install --catalog`,
  and fails unless install, status, and doctor report the archive digest as
  the provenance (`source=embedded` fails). `cargo xtask hermes
  throwaway-catalog` writes such a catalog and its anchor for the release
  smoke. `packaging/smoke-hermes-plugin-release` ships in the daemon archive
  and takes the extracted daemon archive, the package archive, the catalog, the
  anchor, and the Hermes executable. Documented in the source map.

### 2026-10-12, Hermes lock shape, #147

- `compat/hermes/compatibility-lock.json` has the official-package lock shape:
  `schema`, `package` (`pohunek.runtime.hermes`), `runtime` (`hermes`), an
  `upstream` object of kind `provisioner` that holds the release and its source
  provenance, `supported` (`[0.20.0, 0.20.1)`, equal to the package descriptor's
  version probe range) and `verified_with`; the launch contract is `launch`.
  `cargo xtask compat attest` and `compat verify` read it like the npm locks
  (`compat matrix-check` once `runtime-packages/hermes/` exists), and
  `compat stage-upstream` refuses it for having no `upstream.npm`.
  Documented in `concepts/upstream-staging` and `compat/hermes/README.md`.

### 2026-10-12, Hermes package in runtime-packages, #147

- `runtime-packages/hermes/` is the official Hermes runtime package:
  `runtime.toml`, `detect.toml`, the closed operator sidecar `operator.toml`
  and its payload in `operator/`. `compat/hermes/` holds the compatibility
  lock, the PTY goldens and the evidence notes. `cargo xtask hermes
  generate-skill` writes the operator skill and its checksum into the package.
- Releases build `pohunek-runtime-hermes-<version>.tar.zst` like every other
  official package. `compat/matrix.json` has Hermes rows for
  `x86_64-unknown-linux-gnu` and `x86_64-unknown-linux-musl`, so the signed
  catalog authorizes the reserved `hermes` id on those targets and every Linux
  daemon archive ships `runtime/packages/hermes.tar.zst`. The macOS daemon
  archive carries no runtime package (#929). The release-evidence `rows` and
  `smoke` jobs install Python and uv for a provisioner lock, and the archive
  smoke restores every staged runtime from an untouched copy and verifies it
  before each Linux daemon archive.
- The built-in Hermes runtime and the CLI's compiled operator payload stay as
  the source for a host without an installed, enabled and selected official
  package.
- The regenerated operator skill changes the operator payload digest, so an
  existing operator install reports `outdated=true` in `integration status`
  until `pohunek integration update --agent hermes` for its Hermes profile
  rewrites it.
- The Linux CI job `hermes-package` follows the runtime package selection,
  builds its own binaries and the archive with `cargo xtask package build
  --evidence-dir`, matches a verified release baseline digest, runs the
  compatibility gate and the real-Hermes package test, and uploads
  `package-evidence-hermes` and `package-junit-hermes`. The macOS Hermes job
  also runs when the selection did not succeed or selects Hermes.
- Documented in the new `hermes-package` guide, the `hermes-operator` guide
  (regenerated Hermes skill), the `runtime-packages` guide,
  `concepts/release-bundle`, the index and the source map, and in
  `runtime-packages/README.md`, `compat/hermes/README.md`, `docs/install.md`,
  `docs/architecture.md`, `docs/development.md`,
  `docs/runbooks/hermes-operator-plugin.md` and
  `.agents/instructions/verification.md`.

### 2026-10-12, Hermes release consumer driver, #147

- The release consumer suite has a `hermes` driver. It installs the Hermes
  package from the catalog, runs `integration install --agent hermes` into a
  private Hermes home and requires the install and status results to report
  `provenance` `source=package` with the archive's package id and digest, then
  drives a real pinned Hermes through one turn against a loopback provider,
  stops it and resumes it by the conversation id the plugin hook reported. The
  Linux Hermes package CI job (`hermes-package`) runs it in row mode on the
  archive built from `runtime-packages/hermes`, after restoring and verifying a
  pristine stage. Documented
  in `docs/development.md` ("Release consumer suite") and the source map.

### 2026-10-12, provisioned upstream staging, #147

- `cargo xtask compat stage-upstream` stages a lock whose `upstream.kind` is
  `provisioner`, a Python virtual environment at `venv/`: it runs the script
  `upstream.provisioner` names (only
  `scripts/<name>`, a regular executable file, never a link) in place at
  `<out>/<runtime>` with a cleared environment, links `bin/<binary>` to the
  entrypoint the script prints, copies the lock and script into `inputs/`,
  requires the entrypoint's first line to be exactly
  `#!<stage>/venv/bin/python` or `#!<stage>/venv/bin/python3` (uv writes the
  latter on macOS),
  writes `STAGE.sha256` and `STAGE.links`, and requires the banner as the first
  line of `--version`. A stage path at which uv would write a `#!/bin/sh`
  trampoline is refused before the script runs. `compat verify-stage` also
  refuses a provisioned stage whose `inputs/` differ from the committed files,
  a trampoline entrypoint, another interpreter and a moved stage. Hermes is staged this way; its
  stage is never moved. Hermes writes into its editable checkout on launch,
  and a daemon-launched session and the CLI's `-I` plugin probes write
  bytecode into it, so a stage is verified from a pristine copy before each
  use. The pinned Hermes CI jobs stage through the command, cache a copy
  taken before any consumer runs, run `verify-stage` on a cache hit, and
  restore and verify that copy again before each later consumer. Documented in `concepts/upstream-staging`,
  `compat/hermes/README.md` and `docs/development.md`.

### 2026-10-12, release baseline in CI package selection, #149

- The `package-selection` CI job downloads release `v<workspace version>`'s
  runtime catalog, attestations and package archives with `gh release
  download` and runs `cargo xtask package baseline --json`. A pull request
  skips a package job only when the package and the core are unchanged and the
  signed release verifies the package; a failed download makes every package
  missing and runs every job, and only an unreadable checkout fails the
  selector. Each package job requires its rebuilt archive to hash to a verified
  baseline digest; a difference fails the job as a non-reproducible build.
  Release workflows never consult a baseline. Documented in
  `concepts/runtime-package-archive` ("Release baseline") and
  `docs/development.md`.

### 2026-10-12, runtime package builder evidence, #149

- `cargo xtask package build --evidence-dir <D>` writes the builder evidence of
  an official package next to its archive: `<archive>.sha256`,
  `<rt>.manifest.json`, `<rt>.provenance-input.json` (source commit and Git
  tree, builder, archive entries, the lock's whole `upstream` object of any
  kind) and `<rt>.compat-vector.json` (the package half of a compatibility
  attestation),
  as deterministic JSON. A package tree, lock or matrix that differs from
  `HEAD`, a missing or mismatched lock and an evidence directory inside the
  package are refused with nothing written. The per-PR package jobs upload it
  as `package-evidence-<rt>`, the release build as `package-evidence`; it is
  not a release asset. Documented in `concepts/runtime-package-archive` and
  `concepts/release-bundle`.

### 2026-10-12, runtime-declared transcripts, #487

- A runtime descriptor may declare `[transcripts]` (`parser`, a compiled parser
  id, and `dir`, a plain relative path below `[config_home]`); the external
  observer takes each transcript root and its parser from it instead of naming
  Claude and Codex. The built-in and official `codex` and `claude` descriptors
  declare `jsonl-head-v1` with `sessions` and `projects`, so the observed roots
  are unchanged; a runtime without the table (Pi) contributes no root, and a
  tree that equals or nests with another runtime's is attributed to neither
  (warning `external.transcript_roots.ambiguous`, code
  `transcripts_ambiguous_owner`). An
  unknown parser, an unsafe `dir` or a table without `[config_home]` is
  `descriptor_invalid`. Documented in the `runtime-packages` guide, the
  `sessions` and `agent-profiles` concepts and the public API.

### 2026-10-12, single worker-instance marker, #493

- `POHUNEK_WORKER_INSTANCE_ID` is the only worker-instance marker the process
  inspectors, the runtime sweep, the managed Claude/Codex hooks and the Hermes
  reporter read. A live worker whose journal names a release before 0.33.1 (or
  none) marks its children with another name, so the upgrade preflight reports
  it `would_not_be_adopted` with `worker_marker_legacy`, and startup leaves it
  running as `incompatible` with the same reason; `session stop`, input,
  resize and attach on it keep the code `worker_protocol_incompatible` but name
  `worker_marker_legacy` in `msg` with a `recover` hint. A sweep never
  signals a worker child (`POHUNEK_WORKER_ID`, set only by a worker) that
  carries the swept session's `POHUNEK_SESSION_ID` but no worker-instance
  marker; a lifecycle hook the daemon runs for the session has no worker
  marker and is ignored. Such a child keeps the cleanup unconfirmed
  (`runtime_lost_cleanup_unconfirmed`, removal refused) and names such
  processes by pid in the `session.runtime.sweep_unmarked` WARN. The runtime
  inventory lists a refused worker as `incompatible` with the same reason. Installed hooks of the previous release differ from the
  shipped assets and are reported for reinstall. Documented in
  `update-after-release`, `debug-session-runtime` and `concepts/sessions`.

### 2026-10-12, resumable Pi forks, #546

- A runtime with `[native_reference] strategy = "assigned"` may declare
  `assign_fork = true` (only next to `[fork] supported = true`, otherwise
  `descriptor_invalid`). `session.fork` then generates a fresh reference for the
  fork and appends the rendered `launch_args` after the `[fork]` args; the fork
  holds it with provenance `assigned` from creation, so it resumes into its own
  conversation after a stop or a daemon restart. The official Pi package
  declares it from package version 1.0.1 (`pi --fork <source> --session-id
  <fork>`, verified against Pi 1.0.2, which writes the fork's
  `<time>_<fork>.jsonl` at once); `plugin update` installs 1.0.1 beside 1.0.0. The flag is
  frozen into the session's native launch spec (store schema 6, a no-op
  migration from 5), and `PackageRuntimeInfo` gains `fork_launch_args`, shown by
  `plugin inspect` as the fork's `then adds:` line. Documented in
  `guides/pi-package`, `concepts/sessions`, `concepts/agent-profiles`,
  `docs/install.md`, and `docs/public-api.md`.

### 2026-10-12, Pi dialogs, selectors and session-dir overrides, #547

- The Pi package (version 1.0.2) reads Pi's dialogs as `blocked`: an
  extension's select, confirm, input or editor dialog (also a permission check
  raised mid-turn), the project trust prompt at startup, the missing session
  cwd prompt and every login step. A body that holds a selector list (a cursor
  row and a row indented by two spaces) withholds `idle`,
  so the model, session, tree, fork and settings selectors match no rule; a
  quoted draft (`> text`) stays `idle`. Pi's own confirms drawn like an
  extension dialog (project trust, missing session cwd, "Summarize branch?",
  "Import session"), the `/trust` selector and the login steps read `blocked`
  even when the owner opened them. `scripts/tests/test_pi_detect_regex.py`
  runs the generator in CI and requires `detect.toml` to hold its output. The
  1.0.1 manifest read 93 of 120 captured dialog screens and 36 of 50 selector
  screens as `idle`. Screens of a real Pi 1.0.2 at widths 20 to 200 are in
  `compat/pi/screens/overlays/`.
- A file existence check may declare `store_env` and `store_max_depth` (a
  variable that names the store itself, followed by the check),
  `relocating_args` and `relocating_settings` (store moves the check cannot
  follow). `session.new`, `session.resume` and `session.fork` refuse a launch
  that moves the store out of reach with the new code
  `runtime/agent_native_store_relocated` and a hint naming the variable. Pi
  declares `PI_CODING_AGENT_SESSION_DIR`, `--session-dir` and the `sessionDir`
  setting of the agent directory and the project. A settings path that is not
  a regular file (a FIFO, a directory) is refused without blocking. Recovery
  runs the same refusal, so a `sessionDir` written after launch, or the loss
  of the variable the launch had, refuses resume and fork; there the hint says
  to undo that change (remove the setting, or restore the variable to the path
  the session was launched with and accept the profile change). A crash of the
  check (on recovery the whole check, Claude's transcript check included) is
  `daemon/native_store_check_task_panicked`. The keys are frozen into the
  session's launch spec (store schema 7, a no-op migration from 6).
  Documented in the `pi-package` guide, `concepts/sessions`, the
  `debug-session-runtime` runbook, `docs/public-api.md`, `docs/install.md` and
  the source map.

### 2026-10-12, Claude package detection rules, #613

- The official Claude package is version 1.0.1. Its detection manifest adds to
  the built-in one: the `◐`/`◑` running-turn title and the `esc to interrupt`
  footer read `working`, so a streaming reply reads working; the question
  form reads `blocked` when its footer wraps at 30 and 40 columns; the theme
  picker, the login method list and the folder trust dialog read `blocked`;
  the completed-turn line with ` · done <time>` is the completed-turn rule; the
  npm `claude.exe` process matches, and a `node`/`bun` script that merely names
  `claude` (`claude-companion.mjs`) does not. The built-in manifest is
  unchanged. The package tests enumerate these differences from the v0.34.2
  golden. Documented in the `claude-package` guide and the source map.

### 2026-10-12, coalition exclusion in the runtime sweep, #821

- The worker journals its kernel coalitions as the optional `worker_coalitions`
  (`<resource>:<jetsam>`, decimal; additive, no journal schema bump, so a worker
  of the previous release lacks it). On macOS the sweep uses them for a hidden
  process whose fork lineage is open (a launchd creator number, or a creator
  that exited): when the kernel puts the process in a resource and a jetsam
  coalition that both differ from the worker's, it cannot have descended from
  the worker and is ignored, not reported. A launchd job, a system helper such
  as `mdworker_shared` or `biomesyncd`, or another session's agent started after
  the worker therefore no longer leaves a removal or a lost-runtime cleanup
  unconfirmed. Equal, unreadable or missing coalitions prove nothing and keep
  the process a candidate; a lineage descendant whose coalitions differ is
  skipped, never selected. Nothing is signalled that was not before.

### 2026-10-12, the sweep waits for unreadable candidates, #821

- The runtime sweep no longer leaves a cleanup unconfirmed because of a hidden
  process that is only passing: when a pass signals nothing and every remaining
  candidate is an unreadable-marker process, the daemon re-reads the process
  table for up to the sweep grace (`sweep.grace_ms`) before it reports those
  candidates. A process caught between images, or an orphan of a creator that
  has just exited and is about to follow it, no longer blocks a removal or a
  lost-runtime cleanup; a candidate that outlives the grace stays listed and the
  cleanup unconfirmed, exactly as before.
- The wait is shared by every runtime one operation sweeps: the startup
  reconciliation, one background re-check of a session, and one removal or stop
  cleanup each wait at most one sweep grace in total for such candidates, so
  that wait adds at most one grace to startup readiness however many crashed
  runtimes a persistent candidate blocks; the runtimes decided after it stay
  lost with their cleanup unconfirmed.

### 2026-10-12, CLI session turn waits, #858

- `pohunek session wait <target>...` waits for turn events through
  `session.wait_turn` when no legacy flag is given, also with no flags at all:
  `--until` (comma list or repeated, default all of `turn_completed`,
  `agent_blocked`, `approval_required`, `exited`), `--after <cursor>`, and
  `--timeout <duration>` with a unit (`90s`, `5m`; default the daemon default).
  It takes up to 32 targets on one host; targets on different hosts, several
  targets in legacy mode, and legacy flags mixed with turn flags are usage
  errors before any request. `--json` prints the daemon result; the human form
  prints the event or reason, one `progress:` line per target, and a final
  `cursor:` line. Every reason exits 0. The legacy predicate wait is selected by
  any of its flags and is unchanged. Documented in `docs/cli.md`,
  `concepts/sessions`, the `debug-session-runtime` runbook, a manager-agent loop
  in the `agent-skill` guide (regenerated skill artifact), and a note in the
  `hermes-operator` guide that the plugin's wait tool is the short predicate
  wait (regenerated Hermes skill).

### 2026-10-12, notifications watch filters, #858

- `pohunek notifications watch` accepts `--session <id>`, `--kind <kind>`, and
  `--status <status>` (`--unread` is `--status unread`), with the values of the
  matching `notifications list` flags. The daemon subscription stays global;
  the filters run client-side on the record each `notification_created` or
  `notification_updated` event carries, on every host with `--all-hosts`, in
  human and JSON output. An update that marks an earlier `turn_completed`
  `acknowledged` therefore does not pass `--unread`. While any filter is set,
  `notification_deleted` events are dropped, because they carry only the
  notification id, and `--status deleted` is refused. Without filters every
  event is printed. Documented in the
  `debug-daemon` runbook, the `remote-hosts` guide, `docs/cli.md`, and
  `docs/public-api.md`.

### 2026-10-12, service.toml turn-wait timings, #858

- `service.toml` schema 4 adds `[waits]`: `turn_default_ms` (the timeout of a
  `session.wait_turn` call that names none, 300000 on fresh installs) and
  `turn_max_ms` (the ceiling a requested timeout may not exceed, 1800000).
  Both are whole milliseconds in `5000..=3600000`, and a default above the
  ceiling makes the daemon refuse startup. `pohunek service upgrade` migrates
  schema-2 and schema-3 files with the same backup and rollback transaction,
  assigning the defaults of the missing tables and keeping every recorded
  value; `config_schema_migration` reports `2` or `3`. Documented in
  `guides/setup`, the `update-after-release` runbook and `docs/public-api.md`.

### 2026-10-12, session turn waits, #858

- New protocol method `session.wait_turn` (Rust SDK `Client::session_wait_turn`)
  waits for the next `turn_completed`, `agent_blocked`, `approval_required`, or
  `exited` event of one or more sessions after an opaque cursor, bounded by an
  agent-chosen timeout (daemon default 5 minutes, ceiling 30 minutes). Results
  carry the next cursor and per-session progress; reasons are `event`,
  `timeout`, `cursor_reset`, and `targets_ended`. Turn events come only from
  admitted provider hook reports for held sessions and from the daemon
  projector, and are recorded after the attention debounce whether or not the
  notification policy keeps an inbox record; a `turn_completed` whose window
  ends while the session works is dropped as a stale stop. `host.inspect` advertises the method with
  `session_wait_turn_supported`. Documented in `concepts/sessions`, the `debug-session-runtime`
  runbook, and `docs/public-api.md`.

### 2026-10-12, TypeScript turn waits, #858

- The TypeScript SDK adds `client.sessionWaitTurn(params)` for
  `session.wait_turn`, on a dedicated connection whose deadline follows
  `timeout_ms` or, when it is omitted, `MAX_SESSION_WAIT_TURN_MS`; generic
  `call("session.wait_turn", ...)` takes the same path. `@pohunek/protocol`
  exports `MAX_SESSION_WAIT_TURN_MS`, `MAX_SESSION_WAIT_TURN_TARGETS`, and
  `MAX_SESSION_TURN_CURSOR_BYTES`. The testkit fixture daemon serves the method
  and adds `scenario.recordTurnEvent`. Documented in the `ts-sdk` guide,
  `concepts/sessions`, `sdk/ts/sdk/README.md`, and `docs/public-api.md`.

### 2026-10-12, subagent restart, Claude helper stop, main-turn snapshot and hook failure trace, #883

- A `SubagentStart` with a newer sequence for a terminal subagent reopens its
  record: `running` with a new revision, `finished_at_ms` cleared,
  `started_at_ms` kept; the next `SubagentStop` completes it. This tracks
  Claude background agents resumed with `SendMessage` or woken by their own
  background shell. A start for a running subagent is idempotent.
- A subagent record's phase is the phase implied by the highest-sequence
  claim the worker admitted for its id, for every provider. A newer start for
  a running record or a newer stop for a terminal one is ignored but its
  sequence is persisted in the journal, so a delayed older claim cannot reopen
  or complete the record; a repeated Codex per-turn stop on a finished child
  only advances that sequence.
- `identity-subagent-v1` lists `claude` as a provider whose stop is admitted
  only after a recorded start. Claude's prompt-suggestion helper stop after
  every main turn creates no row, changes no count and evicts no history. The
  worker remembers its sequence in an in-memory set of at most 64 stops, drops
  an entry once a start for that id applies, and ignores (`stale_sequence`) a
  delayed start that is not newer than the remembered stop. A Codex stop
  without a start records a completed subagent (#916).
- The worker logs every ignored subagent claim as
  `worker.subagent.claim.ignored` (`duplicate_start`, `stop_without_start`,
  `stale_sequence`, `not_running`; INFO, hook answer `ok: true`) and every
  refused one as `worker.subagent.claim.refused` (`capacity`; WARN, hook
  answer `ok: false`).
- The Claude state hook runs on the main-agent `Stop` (a second managed `Stop`
  entry beside the notify hook) and sends the worker a `subagent_snapshot`
  claim with only the `id`, `type` and `status` of each `background_tasks`
  entry. It reads at most 1 MiB for this action (64 KiB for the others) and
  sends nothing for a `Stop` with a non-empty `agent_id` or a missing, invalid
  or over-256-entry list. `identity-subagent-v1` admits the snapshot.
- The worker reconciles the rows of the same reporting process with an older
  sequence and settles only rows whose end the snapshot proves: a running row
  missing from the snapshot whose newest listing by the reporter falls within
  its run and is older than the snapshot is `completed`, and any other missing
  running row is `completed` only when no task that can host an unlisted agent
  (any type except `shell`, `monitor` and `MCP task`) is listed and the
  reporter's newest snapshot is older than this one and newer than the row,
  because Claude builds the listing before the hook reads its clock. Only that
  newest evidence is kept, so a snapshot older than it, delivered out of
  order, settles nothing from it. A listed row,
  running or terminal, is left unchanged, so a fast agent's own stop completes
  it and a self-woken agent reopens through its own start; a completed row keeps its
  own sequence, so a resume start ordered before the snapshot still reopens
  it. It logs `worker.subagent.reconciled` (`snapshot_absent`) and
  `worker.subagent.snapshot.applied` with the task count `tasks`, the `hosts`
  flag and the row counts `listed`, `terminalized` and `deferred`. A
  never-listed row settles at the earliest at the second main-turn end after
  its start; a row whose reporter never ends another main turn stays
  `running` until the runtime ends (`lost`). Codex has no snapshot (#916).
- The sequence contract names the clock the Codex and Claude hooks read:
  `time.clock_gettime_ns(time.CLOCK_MONOTONIC)`, system-wide, because
  `time.monotonic_ns()` is defined only within one process.
- Once a Codex or Claude state hook has seen `POHUNEK_ENV=1` and a session
  id and started `python3`, it records every reason it fails to deliver a
  report as one line in the hook failure trace `pohunek-hooks.jsonl` in the
  pohunek log directory: `input_too_large`, `input_invalid`, `no_snapshot` (with
  `detail` `subagent_stop`, `tasks_missing`, `tasks_invalid` or
  `tasks_over_bound`), `worker_socket_missing`,
  `worker_instance_missing`, `agent_pid_invalid`, `agent_identity_unavailable`,
  `worker_unreachable`, `worker_timeout`, `worker_closed`, `worker_refused`,
  and `daemon_socket_missing`, `daemon_unreachable`, `daemon_timeout`,
  `daemon_closed`, `daemon_refused` and `daemon_protocol_invalid` for the
  daemon fallback. A line is one JSON object of at most 512 bytes with `ts`,
  `session`, `provider`, `action`, `reason` and an optional fixed `detail`
  code, and never carries payload content, input ids, task data, paths or
  environment values. The worker injects the reserved `POHUNEK_HOOK_TRACE_PATH`
  and `POHUNEK_HOOK_TRACE_MAX_BYTES` (1 MiB); the hook traces only when both
  are valid, writes its lines at exit under an exclusive lock that it tries
  without blocking (at most 5 attempts, 5 ms apart, else the run's lines are
  dropped), opens the file
  with `O_NOFOLLOW` and mode `0600`, writes only to an owner-private regular
  file of the user with one link, and rotates it once into
  `pohunek-hooks.jsonl.1`, so the trace holds at most 2 MiB. Tracing never
  changes the hook's exit code or output, a report delivered on its first
  route writes no line, and a hook without `python3` writes no trace.
- `POHUNEK_INTEGRATION_VERSION` is 13. `SubagentInfo` and the public wire
  protocol are unchanged; the private worker hook protocol carries
  `subagent_snapshot`. Documented in `concepts/sessions`, the `claude-package`
  and `codex-package` guides, the `debug-session-runtime` and
  `update-after-release` runbooks, the `runtime-packages` guide,
  `docs/architecture.md` and
  `docs/public-api.md` (hook schemas, `SessionInfo.subagents`,
  `subagent_state`, Provider Notification Hooks, Hook failure trace,
  Active-Agent Hook Payloads reserved environment, Claude notification hooks,
  integration version).

### 2026-10-12, background work snapshot in the Claude hook, #890

- `POHUNEK_INTEGRATION_VERSION` is 14. The Claude `stop` hook forwards each
  background task's sanitized `label` (every type), `program` (`shell` only,
  the command word's basename) and `agent_type` (`subagent` only) in the
  `subagent_snapshot` claim. The command and its arguments are never forwarded;
  the label and program limits come from worker-injected environment variables.
  The `session` hook forwards `session_source` (`startup`, `resume`, `clear`,
  `compact`) in its identity report.
- Documented in the `claude-package` guide. Concept and CLI pages follow with
  the later slices of #890.

### 2026-10-10, macOS 27 withheld environments, #790

- On macOS 27 the kernel withholds the environment of restricted Apple platform
  binaries (`/bin/sh`, `/bin/zsh`, `/bin/sleep`). The Darwin inspector now reads
  such a process as unobservable instead of unmarked, so a lost-runtime sweep
  lists every one of them as an unreadable candidate and the cleanup stays
  unconfirmed (`session rm` refuses until they are inspected or
  `--accept-unconfirmed-cleanup` is given). The runbook `debug-session-runtime`
  names the case.

### 2026-10-10, fork lineage decides withheld environments, #795

- The runtime sweep decides macOS 27 platform binaries by fork lineage instead
  of listing each as an unreadable candidate. The kernel serves a boot-wide
  creation number for every same-user process, withheld environment or not, and
  records the creation number of the creator. That creator number is rewritten
  to launchd's when the process re-executes after being reparented, so a
  launchd creator is ambiguous and never excludes a process. The worker journals
  its own number as the optional `worker_spawn_id` (decimal string, no schema
  bump), and the daemon gives it to every journal-backed sweep only when the
  journal's boot identity is the current boot's. A process the worker reached
  through its creators is reaped like a marked one; a process created before the
  worker, or under an older non-launchd creator, is ignored and not reported;
  every other hidden process (created after the worker by launchd, a re-executed
  orphan, one whose creator exited after the worker started) stays an
  unreadable candidate and the cleanup unconfirmed. After a lost runtime on
  macOS 27 the runtime's own processes are reaped without
  `--accept-unconfirmed-cleanup`; the flag may still be needed for the
  remaining candidates, which the refusal lists by pid and command name, and
  for a runtime whose worker journaled no creation number (started by the
  previous release). Linux keeps its start-time ordering. Documented in the
  `debug-session-runtime` runbook, `concepts/sessions`, `concepts/architecture`
  and `docs/cli.md`.

## 0.34.0

### 2026-10-08, digest-bound release evidence, #150

- The Release workflow is rewired: producers upload workflow artifacts only,
  the reusable `release-build.yml` and `release-evidence.yml` build the
  packages and run the compatibility rows, provenance, catalog signing and the
  archive smoke, and a single `publish` job creates a draft release, uploads
  and verifies the complete inventory and then publishes it. `ci.yml` rehearses
  the same flow on pull requests with a throwaway key.
- `packaging/smoke-archive` runs a finished daemon archive in a network- and
  PID-isolated namespace: it verifies the staged upstreams, installs every
  shipped package from the archive's own signed catalog and anchor, and runs
  the real-runtime consumer suite against the archive's binaries.
- `cargo xtask compat stage-upstream|verify-stage` install and verify the pinned
  upstream runtime releases from `compat/<rt>/npm` lockfiles with an integrity
  per package; the locks gain `integrity`, `scripts` and `version_output`. The
  concept page `upstream-staging` describes the stage layout and its POSIX
  verifier.
- `cargo xtask release assemble|verify-inventory` builds and checks the release
  bundle from the producer artifacts: it recomputes every digest, verifies the
  attestation of each matrix row, signs the schema 2 catalog and rebuilds the
  daemon archives with a `runtime/` directory. `packaging/release-policy.json`
  is the single source of the expected inventory; the concept page
  `release-bundle` describes the layout, the macOS-without-packages rule and
  the inventory the publisher verifies.
- Runtime catalog schema 2: a signed `release` block (version, commit, binary
  sets per target) and, per entry, `runtime_api` and per-platform attestation
  digests; the signing domain separator is v2, schema 1 documents are refused.
  The daemon does not enforce the new fields yet.
- `cargo xtask compat attest|verify|matrix-check`, the canonical binary-set
  digest and `compat/matrix.json` (runtime x target rows, suite version)
  define the compatibility attestation each release row emits; the new concept
  page `release-attestation` describes the tuple and the trust model.
- The release consumer suite (`crates/cli/tests/release_consumer.rs`) runs one
  runtime out of process through the exact release binaries and writes the
  consumer report that `compat attest` consumes.

### 2026-10-08, digest-bound release evidence, #150

- Runtime catalog schema 2: a signed `release` block (version, commit, binary
  sets per target) and, per entry, `runtime_api` and per-platform attestation
  digests; the signing domain separator is v2, schema 1 documents are refused.
  The daemon does not enforce the new fields yet.
- `cargo xtask compat attest|verify|matrix-check`, the canonical binary-set
  digest and `compat/matrix.json` (runtime x target rows, suite version)
  define the compatibility attestation each release row emits; the new concept
  page `release-attestation` describes the tuple and the trust model.

### 2026-10-08, digest-bound release evidence, #150

- Runtime catalog schema 2: a signed `release` block (version, commit, binary
  sets per target) and, per entry, `runtime_api` and per-platform attestation
  digests; the signing domain separator is v2, schema 1 documents are refused.
  The daemon does not enforce the new fields yet.

### 2026-10-08, production catalog trust anchor is checked in

- Decision: the release trust anchor `runtime-catalog-anchor.json` has two
  roots, both valid from 2026-10-08T00:00:00Z: the CI secondary root
  (`e68204fe...cd771`, until 2028-10-08) signs routine release catalogs and the
  offline primary root (`f52cf66e...989fe`, until 2036-10-08) signs only CI-key
  endorsement and CI-revoking catalogs. The CI root is rotated before its
  `not_after` by a primary-endorsed `key_chain` record and a new anchor in the
  next release.
- The finished anchor is checked in at `packaging/runtime-catalog-anchor.json`
  from public key files under `packaging/catalog-trust/`, with a test that
  regenerates it through `catalog anchor` and requires byte equality, so the
  shipped file is reproducible from reviewed public inputs. The runtime catalog
  concept page names the roots, windows and rotation rule (#655).
- Daemon release archives carry the anchor at the archive root beside `pohunekd`;
  CLI and relay archives carry none, and staging a daemon archive without the
  checked-in anchor is refused.
- The installer copies the anchor into the version directory beside the daemon, so
  the `catalog_trust_anchor` check is `ok` after a release install; an invalid
  staged anchor fails the install before anything is published, and a different
  anchor on republish is a version conflict.

### 2026-10-08, catalog anchor writes several roots

- `cargo xtask catalog anchor` takes a repeatable `--root
  <public-key-file>:<not-before>:<not-after>` instead of the single-key
  `--public-key-file/--not-before/--not-after` flags, so one anchor lists the
  offline primary root and the CI secondary root (owner decision on #150), each
  with its own window, plus the revoked key ids. Root count, repeated keys and
  empty windows are refused by the anchor validation with no file written; the
  output is sorted by key id. The runtime catalog concept page states the form
  and the custody roles (#650).

### 2026-10-07, stop and remove need no runtime definition

- `session.stop` and `session.remove` no longer require the session's agent
  runtime to resolve, so the owner can end the worker of and delete a session
  whose runtime is not installed or whose recorded kind is a historical label.
  Resume, fork, input and every other mutation stay refused with
  `runtime_not_installed` or `agent_kind_unsupported`; external sessions stay
  read-only. The public API reference and the agent-profiles concept page state
  the rule.

### 2026-10-07, outdated integration hook assets are flagged after an upgrade

- Decision: after a daemon upgrade the managed hook assets are flagged loudly and
  reinstalled by one documented owner command; the daemon and the installer never
  rewrite files in an agent's config home on their own, because those homes are
  user-owned and an install also edits the provider's registration files.
- Claude and Codex status already compared the full installed script with the
  embedded one, so content drift at an unchanged version marker was reported as
  outdated; the doctor classifies it as `asset_modified`. Hermes compared the
  installed plugin only with the checksums its own ownership marker recorded, so
  an untouched install from an older release passed. Hermes status now reports
  `outdated`, and the Hermes doctor has an `asset_current` check (16 checks).
- A launch (new, resume or fork) whose agent has outdated Claude or Codex hook
  assets carries a session warning of the existing `hook` kind naming the install
  command. Decision: no new `SessionWarningKind`, because warnings are persisted
  in the session record and decoded as a closed enum by released clients and by
  an older daemon reading the store, so a new variant would need a protocol and
  store schema bump with an adapter; `hook` already means a hook that could not
  do its job. The warning is recomputed at each launch, so it stays current. The installer wrapper prints the doctor and
  install commands after a successful install or upgrade, and the update runbook
  has a "Managed hook assets after an upgrade" section.

### 2026-10-07, package test daemons use the test-host process view

- The shared package test harness builds its daemon with
  `SessionRegistry::new_production_with_inspector` and the test-host process
  view, so an unreadable same-user process of a loaded test host no longer makes
  a session removal refuse. Production daemons keep the real host view.

### 2026-10-07, Claude hook reporter behind a wrapper shell

- The managed Claude hook scripts skip a wrapper shell when they pick the process
  that reports: Claude runs hooks as `/bin/sh -c`, and where that is dash the
  shell stays between Claude and the script, so the worker rejected the
  SessionStart report and no native reference was recorded. The Claude package
  guide records the finding.

### 2026-10-07, Codex conversation id becomes the native reference

- The session worker verifies a launch claim from a provider-named direct child
  of the launch process in the provider's hook-helper role (`codex app-server`), so the conversation id Codex reports from its
  `app-server` child becomes the session's native reference and `session resume`
  works. The sessions concept page states which process may report the id, and
  the Codex package guide replaces its known-gap statement with the verified
  behavior.

### 2026-10-07, Claude Code runtime package source

- Added the Claude Code runtime package guide and the package source
  (`runtime-packages/claude`, `compat/claude/compatibility-lock.json`,
  `compat/claude/screens/`): the descriptor and detection manifest equal the
  built-in Claude files, plus a `semver-line-v1` probe for `<release> (Claude
  Code)` from 2.1.289. The package can be served as the official `claude` runtime
  only through a signed catalog, no release catalog or signing key exists yet,
  and the built-in Claude runtime stays in the daemon. The guide records the
  first-run state files of a Claude home, what was verified against a real
  Claude Code 2.1.289 (hooks from the launched process, resume and fork argv,
  subagent hooks) and the gaps found: the working title uses a glyph no rule
  names, narrow question forms and the trust dialog are not classified, and a
  forked session keeps its source's native reference so its own conversation id
  is rejected.
- The source map lists the package source, the lock, the screens, the tests, the
  Messages stub, the shared process guard and the `claude-package` CI job.

### 2026-10-06, Codex hook reporter ancestry

- The real-Codex hook test requires the reporting process to descend from the
  launched process instead of being its direct child, because an npm install
  launches Node, then the native binary, then the app-server. The guide records
  the observed process tree of both installs and which processes the package
  matchers accept.

### 2026-10-06, Codex package tests install the package

- The Codex package tests install the built archive through a signed catalog
  with a throwaway key and trust anchor, so the real-Codex tests launch through
  the installed package and its version probe, and an always-running test drives
  that probe with unsupported and supported banners. The fixture kills every
  process it started (worker, Codex, detached app-server) on success and on
  failure. The guide and the package README state that the package is official
  only through a signed catalog and that no release catalog or key exists.

### 2026-10-06, trust anchor ACL policy

- The catalog trust anchor and the catalog signing key file are judged on macOS
  extended ACLs as well as mode bits, through the shared
  `pohunek_platform::filesystem::acl_grants_change` (anchor: no allow entry that
  lets another principal change the file) and `acl_grants_access` (signing key:
  deny-only ACLs only). An unreadable ACL fails closed. Documented in the
  runtime catalog concept.

### 2026-10-05, Codex runtime package source

- Added the Codex runtime package guide and the package source
  (`runtime-packages/codex`, `compat/codex/compatibility-lock.json`,
  `compat/codex/screens/`): the descriptor and detection manifest equal the
  built-in Codex files, plus a `semver-line-v1` probe for `codex-cli 0.160.x`.
  The package can be served as the official `codex` runtime only through a signed
  catalog, and no release catalog or signing key exists yet. The guide
  records what was verified against a real Codex 0.160.0 and two gaps: the real
  folder-trust dialog wording is not matched by `workspace_trust_prompt`, and
  Codex runs its hooks from an app-server process below the launched one, so the
  hook-reported conversation id is not recorded as the native reference.
- The source map lists the package source, the lock, the screens, the tests, the
  Responses stub and the `codex-package` CI job.

### 2026-10-05, reporter templates

- The Codex reporter scripts are core-owned templates with `@POHUNEK_AGENT_ID@`
  and `@POHUNEK_AGENT_NAME@` placeholders, rendered from the runtime's id and
  display name before staging. Rendering refuses a value outside the safe
  character set. The installed bytes are unchanged, so trust hashes and
  installed integrations are unaffected. Documented in the runtime packages
  guide and the source map.

### 2026-10-05, catalog trust anchor

- The daemon reads its catalog trust anchor from `runtime-catalog-anchor.json`
  beside its executable (public keys, windows, revoked key ids), with an
  integrity policy on the file and its directories. A missing file keeps
  `official_trust_unavailable`; a file or location that cannot be trusted gives
  the new `official_trust_anchor_invalid` and a failing `catalog_trust_anchor`
  doctor check, while the daemon keeps serving local trust. `cargo xtask catalog
  build|sign|verify|anchor|public-key` builds, signs (with an owner-private key
  file named by path) and verifies catalogs and writes anchor files. No key is
  shipped or compiled in; custody and release staging stay with #150. Documented
  in the runtime catalog concept, the runtime packages guide, the public API
  reference and the source map.

### 2026-10-05, line version probe

- Runtime descriptors can declare `version_probe = { parser = "semver-line-v1",
  args, min, below, line }`, where `line` is a literal template
  (`codex-cli {version}`, `{version} (Claude Code)`, `Hermes Agent v{version}
  {annotation}`) the first output line must match, so the official runtimes'
  real `--version` banners are readable by a package descriptor. Pre-release
  suffixes never match. Templates are validated with the package. `semver-v1`
  is unchanged. Documented in the public API reference, the agent profiles
  concept and the source map.

### 2026-10-05, official runtime aliases

- A catalog-authorized official package may serve `codex`, `claude` or `hermes`
  in place of the built-in runtime; local, linked and explicit-digest packages
  and the shell stay refused. Disabling or uninstalling the package returns the
  alias to the built-in. A session launched from the built-in runtime is refused
  resume and fork with the new `runtime/runtime_served_by_package` error while a
  package serves its runtime, keeping its binding. The runtime packages guide,
  runtime catalog and archive concepts and the public API describe it.

### 2026-10-05, preflight hook schema

- The upgrade preflight resolves the hook schema of a worker whose journal
  carries none from the runtime definitions (built-in runtimes and the package
  store, read-only), so a live agent session that reported its active identity
  is adoptable. `worker_identity_unverified` remains only for a runtime whose
  definition cannot be read.

### 2026-10-05, config-home id and observer roots

- `host.inspect` runtime entries may carry `config_home_id`, an opaque keyed
  identifier of the config home a launch of the entry gives its agent (bare
  runtimes that declare `[config_home]` and each profile), so clients group
  profiles by account without learning a path. External observation now watches
  the transcript tree of every distinct config home of the host, re-read on every
  pass, instead of one root per provider taken from the daemon's own environment.
  The agent profiles, sessions and secrets pages and the public API describe it.

### 2026-10-05, config homes

- A runtime descriptor may declare its config home in `[config_home]` (a
  variable name and a home-relative default); the built-in `claude` and `codex`
  declare `CLAUDE_CONFIG_DIR` / `.claude` and `CODEX_HOME` / `.codex`, moved out
  of code. One resolver gives the directory a launch would give the agent: the
  variable from the daemon's base environment overridden by the profile's
  `[env]`, else the default below `HOME`. A value that is not absolute is
  refused, never expanded. The daemon's own process environment no longer steers
  install or status, so they agree with the launched agent.
- `integration.install`, `status`, `doctor` and `uninstall` accept `profile` and
  `all_profiles` (local control socket only), report the `home` of each result,
  run one transaction per distinct home and list a failing home in `failed`.
  `pohunek integration` gains `--profile` and `--all-profiles`. The agent
  profiles page starts the subscription-switching guide, the public API, CLI,
  runtime packages and secrets pages describe the surface.

### 2026-10-05, upgrade test

- CI upgrades a session started on the previous release's published binaries
  to the current build through `pohunek service check` and `service upgrade`
  and asserts the session survives (`scripts/upgrade-test`, the `upgrade`
  workflow, and `release.yml` before any publishable binary is built). The
  update-after-release runbook and the source map describe it.

### 2026-10-05, frozen profile revision

- A session launched from a host profile freezes the profile's keyed revision
  into its resume binding (store schema 3, optional `profile_revision`).
  `session.resume` and `session.fork` resolve the profile once and relaunch only
  while the revision matches: an edited profile or a legacy session fails with
  `agent_profile_changed`, a missing one with `agent_profile_missing`, and an
  unreadable key with `agent_profile_revision_unavailable`. The owner's
  `accept_profile_change` (`--accept-profile-change`) relaunches under the
  current profile and re-freezes it; `session.resume` still accepts a bare
  session id, and the decision is honored on the local control socket only
  (`agent_profile_change_local_only`). The profile environment now travels in a
  redacting `LaunchEnv` carrier. The public API, CLI, architecture, secrets and
  agent profile docs describe the behavior.

### 2026-10-05, hook schema gaps

- A hook schema now declares the subagent sequence rule next to the subagent
  fields, and a schema without the rule admits no subagent record. The daemon
  import applies the schema's ancestry matcher to identities and its field and
  outcome set to subagents. The integration update check derives the operations
  of the staged asset set from the staged registration and the embedded scripts'
  action tables. The public API and the sessions and runtime packages guides
  describe the rules.

### 2026-10-05, compatibility-gated selection

- A package version whose integration (handler id and hook schema id, or none)
  differs from a version of the same package that a live, lost or resumable
  session or a host profile pin still references stays installed but unselected:
  `package.select` is refused with `package_integration_incompatible`,
  `package.install` with `select: true` installs it unselected, and
  `package.list`, `inspect` and `doctor` report `selection_blocked`. The state
  is derived from the registry and the retention scan, clears when the last
  reference is gone, and never selects the package on its own. The runtime
  packages guide and the public API describe the rule, `PackageRuntimeInfo`
  gained `hook_schema`, a profile pin of an incompatible version is refused, a
  launch that raced a select gets `runtime_package_changed`, and the
  integration update path checks the asset set against the schemas of retained
  versions as well.

### 2026-10-05, integration handlers

- Integration install, status, doctor, and uninstall dispatch through the
  compiled handler a runtime definition names (`integration.handler`) instead of
  the runtime id. The runtime packages guide and the public API describe the
  closed handler set, the staged update transaction (stage, compatibility
  check, atomic activation, rollback to the exact prior tree), the
  `integration_update_incompatible` error, and that `hermes-hook-v1` is
  registered with its lifecycle in the CLI. The source map lists the handler
  sources. `pohunek integration --agent` accepts any
  runtime id (built-in names unchanged), and status and doctor recovery commands
  name the runtime that was addressed.

### 2026-10-05, upgrade preflight

- The update runbook describes the read-only upgrade preflight that
  `pohunek service check|upgrade` run with the new binaries: the store dry run,
  the per-session verdicts (`adoptable`, `would_lose_recovery`,
  `would_not_be_adopted`) and their reason codes, what it cannot see, the error
  codes `service_upgrade_sessions_at_risk`, `service_upgrade_store_unusable` and
  `service_upgrade_preflight_failed`, and that `--accept-runtime-loss` is the
  one consent flag shared with the legacy migration path.
- The CLI reference, the setup guide, the macOS runbook, the session-runtime
  runbook and the public API cross-reference it.

### 2026-10-05, hook schemas

- The hook schema is enforced on the public socket (`session.report_agent`,
  `session.release_agent`, `session.report_native_id`, hook-claim
  `notification.create`) as well as on the worker socket.

- Runtime descriptors name a core-owned hook schema next to the integration
  handler (`[integration] handler`, `hook_schema`). The runtime packages guide
  and the public API document the closed schema set (`identity-v1`,
  `identity-subagent-v1`), the install-time refusals, and that a runtime without
  an integration accepts no hook report. The sessions concept describes how the
  schema reaches the worker, is journaled, and validates daemon imports,
  including the re-projection of a worker that journals no schema.

### 2026-10-05, Pi detection and probe PATH

- The Pi package guide describes detection as one bottom-anchored editor frame
  (upper border, draft, lower border, footer) read for both states, with busy
  borders recognised at every terminal width (their closing rule can be one
  column), the busy indicators (`Working`, compaction, retry), the 20-column
  floor for idle, the rule that draft and transcript text never decides, and
  that the working and idle rules cannot both match. It
  also states that the version probe runs under the launch `PATH`, profile
  override included.

### 2026-10-05, client-side protocol window

- The Rust client and the CLI advertise the protocol window `3..=4`
  (`CLIENT_PROTOCOL_VERSIONS` is `SUPPORTED_PROTOCOL_VERSIONS`) and translate
  through the `v3` adapter against a daemon of the previous release, so a
  staggered multi-host upgrade no longer needs one pass for them. A method new
  in the current protocol fails on the client with `daemon/daemon_protocol_too_old`
  (host, daemon protocol, required protocol, upgrade hint); an untranslatable
  payload fails with `daemon/version_translation_failed`. Discovery classifies
  peers for the asking client's range. The TypeScript SDK advertises the same window
  and carries a port of the adapter (`sdk/ts/sdk/src/compat.ts`) with a typed
  `daemonProtocolTooOld` error; its key names and introduced-method list are
  generated from the Rust adapter. The update runbook gains "Mixed releases
  across hosts"; `public-api.md` and the architecture "Protocol window" section
  describe the client side. The source map lists the client fixture test.

### 2026-10-05, reported references supersede assigned ones

- A validated report replaces an assigned native reference: the sessions page,
  the public API reference and the runtime packages guide state that an
  `assigned` runtime with an integration handler and hook schema follows
  `/clear` and in-session resume, that the replacement sets the provenance to
  `reported` in the session, its record and its resume binding, that resume and
  fork then use the reported reference without the existence check, and that an
  assigned value never replaces a reported one. Report sequences are ordered
  per transport (worker claim or public report) and per runtime generation, the
  worker's verified launch process (not only the root child) is the process
  whose conversation switches count, and the session store schema is 4. The
  worker journals the launch process's latest reference apart from the claim
  lease, every replacement carries an ordering key, and a recovered session
  keeps the key of its record.

### 2026-10-04, upgrade window and store schema

- The update runbook states the upgrade window (release N carries N-1 for live
  workers, the worker journal and public-protocol clients; persisted state
  migrates from any older kept schema), the `metadata.jsonl.pre-schema-<old>`
  backup, and the recovery from a newer-schema refusal. The daemon debug
  runbook points at it, and the source map lists the schema and shape-guard
  sources.

### 2026-10-04, conflict watch and stop exit

- Documented the WARN logged for every `conflict`, `lost`, `reconnecting`, or
  `incompatible` classification, the background re-check of a `conflict` and
  what ends it, adoption of a live worker after an upgrade (a binding without a
  launch spec does not block it), and `session stop` of a `conflict` with its
  journal and job proof and error codes.

### 2026-10-04, public protocol window

- Documented the public protocol window: a daemon accepts protocol `3..=4`
  through shape-only edge adapters while clients advertise only their own
  version, `daemon.health` and `host.inspect` report the negotiated version, and
  the update runbook now says to upgrade daemons before their clients (a new
  client against an N-1 daemon remains #527). The source
  map lists `crates/protocol/src/compat/`.

### 2026-10-04, Pi runtime package

- Added the Pi runtime package guide: package source layout
  (`runtime-packages/pi`, `compat/pi`), explicit-digest install, the assigned
  `--session-id`/`--session`/`--fork` contract, the session-file existence check
  verified against Pi 1.0.2, detection facts, limits, and how CI keeps the
  descriptor, the supported range and the tests in sync.
- The source map lists the package sources, the compatibility lock, the real-Pi
  test and the `pi-package` CI job.

### 2026-10-04, data-driven version probe

- Runtime descriptors can declare `version_probe = { parser = "semver-v1", args,
  min, below }`: the daemon probes the program with the declared argv in the
  sandboxed probe environment and accepts a release in `[min, below)`, so a
  package moves its supported range without a daemon release. Documented in the
  public API reference and the source map.

### 2026-10-04, legacy resume binding migration

- Documented that the store migration maps v0.33.0 flat recovery fields and
  repairs v0.33.1 records that lost their native launch spec, and that an
  unrepairable record logs a WARN, carries a `native_recovery` session warning
  and is never resumed automatically. The public API lists the new warning kind.

### 2026-10-04, README and reference pages

- The README is an agent-focused entry point; the human reference lives in
  `docs/features.md`, `docs/install.md`, `docs/cli.md`, `docs/sdk.md`, and
  `docs/development.md`, which every release archive carries next to the
  README. The source map lists those pages, and the macOS install runbook names
  them among the archive contents.

### 2026-10-04, daemon package host

- Documented the daemon side of runtime packages: the `<state>/plugins` store,
  `PackageSource` loading, explicit reload, pin resolution by digest,
  verification before launch and integration changes, the
  `runtime_incompatible` error and retention-checked uninstall.

### 2026-10-04, runtime catalog

- Added the runtime catalog concept: the signed catalog that authorizes official
  runtime packages, canonical signed bytes, key rotation and revocation,
  anti-rollback, reserved runtime ids, and explicit-digest local trust. The
  source map lists the new `crates/package` files.

### 2026-10-04, runtime package archive

- Added the runtime package archive concept: the canonical deterministic
  `tar.zst` format, the strict reader's rejection rules, the named size limits,
  and `cargo xtask package build|verify`. The source map lists the new
  `crates/package` files.

### 2026-10-04, assigned native references

- Runtime definitions declare how core obtains the native session reference in
  a required `[native_reference]` table: `hook`, `assigned` or `none`. The
  public API reference and the sessions page state the corrected rule for
  runtime packages without an integration handler (resume and fork only through
  an assigned reference), the assigned launch template and existence check, the
  `assigned`/`reported` provenance, and the `agent_native_reference_missing`
  error. The agent-profiles page notes that a profile inherits an assigned
  base's assignment. The rule that a later reported reference supersedes an
  assigned one is not part of this change.

## 0.33.1

### 2026-10-03, native launch spec

- Replaced the profile `[resume] mode`/`ref_kind` keys and the `[fork]` table
  with a typed native-session launch spec: `[resume] reference_kind`, `args`,
  and optional `fork_args`, each argv with one whole-token `{reference}`.
  `fork_args` is accepted only on bases with compiled fork support (`claude`)
  until runtime packages declare their own; `codex` and `hermes` profiles that
  set it are rejected. `resumable = false` now also removes fork, since fork requires resume. The
  agent-profiles page documents the built-in specs, the profile form, and the
  `invalid_profile` rejections; the public API `capabilities` note and the
  sessions fork paragraph follow the frozen spec.

## 0.33.0

### 2026-10-03

- Documented the macOS release shape: `aarch64-apple-darwin` CLI and daemon
  archives are ad-hoc signed (`signing adhoc` in the `MANIFEST`), not notarized,
  and every release asset, including the `.sha256` checksum files, has a
  GitHub build-provenance attestation
  (`gh attestation verify <file> --repo zajca/pohunek`). The install-on-macos
  runbook covers the Homebrew formula (`zajca/pohunek/pohunek`, with
  `pohunek service install|upgrade|uninstall` around brew operations), the
  `curl -fLO` archive path, and troubleshooting for Gatekeeper on browser
  downloads and the Keychain re-prompt after an upgrade. The source map drops
  the Developer ID keychain and notarization scripts and describes
  `packaging/macos/sign`, `verify-signed --adhoc`, and `package --adhoc-release`.

## 0.32.0

### 2026-09-29

- Moved the `pohunek attach` reconnect settings from `launcher.conf` to the
  core-owned `<config_dir>/attach.conf` (same keys, same validation, installed
  as a commented template by `pohunek setup config`). Core never reads
  `launcher.conf`; an operator who tuned `attach_reconnect_seconds`,
  `attach_reconnect_interval_seconds` or `attach_reconnect_max_attempts` there
  must copy the keys into `attach.conf`. The attach terminal behavior and the
  reconnect settings are documented in the sessions concept page.
- Removed the rofi/sway launchers from the bundle: the launcher guide and the
  launcher debug runbook are deleted, the launcher scripts leave the source map,
  and `pohunek setup` keeps only `config` and `completions` (a bare `setup` is
  `setup config`). `pohunek doctor` and `daemon.doctor` no longer report
  `bin:rofi`, `bin:swaymsg`, `bin:python3`, `bin:timeout`, `terminal`,
  `launcher_scripts` or `sway_include`; hook interpreter readiness stays in
  `integration.doctor`. The launchers are developed in `zajca/pohunek-work`.
- Documented the upgrade handoff for launcher assets that earlier releases
  installed: the update-after-release runbook lists the exact
  `<data_dir>/bin` scripts and the `<config_home>/sway/config.d/pohunek.conf`
  drop-in to remove (or hand over to the `pohunek-work` setup); core deletes
  nothing. Corrected the `stale-installation` and `config-not-installed` eval
  scenarios to describe only signals `pohunek health` and `prompt_not_found`
  actually produce.
- Removed the native GUI from the bundle: the GUI setup guide, the GUI review
  guide, the GUI attach-template section of the environment guide, the GUI
  provider-token section of the secrets policy, and the macOS GUI app bundle
  runbook parts. The native GUI is developed in `zajca/pohunek-work`; the public
  API reference lists it as an external client and names the core tests that
  cover `host.discover`, `subscribe`, and `worktree.remove`.
- Removed the web control center from the bundle: the web control center guide
  is replaced by the TypeScript SDK guide (package surfaces, WebSocket relay
  transport contract, loopback test relay, runtime paths), and the macOS
  install and update runbooks, the concept pages, the remote-hosts guide, and
  the source map no longer describe the web backend or its archive. The web
  control center is developed in `zajca/pohunek-work`.
- Stated the UI-less core policy in the architecture concept page: core ships no
  user interface, external clients in `zajca/pohunek-work` use public contracts
  only (CLI `--json`, and the public protocol through the Rust crates pinned by
  git tag and the TypeScript SDK release tarballs pinned by URL and integrity),
  move in lockstep with the protocol version, and link core crates that are a
  pinned, not a stable, API. Issue/PR providers live only in `zajca/pohunek-work`.
- Documented the owner backend's optional rotating owner-private log files
  (`POHUNEK_BACKEND_LOG_DIR` and its limits, failure fallback, torn-line
  recovery, repair at open, startup failures recorded in the files).
- Documented that the Bun owner backend resolves the daemon socket with the shared
  runtime-path contract (including the macOS default and the native socket path
  limit) and Node discovery for the dev stack.
- Documented that the `netbird` CLI is resolved by the trusted-executable policy
  (process `PATH`, then the macOS fallback directories) in the process that runs
  it, and that the doctor `netbird_cli` check uses the same lookup. Added the
  macOS host section of the remote-hosts guide (listener binding, sleep and wake,
  troubleshooting).
- Added the macOS install runbook: archives and what each installs, verification
  with `shasum`/`codesign`/`spctl`, daemon install, start/status/stop with the
  launchd label, GUI and web backend, upgrade without lost sessions, rollback,
  uninstall (refused with live sessions, `--stop-sessions` and `--purge`
  explicit), log locations, logout/reboot/sleep semantics, and Gatekeeper
  remediation that never disables it.
- Documented the owner web backend's macOS archive and launchd agent: separate
  client service labelled with the daemon namespace, `plutil`-written property
  list, allowlisted non-secret environment copied from `backend.env`, bounded
  private logs, `install.sh --uninstall` keeping configuration and logs, and the
  shared `packaging/verify-archive` preflight.
- Documented the macOS GUI app bundle (`Pohunek.app`, identifier
  `io.github.zajca.pohunek.gui`), how it finds the installed CLI, and the
  Developer ID signing and notarization pipeline of the release workflow
  (owner-protected `macos-signing` environment, ephemeral keychain, notary API
  key; missing credentials fail the macOS release jobs and nothing unsigned is
  published). macOS is not yet a published platform.
- Documented the native macOS package tooling: the deployment-target file, the
  Mach-O audit (arm64 only, deployment target, system libraries only, no
  build-machine paths), the unsigned development package, and the CI acceptance
  that installs, upgrades with live sessions, refuses bad archives, and
  uninstalls from the extracted archives against real launchd.
- Documented release archive integrity: every archive carries a `MANIFEST`
  (component, version, target, signing state, SHA-256 of each member) and
  `packaging/install-daemon.sh` verifies it, the host OS and architecture, the
  macOS minimum version, and member permissions before it runs any archive
  binary or changes anything; archives are deterministic (`packaging/archive`).
- Documented the reserved delegated task error contract: the `task_*`,
  `worktree_*` and `check_*` codes, their fixed text, `worktree_in_use` shared by
  `session.remove` and `worktree.remove`, and `task.*` still answering
  `method_not_found`.
- Documented the executable search-path policy: the `service.toml`
  `[environment] search_path` key, the `service_search_path_unavailable` error
  code, and the environment-resolution guide.
- Documented macOS platform diagnostics and setup: the platform-specific
  `pohunek doctor` and `daemon.doctor` check lists (Linux-only launcher probes
  omitted on macOS; `runtime_dir_private`, `socket_path_length`,
  `filesystem_access` with the Privacy & Security explanation,
  `worker_executable`, `launchd_domain`, `launchd_job`, `login_shell`,
  `terminal`, `desktop_notifications`, `keychain`), executable resolution that
  requires an execute bit, and `pohunek setup` skipping the sway/rofi steps on
  macOS with a successful, typed `skipped` outcome.
- Documented transcript indexing for external observation: a bounded
  reconciliation pass every 30 seconds (and on lost-event hints) converges the
  index independently of the inotify or FSEvents watcher, which only reduces
  latency; the per-pass scan bounds; and the `external_transcript_watcher_unavailable`
  and `external_transcript_watcher_degraded` causes.
- Documented `pohunek integration doctor` and `pohunek integration uninstall` for
  Codex and Claude (`integration.doctor` and `integration.uninstall`): stable
  findings with remediation, the macOS `python3` stub check that never runs the
  stub, the socket path limit check, and marker-owned, rollback-protected removal.
- Documented the Claude and Codex integration installer transaction: a
  per-config-directory lock file, rollback of committed files on failure, the
  distinct `integration_install_in_progress`, `integration_destination_collision`,
  and `integration_recovery_required` errors, an absent agent config directory
  reported as informational `not_installed` with recovery `none`, and the macOS
  remediation for symlinked config roots and Darwin socket path limits.
- Documented that Hermes hook identity reports use the platform's process start
  identity on Linux and macOS, matching the daemon's derivation.
- Documented that the managed agent hook scripts run Python in isolated mode, so
  modules in the agent's working directory and `PYTHON*` variables cannot affect
  the hook interpreter's configuration or module resolution.

### 2026-09-28

- Documented that a `session.remove` refused with `runtime_supervision_ambiguous`
  because same-user processes with unreadable environments may belong to the
  runtime now lists them (pid, start identity, command name; at most eight,
  then a count) in the error message and carries a `recover` hint.
- Documented `pohunek session rm --accept-unconfirmed-cleanup`, which calls the
  new `session.remove_accepting_unconfirmed` method (params `SessionId`, result
  `SessionRemoveResult`): per-call consent to remove a session although only
  unreadable-environment processes keep its marker sweep unconfirmed. Plain
  `session.remove` keeps refusing. The accepted processes (at most 64) are never
  signalled and are reported as `accepted_unconfirmed_processes`; reconciliation
  and the retention sweep never consent, and every other unconfirmed reason
  still refuses.

- Documented `pohunek service lock -- <command>`, which runs a command under
  the service transaction lock and lets its `pohunek service` calls adopt
  the lock with the holder token in `POHUNEK_SERVICE_LOCK_TOKEN`
  (`service_inherited_lock_invalid` for a token that proves no live holder),
  and `pohunek service check`, which runs the install or upgrade preflight,
  including the stale daemon-job check, without changing anything. Adopting
  commands hold `service-install.lock.adopted` shared, the holder waits for
  them before it releases the lock, adopted transactions are serialized by
  `service-install.lock.inherited`, and the command runs in its own process
  group (in the terminal's foreground when `service lock` owns it) so each
  signal reaches it exactly once; `Ctrl-Z` stops and `fg` resumes the lock
  and its command together, like a job.
- Documented that `packaging/install-daemon.sh` runs its legacy retirement and
  final install or upgrade under that lock and runs `service check` before it
  touches the legacy install.

### 2026-09-27

- Documented that a failed `session new` whose worktree compensation cannot
  finish stays listed as `reconnecting` with `create_compensation_pending`
  and is retried by the running daemon, and that `session new` and `session
  fork` fail with `migration_manifest_missing` while unimported legacy resume
  bindings exist.
- Documented that a session becomes `lost` only after its ended job is retired
  (otherwise `reconnecting`, `runtime_supervision_unavailable`, retried), and
  that reconciliation finishes an interrupted removal through the same
  retirement and cleanup as `session rm`, keeping the session listed and
  retried until they succeed.
- Documented that `session rm` of a `conflict`, `reconnecting`, or
  `incompatible` session retires the worker job of its recorded generation
  through the service manager before deleting the record, refuses a record that
  names no generation with its runtime code, and keeps the record with
  `runtime_supervision_unavailable` when retirement fails.
- Documented that `service uninstall` clears the transaction record before
  `service.toml`, uninstalls a registered pending install whose `service.toml`
  is gone, and refuses with `service_outdated_journals` while a journal of an
  earlier schema names a worker that may still run; such journals also keep
  every version directory during an upgrade.
- Documented the worker session ID grammar: `s-<ULID>` or `s-<digits>` with 1
  to 20 digits.

### 2026-09-25

- Documented that `migration preflight` takes an explicit `--socket <path>` so
  the archive installer can dial the legacy daemon after renaming its control
  socket aside as a connect barrier, retire it in a fail-closed order
  (barrier, preflight, worker inventory, stop, post-stop re-inventory), and
  abort without removing legacy files when a not-inactive template worker
  survives.

## 0.31.0

### 2026-08-12

- Documented that a Darwin process between images no longer fails a process
  table read: it is listed without a command line, its markers are
  unobservable, and the runtime sweep skips it as unreadable.
- Documented that cwd evidence is ordered by observation time: a procwatch read
  taken before an OSC 7 hint arrived no longer moves the session back.
- Documented native worker supervision (#100): every worker generation is its
  own systemd transient unit (`pohunek-<ns>-worker-<session-id>-<generation>.service`
  in `pohunek-<ns>-sessions.slice`, systemd 255 or newer) or launchd job
  (`io.github.zajca.pohunek.<ns>.worker.<session-id>.<generation>`, private
  definition, no `KeepAlive`); the `pohunek-session@.service` template and the
  `packaging/systemd` files are gone. Added `pohunek service
  install|upgrade|uninstall|status`, the versioned
  `<prefix>/libexec/pohunek/<version>/` layout, `service.toml`, the install
  journal, and `pohunek daemon start --dev-subprocess`; `pohunek daemon start`
  now requires an installed service.
- Documented the lifetime scope: terminal close and screen lock are safe;
  logout and reboot end workers, which the next login reports as `lost` with
  `runtime_lost` and never restarts. Added the reconciliation reasons
  `runtime_supervision_unavailable`, `runtime_supervision_ambiguous`,
  `runtime_identity_mismatch`, `runtime_lost_cleanup_unconfirmed`,
  `worker_job_absent`, and `stale_worker_generation`, and the
  manual macOS acceptance procedure in `docs/acceptance/`.
- Documented that agents no longer inherit the daemon's whole environment:
  the worker builds the child environment from an empty base plus the
  allowlisted `BaseEnv` (`[environment] allowlist` in `service.toml`), `TERM`,
  the profile environment, and its `POHUNEK_*` identity, and always strips
  service-manager variables.
- Documented portable PTY readiness in the session worker: one `poll(2)`
  implementation over the PTY master and a cancellation self-pipe on Linux and
  Darwin, with the worker's complete test suite running on native macOS CI.
  Darwin kernel peer identity is recorded as in place; launchd, clients,
  packaging, and native acceptance remain deferred through #100-#105.
- Documented that both process backends keep reporting an exited but unreaped
  process with its identity, marked as no longer running.
- Documented automatic session retention: the conservative opt-in default
  policy, the separate terminal and lost TTLs, `session policy get`/`set`,
  `session retention sweep --dry-run`/`--apply`, and the eligibility rules that
  keep external, conflicting, incompatible and in-TTL sessions untouched.
- Documented the sweep's unsaved-work hold and its truthful counters: a matched
  session whose owned worktree has uncommitted, untracked or unpushed work — or
  a state git cannot report — is held rather than removed and carries a `hold`
  reason, `worktrees_cleaned` counts only checkouts confirmed gone with a
  surviving checkout reported as `worktrees_failed`, and
  `session retention sweep` exits non-zero on a partial failure.
- Documented the native Darwin process backend and the single shared host
  inspector: `libproc` process records, `sysctl` `KERN_PROCARGS2` argument and
  environment regions parsed separately, bounded allocations and traversal,
  checked kernel start-identity encoding interpreted identically by daemon and
  worker, controlling-terminal foreground groups resolved without assuming the
  group equals the root process, and an event-driven kqueue `NOTE_EXIT` exit
  watch that re-verifies process identity after registration. Complete macOS
  host, WebUI, packaging, and release support remains deferred through #98-#105.
- Documented the Darwin process-inspection privilege boundary: ownership decided
  by the unprivileged short process record, another user's process reported as
  absent while a refused fact about an owned process stays a denial, and the
  three facts macOS withholds without a privilege pohunek does not request
  (a foreign process's working directory and argument vector, and a
  code-signing-restricted process's environment). An argument vector an `exec`
  or an exit withholds leaves that one process without a command line instead of
  failing the inventory it appears in.
- Documented the implemented provider-neutral relay account linking: identity is
  exactly issuer plus immutable subject, provider profile attributes never link
  accounts, both the current relay actor and the new identity prove themselves in
  one audited transaction completable only through its own browser or device
  channel, and a link or unlink takes effect on current credentials and sessions
  immediately. Recorded the HTTPS start/poll/status/cancel/unlink surface with no
  CLI subcommand, the durable PostgreSQL guarantees, and the user-facing safety
  rules. Kept host links, routing, attach, team administration, provider
  verification, and team clients explicitly deferred.
- Documented the shared secure runtime-path and portable filesystem foundation:
  preserved XDG durable locations, the owner-private macOS runtime default,
  fail-closed path validation, byte-bounded Unix sockets, atomic no-replace
  installation, and explicit uncertain-durability handling. Complete macOS
  host, WebUI, packaging, and release support remains deferred through #97-#105.
- Added the bundled agent-skill guide: safe agent CLI operation covering
  discovery, explicit targeting, JSON state reads, event subscriptions,
  send-and-wait flows, worktree diff inspection, destructive-op caution, and
  owner-first approvals. The guide is the hand-authored source for the
  checked-in CLI skill artifact guarded by xtask drift checks. The
  `pohunek agent-skill` command prints that artifact verbatim, or with
  `--json` as one envelope carrying the skill text and its `content_sha256`;
  the command is fully local and the global `--host` flag is accepted and
  ignored.
- Documented the accepted complete macOS host/client contract and GitHub-owned
  #94-#105 delivery tracking through the issue hierarchy, milestone, and
  Project. Recorded the shipped shared-platform/Linux migration and native
  Darwin contract CI while keeping full macOS support explicitly unshipped
  until native release acceptance closes.
- Documented the implemented reduced relay foundation: PostgreSQL fencing and
  recovery, protected initial Owner/service-account provisioning, generic OIDC
  browser and device authentication, bounded HTTPS account and credential
  lifecycle, and the native HTTPS/keyring credential CLI. Kept host links,
  routing, attach, account linking, complete team administration, provider
  verification, and team clients explicitly deferred.
- Documented shipped host-local stable identity and safe governance inspection:
  explicit never-enrolled state, exact principal-or-team owner, checked
  revisions, quarantine, owner-private persistence, doctor checks, CLI, SDK,
  GUI, and transparent owner-WebUI boundaries. Kept relay, team, enrollment,
  transfer, and share APIs explicitly unshipped.
- Added the accepted optional team-relay concept and separated its future
  protocol-v4, multi-team, `HostShare`, and trusted-relay boundaries from the
  currently shipped owner-only protocol v3 and transparent Bun web backend.
- Documented the simplified session-first native GUI: prioritized cross-host
  groups, modal session detail, direct lifecycle actions, and removal of the
  Agents monitor, provider browsers, review, and worktree-management surfaces.
- Documented standard Tab/Shift+Tab form focus, Enter/Ctrl+Enter submission,
  modal focus containment, and mouse selection/copy for native GUI detail text.
- Documented source-locked, credential-free Hermes compatibility CI and
  extracted release-archive plugin smoke verification.
- Documented configurable Hermes plugin timeout, output, screen, and concurrency
  bounds plus protocol-range repair during integration update.
- Added the Hermes operator guide: explicit managed runtime selection, isolated
  plugin lifecycle, access and host policy, complete typed tool surface,
  origin-session protection, bounded control-loop recovery, and payload-free
  lifecycle reporting.
- Clarified that native GUI releases target glibc x86_64 because Wayland and
  graphics libraries remain dynamic runtime dependencies; MUSL archives remain
  available for the CLI and daemon.
- Documented durable per-session PTY workers, daemon restart reconciliation,
  runtime state and events, explicit native recovery, systemd diagnostics, and
  the one-time legacy migration boundary.
- Documented browser session lifecycle and metadata management, the host-scoped
  Projects screen, and daemon-authoritative worktree removal safeguards.
- Documented the M1 web control center, browser-safe TypeScript SDK entry,
  backend deployment boundary, and fixture-backed development stack.
- Documented the self-contained Linux x86_64 web release archive and its
  systemd user-service installation flow.
- Documented that the native GUI `Start session` and Review "Dispatch as
  session…" agent pickers use the selected host's launchable runtime inventory,
  including resolvable profiles. The GUI fails closed when that inventory is
  unavailable instead of deriving launch permission from the name-only
  `supported_agents` field or falling back to built-in base kinds.
- Cross-linked agent profiles from the GUI Session Launch section.
- Documented fail-closed daemon shutdown when an overlay listener supervisor
  exits or panics unexpectedly after readiness.

## 0.18.3

- Documented native GUI keyboard list navigation and configurable
  `[keybindings]` overrides in `gui.toml`, including default binding names,
  key-string syntax, and same-context conflict validation.
- Linked GUI keyboard/config/reducer/provider source files from the assistant
  source map.

## 0.15.3

- Documented session notification dedupe/debounce behavior for
  `turn:<session_id>`: turn-completed creates share the debounce window,
  resolve on session resume, supersede older unread turn rows, and are collapsed
  by visible attention records.

## 0.15.2

- Documented the attention notification debounce window
  (`attention_debounce_secs`), the deferred-create behavior for
  `agent_blocked`/`approval_required` (`created: true` with a minted id, held
  pending until it flushes or is suppressed by an in-window resolve), and its
  relationship to `attention_dedupe_window_secs` in the sessions concept, the
  debug-daemon runbook, and the public API reference.

## 0.14.5

- Documented the durable cross-host notification Inbox, CLI/API surface,
  provider hook requirements, source-priority dedupe, retention, and trust-model
  boundary.

## 0.7.4

- Documented that the native GUI `Start session` runtime picker supports the
  built-in `shell`, `codex`, and `claude` choices.

## 0.7.3

- Documented that `pohunek-gui` is Wayland-only and fails fast when
  `WAYLAND_DISPLAY` is missing or empty.

## 0.7.2

- Documented explicit `session.resume` and the GUI "Open in terminal" behavior
  for terminal sessions with native resume metadata.

## 0.7.1

- Documented that release archives include the native `pohunek-gui` binary and
  linked release packaging files from the assistant source map.

## 0.7.0

- Added native GUI provider-integration guidance for Linear and GitHub, including
  `gui.toml` provider configuration, keyring and `gh` boundaries, request
  staleness handling, provider launch flow, `link.*` metadata, and PR status
  degradation rules.
- Linked the new GUI provider implementation and provider test files from the
  assistant source map.

## 0.5.0

- Added GUI setup guidance for `pohunek-gui`, including `gui.toml`, external
  attach delegation, Wayland startup diagnostics, project/worktree method
  boundaries, and secret-handling rules.
- Added native GUI prompt-management guidance covering host-resolved
  prompt/action browse, preview rendering through `crates/prompt`, and
  `session.new input` launch behavior.
- Linked GUI setup from the knowledge index and source map.

## 0.3.3

- Added the Phase 1 hand-authored knowledge skeleton for the Universal Pohunek
  Assistant.
- Reserved `index.md` for navigation and `log.md` for bundle history.
- Kept generated reference content out of the committed tree.
