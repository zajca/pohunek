#!/usr/bin/env bash
set -euo pipefail

script_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd -P)"
fixture_root="$script_root/scripts/tests/fixtures"
smoke="$script_root/scripts/smoke-hermes-plugin-release"
# A short fixed parent: $TMPDIR is long on macOS (/var/folders/.../T/) and
# would push the daemon socket path over its byte budget, so the test root
# never lives under it. /tmp resolves short on both macOS (/private/tmp)
# and Linux.
test_root="$(mktemp -d /tmp/pohunek-smoke.XXXXXX)"
unsafe_temp_parent="$test_root/u"
safe_temp_parent="$test_root/s"
mkdir -p "$unsafe_temp_parent/.git" "$safe_temp_parent"

cleanup() {
  rm -rf -- "$test_root"
}
trap cleanup EXIT

# A controlled package, catalog and anchor. Only the package bytes matter: the
# controlled CLI reports the SHA-256 of the archive it was asked to install.
inputs="$test_root/inputs"
mkdir -p "$inputs"
printf '%s\n' 'controlled package archive' > "$inputs/hermes.tar.zst"
printf '%s\n' '{"controlled":"catalog"}' > "$inputs/runtime-catalog.json"
printf '%s\n' '{"controlled":"anchor"}' > "$inputs/runtime-catalog-anchor.json"

# Builds a release directory whose controlled CLI runs in $1 mode and daemon
# in $2 mode. A third argument is the only package digest the CLI installs.
release() {
  local directory="$test_root/release-$1-$2${3:+-expecting}"
  mkdir -p "$directory"
  sed -e "s/^mode=ok\$/mode=$1/" -e "s/^expected_digest=\$/expected_digest=${3:-}/" \
    "$fixture_root/smoke-pohunek" > "$directory/pohunek"
  sed "s/^mode=ok\$/mode=$2/" "$fixture_root/smoke-pohunekd" > "$directory/pohunekd"
  cp "$fixture_root/smoke-pohunek-sessiond" "$directory/pohunek-sessiond"
  chmod 755 "$directory/pohunek" "$directory/pohunekd" "$directory/pohunek-sessiond"
  printf '%s\n' "$directory"
}

run_smoke() {
  local release="$1" primary="$2" fallback="$3"
  shift 3
  "$smoke" "$release" "$inputs/hermes.tar.zst" "$inputs/runtime-catalog.json" \
    "$inputs/runtime-catalog-anchor.json" "$fixture_root/smoke-hermes" \
    --temp-parent-primary "$primary" \
    --temp-parent-fallback "$fallback" "$@"
}

# Runs the smoke expecting a failure whose stderr contains $1.
expect_failure() {
  local expected="$1"
  shift
  if run_smoke "$@" >/dev/null 2>"$test_root/failure-stderr"; then
    printf 'smoke unexpectedly passed, expected: %s\n' "$expected" >&2
    exit 1
  fi
  if ! grep -Fq -- "$expected" "$test_root/failure-stderr"; then
    printf 'smoke failed without the expected message %s:\n' "$expected" >&2
    cat "$test_root/failure-stderr" >&2
    exit 1
  fi
}

export POHUNEK_SMOKE_AMBIENT_SENTINEL="controlled-ambient-value"
export OPENAI_API_KEY="controlled-not-a-credential"
export HTTPS_PROXY="http://controlled.invalid"
export HERMES_API_KEY="controlled-not-a-credential"

ok_release="$(release ok ok)"

if run_smoke "$(release wrong-layout ok)" "$unsafe_temp_parent" "$safe_temp_parent" >/dev/null 2>&1; then
  printf '%s\n' 'wrong plugin layout unexpectedly passed' >&2
  exit 1
fi

output="$(run_smoke "$ok_release" "$unsafe_temp_parent" "$safe_temp_parent")"
if [[ "$output" != *"Hermes release-plugin smoke passed."* ]]; then
  printf '%s\n' 'controlled release smoke did not report success' >&2
  exit 1
fi
# The smoke stops the daemon it started and removes its private root.
if [[ -n "$(find "$safe_temp_parent" -mindepth 1 -maxdepth 1 -print)" ]]; then
  printf '%s\n' 'the smoke left its private root behind' >&2
  exit 1
fi

