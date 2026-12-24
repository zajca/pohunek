import type {
  ErrorClass,
  ErrorDetails,
  ProtocolError,
  ProtocolVersion,
  ProtocolVersionRange,
} from "@pohunek/protocol";

/**
 * The class of an error as a client observes it. A class that a newer daemon
 * defines and this build does not reads as `"unknown"`, so the daemon's `code`,
 * `msg` and `recover` stay available. The generated `ErrorClass` type lists
 * only the classes this build defines and is unchanged.
 */
export type ObservedErrorClass = ErrorClass | "unknown";

/** A `ProtocolError` whose class may be `"unknown"`. */
export type ObservedProtocolError = Omit<ProtocolError, "class"> & {
  class: ObservedErrorClass;
};

export const ClientErrorClass = {
  Configuration: "configuration",
  Daemon: "daemon",
  Transport: "transport",
  Runtime: "runtime",
  Discovery: "discovery",
} as const satisfies Record<string, ErrorClass>;

export const ClientErrorCode = {
  DaemonUnreachable: "daemon_unreachable",
  Framing: "framing",
  HostUnreachable: "host_unreachable",
  RemoteDaemonUnavailable: "remote_daemon_unavailable",
  RequestTimeout: "request_timeout",
  SessionResumeOutcomeUnknown: "session_resume_outcome_unknown",
  SessionStopOutcomeUnknown: "session_stop_outcome_unknown",
  SessionRemoveOutcomeUnknown: "session_remove_outcome_unknown",
  SessionRemoveTreeOutcomeUnknown: "session_remove_tree_outcome_unknown",
  SessionTakeOverOutcomeUnknown: "session_take_over_outcome_unknown",
  SessionMoveOutcomeUnknown: "session_move_outcome_unknown",
  SessionTakeBackOutcomeUnknown: "session_take_back_outcome_unknown",
  Io: "io_error",
  Json: "json_error",
  InputWaitContract: "session_input_wait_contract_mismatch",
  VersionMismatch: "version_mismatch",
  DaemonProtocolTooOld: "daemon_protocol_too_old",
  VersionTranslationFailed: "version_translation_failed",
  SessionNewSecretEnvUnsupported: "session_new_secret_env_unsupported",
  SessionNewSecretEnvRelayRefused: "session_new_secret_env_relay_refused",
  SessionNewRequestIdUnsupported: "session_new_request_id_unsupported",
  SessionNewContextPinUnsupported: "session_new_context_pin_unsupported",
  SessionNewFetchRefUnsupported: "session_new_fetch_ref_unsupported",
  SessionNewAgentOptionsUnsupported: "session_new_agent_options_unsupported",
  SessionNewSkipRepoHooksUnsupported: "session_new_skip_repo_hooks_unsupported",
  SessionNewSandboxUnsupported: "session_new_sandbox_unsupported",
  SessionAttentionIsolationUnsupported: "session_attention_isolation_unsupported",
  SessionListTreeFiltersUnsupported: "session_list_tree_filters_unsupported",
  SessionRetentionSelectorUnsupported: "session_retention_selector_unsupported",
  SessionRemoveTreeUnsupported: "session_remove_tree_unsupported",
  SessionLossGroupsUnsupported: "session_loss_groups_unsupported",
  SessionSearchUnsupported: "session_search_unsupported",
  CommandUnsupported: "command_unsupported",
  PackageInstallCommandsUnsupported: "package_install_commands_unsupported",
} as const;

export type ClientErrorKind =
  | "daemonUnreachable"
  | "framing"
  | "protocol"
  | "hostUnreachable"
  | "remoteDaemonUnavailable"
  | "requestTimeout"
  | "sessionResumeOutcomeUnknown"
  | "sessionStopOutcomeUnknown"
  | "sessionRemoveOutcomeUnknown"
  | "sessionRemoveTreeOutcomeUnknown"
  | "sessionTakeOverOutcomeUnknown"
  | "sessionMoveOutcomeUnknown"
  | "sessionTakeBackOutcomeUnknown"
  | "remoteProtocol"
  | "io"
  | "json"
  | "inputWaitContract"
  | "versionMismatch"
  | "daemonProtocolTooOld"
  | "versionTranslation"
  | "sessionNewSecretEnvUnsupported"
  | "sessionNewSecretEnvRelayRefused"
  | "sessionNewRequestIdUnsupported"
  | "sessionNewContextPinUnsupported"
  | "sessionNewFetchRefUnsupported"
  | "sessionNewAgentOptionsUnsupported"
  | "sessionNewSkipRepoHooksUnsupported"
  | "sessionNewSandboxUnsupported"
  | "sessionAttentionIsolationUnsupported"
  | "sessionListTreeFiltersUnsupported"
  | "sessionRetentionSelectorUnsupported"
  | "sessionRemoveTreeUnsupported"
  | "sessionLossGroupsUnsupported"
  | "sessionSearchUnsupported"
  | "commandUnsupported"
  | "packageInstallCommandsUnsupported";

