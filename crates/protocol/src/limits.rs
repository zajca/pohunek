//! Shared protocol framing limits.
//!
//! Control traffic is newline-delimited JSON, so every peer must agree on the
//! maximum accepted line length to avoid asymmetric framing failures.

/// Maximum accepted control line length, in bytes.
///
/// The 1 MiB cap bounds per-connection buffering for malformed or malicious
/// unterminated JSON lines while leaving ample room for legitimate control
/// envelopes. Raw PTY bytes use the separate attach transport and are not
/// constrained by this line-framing limit.
pub const MAX_CONTROL_LINE_BYTES: usize = 1024 * 1024;

/// Maximum UTF-8 bytes accepted as one programmatic session-input payload.
///
/// One quarter of the control-line ceiling leaves room for the request envelope
/// and worst-case JSON escaping without letting any client bypass the CLI's
/// bounded-stdin contract.
pub const MAX_SESSION_INPUT_BYTES: usize = MAX_CONTROL_LINE_BYTES / 4;

/// Maximum UTF-8 bytes in one request correlation identifier.
///
/// Envelope constructors additionally restrict IDs to unescaped ASCII wire
/// characters, making their serialized contribution exactly their byte length.
pub const MAX_REQUEST_ID_BYTES: usize = 128;

/// Maximum UTF-8 bytes in a logical session identifier carried by observation results.
///
/// Current daemon-generated ULIDs are substantially shorter. The larger public
/// ceiling leaves room for deterministic fixture and imported identifiers while
/// keeping output-response metadata bounded.
pub const MAX_SESSION_ID_BYTES: usize = 128;

/// Maximum UTF-8 bytes in a PTY runtime identifier.
///
/// Runtime identifiers are opaque but participate in every cursor coordinate,
/// so their wire contribution must remain bounded independently of provider.
pub const MAX_WORKER_INSTANCE_ID_BYTES: usize = 128;

/// Exact payload length for canonical governance identifiers.
///
/// An unpadded base64url encoding of exactly 32 bytes is always 43 ASCII
/// characters. The fixed width prevents alternate spellings and keeps every
/// governance coordinate bounded in control envelopes and durable records.
pub const GOVERNANCE_ID_PAYLOAD_BYTES: usize = 43;

/// Exact decoded length of an Ed25519 host approval signature.
///
/// Ed25519 signatures are fixed at 64 bytes. Pinning the algorithm avoids an
/// ambiguous host-approval proof format on the durable transfer wire.
pub const ED25519_SIGNATURE_BYTES: usize = 64;

/// Exact unpadded base64url length of one Ed25519 signature.
///
/// A 64-byte payload encodes to 86 base64url characters without padding.
pub const ED25519_SIGNATURE_PAYLOAD_BYTES: usize = 86;

/// Maximum variables one `session.new` `secret_env` map may carry.
///
/// A metering credential is a handful of variables; 16 bounds the per-launch
/// secret surface and the profile `secret_env` list alike.
pub const MAX_SESSION_SECRET_ENV_ENTRIES: usize = 16;

/// Maximum UTF-8 bytes in one `secret_env` value.
///
/// Large enough for a signed token or a PEM-sized credential, small enough that
/// sixteen of them fit one control line.
pub const MAX_SESSION_SECRET_ENV_VALUE_BYTES: usize = 16 * 1024;

/// Maximum UTF-8 bytes in a profile `display_name`, after trimming.
///
/// A label is a short human name for pickers and tables; 128 bytes fit a
/// long multi-word title while keeping table rows and inspect payloads
/// bounded.
pub const MAX_PROFILE_DISPLAY_NAME_BYTES: usize = 128;

/// Maximum bytes of any config name accepted from the wire or from a config
/// file: prompt, action, template, agent, manifest, option and profile names
/// alike.
///
/// Shared by the daemon's `validate_name` and the CLI's profile-name check so
/// both sides refuse exactly the same names. 128 bytes matches the other name
/// bounds of the protocol (`MAX_SESSION_SECRET_ENV_NAME_BYTES`,
/// `MAX_PROFILE_DISPLAY_NAME_BYTES`); a machine name never needs more, and
/// the cap is what makes the per-record maximum of a `project.actions` reply
/// provable. A name over the cap is refused with `invalid_name`, never
/// truncated or echoed.
pub const MAX_CONFIG_NAME_BYTES: usize = 128;

