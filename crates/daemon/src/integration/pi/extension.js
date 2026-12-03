// Pohunek launch-hook extension for the Pi coding agent.
//
// The daemon writes this file into the session's private launch-input
// directory and starts Pi with `-e <path>`. Pi loads it inside its own root
// process beside the user's extensions, so every report here comes from the
// process the worker started and names no other process.
//
// The extension sends the same newline-delimited JSON records the shell
// reporters send to `POHUNEK_WORKER_SOCKET_PATH`. It reports only identity and
// prompt acceptance; activity stays with Pi's program-status records and
// screen rules, and this file draws nothing.
//
// Outside a Pohunek session (`POHUNEK_ENV` or `POHUNEK_SESSION_ID` absent) the
// factory is inert. It never opens a socket or a trace file in the factory.

import { constants as fsConstants, closeSync, fstatSync, lstatSync, openSync, renameSync, writeSync } from "node:fs";
import { createConnection } from "node:net";

const PROVIDER = "pi";
const IDENTITY_TTL_MS = 30_000;
const SOCKET_TIMEOUT_MS = 500;
const MAX_TRACE_LINE_BYTES = 512;
const MAX_TRACE_BYTES_DIGITS = 15;
const TRACE_ROTATED_SUFFIX = ".1";
const TRACE_OPEN_ATTEMPTS = 3;
const TRACE_SHARED_MODE_BITS = 0o077;
const TRACE_FILE_MODE = 0o600;
const SESSION_SOURCES = new Set(["startup", "resume"]);
const PROMPT_SOURCES = new Set(["interactive", "rpc"]);

const TRACE_OPEN_FLAGS =
  fsConstants.O_WRONLY |
  fsConstants.O_APPEND |
  fsConstants.O_CREAT |
  (fsConstants.O_NOFOLLOW ?? 0) |
  (fsConstants.O_CLOEXEC ?? 0) |
  (fsConstants.O_NONBLOCK ?? 0);

const session = process.env.POHUNEK_SESSION_ID;
const workerSocket = process.env.POHUNEK_WORKER_SOCKET_PATH;
const workerInstance = process.env.POHUNEK_WORKER_INSTANCE_ID;
const traceMaxBytes = positiveInt(process.env.POHUNEK_HOOK_TRACE_MAX_BYTES);
const tracePath = process.env.POHUNEK_HOOK_TRACE_PATH;
const traceEnabled = Boolean(tracePath) && tracePath.startsWith("/") && traceMaxBytes !== null;

let lastSequence = 0n;

function positiveInt(raw) {
  if (typeof raw !== "string" || !/^[1-9][0-9]{0,14}$/.test(raw) || raw.length > MAX_TRACE_BYTES_DIGITS) {
    return null;
  }
  return Number(raw);
}

function nextSequence() {
  // Pi reloads extensions for `/new`, `/resume`, `/fork` and `/reload`, so a
  // per-instance counter would restart. The host monotonic clock keeps every
  // report of one process ordered, and the fallback covers a clock that did
  // not advance between two sends in this runtime. The exact BigInt digits go
  // on the wire, so JSON.stringify cannot round a sequence past 2^53.
  let now = process.hrtime.bigint();
  if (now <= lastSequence) {
    now = lastSequence + 1n;
  }
  lastSequence = now;
  return JSON.rawJSON(now.toString());
}

function errnoName(error) {
  return typeof error?.code === "string" ? error.code : null;
}

function trace(reason, detail) {
  if (!traceEnabled) {
    return;
  }
  const entry = {
    ts: new Date().toISOString(),
    session,
    provider: PROVIDER,
    reason,
  };
  if (detail) {
    entry.detail = detail;
  }
  const line = `${JSON.stringify(entry)}\n`;
  const bytes = Buffer.byteLength(line);
  if (bytes > MAX_TRACE_LINE_BYTES || bytes > traceMaxBytes) {
    return;
  }
  for (let attempt = 0; attempt < TRACE_OPEN_ATTEMPTS; attempt += 1) {
    let descriptor;
    try {
      descriptor = openSync(tracePath, TRACE_OPEN_FLAGS, TRACE_FILE_MODE);
    } catch {
      return;
    }
    try {
      const opened = fstatSync(descriptor);
      const owner = process.getuid?.();
      if (!opened.isFile() || opened.nlink !== 1) {
        return;
      }
      if (owner !== undefined && opened.uid !== owner) {
        return;
      }
      if ((opened.mode & TRACE_SHARED_MODE_BITS) !== 0) {
        return;
      }
      const current = lstatSync(tracePath);
      if (current.dev !== opened.dev || current.ino !== opened.ino) {
        // Another reporter rotated the trace while this one waited.
        continue;
      }
      if (opened.size + bytes <= traceMaxBytes) {
        writeSync(descriptor, line);
        return;
      }
      renameSync(tracePath, `${tracePath}${TRACE_ROTATED_SUFFIX}`);
    } catch {
      return;
    } finally {
      try {
        closeSync(descriptor);
      } catch {
        // A failed close never changes the report this trace describes.
      }
    }
  }
}