/** Facts of a method that a negotiated protocol version predates. */
export interface DaemonProtocolTooOldDetail {
  /** Route of the remote host, or `undefined` for the local daemon. */
  readonly host: string | undefined;
  readonly method: string;
  /** Protocol version the daemon negotiated for the connection. */
  readonly daemonVersion: ProtocolVersion;
  /** Protocol version that defines the method. */
  readonly requiredVersion: ProtocolVersion;
}

export class ClientError extends Error {
  public override readonly name = "ClientError";
  public readonly kind: ClientErrorKind;
  public readonly errorClass: ObservedErrorClass;
  public readonly code: string;
  public readonly source: unknown;
  /** Set for `daemonProtocolTooOld` errors. */
  public readonly tooOld: DaemonProtocolTooOldDetail | undefined;

  private readonly structured: ObservedProtocolError;

  private constructor(
    kind: ClientErrorKind,
    message: string,
    structured: ObservedProtocolError,
    source?: unknown,
    tooOld?: DaemonProtocolTooOldDetail,
  ) {
    super(message);
    this.tooOld = tooOld;
    this.kind = kind;
    this.errorClass = structured.class;
    this.code = structured.code;
    this.structured = cloneProtocolError(structured);
    this.source = source;
  }

  public static daemonUnreachable(socketPath: string, source: unknown): ClientError {
    const detail = messageFromUnknown(source);
    const msg = `cannot reach the daemon at ${socketPath}: ${detail}`;
    return new ClientError(
      "daemonUnreachable",
      msg,
      protocolError(
        ClientErrorClass.Daemon,
        ClientErrorCode.DaemonUnreachable,
        msg,
        "start the daemon with `pohunek daemon start`",
      ),
      source,
    );
  }

  public static framing(message: string): ClientError {
    return new ClientError(
      "framing",
      `protocol framing error: ${message}`,
      protocolError(
        ClientErrorClass.Transport,
        ClientErrorCode.Framing,
        `protocol framing error: ${message}`,
      ),
    );
  }

  public static protocol(source: ObservedProtocolError): ClientError {
    return new ClientError("protocol", `daemon error: ${source.msg}`, source, source);
  }

  public static remoteProtocol(host: string, source: ObservedProtocolError): ClientError {
    const structured = cloneProtocolError(source);
    structured.msg = `host '${host}': ${source.msg}`;
    return new ClientError("remoteProtocol", structured.msg, structured, source);
  }

  public static hostUnreachable(host: string, source: unknown): ClientError {
    const detail = messageFromUnknown(source);
    const msg = `could not open an overlay connection to host '${host}': ${detail}`;
    return new ClientError(
      "hostUnreachable",
      msg,
      protocolError(
        ClientErrorClass.Transport,
        ClientErrorCode.HostUnreachable,
        msg,
        "check that the host is online and its pohunek daemon is running",
      ),
      source,
    );
  }

  public static remoteDaemonUnavailable(host: string): ClientError {
    const msg = `connected to host '${host}' but no compatible pohunek daemon answered`;
    return new ClientError(
      "remoteDaemonUnavailable",
      msg,
      protocolError(
        ClientErrorClass.Daemon,
        ClientErrorCode.RemoteDaemonUnavailable,
        msg,
        "ensure a matching pohunek daemon is running on the host",
      ),
    );
  }

  public static requestTimeout(
    remoteHost: string | undefined,
    timeoutMs: number,
    phase?: "version probe",
  ): ClientError {
    const target = remoteHost === undefined ? "the local daemon" : `host '${remoteHost}'`;
    const subject = phase === undefined ? "a response" : `a response to the ${phase}`;
    const msg = `timed out after ${timeoutMs}ms waiting for ${subject} from ${target}`;
    return new ClientError(
      "requestTimeout",
      msg,
      protocolError(
        ClientErrorClass.Transport,
        ClientErrorCode.RequestTimeout,
        msg,
        "the request may have completed; reconcile daemon state before retrying a mutation",
      ),
    );
  }

