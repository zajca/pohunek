---
type: Concept
id: concept/worktrees
title: Worktrees
description: Pohunek can bind sessions to repository worktrees so agent work is isolated from the main checkout.
source_kind: manual
intents: [project, debug, help]
---

# Worktrees

Pohunek sessions can run in place or in a dedicated Git worktree. A worktree is
requested through `pohunek session new` with a repository or project plus a
branch. The base branch is taken from `--base-branch`, then the project's
configured default, then the repository default. A requested base branch (the
flag or the project's configured default) is never replaced by another branch.
When it is not present locally, Pohunek fetches it from `origin`; if it does not
exist, or the fetch fails, the create fails with `invalid_base_branch` or
`base_branch_fetch_failed` and no worktree is made. A base that exists locally
is used even when its fetch from `origin` fails; the `session.new` result then
carries a `fetch` warning. Only a request without any base starts from the
repository's current branch.

The base branch only applies to a branch the worktree creates. A `--branch`
that already exists locally is checked out as it is. When `--base-branch` was
given explicitly and that existing branch is at another commit than the base,
for example a local pull-request branch behind its `origin` copy, the
`session.new` result carries a `base_branch_fallback` warning whose `detail`
names both commits. The warning arrives with the created session, so a caller
that must not let the agent act on another commit starts the session without
`--input`, checks `warnings`, and only then sends the prompt with
`session input`.

`pohunek session new --branch <b> --from-remote` takes the branch from `origin`
instead of the local copy, so a stale local branch cannot reach the agent. The
daemon fetches `origin/<b>` and then, by how the local branch `<b>` relates to
the fetched commit: creates `<b>` there when it is missing, uses it when equal,
fast-forwards it when it is behind, uses the local head with a
`branch_ahead_of_remote` warning when it is ahead (its commits are not on the
remote), and refuses with `branch_diverged` when both have commits the other
lacks. `--reset-diverged` instead keeps the old local head as
`backup/<b>-<short-sha>` and resets `<b>` to the remote head, so no local commit
becomes unreachable; a taken backup name fails with `backup_ref_exists` (a ref that already holds the
old head is reused, never reported as taken or advised to be deleted), and every
failure after the reset names the backup ref. A branch checked out in another worktree, in the middle of a rebase or bisect there, or listed in the `update-refs` of a rebase there (`git rebase --update-refs` moves the other branches of its stack when it ends), is never moved (`worktree_branch_in_use`); a shorthand such as `@{-1}` is an `invalid_branch`.
A missing `origin` or remote branch (`remote_branch_not_found`) and a failed
fetch (`branch_fetch_failed`) fail the create instead of warning. The result
names the commit the worktree was built from in `worktree_source`. The flag
excludes `--base-branch`, and git's upstream configuration of the branch is not
changed.

A branch the worktree creates from a base has no upstream. The base is fetched
into a temporary ref, not a remote-tracking branch, and an upstream set to a
base with another name would make a plain `git push` target the base branch.
Set one when the branch is first pushed, with `git push -u origin <branch>`.

## Fetching one extra ref

`session.new` with `branch` accepts an optional `fetch_ref` (`source_ref` plus
`commit`): the daemon fetches one extra ref from `origin` into the worktree's
repository without checking it out, after base resolution and before any
hook runs. A GitHub pull-request head is `refs/pull/<n>/head`; the daemon
has no forge-specific knowledge. The fetch writes no `FETCH_HEAD` entry
(needs git 2.29 or newer, else `fetch_ref_failed`), recurses into no
submodule, and moves no remote-tracking ref, even one a configured
`remote.origin.fetch` refspec maps. It lands in the daemon-chosen
`refs/pohunek/sessions/<session_id>/fetched` once the checkout stands, which
lives as long as the worktree binding (a failed or refused request leaves no
session, binding, worktree, temp ref or session ref behind, and
`session.remove` deletes it with the binding). The first response reports `fetched_ref`
(`ref`, `source_ref`, `commit`); a replay and the stored session never carry
it. Clients check `HostCapabilities.session_new_fetch_ref_supported` first.

Worktree operations on one repository wait for each other. Adding, removing and
pruning worktrees run one at a time, and a base-branch fetch waits for a running
add or prune and holds those back while it runs (fetches run side by side).
Each wait is bounded by the git command timeout (30 seconds). Finding the lock
(a `git rev-parse --git-common-dir`) and the git command that follows each have
their own 30 seconds, so one operation can take up to about 90 seconds (a fetch
also runs a few unlocked git steps, each with its own 30-second bound). A wait
that runs out is reported like the operation's own failure, with the text
"waiting for another worktree operation on the same repository": as the `fetch`
warning when the base exists locally, as `base_branch_fetch_failed` when it does
not, and as a failed create or removal for an add or remove. The ordering holds
within one daemon; another daemon, or a manual `git worktree add` on the same
repository, is not ordered with it.

Worktrees are useful when an agent should make branch-scoped edits without
touching the main checkout. They also make remote project sessions practical:
the daemon resolves the project on the target host and creates the worktree in
that host's filesystem.

`pohunek project show <project> --json` lists the project's worktrees. A
worktree Pohunek created carries `owned: true` and `owner_session_id`, the
session it was created for, which stays after that session stops; `session_id`
appears only while a live session runs in the worktree. The human output flags
them as `owner=<id>` and `session=<id>`.

Removing a project record never deletes the main repository. The project remove
command has a separate `--prune-worktrees` option for worktrees Pohunek created;
it does not remove unrelated worktrees.

Run inside a session, a prune and a single worktree removal reach only the
worktrees of that session's own descendants
([Session rights](agent-profiles.md#session-rights)).

A pohunek-owned worktree is removed with `git worktree remove --force`, which
deletes the checkout but leaves the branch and its commits in the repository.
`pohunek session rm` does that unconditionally, since it is an explicit operator
action. The automatic session retention sweep does not: it keeps any session
whose owned worktree has uncommitted or untracked changes, commits contained in
no other ref, or a state git cannot report (see the Sessions concept's Retention
section). Cleanup is best-effort, so a checkout whose removal failed is reported
rather than silently counted as cleaned, and the leftover directory needs manual
cleanup.

`pohunek session new` writes a durable create record before it binds a
worktree, and the worktree binding before the checkout, so every worktree a
create makes can be traced back to its session. When the create fails after
the worktree was bound, the daemon removes that worktree only once the
session's worker is proven ended, even if the client disconnected meanwhile,
so the branch is free for a retry: it retires the worker, then removes the
checkout and its binding, then deletes the create record. If the worker
supervisor cannot confirm the worker ended, the create fails with
`runtime_supervision_unavailable`, the session stays listed as reconnecting,
and its worktree is kept until reconciliation proves the worker ended. A
checkout that cannot be removed (for example a worktree locked with `git
worktree lock`) keeps its binding and the create record: the create still
fails with its original error, the session stays listed as reconnecting with
reason `create_compensation_pending`, and the running daemon retries the
removal with the supervision backoff (1 s doubling to 60 s) until it succeeds,
so unlocking the worktree is enough; the next daemon start retries it too. A daemon that stops or crashes mid-create leaves
the same record, so the next start removes the half-created worktree; a
graceful stop first lets in-flight creates finish, including delivery of a
`--input` prompt, and refuses new ones with `daemon_shutting_down`. A create
whose prompt was not delivered before the daemon stopped is removed at the next
start, worktree included, since the prompt was never stored.

A session never starts outside its working directory. Before the worker spawns
the agent, it checks that the launch cwd is still a directory; when the worktree
was removed after binding, the launch is refused with `session_cwd_missing`,
nothing is started, the hint names the missing directory, and the failed create is compensated as above. The daemon
logs the bind, each removal with its reason, and a failed or timed-out
post-create or pre-remove hook at WARN, without the hook's output. Every hook
run also logs `hook started` and `hook finished` at INFO with the session id,
the event, the layer (`host` or `repository`), the script, and its timeout,
duration (`duration_ms`) and outcome. `session.new` answers only after its
`pre-create` and `post-create` hooks finished, each layer bounded by 5 minutes,
so these lines show whether a slow create was waiting on a hook.

A failing `pre-create` or `post-create` hook leaves a `hook` warning on the
session (unless the host requires `post-create`, below). In the `session.new` result its `detail` also carries the last
`hooks.stderr_tail_bytes` bytes of the hook's stderr (`service.toml`, default
4096, `0` disables), sanitized and marked when cut, so the caller can see why
setup failed. The stored session and the logs keep the warning without that
tail. Stdout is never kept, and a successful hook's stderr is discarded.
`session.new` never waits for processes a hook leaves running in the
background; their stderr is drained and discarded. When such a process still
holds the stderr two seconds after the hook ended, the daemon hands the pipe to
a small drain process (`/bin/cat` reading it into `/dev/null`, in a process
group of its own) and logs that at DEBUG with the hook's event and script and
the drain's PID. The drain outlives a daemon restart as the process does, so its
stderr writes keep succeeding, and it ends when the process closes its stderr.
A restart while the hook runs, or within those two seconds, still leaves the
process with a closed pipe: its next stderr write raises `SIGPIPE`. If the
drain cannot start, the daemon keeps discarding and logs a WARN instead. A hook
that starts long-lived processes can still redirect their stderr
(`>/dev/null 2>&1` or a log file); `hooks.stderr_tail_bytes = 0` keeps hook
stderr on `/dev/null`.

A host can make `post-create` required with `[hooks] required = ["post-create"]`
in `service.toml`; a cloned repository cannot. A required `post-create` that
exits non-zero, outlives the hook timeout or cannot be spawned fails
`session.new` with `hook_required_failed` instead of leaving a warning. The
first failing script ends the hook: a repository script after a failing host
script does not run, and the error names it. The create is rolled back like any
failed create (the remove hooks run, no PTY starts, no initial input is sent,
`session-start` does not fire, and no session, binding or worktree directory
remains), and the created branch is kept. When the create had already reset a
diverged branch with `--from-remote`, the error names the backup ref that keeps
its previous head. A reused worktree runs no `post-create`, so the setting does
not apply to it. A required hook that outlasts the client's request timeout
ends the call with the outcome-unknown error while the daemon rolls back: check
`session list` before retrying.

## Allowing repository hooks

A repository's hook scripts (`.pohunek/hooks/<event>` and the legacy
`.pohunek/setup`, which counts as `post-create`) run only once the owner allows
their content for the project. Host scripts need no answer.

### The question

`session new`, `session resume` and `pohunek assistant` in a terminal on the
host, outside every pohunek session, show the new and changed scripts and take
one key: `y` runs them, `n` starts without them, `v` shows what was cut, Ctrl-C
cancels with nothing started. Enter and other keys do nothing. After two minutes
without a key the start goes on as one without a terminal. One answer covers
every script shown, also those this session cannot fire. A `no` is kept until
the content changes. Where the host requires `post-create` and the start would
run it, the question says so, and `n` starts nothing and keeps no answer. The first ten lines of a script are shown, each cut at 200 characters.

The daemon asks before the start makes anything: no hook has run and no branch,
checkout or session exists. A script that exists only once checked out
(rewritten by a filter, `ident`, `working-tree-encoding` or a conversion to
CRLF, a link out of the tree, written by `pre-create`) is asked about after the
checkout, which is then removed; a new branch of that start stays, and a branch
that `--reset-diverged` had reset is named with the ref that keeps its previous
head. Attributes that leave the committed text as it is, such as `eol=lf` on
Linux and macOS, do not defer the question.

A start on a branch that another worktree holds, and a resume that would be
refused, answer with that refusal and ask nothing.

### Starts that cannot ask

Without a terminal, in a background job or under `timeout`, with `--json`, with
`--host`, from inside a session or from an owner's shell, and on `session
recover`, the start goes on without the
unanswered scripts and carries a `hook` warning: `Repository scripts are off
until you allow them: <events>.`, with the command that answers. The attach
menu shows that line in its dialog. A script changed under a running session is
skipped with a log line; a removal whose `pre-remove` or `post-remove` is off
succeeds and warns that the script did not run.

### One command

`pohunek project hooks <project> [--checkout DIR | --commit REV]` shows every
script with its state. In a terminal it asks (`y` allows all shown, `n` turns
them off, Ctrl-C keeps the answers); without one it only shows; `--yes` allows.
A script that can never run is shown with its reason and takes no answer, and
`--commit` shows a script that git rewrites on checkout without its text.
`project rm` drops the answers.

### Rules

- An answer names each script by event and SHA-256 of its content, so a
  changed, new or moved script is unanswered.
- The decision is taken again when the hook fires, so it also reaches running
  sessions. The daemon reads the script once and runs those bytes with
  `sh -c`: `$0` is the script's path and `BASH_SOURCE` is empty.
- An allowed script that runs other files of the checkout (`make`,
  `npm install`) runs them as they are.
- `pre-create` and `post-remove` are read from the repository the worktree is
  created from (`--repo`, else the project's main checkout), which may be a
  linked worktree; the other events are read from the session's worktree or
  directory. Allow such a script with `--checkout` of that repository.
- Scripts in a folder without a git repository, larger than 64 KiB, containing
  a NUL byte or starting with `-` or `+` never run. Use a host script, or `git
  init` for a plain folder.
- A required `post-create` that may not run fails the create with
  `hook_required_not_allowed` before any `post-create` script runs. The message
  names `pohunek project hooks <project> --commit <commit>` when that commit
  holds the script's content, else a start on the branch in a terminal; for a
  script that can never run it says to fix it.
- Git's own hooks, filters and textconv drivers do not depend on the answers.

### Upgrade

At the first start of a daemon over an older store, the scripts in use are
allowed without a question: the last 64 script changes in the history of the
base branches, every worktree and session directory, and the main checkout.
Versions only on an unmerged branch without a checkout are left out, and so is a
checkout, the main one included, whose stored sessions all used
`--no-repo-hooks`; then the history of the main checkout's `HEAD` is left out
too. A removed directory is not read. A removed worktree does not count for the
checkout around it; another removed directory counts for it only when its
session used `--no-repo-hooks`. The daemon serves no client until this ended;
it takes at most 20 seconds.

A checkout carries its own hook layer, so a pull-request head started with
`--base-branch refs/pull/<n>/head` runs those of them whose content is already
allowed. `pohunek
session new --no-repo-hooks` (`skip_repo_hooks` on `session.new`) runs none of
the repository layer, neither `.pohunek/hooks/<event>` nor the legacy
`.pohunek/setup`, for any event of that session and for its whole life:
`pre-create`, `post-create`, `session-start`, `agent-state`, `session-stop`,
`pre-remove` and `post-remove`, also after a resume, a daemon restart, and in
the rollback of a failed create. The daemon never looks the layer up for such a
session, so a link or any other path shape in the checkout cannot bring it back.
The host's scripts in `~/.config/pohunek/hooks/` still run, in the checkout; a
host that must not run code there either has no such script or refuses the start
first (`host inspect --json` reports `host_hooks`, one boolean per event). The
session reports `skip_repo_hooks: true` in `session new --json`, `session
inspect` and `session list`. When `[hooks] required` lists an event that only
the skipped layer could run (the host has no script for it), the start fails
with `hook_required_skipped` before any hook, fetch or git command runs and
before anything is created; a host script removed after that check fails the
create at its `post-create` step with the same code, and the create is rolled
back. Without the switch the rule is unchanged: a required event with no script
anywhere passes.

The switch also turns off the programs git itself runs that a repository
configuration can name by a path relative to the checkout a git command runs
in: its hooks, both those of the hooks directory (`core.hooksPath`, husky
style) and those the configuration names (`hook.<name>.command` with
`hook.<name>.event`, git 2.54 or newer, which run from the checkout's top and
do not depend on `core.hooksPath`), its fsmonitor hook (`core.fsmonitor`) and,
for the daemon's git, filter drivers and textconv drivers (which the
checkout's `.gitattributes` selects). Without the switch a git command there
runs the copies the checkout carries. With it:

- Every git command the daemon runs for the session (create, fetch, `git
  worktree add` and `remove`, `session diff`, the pre-removal check of a
  retention sweep, the rollback) runs with `-c core.hooksPath=/dev/null -c
  core.fsmonitor=false`, and `session diff` also passes `--no-textconv`
  (external diff drivers are off for every session diff). Each of those
  commands also turns off every configured hook (`hook.<name>.event` empty,
  `hook.<name>.enabled` false) and every filter driver
  (`filter.<driver>.clean`, `smudge` and `process` empty, `required` false)
  the configuration it sees defines, listed with `git config` just before the
  command runs. They go in as `GIT_CONFIG_COUNT` pairs, because `git -c`
  splits at the first `=` and a name may hold one; a listing that fails fails
  the command. So the checkout is written without smudge filters (a Git LFS
  file stays a pointer file) and `session diff` and the pre-removal check
  compare the files as they are on disk. Git older than 2.54 reads no
  `hook.*` setting, so the hook pairs change nothing there. Project detection
  runs its read-only git queries, which fire no hook event and apply no
  filter, with the hook path and fsmonitor settings for every session.
- The daemon's git does not look inside submodules (`git status` and
  `git diff` would run there under the submodule's own configuration). The
  check for unsaved work reads each populated submodule itself, turning off
  what that checkout configures, and keeps the worktree when it cannot tell;
  `session diff` shows a submodule in the short form, names moved submodule
  commits and marks no uncommitted work inside a submodule with `-dirty`. A
  fetch recurses into no submodule.
- The agent's environment gets `core.hooksPath=/dev/null`,
  `core.fsmonitor=false` and the off settings of every configured hook as
  more `GIT_CONFIG_COUNT` pairs (`GIT_CONFIG_KEY_<n>`/`GIT_CONFIG_VALUE_<n>`),
  on the first launch and on every relaunch, so the agent's own git in the
  checkout runs no hook and no fsmonitor hook either, including the
  repository's own `.git/hooks`, as long as the process keeps its
  environment. The configured hooks are those git sees in the session's
  directory with the agent's own environment (its `GIT_CONFIG_COUNT` pairs,
  `HOME` and the like included), listed once at the launch: a hook configured
  after it is not covered. The pairs the agent environment already sets (from
  the profile `[env]` or the environment allowlist) keep their values: the new
  pairs are appended behind them. An agent environment that sets
  `GIT_CONFIG_PARAMETERS` (git reads it after the pairs, so it could turn them
  back on) or a `GIT_CONFIG_COUNT` that is not a decimal number, in which git
  cannot list the configured hooks, or that names a hook whose name is not
  UTF-8 (no environment entry can carry it) fails the start with
  `git_hooks_env_conflict` (the create is rolled back) and fails a relaunch
  with the same code; the error names the variable or hook, not a value.
  `GIT_CONFIG_COUNT` needs git 2.31 or newer, which project detection already
  requires.
- Each host-global hook script of the session gets the same settings, with
  the configured hooks its git sees in its directory with its own environment,
  listed before it starts, so its git in the checkout runs no hook and no
  fsmonitor hook of it. A script whose configured hooks cannot be listed does
  not run and is reported like a script that could not be spawned.

Outside the switch: the git of the agent and of the host hook scripts still
applies the filter, textconv and external diff drivers the configuration
defines. Turning filters off there would change what the agent's own
`git add` and `git commit` write (a Git LFS file would be committed whole, not
as a pointer), and a list taken at launch would miss a driver configured
later. A host that reviews untrusted checkouts names no filter, textconv or
diff command by a path relative to the checkout.

The switch belongs to the session started with it. A session started later in
the same checkout, an agent's child or an in-place `--cwd` session, does not
inherit it: `spawned_by` is an origin the caller states, not one the daemon
proves. A client that reviews an untrusted checkout passes `--no-repo-hooks`
(or `skip_repo_hooks`) to every session it starts there.

A host or repository `pre-remove` hook runs inside the worktree before
`pohunek session rm` deletes it, and `post-remove` runs in the repository
afterwards, so a project can release what its `post-create` hook provisioned
for that worktree (containers, networks, ports). The same pair also runs when a
failed create is rolled back, right after `post-create`, so both hooks must be
idempotent. A failing or timed-out remove hook never blocks the removal: the
`session rm` result carries a `hook` warning that names the event, printed by
the CLI and present in `--json` as `warnings`, since the session record no
longer exists to hold it.

Removing a worktree that a live session still uses is refused with the typed
`worktree_in_use` error; the same code is reserved for `session.remove` when
other active delegated tasks use the session's worktree. A live session (or a
session stopped only because a move is running) counts as a user of a worktree
when it owns the worktree's binding, when its launch directory or current
directory lies inside the worktree (canonical paths compared by component), or
when its recorded `worktree_path` matches; the check holds until removal starts,
and `project rm --prune-worktrees` skips any such worktree and keeps the project
record. Stop the sessions or tasks that use the worktree, then retry the
removal.

Assistant guidance should preserve this boundary: verify which checkout or
worktree is active before editing, avoid deleting user-managed worktrees, and
prefer explicit project or repository targeting for project work.
