import type { SessionId, SessionInfo, SessionResumeParams, SessionResumeResult } from "@pohunek/protocol";
import { ClientError, type ObservedProtocolError } from "./error";

/**
 * Daemon error code of a resume whose session is no longer lost, for example
 * because a concurrent resume already recovered it.
 */
export const SESSION_RUNTIME_NOT_RECOVERABLE_CODE = "session_runtime_not_recoverable";

/** How the recovery of one session ended. The `outcome` words are the wire words. */
export type MemberOutcome =
  | { readonly outcome: "recovered"; readonly session: SessionInfo }
  | {
      /** The daemon refused the resume, or the call failed before an answer. */
      readonly outcome: "refused";
      readonly error: ObservedProtocolError;
    }
  | {
      /** The session was no longer lost when its turn came; nothing was done. */
      readonly outcome: "skipped";
      readonly error: ObservedProtocolError;
    }
  | {
      /** The daemon did not answer in time; the resume may still complete. */
      readonly outcome: "outcome_unknown";
      readonly error: ObservedProtocolError;
    };

/** The recovery of one session of a `recoverSessions` call. */
export type MemberRecovery = { readonly sessionId: SessionId } & MemberOutcome;

export interface RecoverSessionsOptions {
  /**
   * The owner's decision on a changed agent profile, sent with every resume.
   * Defaults to `false`, so a profile change refuses the resume.
   */
  readonly acceptProfileChange?: boolean;
  /**
   * Whether a relaunched agent gets the crash-recovery note. Absent lets the
   * host's `[recovery_note]` and the session's agent profile decide; `false`
   * opts out for every member.
   */
  readonly recoveryNote?: boolean;
  /** Called with each member as soon as its outcome is known. */
  readonly onEach?: (member: MemberRecovery) => void;
}

/** Performs one resume; `Client.call("session.resume", ...)` fits this shape. */
export type ResumeCall = (params: SessionResumeParams) => Promise<SessionResumeResult>;

/**
 * Resumes `ids` sequentially. Every session is attempted: a refusal, a skip or
 * an unknown outcome is recorded and the loop moves on. A rejection that is not
 * a `ClientError` is a programming error and propagates.
 */
export async function runRecovery(
  ids: readonly SessionId[],
  resume: ResumeCall,
  options: RecoverSessionsOptions = {},
): Promise<MemberRecovery[]> {
  const acceptProfileChange = options.acceptProfileChange ?? false;
  const members: MemberRecovery[] = [];
  for (const sessionId of ids) {
    const member = await recoverOne(
      sessionId,
      resume,
      acceptProfileChange,
      options.recoveryNote,
    );
    members.push(member);
    options.onEach?.(member);
  }
  return members;
}

async function recoverOne(
  sessionId: SessionId,
  resume: ResumeCall,
  acceptProfileChange: boolean,
  recoveryNote: boolean | undefined,
): Promise<MemberRecovery> {
  try {
    const result = await resume({
      session_id: sessionId,
      accept_profile_change: acceptProfileChange,
      ...(recoveryNote === undefined ? {} : { recovery_note: recoveryNote }),
    });
    return { sessionId, outcome: "recovered", session: result.session };
  } catch (error: unknown) {
    if (!(error instanceof ClientError)) {
      throw error;
    }
    if (error.kind === "sessionResumeOutcomeUnknown") {
      return { sessionId, outcome: "outcome_unknown", error: error.toProtocolError() };
    }
    if (error.code === SESSION_RUNTIME_NOT_RECOVERABLE_CODE) {
      return { sessionId, outcome: "skipped", error: error.toProtocolError() };
    }
    return { sessionId, outcome: "refused", error: error.toProtocolError() };
  }
}