  /**
   * A lifecycle request whose response deadline elapsed. The daemon may still
   * complete it, so the outcome is unknown.
   */
  public static lifecycleOutcomeUnknown(
    operation: LifecycleOperation,
    remoteHost: string | undefined,
    timeoutMs: number,
  ): ClientError {
    const detail = LIFECYCLE_OUTCOME_UNKNOWN[operation];
    const target = remoteHost === undefined ? "the local daemon" : `host '${remoteHost}'`;
    const msg = `timed out after ${timeoutMs}ms waiting for ${target} to ${detail.action}`;
    return new ClientError(
      detail.kind,
      msg,
      protocolError(ClientErrorClass.Transport, detail.code, msg, detail.recover),
    );
  }

  public static io(source: unknown): ClientError {
    const msg = `io error: ${messageFromUnknown(source)}`;
    return new ClientError(
      "io",
      msg,
      protocolError(ClientErrorClass.Runtime, ClientErrorCode.Io, msg),
      source,
    );
  }

  public static json(source: unknown): ClientError {
    const msg = `json error: ${messageFromUnknown(source)}`;
    return new ClientError(
      "json",
      msg,
      protocolError(ClientErrorClass.Daemon, ClientErrorCode.Json, msg),
      source,
    );
  }

  public static inputWaitContract(detail: string): ClientError {
    const msg = `invalid session.input wait response: ${detail}`;
    return new ClientError(
      "inputWaitContract",
      msg,
      protocolError(
        ClientErrorClass.Daemon,
        ClientErrorCode.InputWaitContract,
        msg,
        "delivery outcome is unknown; do not retry blindly; upgrade the daemon and client together, then inspect the session before deciding whether to resend",
      ),
    );
  }

  public static versionMismatch(
    clientVersion: ProtocolVersion | ProtocolVersionRange,
    daemonVersion: ProtocolVersion,
  ): ClientError {
    const clientLabel = typeof clientVersion === "number"
      ? String(clientVersion)
      : `${clientVersion.minimum}..=${clientVersion.maximum}`;
    const msg = `client protocol version ${clientLabel} is incompatible with daemon protocol version ${daemonVersion}`;
    return new ClientError(
      "versionMismatch",
      msg,
      protocolError(
        ClientErrorClass.Daemon,
        ClientErrorCode.VersionMismatch,
        msg,
        "upgrade the older side so both speak the same protocol version",
      ),
    );
  }

  /** A method that the connection's negotiated version predates. */
  public static daemonProtocolTooOld(detail: DaemonProtocolTooOldDetail): ClientError {
    const target = daemonTarget(detail.host);
    const msg = `${target} runs protocol ${detail.daemonVersion}, but \`${detail.method}\` needs protocol ${detail.requiredVersion}`;
    return new ClientError(
      "daemonProtocolTooOld",
      msg,
      protocolError(
        ClientErrorClass.Daemon,
        ClientErrorCode.DaemonProtocolTooOld,
        msg,
        `upgrade pohunek on ${target} to a release that speaks protocol ${detail.requiredVersion}`,
      ),
      undefined,
      { ...detail },
    );
  }

  /** A payload that could not be translated for the negotiated version. */
  public static versionTranslation(
    host: string | undefined,
    daemonVersion: ProtocolVersion,
    source: unknown,
  ): ClientError {
    const target = daemonTarget(host);
    const msg = `a payload cannot be translated for ${target}, which runs protocol ${daemonVersion}`;
    return new ClientError(
      "versionTranslation",
      msg,
      protocolError(
        ClientErrorClass.Daemon,
        ClientErrorCode.VersionTranslationFailed,
        msg,
        `upgrade pohunek on ${target} so both sides speak the same protocol version`,
      ),
      source,
    );
  }

  /**
   * The daemon does not advertise `session_new_secret_env_supported`, so it
   * would drop `secret_env` silently. The message names no variable and no value.
   */
  public static sessionNewSecretEnvUnsupported(host: string | undefined): ClientError {
    const target = daemonTarget(host);
    const msg = `${target} predates secret_env and would drop it silently; nothing was sent`;
    return new ClientError(
      "sessionNewSecretEnvUnsupported",
      msg,
      protocolError(
        ClientErrorClass.Daemon,
        ClientErrorCode.SessionNewSecretEnvUnsupported,
        msg,
        "upgrade the daemon, then retry",
      ),
    );
  }

