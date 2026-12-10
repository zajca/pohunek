// Contract of `format-generated.ts`: the script formats a directory of emitted
// TypeScript with the repository's Prettier configuration, is idempotent (a
// check compares two formatted copies), and refuses an invocation without a
// directory instead of formatting nothing silently.

import { execFile } from "node:child_process";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { afterAll, beforeAll, expect, test } from "bun:test";

const execFileAsync = promisify(execFile);
const SCRIPT = join(dirname(fileURLToPath(import.meta.url)), "..", "format-generated.ts");
const BUN_EXECUTABLE = process.execPath;
// `printWidth` of `.prettierrc.json`; the fixture exceeds it on one line.
const PRINT_WIDTH = 120;
// One Bun start-up plus one small file formats in about 0.2 s; the budget keeps
// room for a loaded macOS runner.
const RUN_TIMEOUT_MS = 30_000;

// Unformatted on purpose: the union of short aliases fits on one line, the
// long call exceeds the print width, and `"subscribe"` keeps its quote
// (`quoteProps: "preserve"` keeps what the generator wrote, `"as-needed"`
// would strip it).
const SOURCE = [
  'export type Flag = "alpha-one" | "beta-two" | "gamma-three" | "delta-four" | "epsilon-five" | "zeta-six";',
  "",
  "export const METHODS = {",
  '  "subscribe": { params: { filter: "all", limit: 10 }, output: "none" },',
  "};",
  "",
  "export const LONG = describeTheWholeThingForALineThatTheFormatterWraps(\"first argument\", \"second argument\", \"third argument\", \"fourth\");",
  "",
].join("\n");

let directory = "";

beforeAll(async () => {
  directory = await mkdtemp(join(tmpdir(), "format-generated-"));
  await writeFile(join(directory, "sample.ts"), SOURCE, "utf8");
});

afterAll(async () => {
  await rm(directory, { recursive: true, force: true });
});

async function run(args: readonly string[]): Promise<{ code: number; stdout: string; stderr: string }> {
  try {
    const result = await execFileAsync(BUN_EXECUTABLE, [SCRIPT, ...args], {
      timeout: RUN_TIMEOUT_MS,
    });
    return { code: 0, stdout: result.stdout, stderr: result.stderr };
  } catch (error) {
    const failure = error as { code?: number; stdout?: string; stderr?: string };
    return {
      code: typeof failure.code === "number" ? failure.code : 1,
      stdout: failure.stdout ?? "",
      stderr: failure.stderr ?? "",
    };
  }
}

test("formats every TypeScript file in the directory with the repository config", async () => {
  const result = await run([directory]);
  expect(result.code).toBe(0);
  const formatted = await readFile(join(directory, "sample.ts"), "utf8");

  for (const line of formatted.split("\n")) {
    expect(line.length).toBeLessThanOrEqual(PRINT_WIDTH);
  }
  // The short alias stays on one line: Prettier, not the generator, decides.
  expect(formatted).toContain(
    'export type Flag = "alpha-one" | "beta-two" | "gamma-three" | "delta-four" | "epsilon-five" | "zeta-six";\n',
  );
  // `quoteProps: "preserve"` keeps the quoted key the generator emitted.
  expect(formatted).toContain('  "subscribe": {');
  expect(formatted.endsWith("\n")).toBe(true);
  expect(formatted.endsWith("\n\n")).toBe(false);
});

test("a second run leaves the formatted directory unchanged", async () => {
  const before = await readFile(join(directory, "sample.ts"), "utf8");
  const result = await run([directory]);
  expect(result.code).toBe(0);
  expect(await readFile(join(directory, "sample.ts"), "utf8")).toBe(before);
});

test("refuses an invocation without a directory", async () => {
  const result = await run([]);
  expect(result.code).not.toBe(0);
  expect(result.stderr).toContain("usage: bun sdk/ts/scripts/format-generated.ts");
});