/// Maximum UTF-8 bytes of a custom project display name (`project.add` `--name`,
/// `project.rename`).
///
/// A project record carries the name on every `project.list` page, so the cap
/// keeps one record far below [`MAX_CONTROL_LINE_BYTES`]: even a maximal name
/// cannot push the walk's reply over the control-line limit. It matches
/// [`MAX_CONFIG_NAME_BYTES`], and the daemon's `validate_project_name` and the
/// CLI's check share it. An over-cap name is refused with `bad_request`, never
/// truncated or echoed.
pub const MAX_PROJECT_NAME_BYTES: usize = MAX_CONFIG_NAME_BYTES;

/// Maximum options one agent profile declares under `[options]`.
///
/// An option is one picker in a launch form (model, effort, permission
/// mode); 16 covers every runtime flag group a profile offers while keeping
/// `host.inspect` entries and the `session.new` selection map bounded.
pub const MAX_PROFILE_OPTIONS: usize = 16;

/// Maximum choices one profile option declares.
///
/// A choice is one entry of a closed enumeration; 32 fits every model or
/// mode list a runtime offers and bounds the schema `host.inspect` reports.
pub const MAX_PROFILE_OPTION_CHOICES: usize = 32;

/// Maximum bytes of a profile option id or choice id.
///
/// Ids are machine names a `session.new` request and a session record carry;
/// 64 bytes fits a descriptive name and bounds both.
pub const MAX_PROFILE_OPTION_ID_BYTES: usize = 64;

/// Maximum UTF-8 bytes of a profile option or choice label, after trimming.
///
/// A label is the short text of one picker or picker entry; 64 bytes keeps
/// a form row on one line.
pub const MAX_PROFILE_OPTION_LABEL_BYTES: usize = 64;

/// Maximum UTF-8 bytes in one `secret_env` variable name.
///
/// Matches the portable environment-name bound used for launch environments.
pub const MAX_SESSION_SECRET_ENV_NAME_BYTES: usize = 128;

/// Largest stdout a `command.run` reply carries, in bytes.
///
/// One response is a single control line of at most [`MAX_CONTROL_LINE_BYTES`],
/// and JSON escaping of control characters can grow text six-fold, so an eighth
/// of the line always fits with the envelope.
pub const MAX_COMMAND_OUTPUT_BYTES: usize = MAX_CONTROL_LINE_BYTES / 8;

/// Longest run of one package command, in milliseconds.
///
/// Each run holds a blocking daemon thread and a process group for this long
/// at most, so the ceiling bounds the cost of an abandoned or hostile call. The
/// SDK reads it to size the request deadline.
pub const MAX_COMMAND_TIMEOUT_MS: u32 = 60_000;

/// Maximum bounded `session.wait` duration accepted on the public wire.
///
/// Eight seconds releases abandoned daemon waiter slots promptly while still
/// amortizing automation round trips.
pub const MAX_SESSION_WAIT_MS: u32 = 8_000;

/// Maximum UTF-8 bytes in one `session.search` regex pattern.
///
/// A pattern beyond this length cannot express a useful bounded search and
/// keeps request parsing and the regex compile bounded. The compile itself is
/// additionally capped by [`SESSION_SEARCH_REGEX_SIZE_LIMIT`].
pub const MAX_SESSION_SEARCH_PATTERN_BYTES: usize = 1024;

/// Maximum compiled size of one `session.search` regex, in bytes.
///
/// The `regex` crate's own default compile limit is 10 MiB; the tighter 1 MiB
/// bound keeps a pathological pattern from occupying worker or daemon memory
/// while still admitting every ordinary expression.
pub const SESSION_SEARCH_REGEX_SIZE_LIMIT: usize = 1024 * 1024;

/// Maximum number of sessions one `session.search` request may target.
///
/// 128 covers the issue's acceptance scale (50 full rings) with headroom and
/// bounds the fan-out's aggregate scan work and the result's skip lists.
pub const MAX_SESSION_SEARCH_TARGETS: usize = 128;

/// Default overall hit cap of one `session.search`, across its targets.
///
/// With [`MAX_SESSION_SEARCH_EXCERPT_BYTES`] excerpts, worst-case JSON
/// escaping of every hit stays far below [`MAX_SESSION_SEARCH_RESULT_BYTES`].
pub const DEFAULT_SESSION_SEARCH_MAX_HITS: u32 = 128;