  /**
   * The daemon does not advertise `session_new_context_pin_supported`, so it
   * would drop `context_package_digest` silently and start an unpinned session.
   */
  public static sessionNewContextPinUnsupported(host: string | undefined): ClientError {
    const target = daemonTarget(host);
    const msg = `${target} predates context_package_digest and would drop it silently; nothing was sent`;
    return new ClientError(
      "sessionNewContextPinUnsupported",
      msg,
      protocolError(
        ClientErrorClass.Daemon,
        ClientErrorCode.SessionNewContextPinUnsupported,
        msg,
        "upgrade the daemon, then retry",
      ),
    );
  }

  /**
   * The daemon does not advertise `session_new_fetch_ref_supported`, so it
   * would drop `fetch_ref` silently and start a session without the extra ref.
   */
  public static sessionNewFetchRefUnsupported(host: string | undefined): ClientError {
    const target = daemonTarget(host);
    const msg = `${target} predates fetch_ref and would drop it silently; nothing was sent`;
    return new ClientError(
      "sessionNewFetchRefUnsupported",
      msg,
      protocolError(
        ClientErrorClass.Daemon,
        ClientErrorCode.SessionNewFetchRefUnsupported,
        msg,
        "upgrade the daemon, then retry",
      ),
    );
  }

  /**
   * The daemon does not advertise `session_new_agent_options_supported`, so it
   * would drop `agent_options` silently and launch every option with its
   * default.
   */
  public static sessionNewAgentOptionsUnsupported(host: string | undefined): ClientError {
    const target = daemonTarget(host);
    const msg = `${target} predates agent_options and would launch every option with its default; nothing was sent`;
    return new ClientError(
      "sessionNewAgentOptionsUnsupported",
      msg,
      protocolError(
        ClientErrorClass.Daemon,
        ClientErrorCode.SessionNewAgentOptionsUnsupported,
        msg,
        "upgrade the daemon, then retry",
      ),
    );
  }

  /**
   * The daemon does not advertise `session_new_skip_repo_hooks_supported`, so
   * it would drop `skip_repo_hooks` silently and run the repository's hooks.
   */
  public static sessionNewSkipRepoHooksUnsupported(host: string | undefined): ClientError {
    const target = daemonTarget(host);
    const msg = `${target} predates skip_repo_hooks and would run the repository's hooks; nothing was sent`;
    return new ClientError(
      "sessionNewSkipRepoHooksUnsupported",
      msg,
      protocolError(
        ClientErrorClass.Daemon,
        ClientErrorCode.SessionNewSkipRepoHooksUnsupported,
        msg,
        "upgrade the daemon, then retry",
      ),
    );
  }

  /**
   * The daemon does not advertise `session_new_sandbox_supported`, so it would
   * drop `sandbox` silently and start the agent on the host.
   */
  public static sessionNewSandboxUnsupported(host: string | undefined): ClientError {
    const target = daemonTarget(host);
    const msg = `${target} cannot run sandboxed sessions; nothing was sent`;
    return new ClientError(
      "sessionNewSandboxUnsupported",
      msg,
      protocolError(
        ClientErrorClass.Daemon,
        ClientErrorCode.SessionNewSandboxUnsupported,
        msg,
        "upgrade the daemon, then retry",
      ),
    );
  }

  /**
   * The daemon does not advertise `session_attention_isolation_supported`,
   * so it would store the reserved flag without honoring it.
   */
  public static sessionAttentionIsolationUnsupported(host: string | undefined): ClientError {
    const target = daemonTarget(host);
    const msg = `${target} predates attention isolation and would store the flag without honoring it; nothing was sent`;
    return new ClientError(
      "sessionAttentionIsolationUnsupported",
      msg,
      protocolError(
        ClientErrorClass.Daemon,
        ClientErrorCode.SessionAttentionIsolationUnsupported,
        msg,
        "upgrade the daemon, then retry",
      ),
    );
  }

