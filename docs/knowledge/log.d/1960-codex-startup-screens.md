## Unreleased (2026-12-06, Codex startup screens recaptured on 0.164.0, #1960)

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
