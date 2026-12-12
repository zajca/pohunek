"""The shared spawned-binary table (`scripts/spawned_binaries.py`), stdlib only.

Two scripts used to each hold a copy of the table of binaries a scenario can
start (`scripts/affected` `SPAWNED_BINARIES`, `scripts/red-on-old`
`ALL_BUILDS`/`BIN_OVERRIDE_VARS`), with a third copy of the override names in
`crates/test-support/src/lib.rs` (`BINARY_OVERRIDE_VARS`). A binary added to
one copy alone got no per-tree build or override in `scripts/red-on-old`. The
table now lives in `scripts/spawned_binaries.py`, which both scripts load by
path, and this suite pins it against the Rust source so a drift in either
direction fails here.
"""

import importlib.machinery
import importlib.util
import pathlib
import re
import unittest

SCRIPTS = pathlib.Path(__file__).resolve().parents[1]
ROOT = SCRIPTS.parent
MODULE = SCRIPTS / "spawned_binaries.py"
RUST_SOURCE = ROOT / "crates/test-support/src/lib.rs"


def load(name, path):
    loader = importlib.machinery.SourceFileLoader(name, str(path))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    module = importlib.util.module_from_spec(spec)
    loader.exec_module(module)
    return module


spawned = load("spawned_binaries", MODULE)


TABLE_ROW = re.compile(r"(\w+|\"[^\"]*\")\s*,\s*(\w+(?:::\w+)*|\"[^\"]*\")")


def rust_table():
    """`BINARY_OVERRIDE_VARS` of the Rust source, plus the constants it names.

    Every row of the table body must parse: a row written with a string
    literal or a qualified constant is resolved here, and a row in any
    other shape is an assertion error instead of a silently skipped pair
    (an unparsed row would otherwise shrink the pin without failing it).
    """
    text = RUST_SOURCE.read_text()
    constants = dict(
        re.findall(r'const\s+(\w+):\s*&str\s*=\s*"([^"]*)"', text)
    )
    table = re.search(
        r"const BINARY_OVERRIDE_VARS: &\[.*?\] = &\[(.*?)\];", text, re.DOTALL
    )
    if table is None:
        raise AssertionError("BINARY_OVERRIDE_VARS not found in the Rust source")

    def resolve(token):
        if token.startswith('"'):
            return token[1:-1]
        name = token.rpartition("::")[2]
        if name not in constants:
            raise AssertionError(f"{token!r} is not a string constant of the Rust source")
        return constants[name]

    rows = []
    for chunk in table.group(1).split("),"):
        chunk = chunk.strip().strip("()")
        if not chunk:
            continue
        match = TABLE_ROW.fullmatch(chunk)
        if match is None:
            raise AssertionError(f"unparsed BINARY_OVERRIDE_VARS row: {chunk!r}")
        rows.append((resolve(match.group(1)), resolve(match.group(2))))
    return dict(rows)


class RustTableTest(unittest.TestCase):
    def test_every_registered_override_matches_the_shared_table(self):
        rust = rust_table()
        self.assertTrue(rust, "the Rust table parsed empty")
        for binary, variable in rust.items():
            with self.subTest(binary=binary):
                row = spawned.by_binary().get(binary)
                self.assertIsNotNone(row, f"{binary} missing from the shared table")
                self.assertEqual(row[2], variable)

    def test_a_cross_package_binary_without_a_rust_entry_derives_its_variable(self):
        # `bin_exe` falls back to `POHUNEK_<NAME>_BIN` for a binary with no
        # registered name; a cross-package row has no such entry only if its
        # variable is exactly that derivation.
        rust = rust_table()
        for _package, binary, _features, variable in spawned.cross_package():
            if binary not in rust:
                self.assertEqual(variable, spawned.derived_override_var(binary), binary)