/// Absolute ceiling on the `session.search` overall hit cap.
///
/// Bound on the daemon's aggregation work and the serialized result: at
/// worst-case escaping an excerpt can occupy roughly six times its byte
/// length, and 256 such hits plus metadata stay inside
/// [`MAX_SESSION_SEARCH_RESULT_BYTES`].
pub const MAX_SESSION_SEARCH_HITS: u32 = 256;

/// Default per-session hit cap of one `session.search`.
///
/// Keeps one noisy ring from consuming the overall cap before its peers are
/// searched.
pub const DEFAULT_SESSION_SEARCH_MAX_HITS_PER_SESSION: u32 = 64;

/// Absolute ceiling on the `session.search` per-session hit cap.
///
/// Equals [`MAX_SESSION_SEARCH_HITS`], so one target can at most consume the
/// whole overall budget and never force the daemon to drop a peer's hits
/// because of the ceiling alone.
pub const MAX_SESSION_SEARCH_HITS_PER_SESSION: u32 = 256;

/// Default `session.search` deadline, in milliseconds.
///
/// A linear scan over the default fleet (50 full 10 MiB rings) finishes well
/// inside it; the deadline only bounds pathological rings or patterns.
pub const DEFAULT_SESSION_SEARCH_TIMEOUT_MS: u32 = 10_000;

/// Absolute ceiling on a requested `session.search` deadline, in milliseconds.
///
/// Bounds the lifetime of one abandoned search task under any operator or
/// client setting while admitting the largest configured rings (256 MiB each)
/// on slower hosts.
pub const MAX_SESSION_SEARCH_TIMEOUT_MS: u32 = 30_000;

/// Maximum UTF-8 bytes of one `session.search` excerpt.
///
/// Excerpts are line-clipped windows around a match; 128 bytes is enough to
/// identify the line and keeps the whole hit list inside the response budget
/// under worst-case JSON escaping.
pub const MAX_SESSION_SEARCH_EXCERPT_BYTES: usize = 128;

/// Maximum serialized `session.search` result bytes.
///
/// Chosen as half of [`MAX_CONTROL_LINE_BYTES`] like [`MAX_SESSION_DIFF_BYTES`]
/// so the full response envelope is guaranteed to fit one control line even in
/// the worst case, because excerpts can require six-fold JSON escaping.
pub const MAX_SESSION_SEARCH_RESULT_BYTES: usize = 512 * 1024;

/// Absolute ceiling on a `session.wait_turn` duration, in milliseconds.
///
/// A daemon's configured turn-wait ceiling must not exceed it, so it bounds
/// the lifetime of an abandoned turn-waiter slot under any operator setting.
/// A client uses it as the dedicated-connection deadline when a request leaves
/// the duration to the daemon default. One day is far above any interactive
/// agent turn and still fits the `u32` wire field.
pub const MAX_SESSION_WAIT_TURN_MS: u32 = 24 * 60 * 60 * 1_000;

/// Maximum number of sessions one `session.wait_turn` request may target.
///
/// A manager agent follows a handful of sessions; 32 covers a large fleet on one
/// host while bounding the per-request waiter slots, journal matching work, and
/// the per-target progress list in the result.
pub const MAX_SESSION_WAIT_TURN_TARGETS: usize = 32;

/// Maximum UTF-8 bytes in an opaque `session.wait_turn` cursor.
///
/// A daemon cursor carries a daemon instance identifier plus two decimal
/// integers, well under 128 bytes. The ceiling keeps a hostile cursor from
/// inflating request parsing or log lines.
pub const MAX_SESSION_TURN_CURSOR_BYTES: usize = 256;

/// Maximum lifetime of a provider identity claim, measured from receipt.
///
/// Hooks normally issue 30-second claims. A 60-second hard ceiling tolerates
/// scheduling delay while preventing a captured future-dated claim from
/// pinning provider identity indefinitely.
pub const MAX_IDENTITY_CLAIM_TTL_SECS: u64 = 60;

/// Largest fixed success-envelope overhead for any public protocol version.
///
/// The literal uses the longest possible `u32` protocol version and an empty
/// JSON result. A validated request ID adds at most [`MAX_REQUEST_ID_BYTES`]
/// bytes without JSON escaping.
pub const MAX_SUCCESS_RESPONSE_ENVELOPE_BYTES: usize =
    r#"{"v":4294967295,"id":"","ok":}"#.len() + MAX_REQUEST_ID_BYTES;