  /**
   * The daemon does not advertise `session_list_tree_filters_supported`, so
   * it would ignore the tree filters silently and return the wrong set.
   */
  public static sessionListTreeFiltersUnsupported(host: string | undefined): ClientError {
    const target = daemonTarget(host);
    const msg = `${target} predates tree list filters and would ignore them silently; nothing was sent`;
    return new ClientError(
      "sessionListTreeFiltersUnsupported",
      msg,
      protocolError(
        ClientErrorClass.Daemon,
        ClientErrorCode.SessionListTreeFiltersUnsupported,
        msg,
        "upgrade the daemon, then retry",
      ),
    );
  }

  public static sessionRetentionSelectorUnsupported(host: string | undefined): ClientError {
    const target = daemonTarget(host);
    const msg = `${target} predates sweep selectors and would sweep everything eligible; nothing was sent`;
    return new ClientError(
      "sessionRetentionSelectorUnsupported",
      msg,
      protocolError(
        ClientErrorClass.Daemon,
        ClientErrorCode.SessionRetentionSelectorUnsupported,
        msg,
        "upgrade the daemon, then retry",
      ),
    );
  }

  public static sessionRemoveTreeUnsupported(host: string | undefined): ClientError {
    const target = daemonTarget(host);
    const msg = `${target} predates session.remove_tree; nothing was sent`;
    return new ClientError(
      "sessionRemoveTreeUnsupported",
      msg,
      protocolError(
        ClientErrorClass.Daemon,
        ClientErrorCode.SessionRemoveTreeUnsupported,
        msg,
        "upgrade the daemon, then retry",
      ),
    );
  }

  /**
   * The daemon does not advertise `session_loss_groups_supported`, so it would
   * answer `method_not_found`; the client refuses to send the listing.
   */
  public static sessionLossGroupsUnsupported(host: string | undefined): ClientError {
    const target = daemonTarget(host);
    const msg = `${target} predates session.loss_groups; nothing was sent`;
    return new ClientError(
      "sessionLossGroupsUnsupported",
      msg,
      protocolError(
        ClientErrorClass.Daemon,
        ClientErrorCode.SessionLossGroupsUnsupported,
        msg,
        "upgrade the daemon, then retry",
      ),
    );
  }

  /**
   * The daemon does not advertise `session_search_supported`, so it would
   * answer `method_not_found`; the client refuses to send the search.
   */
  public static sessionSearchUnsupported(host: string | undefined): ClientError {
    const target = daemonTarget(host);
    const msg = `${target} predates session.search; nothing was sent`;
    return new ClientError(
      "sessionSearchUnsupported",
      msg,
      protocolError(
        ClientErrorClass.Daemon,
        ClientErrorCode.SessionSearchUnsupported,
        msg,
        "upgrade the daemon, then retry",
      ),
    );
  }

  /**
   * The daemon does not advertise `session_new_request_id_supported`, so it
   * would drop `client_request_id` silently and a retry would create a second
   * session.
   */
  public static sessionNewRequestIdUnsupported(host: string | undefined): ClientError {
    const target = daemonTarget(host);
    const msg = `${target} predates client_request_id and would drop it silently; nothing was sent`;
    return new ClientError(
      "sessionNewRequestIdUnsupported",
      msg,
      protocolError(
        ClientErrorClass.Daemon,
        ClientErrorCode.SessionNewRequestIdUnsupported,
        msg,
        "upgrade the daemon, then retry",
      ),
    );
  }

  /**
   * The daemon does not serve `command.run`: it answered `method_not_found`, or
   * its negotiated protocol version never defined the method.
   */
  public static commandUnsupported(host: string | undefined): ClientError {
    const target = daemonTarget(host);
    const msg = `${target} does not support command.run`;
    return new ClientError(
      "commandUnsupported",
      msg,
      protocolError(
        ClientErrorClass.Daemon,
        ClientErrorCode.CommandUnsupported,
        msg,
        `upgrade pohunek on ${target} to a release that supports package commands`,
      ),
    );
  }

  /**
   * The daemon does not advertise `package_install_commands_supported`, so it
   * would reject `accept_commands`; nothing was sent.
   */
  public static packageInstallCommandsUnsupported(host: string | undefined): ClientError {
    const target = daemonTarget(host);
    const msg = `${target} predates package commands and rejects accept_commands; nothing was sent`;
    return new ClientError(
      "packageInstallCommandsUnsupported",
      msg,
      protocolError(
        ClientErrorClass.Daemon,
        ClientErrorCode.PackageInstallCommandsUnsupported,
        msg,
        "upgrade the daemon, then retry",
      ),
    );
  }