class SharedTableTest(unittest.TestCase):
    def test_binaries_are_unique_and_variables_match_the_derivation(self):
        # A binary with a registered name in `BINARY_OVERRIDE_VARS` keeps the
        # irregular name (`pohunek` -> `POHUNEK_CLI_BIN`); every other row
        # must carry the derived name `bin_exe` computes, or a caller export
        # of the derived variable would outrank the tree's own build.
        rust = rust_table()
        binaries = [row[1] for row in spawned.SPAWNED_BINARIES]
        self.assertEqual(len(binaries), len(set(binaries)))
        variables = [row[3] for row in spawned.SPAWNED_BINARIES]
        self.assertEqual(len(variables), len(set(variables)))
        for _package, binary, _features, variable in spawned.SPAWNED_BINARIES:
            if binary not in rust:
                self.assertEqual(
                    variable, spawned.derived_override_var(binary), binary
                )

    def test_the_own_package_rows_are_exactly_the_unregistered_binaries(self):
        # `xtask` and `pohunek-plugin-kit` are the spawned binaries outside
        # `BINARY_OVERRIDE_VARS`: only their own package spawns them, so
        # Cargo's `CARGO_BIN_EXE_<name>` decides and `red-on-old` scrubs
        # their derived override instead of building them ahead.
        rust = rust_table()
        own = {row[1] for row in spawned.own_package()}
        self.assertEqual(own, {"pohunek-plugin-kit", "xtask"})
        for binary in own:
            self.assertNotIn(binary, rust)
        scrubbed = set(spawned.scrubbed_override_vars())
        for binary in own:
            self.assertIn(spawned.derived_override_var(binary), scrubbed)
        # The shortened `pohunek-` spelling is scrubbed too: `bin_exe`
        # derives `POHUNEK_POHUNEK_PLUGIN_KIT_BIN` from the file name,
        # but the shortened `POHUNEK_PLUGIN_KIT_BIN` is the name callers
        # write, so both forms must leave the tree environment.
        self.assertIn("POHUNEK_PLUGIN_KIT_BIN", scrubbed)
        self.assertIn("POHUNEK_XTASK_BIN", scrubbed)

    def test_each_row_names_a_real_workspace_binary(self):
        # The pin against the manifests: a row whose package or binary does
        # not exist would build nothing and point its override at a path the
        # tree never produced.
        for package, binary, _features, _variable in spawned.SPAWNED_BINARIES:
            manifests = sorted((ROOT / "crates").glob(f"*/Cargo.toml"))
            owners = [
                manifest.parent.name
                for manifest in manifests
                if f'name = "{package}"' in manifest.read_text()
            ]
            self.assertEqual(len(owners), 1, package)
            manifest = ROOT / "crates" / owners[0] / "Cargo.toml"
            self.assertIn(f'name = "{binary}"', manifest.read_text(), package)


class ScriptParityTest(unittest.TestCase):
    """Both scripts read the one table; neither keeps a second copy."""

    def test_affected_places_exactly_the_cross_package_rows(self):
        affected = load("affected", SCRIPTS / "affected")
        all_members = [
            {"name": row[0], "dir": f"crates/{row[0]}", "deps": []}
            for row in spawned.SPAWNED_BINARIES
        ]
        placed = affected.placed_binaries(set(), all_members)
        self.assertEqual(
            {(package, binary, features) for package, binary, features in placed},
            {
                (package, binary, features)
                for package, binary, features, _variable in spawned.cross_package()
            },
        )
        selected = {row[0] for row in spawned.SPAWNED_BINARIES}
        self.assertEqual(affected.placed_binaries(selected, all_members), [])

    def test_red_on_old_loads_the_shared_module_once_from_the_new_tree(self):
        # The table is a property of the harness, not of the code under
        # test: loaded once from the new tree and shared by both trees, so
        # restoring the old tree to the merge base cannot delete or revert
        # the module mid-run (the MEDIUM of review round 1 on #2880).
        text = (SCRIPTS / "red-on-old").read_text()
        self.assertIn("load_spawned_binaries(root)", text)
        self.assertNotIn("load_spawned_binaries(worktree)", text)
        self.assertIn("new_tree.spawned", text)
        self.assertIn("scrubbed_override_vars()", text)

    def test_no_script_keeps_a_second_spawned_table(self):
        for script in ("affected", "red-on-old"):
            text = (SCRIPTS / script).read_text()
            self.assertNotIn("SPAWNED_BINARIES = (", text, script)
            self.assertNotIn("ALL_BUILDS", text, script)
            self.assertNotIn("BIN_OVERRIDE_VARS = {", text, script)


if __name__ == "__main__":
    unittest.main()
