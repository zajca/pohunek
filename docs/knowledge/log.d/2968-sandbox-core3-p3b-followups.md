## Unreleased (2026-12-29, Sandbox Core 3 P3b follow-ups, #2968)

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