# An install that records an older CLI's compiled copy (`source=embedded`), or
# another package, is not the package-backed install the release must prove.
expect_failure 'reported source=embedded' "$(release embedded ok)" "$safe_temp_parent" "$safe_temp_parent"
expect_failure 'did not report the installed Hermes package' "$(release wrong-digest ok)" "$safe_temp_parent" "$safe_temp_parent"

# Exported release_package, release_catalog and release_anchor variables are
# not inputs of the daemon route: the positional package, catalog and anchor
# win, whether the variables name other files or files that do not exist. The
# controlled CLI exits 96 when it is handed any package but the positional one.
other="$test_root/other"
mkdir -p "$other"
printf '%s\n' 'another package archive' > "$other/hermes.tar.zst"
printf '%s\n' '{"controlled":"other catalog"}' > "$other/runtime-catalog.json"
printf '%s\n' '{"controlled":"other anchor"}' > "$other/runtime-catalog-anchor.json"
positional_digest="sha256:$(
  if [[ -x /usr/bin/sha256sum ]]; then
    /usr/bin/sha256sum -- "$inputs/hermes.tar.zst"
  else
    /usr/bin/shasum -a 256 -- "$inputs/hermes.tar.zst"
  fi | cut -d' ' -f1
)"
expecting_release="$(release ok ok "$positional_digest")"
for exported in "$other" "$test_root/missing"; do
  output="$(
    release_package="$exported/hermes.tar.zst" \
      release_catalog="$exported/runtime-catalog.json" \
      release_anchor="$exported/runtime-catalog-anchor.json" \
      run_smoke "$expecting_release" "$safe_temp_parent" "$safe_temp_parent"
  )"
  if [[ "$output" != *"Hermes release-plugin smoke passed."* ]]; then
    printf 'exported release variables overrode the positional inputs (%s)\n' "$exported" >&2
    exit 1
  fi
done
# The control: the expectation does fail the smoke for another package.
other_expecting="$(release ok ok "sha256:$(printf '0%.0s' $(seq 1 64))")"
if run_smoke "$other_expecting" "$safe_temp_parent" "$safe_temp_parent" >/dev/null 2>&1; then
  printf '%s\n' 'a CLI expecting another package digest unexpectedly passed' >&2
  exit 1
fi

# A daemon that never accepts connections fails the smoke before any install.
expect_failure 'exited before it accepted connections' "$(release ok exits)" "$safe_temp_parent" "$safe_temp_parent"

# A daemon that starts without confirming `--local-only` in its log fails the
# smoke: the release must exercise the overlay-disabled start the proof rigs
# rely on. Only the log bound is lowered to 5 polls (one second), so the case
# does not wait the production 30 s for a line this fixture never writes while
# the accept-connections bound stays at production length.
expect_failure 'did not run with --local-only' \
  "$(release ok ignores-local-only)" "$safe_temp_parent" "$safe_temp_parent" \
  --daemon-log-attempts 5

# A daemon that ignores SIGTERM is killed after the exit bound and fails the
# smoke instead of hanging it. The bound is lowered to 5 polls (one second) so
# the case does not wait the production minute.
if "$smoke" "$(release ok ignores-term)" "$inputs/hermes.tar.zst" "$inputs/runtime-catalog.json" \
  "$inputs/runtime-catalog-anchor.json" "$fixture_root/smoke-hermes" \
  --temp-parent-primary "$safe_temp_parent" \
  --temp-parent-fallback "$safe_temp_parent" \
  --daemon-exit-attempts 5 >/dev/null 2>"$test_root/hung-stderr"; then
  printf '%s\n' 'a daemon ignoring SIGTERM unexpectedly passed' >&2
  exit 1
fi
grep -Fq 'did not exit within 5 polls of SIGTERM and was killed' "$test_root/hung-stderr"
hung_pid="$(sed -n 's/^controlled daemon pid \([0-9][0-9]*\)$/\1/p' "$test_root/hung-stderr")"
if [[ -z "$hung_pid" ]] || kill -0 "$hung_pid" 2>/dev/null; then
  printf '%s\n' 'the daemon that ignored SIGTERM is still running' >&2
  exit 1
fi

# A release directory without the daemon is refused before anything starts.
incomplete="$test_root/incomplete"
mkdir -p "$incomplete"
cp "$ok_release/pohunek" "$incomplete/pohunek"
if run_smoke "$incomplete" "$safe_temp_parent" "$safe_temp_parent" >/dev/null 2>&1; then
  printf '%s\n' 'a release without the daemon unexpectedly passed' >&2
  exit 1