/// Maximum size of the JSON-escaped `diff` string in a `session.diff` result,
/// in bytes.
///
/// Chosen as half of [`MAX_CONTROL_LINE_BYTES`] so the full response envelope
/// (the escaped diff plus the surrounding envelope fields and JSON escaping
/// overhead) is guaranteed to fit in one control line even in the worst case.
/// The daemon truncates the diff at a file boundary and sets `truncated: true`
/// on the `session.diff` result when the underlying diff exceeds this cap;
/// raising this value without also raising `MAX_CONTROL_LINE_BYTES` risks the
/// daemon producing a response it cannot itself transmit.
pub const MAX_SESSION_DIFF_BYTES: usize = 512 * 1024;

/// Bytes reserved for the public response envelope around observation data.
///
/// Observation responses include a request id, negotiated protocol version,
/// runtime metadata, JSON punctuation, and an error-safe margin. Keeping this
/// reserve explicit means a fully populated response can never exceed
/// [`MAX_CONTROL_LINE_BYTES`] merely because the envelope grew.
pub const OBSERVATION_RESPONSE_ENVELOPE_HEADROOM_BYTES: usize = MAX_SUCCESS_RESPONSE_ENVELOPE_BYTES;

/// Serialized-result bytes reserved for output metadata around `data_base64`.
///
/// Runtime identities, all decimal offsets, booleans, gap metadata, and JSON
/// punctuation fit inside this reserve under their protocol field bounds.
pub const SESSION_OUTPUT_METADATA_HEADROOM_BYTES: usize = 4 * 1024;

/// Maximum raw PTY bytes carried by one `session.output` response.
///
/// Base64 expands every three input bytes to four output bytes. This value is
/// therefore the largest multiple of three whose encoded form fits after the
/// response envelope reserve. Daemon configuration may choose a lower limit.
pub const MAX_SESSION_OUTPUT_BYTES: usize = ((MAX_CONTROL_LINE_BYTES
    - OBSERVATION_RESPONSE_ENVELOPE_HEADROOM_BYTES
    - SESSION_OUTPUT_METADATA_HEADROOM_BYTES)
    / 4)
    * 3;

/// Maximum serialized `session.screen` result bytes.
///
/// Screen text can require JSON escaping, so the worker must measure the
/// serialized result before the daemon adds its envelope. The dedicated reserve
/// keeps the full newline-delimited control response within the framing limit.
pub const MAX_SESSION_SCREEN_RESPONSE_BYTES: usize =
    MAX_CONTROL_LINE_BYTES - OBSERVATION_RESPONSE_ENVELOPE_HEADROOM_BYTES;

/// Maximum serialized `session.read` result bytes.
///
/// Read text is JSON-escaped before measurement, so the dedicated reserve keeps
/// the full newline-delimited control response within the framing limit while
/// allowing truncation to be represented accurately.
pub const MAX_SESSION_READ_RESPONSE_BYTES: usize =
    MAX_CONTROL_LINE_BYTES - OBSERVATION_RESPONSE_ENVELOPE_HEADROOM_BYTES;

/// Maximum line count accepted and returned by `session.read`.
///
/// One thousand rows covers every supported terminal geometry while bounding
/// JSON escaping and daemon-side allocation independently of terminal size.
pub const MAX_SESSION_READ_LINES: u32 = 1_000;

/// Sessions one `session.list` page asks for when a caller lists the whole set.
///
/// A page of typical session records fits one control line with room to spare;
/// a caller halves the page when the daemon answers `session_list_too_large`.
pub const SESSION_LIST_PAGE_SIZE: u32 = 200;

/// Most records one client-side list walk collects before it stops.
///
/// A daemon that keeps answering full pages with increasing keys cannot make the
/// client grow without bound; a real host holds far fewer records.
pub const LIST_WALK_MAX_ITEMS: usize = 100_000;

/// Most serialized bytes one client-side list walk collects before it stops.
///
/// Bounds the memory of a walk whose records are large, which the record count
/// alone does not: a daemon that answers one record of nearly a control line
/// per page stays under [`LIST_WALK_MAX_ITEMS`] while holding gigabytes.
pub const LIST_WALK_MAX_BYTES: usize = 64 * 1024 * 1024;

/// Projects one `project.list` page asks for when a caller lists the whole set.
///
/// The same size as [`SESSION_LIST_PAGE_SIZE`]: typical project records are a
/// few hundred bytes, so a page stays far below one control line. A caller
/// halves the page when the daemon answers `project_list_too_large`.
pub const PROJECT_LIST_PAGE_SIZE: u32 = 200;