function workerRoute() {
  if (!workerSocket) {
    trace("worker_socket_missing", "unset");
    return null;
  }
  if (!workerInstance) {
    trace("worker_instance_missing");
    return null;
  }
  return { socket: workerSocket, instance: workerInstance };
}

function send(request) {
  const route = workerRoute();
  if (route === null) {
    return Promise.resolve(false);
  }
  return new Promise((resolve) => {
    let settled = false;
    let response = "";
    const socket = createConnection({ path: route.socket });
    const finish = (accepted) => {
      if (settled) {
        return;
      }
      settled = true;
      socket.destroy();
      resolve(accepted);
    };
    socket.setTimeout(SOCKET_TIMEOUT_MS, () => {
      trace("worker_timeout");
      finish(false);
    });
    socket.on("connect", () => {
      socket.write(`${JSON.stringify(request)}\n`);
    });
    socket.on("data", (chunk) => {
      response += chunk.toString("utf8");
      if (!response.includes("\n")) {
        return;
      }
      const line = response.slice(0, response.indexOf("\n"));
      let answer = null;
      try {
        answer = JSON.parse(line);
      } catch {
        answer = null;
      }
      if (answer === null || typeof answer !== "object") {
        trace("worker_closed", "malformed");
        finish(false);
        return;
      }
      if (answer.ok !== true) {
        trace("worker_refused");
      }
      finish(answer.ok === true);
    });
    socket.on("error", (error) => {
      trace("worker_unreachable", errnoName(error));
      finish(false);
    });
    socket.on("close", () => {
      finish(false);
    });
  });
}

function baseRequest(sequence) {
  return {
    runtime_id: workerInstance,
    provider: PROVIDER,
    pid: process.pid,
    sequence,
  };
}

function expiresAt() {
  return new Date(Date.now() + IDENTITY_TTL_MS).toISOString();
}

function reportIdentity(reason, sessionId) {
  const request = {
    type: "identity_report",
    ...baseRequest(nextSequence()),
    expires_at: expiresAt(),
    reference_kind: "id",
    native_reference: sessionId,
  };
  if (SESSION_SOURCES.has(reason)) {
    request.session_source = reason;
  }
  return send(request);
}

function releaseIdentity() {
  return send({
    type: "identity_release",
    ...baseRequest(nextSequence()),
  });
}

function acceptPrompt() {
  return send({
    type: "prompt_accepted",
    ...baseRequest(nextSequence()),
    expires_at: expiresAt(),
  });
}

export default function pohunekPi(pi) {
  if (process.env.POHUNEK_ENV !== "1" || !session) {
    return;
  }

  pi.on("session_start", async (event, ctx) => {
    const sessionId = ctx.sessionManager.getSessionId();
    if (typeof sessionId !== "string" || sessionId.length === 0) {
      trace("native_reference_missing");
      return;
    }
    await reportIdentity(event.reason, sessionId);
  });

  pi.on("input", (event) => {
    if (PROMPT_SOURCES.has(event.source)) {
      // The prompt must not wait for the worker: a slow or absent socket is
      // bounded by the send itself, and Pi continues at once.
      void acceptPrompt();
    }
    return { action: "continue" };
  });

  pi.on("session_shutdown", async (event) => {
    // `/reload` replaces the extension runtime but keeps the conversation in
    // the same process. The new runtime reports the same identity; releasing
    // here would clear it before or after that report depending on socket
    // ordering, so reload keeps the claim.
    if (event?.reason === "reload") {
      return;
    }
    await releaseIdentity();
  });
}
