import { afterEach, describe, expect, test } from "bun:test";
import {
  PROTOCOL_VERSION,
  type HostCapabilities,
  type SessionLossGroupsParams,
  type SessionLossGroupsResult,
} from "@pohunek/protocol";
import {
  Client,
  ClientError,
  SESSION_LOSS_GROUPS_REQUEST_BUDGET_MS,
  connectTcp,
} from "@pohunek/sdk";
import {
  errResponseLine,
  minimalSessionInfo,
  okResponseLine,
  parseRequestLine,
  requestIdFromLine,
  startTcpDaemon,
  type MockDaemon,
  type ScriptStep,
} from "./mock-daemon";

/**
 * `session.loss_groups` is sent only to a daemon that advertises
 * `session_loss_groups_supported`; `recoverSessions` resumes members one by one
 * and keeps going after a refusal.
 */

const HOST = "netbird:loss-groups";
const SETTLE_MS = 100;
// Equal to the suite hang guard: a lost reply fails the test instead of a short client deadline.
const REQUEST_TIMEOUT_MS = 120_000;
// A reply that outlasts the short client timeout but fits the dedicated budget.
const SHORT_REQUEST_TIMEOUT_MS = 200;
const SLOW_REPLY_MS = 800;
const RESUME_REFUSED_CODE = "session_not_found";
const RESUME_REFUSED_MSG = "no lost session with that id";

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

function loss(): SessionLossGroupsResult {
  return {
    groups: [
      {
        id: "lg-01JTEST",
        first_detected_at: "2026-12-10T08:00:00Z",
        last_detected_at: "2026-12-10T08:00:02Z",
        causes: { oom: 2 },
        members: ["s-a", "s-b"],
      },
    ],
    ungrouped: [],
  };
}

function lossStep(): ScriptStep {
  return {
    kind: "reply",
    line: (line) => okResponseLine(requestIdFromLine(line), loss()),
  };
}

function resumeOkStep(): ScriptStep {
  return {
    kind: "reply",
    line: (line) => okResponseLine(requestIdFromLine(line), {
      session: minimalSessionInfo(),
    }),
  };
}

function resumeRefusedStep(): ScriptStep {
  return {
    kind: "reply",
    line: (line) => errResponseLine(requestIdFromLine(line), {
      class: "runtime",
      code: RESUME_REFUSED_CODE,
      msg: RESUME_REFUSED_MSG,
    }),
  };
}

function resumeNotRecoverableStep(): ScriptStep {
  return {
    kind: "reply",
    line: (line) => errResponseLine(requestIdFromLine(line), {
      class: "daemon",
      code: "session_runtime_not_recoverable",
      msg: "the session is no longer lost",
    }),
  };
}

async function connect(daemon: MockDaemon): Promise<Client> {
  if (daemon.endpoint.kind !== "tcp") {
    throw new Error("loss groups tests require a real TCP endpoint");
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

describe("session.loss_groups against a mock daemon", () => {
  test("a capable daemon returns the loss groups for the requested selector", async () => {
    const daemon = track(await startTcpDaemon([
      inspectStep({ session_loss_groups_supported: true }),
      lossStep(),
    ]));
    const client = await connect(daemon);
    const params: SessionLossGroupsParams = { preflight: false };
    const result = await client.sessionLossGroups(params);

    expect(result).toEqual(loss());
    const seen = await methodsSeen(daemon, 2);
    expect(seen.map((request) => request["method"])).toEqual([
      "host.inspect",
      "session.loss_groups",
    ]);
    expect(seen[1]?.["params"]).toEqual({ preflight: false });
    await client.close();
  });

  test("a reply slower than the default request timeout is awaited within the dedicated budget", async () => {
    const slowReply = new Promise<void>((resolve) => setTimeout(resolve, SLOW_REPLY_MS));
    const daemon = track(await startTcpDaemon([
      inspectStep({ session_loss_groups_supported: true }),
      {
        kind: "gate",
        ready: slowReply,
        line: (line) => okResponseLine(requestIdFromLine(line), loss()),
      },
    ]));
    if (daemon.endpoint.kind !== "tcp") {
      throw new Error("loss groups tests require a real TCP endpoint");
    }
    const client = await connectTcp(
      HOST,
      { host: daemon.endpoint.host, port: daemon.endpoint.port },
      { requestTimeoutMs: SHORT_REQUEST_TIMEOUT_MS },
    );

    expect(SESSION_LOSS_GROUPS_REQUEST_BUDGET_MS).toBe(5 * 60 * 1_000);
    expect(await client.sessionLossGroups({ preflight: true })).toEqual(loss());
    await client.close();
  });

  test("a daemon without the capability flag is refused before the request is sent", async () => {
    const daemon = track(await startTcpDaemon([inspectStep({ session_loss_groups_supported: false })]));
    const client = await connect(daemon);
    const error = await rejection(client.sessionLossGroups({}));

    expect(error.kind).toBe("sessionLossGroupsUnsupported");
    expect(error.code).toBe("session_loss_groups_unsupported");
    expect(error.errorClass).toBe("daemon");
    const seen = await methodsSeen(daemon, 1);
    expect(seen.map((request) => request["method"])).toEqual(["host.inspect"]);
    await daemon.expectNoRequest(SETTLE_MS);
    await client.close();
  });

  test("recoverSessions resumes every id in order and continues after a refusal", async () => {
    const daemon = track(await startTcpDaemon([
      resumeOkStep(),
      resumeRefusedStep(),
      resumeNotRecoverableStep(),
    ]));
    const client = await connect(daemon);
    const seen: string[] = [];
    const members = await client.recoverSessions(["s-a", "s-b", "s-c"], {
      onEach: (member) => seen.push(`${member.sessionId}:${member.outcome}`),
    });

    expect(members.map((member) => [member.sessionId, member.outcome])).toEqual([
      ["s-a", "recovered"],
      ["s-b", "refused"],
      ["s-c", "skipped"],
    ]);
    expect(seen).toEqual(["s-a:recovered", "s-b:refused", "s-c:skipped"]);
    const refused = members[1];
    expect(refused?.outcome === "refused" ? refused.error.code : undefined).toBe(RESUME_REFUSED_CODE);

    const requests = await methodsSeen(daemon, 3);
    expect(requests.map((request) => request["method"])).toEqual([
      "session.resume",
      "session.resume",
      "session.resume",
    ]);
    expect(requests.map((request) => request["params"])).toEqual([
      { session_id: "s-a", accept_profile_change: false },
      { session_id: "s-b", accept_profile_change: false },
      { session_id: "s-c", accept_profile_change: false },
    ]);
    await client.close();
  });
});
