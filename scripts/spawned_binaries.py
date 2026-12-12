"""The spawned test binaries and their override variables, in one place.

Integration scenarios spawn workspace binaries by file name through
`pohunek_test_support::bin_exe`. That helper resolves, in order, the
`POHUNEK_<NAME>_BIN` override, then `CARGO_BIN_EXE_<name>` (which Cargo sets
only for a test of the binary's own package), then the binary beside the
profile directory.

`bin_exe` names its variable explicitly for the binaries in
`BINARY_OVERRIDE_VARS` (`crates/test-support/src/lib.rs`); a binary without an
entry derives `POHUNEK_<NAME>_BIN` from its file name (upper-cased, every
other character replaced by `_`). This module is that table for the scripts,
plus the package and features each binary is built with. `scripts/affected`
builds a narrowed run's missing binaries from it; `scripts/red-on-old` builds
every cross-package binary per tree and points the overrides at that tree,
so a scenario can never spawn a binary the tree did not build or a value the
caller exported.

Two classes of binary appear here:

* Cross-package binaries are spawned by tests of other packages, where
  `CARGO_BIN_EXE_<name>` is unset, so both scripts build them explicitly
  (requested `test-util` feature where the crate has one: integration
  scenarios spawn them as test binaries and drive the seams it carries).
* Own-package binaries are spawned only by their own package's tests, so
  Cargo always sets `CARGO_BIN_EXE_<name>` and neither script builds them.
  `scripts/red-on-old` still scrubs their derived override variables from
  each tree's environment (see `scrubbed_override_vars`): a caller-exported
  `POHUNEK_XTASK_BIN` outranks `CARGO_BIN_EXE_xtask` inside `bin_exe`, so
  leaving it reaches both trees and bypasses the per-tree build. Building
  `xtask` ahead of the scenario run is not an option (it depends on the
  CLI, and building it with the scenario's features would rebuild the CLI
  without the seams), and its own package's test run builds it per tree.

`scripts/tests/test_spawned_binaries.py` pins this table against
`BINARY_OVERRIDE_VARS` and derives the rest of `bin_exe`'s contract, so a
renamed variable or a new spawned binary fails a script test instead of
silently leaking a caller binary into both trees of `scripts/red-on-old`.
"""

from __future__ import annotations

# One row per spawned binary: (package, binary file name, build features,
# override variable). `features` is the tuple a `cargo build` requests; an
# empty tuple builds the package's default features. Rows are ordered by
# binary name only for readability; consumers do not depend on the order.
SPAWNED_BINARIES = (
    ("pohunek-cli", "pohunek", ("test-util",), "POHUNEK_CLI_BIN"),
    ("pohunek-daemon", "pohunekd", ("test-util",), "POHUNEK_DAEMON_BIN"),
    ("pohunek-plugin-kit", "pohunek-plugin-kit", (), "POHUNEK_POHUNEK_PLUGIN_KIT_BIN"),
    ("pohunek-session-worker", "pohunek-sessiond", ("test-util",), "POHUNEK_WORKER_BIN"),
    ("pohunek-test-support", "pohunek-test-reaper", (), "POHUNEK_REAPER_BIN"),
    ("xtask", "xtask", (), "POHUNEK_XTASK_BIN"),
)

# Binaries spawned only by their own package's tests: Cargo sets
# `CARGO_BIN_EXE_<name>` for those runs, so no script builds them ahead.
OWN_PACKAGE_BINARIES = ("pohunek-plugin-kit", "xtask")


def derived_override_var(binary: str) -> str:
    """The override `bin_exe` derives for a binary with no registered name."""
    upper = "".join(
        character.upper() if character.isascii() and character.isalnum() else "_"
        for character in binary
    )
    return f"POHUNEK_{upper}_BIN"


def by_binary() -> dict[str, tuple[str, tuple[str, ...], str]]:
    """`{binary: (package, features, override variable)}` for every row."""
    return {
        binary: (package, features, variable)
        for package, binary, features, variable in SPAWNED_BINARIES
    }


def cross_package() -> tuple[tuple[str, str, tuple[str, ...], str], ...]:
    """The rows a test of another package can spawn, built explicitly."""
    own = set(OWN_PACKAGE_BINARIES)
    return tuple(row for row in SPAWNED_BINARIES if row[1] not in own)


def own_package() -> tuple[tuple[str, str, tuple[str, ...], str], ...]:
    """The rows only their own package's tests spawn."""
    own = set(OWN_PACKAGE_BINARIES)
    return tuple(row for row in SPAWNED_BINARIES if row[1] in own)


def scrubbed_override_vars() -> tuple[str, ...]:
    """Override variables removed from a scenario tree's environment.

    The own-package binaries resolve through `CARGO_BIN_EXE_<name>` in
    their own package's run; their derived override must not outrank it
    from a caller export, so `scripts/red-on-old` drops exactly these.
    For a `pohunek-` binary the dropped set also carries the shortened
    `POHUNEK_<suffix>_BIN` form (`POHUNEK_PLUGIN_KIT_BIN`): `bin_exe`
    derives the doubled name from the file name, but callers and the
    issue text name the shortened one, and scrubbing only one form would
    leave the other spelled leak open.
    """
    variables = []
    for _package, binary, _features, variable in own_package():
        variables.append(variable)
        if binary.startswith("pohunek-"):
            shortened = derived_override_var(binary[len("pohunek-"):])
            if shortened not in variables:
                variables.append(shortened)
    return tuple(variables)
