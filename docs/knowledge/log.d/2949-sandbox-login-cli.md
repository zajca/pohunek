## Unreleased (2026-12-25, sandbox logins in the CLI, #2949)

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