fi

# macOS reaches its temporary directories through symlinks (/tmp, /var/tmp,
# $TMPDIR under /var). A symlinked parent that resolves outside any repository
# is accepted; one that resolves into a repository is refused.
symlink_parent="$test_root/symlinked-parent"
ln -s "$safe_temp_parent" "$symlink_parent"
output="$(run_smoke "$ok_release" "$symlink_parent" "$unsafe_temp_parent")"
if [[ "$output" != *"Hermes release-plugin smoke passed."* ]]; then
  printf '%s\n' 'symlinked temporary parent was not accepted' >&2
  exit 1
fi
unsafe_link="$test_root/unsafe-link"
ln -s "$unsafe_temp_parent" "$unsafe_link"
if run_smoke "$ok_release" "$unsafe_link" "$unsafe_link" >/dev/null 2>&1; then
  printf '%s\n' 'symlink into a repository unexpectedly passed' >&2
  exit 1
fi

# A parent too long for the daemon socket path is skipped, and the script fails
# with the byte budget when no parent fits. 60 characters exceed both the
# Darwin and the Linux budget.
long_parent="$safe_temp_parent/$(printf 'p%.0s' $(seq 1 60))"
mkdir -p "$long_parent"
output="$(run_smoke "$ok_release" "$long_parent" "$safe_temp_parent")"
if [[ "$output" != *"Hermes release-plugin smoke passed."* ]]; then
  printf '%s\n' 'too-long temporary parent did not fall through to a short one' >&2
  exit 1
fi
expect_failure 'short enough for the daemon socket path' "$ok_release" "$long_parent" "$long_parent"

# The plugin files must be non-empty: an empty file cannot come from the
# package's operator payload.
if run_smoke "$(release empty-assets ok)" "$safe_temp_parent" "$safe_temp_parent" >/dev/null 2>&1; then
  printf '%s\n' 'empty plugin assets unexpectedly passed' >&2
  exit 1
fi

# The no-daemon form installs from the release's own runtime/ and starts no
# daemon. Each case gets a release directory that carries the package, the
# catalog and the anchor.
offline_release() {
  local directory
  directory="$(release "$1" ok)"
  mkdir -p "$directory/runtime/packages"
  cp "$inputs/hermes.tar.zst" "$directory/runtime/packages/hermes.tar.zst"
  cp "$inputs/runtime-catalog.json" "$directory/runtime/runtime-catalog.json"
  cp "$inputs/runtime-catalog-anchor.json" "$directory/runtime-catalog-anchor.json"
  printf '%s\n' "$directory"
}

run_offline() {
  "$smoke" --no-daemon "$1" "$fixture_root/smoke-hermes" \
    --temp-parent-primary "$safe_temp_parent" \
    --temp-parent-fallback "$safe_temp_parent"
}

output="$(run_offline "$(offline_release ok)")"
if [[ "$output" != *"Hermes release-plugin smoke passed."* ]]; then
  printf '%s\n' 'the no-daemon smoke did not report success' >&2
  exit 1
fi
if [[ -n "$(find "$safe_temp_parent" -mindepth 1 -maxdepth 1 -name 'pohunek-hermes-release.*' -print)" ]]; then
  printf '%s\n' 'the no-daemon smoke left its private root behind' >&2
  exit 1
fi

# expect_offline_failure <message> <mode>: the no-daemon smoke fails with the message.
expect_offline_failure() {
  if run_offline "$(offline_release "$2")" >/dev/null 2>"$test_root/offline-stderr"; then
    printf 'no-daemon smoke unexpectedly passed, expected: %s\n' "$1" >&2
    exit 1
  fi
  if ! grep -Fq -- "$1" "$test_root/offline-stderr"; then
    printf 'no-daemon smoke failed without %s:\n' "$1" >&2
    cat "$test_root/offline-stderr" >&2
    exit 1
  fi
}
expect_offline_failure 'did not take the offline route' daemon-route
expect_offline_failure 'reported source=embedded' embedded

# A release without the Hermes package is refused before anything runs.
no_package="$(offline_release ok)"
rm -f "$no_package/runtime/packages/hermes.tar.zst"
if run_offline "$no_package" >/dev/null 2>&1; then
  printf '%s\n' 'a release without the Hermes package unexpectedly passed' >&2
  exit 1
fi

printf '%s\n' 'controlled Hermes release-plugin smoke passed'
