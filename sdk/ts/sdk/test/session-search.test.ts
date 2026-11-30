import { afterEach, describe, expect, test } from "bun:test";
import { PROTOCOL_VERSION, type HostCapabilities, type SessionSearchParams } from "@pohunek/protocol";
import { Client, ClientError, connectTcp } from "@pohunek/sdk";
import {
  okResponseLine,
  parseRequestLine,
  requestIdFromLine,
  startTcpDaemon,
  type MockDaemon,
  type ScriptStep,
} from "./mock-daemon";

/**
 * `sessionSearch` is sent only to a daemon that advertises
 * `session_search_supported`: an older daemon answers `method_not_found`, so
 * the client refuses before sending the search.
 */

const HOST = "netbird:session-search";
const SETTLE_MS = 100;
// Equal to the suite hang guard: a lost reply fails the test instead of a short client deadline.
const REQUEST_TIMEOUT_MS = 120_000;

const open: Array<{ close(): Promise<void> }> = [];

afterEach(async () => {
  while (open.length > 0) {
    await open.pop()?.close();
  }
});

function track<T extends { close(): Promise<void> }>(resource: T): T {
  open.push(resource);
  return resource;
}

function searchParams(): SessionSearchParams {
  return { pattern: "needle", session_ids: ["s-1"] };
}

/** Answers without closing the connection, so the next request can reuse it. */
function keepOpen(line: (requestLine: string) => string): ScriptStep {
  return { kind: "gate", ready: Promise.resolve(), line };
}

function inspectStep(flags: Partial<HostCapabilities>): ScriptStep {
  return keepOpen((line) => okResponseLine(requestIdFromLine(line), {
    daemon_version: "0.0.0-test",
    protocol_version: PROTOCOL_VERSION,
    supported_agents: [],
    runtimes: [],
    git_available: true,
    ...flags,
  }));
}

function searchStep(): ScriptStep {
  return {
    kind: "reply",
    line: (line) => okResponseLine(requestIdFromLine(line), {
      hits: [{
        session_id: "s-1",
        offset: 11,
        line_start: 11,
        line_end: 28,
        excerpt: "needle here",
      }],
      sessions_searched: 1,
      skipped: [],
      sessions_with_more: [],
      total_cap_hit: false,
      deadline_hit: false,
    }),
  };
}

async function connect(daemon: MockDaemon): Promise<Client> {
  if (daemon.endpoint.kind !== "tcp") {
    throw new Error("session search tests require a real TCP endpoint");
  }
  return connectTcp(
    HOST,
    { host: daemon.endpoint.host, port: daemon.endpoint.port },
    { requestTimeoutMs: REQUEST_TIMEOUT_MS },
  );
}

async function methodsSeen(daemon: MockDaemon, count: number): Promise<Array<Record<string, unknown>>> {
  const requests: Array<Record<string, unknown>> = [];
  for (let index = 0; index < count; index += 1) {
    requests.push(parseRequestLine(await daemon.nextRequest()));
  }
  return requests;
}

async function rejection(promise: Promise<unknown>): Promise<ClientError> {
  try {
    await promise;
  } catch (error: unknown) {
    expect(error).toBeInstanceOf(ClientError);
    return error as ClientError;
  }
  throw new Error("expected the call to reject with ClientError");
}

describe("sessionSearch against a mock daemon", () => {
  test("a daemon without the capability flag is refused before the search is sent", async () => {
    const daemon = track(await startTcpDaemon([inspectStep({})]));
    const client = await connect(daemon);
    const error = await rejection(client.sessionSearch(searchParams()));

    expect(error.kind).toBe("sessionSearchUnsupported");
    expect(error.code).toBe("session_search_unsupported");
    expect(error.errorClass).toBe("daemon");
    const seen = await methodsSeen(daemon, 1);
    expect(seen.map((request) => request["method"])).toEqual(["host.inspect"]);
    await daemon.expectNoRequest(SETTLE_MS);
    await client.close();
  });

  test("a capable daemon receives the search", async () => {
    const daemon = track(await startTcpDaemon([
      inspectStep({ session_search_supported: true }),
      searchStep(),
    ]));
    const client = await connect(daemon);
    const result = await client.sessionSearch(searchParams());

    expect(result.sessions_searched).toBe(1);
    expect(result.hits?.[0]?.excerpt).toBe("needle here");
    const seen = await methodsSeen(daemon, 2);
    expect(seen.map((request) => request["method"])).toEqual([
      "host.inspect",
      "session.search",
    ]);
    await client.close();
  });
});