  /** `secret_env` must not pass through the relay, which must never see raw secrets. */
  public static sessionNewSecretEnvRelayRefused(host: string | undefined): ClientError {
    const target = daemonTarget(host);
    const msg = `secret_env is not sent through the relay to ${target}`;
    return new ClientError(
      "sessionNewSecretEnvRelayRefused",
      msg,
      protocolError(
        ClientErrorClass.Configuration,
        ClientErrorCode.SessionNewSecretEnvRelayRefused,
        msg,
        "connect to the host directly over a local socket or an overlay TCP connection",
      ),
    );
  }

  /** Structured detail the daemon attached to the error, for example the exit status of a failed command. */
  public get details(): ErrorDetails | undefined {
    return this.structured.details === undefined ? undefined : structuredClone(this.structured.details);
  }

  public toProtocolError(): ObservedProtocolError {
    return cloneProtocolError(this.structured);
  }

  public recoverHint(): string | undefined {
    return this.structured.recover;
  }
}

/** Lifecycle requests whose elapsed deadline leaves the outcome unknown. */
export type LifecycleOperation = "resume" | "stop" | "remove" | "remove_tree" | "take_over" | "move" | "take_back";

const LIFECYCLE_OUTCOME_UNKNOWN: Record<
  LifecycleOperation,
  { kind: ClientErrorKind; code: string; action: string; recover: string }
> = {
  resume: {
    kind: "sessionResumeOutcomeUnknown",
    code: ClientErrorCode.SessionResumeOutcomeUnknown,
    action: "resume the session",
    recover: "the resume may still complete: run `pohunek session inspect <session>` and read its runtime state before retrying",
  },
  stop: {
    kind: "sessionStopOutcomeUnknown",
    code: ClientErrorCode.SessionStopOutcomeUnknown,
    action: "stop the session",
    recover: "the stop may still complete: run `pohunek session inspect <session>` and read its state; repeating a stop is harmless",
  },
  remove: {
    kind: "sessionRemoveOutcomeUnknown",
    code: ClientErrorCode.SessionRemoveOutcomeUnknown,
    action: "remove the session",
    recover: "the removal may still complete: run `pohunek session list` to see whether the session is gone before retrying",
  },
  remove_tree: {
    kind: "sessionRemoveTreeOutcomeUnknown",
    code: ClientErrorCode.SessionRemoveTreeOutcomeUnknown,
    action: "remove the session tree",
    recover: "the cascade may still complete: run `pohunek session list` to see which sessions are gone before retrying",
  },
  move: {
    kind: "sessionMoveOutcomeUnknown",
    code: ClientErrorCode.SessionMoveOutcomeUnknown,
    action: "move the session",
    recover: "the move may still complete: run `pohunek session inspect <session>` and read its custody before retrying",
  },
  take_back: {
    kind: "sessionTakeBackOutcomeUnknown",
    code: ClientErrorCode.SessionTakeBackOutcomeUnknown,
    action: "take the session back",
    recover: "the take-back may still complete: run `pohunek session inspect <session>` and read its custody before retrying",
  },
  take_over: {
    kind: "sessionTakeOverOutcomeUnknown",
    code: ClientErrorCode.SessionTakeOverOutcomeUnknown,
    action: "start the session",
    recover: "the start may still complete: run `pohunek session inspect <session>` on that host before retrying",
  },
};

function daemonTarget(host: string | undefined): string {
  return host === undefined ? "the local daemon" : `host '${host}'`;
}

function protocolError(
  errorClass: ObservedErrorClass,
  code: string,
  msg: string,
  recover?: string,
  details?: ErrorDetails,
): ObservedProtocolError {
  const error: ObservedProtocolError = { class: errorClass, code, msg };
  if (recover !== undefined) {
    error.recover = recover;
  }
  if (details !== undefined) {
    error.details = structuredClone(details);
  }
  return error;
}

function cloneProtocolError(error: ObservedProtocolError): ObservedProtocolError {
  return protocolError(error.class, error.code, error.msg, error.recover, error.details);
}

function messageFromUnknown(source: unknown): string {
  if (source instanceof Error) {
    return source.message;
  }
  if (typeof source === "string") {
    return source;
  }
  return String(source);
}
