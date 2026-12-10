// Format one generated directory with the repository's Prettier configuration.
//
// `cargo xtask ts generate` and `cargo xtask ts check` call this script on the
// directory they just emitted (the committed bindings, or a scratch copy a
// check compares against), so the committed TypeScript has one canonical
// layout without the Rust generator carrying a formatter. The layout comes from
// `.prettierrc.json` and the `prettier` pin in the root `package.json`; the
// generated files are only as reproducible as that pin and the lockfile, so a
// changed pin or configuration changes the committed bindings and fails
// `cargo xtask ts check`.
//
// Prettier is a root devDependency of the Bun workspace, so run `bun install`
// once in the repository root before the first generation.
//
// `.prettierrc.json` sets two options on purpose. `printWidth: 120` is the
// width the bindings had before the formatter switch, so the reformat diff
// stays close to a line-for-line churn; `quoteProps: "preserve"` keeps wire
// keys such as `subscribe` quoted, because the generated method map marks them
// quoted on purpose and Prettier would otherwise unquote them.

import { readdir, readFile, writeFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { format, resolveConfig } from "prettier";

// Relative to this file (`sdk/ts/scripts`).
const REPOSITORY_ROOT = join(dirname(fileURLToPath(import.meta.url)), "..", "..", "..");
const CONFIG_PATH = join(REPOSITORY_ROOT, ".prettierrc.json");
const TYPESCRIPT_EXTENSION = ".ts";
const USAGE = "usage: bun sdk/ts/scripts/format-generated.ts <directory>";

async function main(): Promise<void> {
  const directory = process.argv[2];
  if (directory === undefined) {
    throw new Error(USAGE);
  }
  const config = await resolveConfig(CONFIG_PATH, { config: CONFIG_PATH });
  if (config === null) {
    throw new Error(`${CONFIG_PATH} holds no Prettier configuration`);
  }
  const entries = await readdir(directory);
  const names = entries.filter((entry) => entry.endsWith(TYPESCRIPT_EXTENSION)).sort();
  for (const name of names) {
    const path = join(directory, name);
    const source = await readFile(path, "utf8");
    // `filepath` selects the parser; without it the configuration has none.
    await writeFile(path, await format(source, { ...config, filepath: path }), "utf8");
  }
}

await main().catch((error: unknown) => {
  const message = error instanceof Error ? error.message : String(error);
  console.error(`format-generated: ${message}`);
  process.exitCode = 1;
});
