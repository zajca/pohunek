//! Ratchet on production deadlines that test code runs on the real clock.
//!
//! The other timing ratchets count literals and sleeps. They miss the shapes
//! that cost review rounds (#2169, #2139, and the #2111 shape — the indirect
//! reach through `session.new`, not flagged below): a named budget constant in
//! a timer position — `tokio::time::timeout(RECORD_WINDOW, ..)` — is not a
//! literal, and a test that reaches a production deadline through the code it
//! calls names no budget at all. When such a test runs with neither an
//! injected clock nor the `timing-allowed` escape, the production deadline
//! races the host's scheduler and the test is slow or flaky.
//!
//! The ratchet keeps a **registry** of production deadline names and flags
//! test code that *arms* one on the ambient clock:
//!
//! - **Harvested constants:** every `const`/`static` of `crates/*/src`
//!   outside test code whose name contains a budget word (`timeout`,
//!   `deadline`, `grace`, `budget`, `wait`, `bound`, `stall`, `limit`, any
//!   case) and whose value is a literal `Duration::from_*(..)` below
//!   `HANG_GUARD`, or an integer below `HANG_GUARD` in milliseconds for a
//!   name ending in `_ms`/`_MS`. Constants of `crates/test-support` are
//!   excluded: that crate is test infrastructure, and its budgets
//!   (`HANG_GUARD`, `POLL_INTERVAL`, ..) are the sanctioned bounds.
//! - **Marked items:** a line comment `// production-deadline: #<issue>
//!   <reason>` on the line of, or directly above, a `const`, `static` or `fn`
//!   registers that item by name, and a valid marker that names no item at
//!   all (a doc comment or an attribute line in between) is itself a
//!   failure. The marker extends the registry to constants the harvest
//!   cannot see (an alias, a computed value, a name without a budget word)
//!   and to *carriers*: production functions that take a marked deadline to
//!   the ambient clock, so a test that calls one runs it. Inside test
//!   code the marker still registers the `const`/`static` it names — that is
//!   how the named-constant timer shape enters the registry, because a
//!   test-defined budget such as the record-only `RECORD_WINDOW` of
//!   `crates/cli/tests/claude_package.rs` is invisible to a production-only
//!   harvest — but it never registers an `fn`: a carrier must be
//!   production code.
//! - **Findings:** in test code (as classified by `xtask::test_code`), an
//!   occurrence of a registered constant name that is
//!   (a) inside the first argument of a `timeout(..)` call,
//!   (b) inside the argument of a `sleep(..)`/`sleep_until(..)` call
//!   (`tokio::time` or `std::thread`, any path prefix, also
//!   `sleep(POLL.min(deadline - now))`),
//!   (c) on the right-hand side of a budget-named struct field, assignment,
//!   `const`/`static` or `let` binding,
//!   (d) in the argument position of a budget-named parameter of a call to a
//!   function defined in the same file — the `capabilities.rs:1576` shape
//!   `run_semver_probe(&tool, VERSION_PROBE_TIMEOUT, .., &Instant::now)` —
//!   unless the call hands that function's clock parameter an injected clock
//!   instead of the ambient `Instant::now`, in which case nothing is armed on
//!   the ambient clock,
//!   or an occurrence of a registered carrier name in call position (the
//!   name followed by `(`, not a definition).
//! - **Test-local helpers:** a `fn` whose body already holds a finding arms a
//!   real-clock deadline, so every call of that helper in test code of the
//!   same file is a finding too, chains included (`Rig::start` ->
//!   `Rig::start_with` -> the armed deadline). The call inherits the helper's
//!   clock: only when every finding in the helper's body is a tokio timer may
//!   a paused clock in the caller virtualize it.
//!
//! Names and calls resolve to what the file itself defines. A name the file
//! defines itself (a `const`/`static`/`fn` anywhere in it) shadows the
//! cross-file registry unless that same file registers the name — its own
//! `production-deadline` marker, or its own production harvest — so a local
//! `SWEEP_GRACE` is not the `SWEEP_GRACE` of `crates/cli/src/service/settings.rs`.
//! A call resolves to the defining item: an associated `fn` counts only
//! through its own impl block (`Fixture::new` never makes `Vec::new` or
//! `Command::new` count), and a method call `.name(` only when the file
//! defines or imports no other item of that name. A budget-named field,
//! parameter or argument counts only when its own item arms a clock — an
//! `Instant`, or a `tokio::time::timeout`/`sleep`/`sleep_until` or
//! `thread::sleep` call (qualified, or bare after a `use`) in the body of the
//! enclosing `fn`, of a same-file helper it calls (transitively), or of a
//! same-file caller of it — because config values that are only validated,
//! serialized or asserted (the Hermes policy values) never run on a clock. A
//! `Duration::from_*` constructor is a value, not a clock, and arms nothing by
//! itself. A clock armed by another test of the same file does not count. A
//! helper that some same-file item calls is armed when the file holds a clock
//! token anywhere, a `Duration::from_*` constructor included (the #2169 shape;
//! the real file's only token is a `Duration::from_secs`); in a file with no
//! clock token at all it is
//! a known gap, like the `Default` reach below. A module-level `const`/`static`
//! alias of a registered constant (`const WAIT_MS: u32 =
//! protocol::MAX_SESSION_WAIT_MS;`) counts once when a fn that names it is not
//! on a paused clock, and not when it is unused or used only by paused tests.
//!
//! Not counted: a tokio timer (a `timeout(..)` first argument or a
//! `tokio::time::sleep(..)` argument) is exempted by a test item declared
//! `#[tokio::test(.. start_paused = true ..)]`, and so is a deadline handed to
//! a budget-named parameter when the call does not also hand the callee's clock
//! parameter the ambient `Instant::now`. A deadline **carrier** is never
//! exempted by `start_paused` — the one real carrier runs on
//! `std::time::Instant` with the blocking `bounded_run::run`, which a paused
//! tokio clock does not virtualize — and `thread::sleep` stays counted on a
//! paused clock as well. An occurrence on a line that carries, or follows a
//! line that carries, a line comment starting `// timing-allowed: #<issue>
//! <reason>` is exempt. A marker inside a `///` doc comment exempts nothing
//! (#2603). A production caller of a marked carrier is never a finding: only
//! test code is scanned. A test that only reads a constant
//! (`assert_eq!(config.deadline, DEFAULT_DEADLINE)`) is not a finding. A
//! test-defined budget constant that carries no marker stays outside the
//! registry: the test chose that budget, and marking it is the deliberate
//! step that puts its timer and budget uses under the ratchet.
//!
//! Not flagged, on purpose: two contract shapes a lexical scan cannot see.
//! The #2169 shape — a deadline reached through a `Default` config
//! (`..SessionRegistryConfig::default()` -> `CandidateConfig::default()` ->
//! `DEFAULT_DEADLINE`, the real pre-fix `Rig::start_with` of
//! `crates/daemon/tests/health_socket/project_candidates.rs`) — names no
//! registered constant in the test file, and no lexical rule follows the
//! `..T::default()` reach. The indirect RPC reach of #2111, where a test
//! sends `session.new` over a real socket and the daemon's handler reaches
//! the carrier — the test file names neither the carrier nor the constant,
//! and flagging that shape needs cross-RPC reachability analysis (wire method
//! constant -> handler -> carrier). Both are known gaps filed as design
//! questions on #2181 (syn/rust-analyzer resolution, or an opt-in carrier
//! marker). The direct carrier calls a test makes are pre-existing calls,
//! and they are flagged.
//!
//! Counts are compared with `production_deadline_baseline.txt` next to this
//! file (one `path count` pair per line). A file whose count rises above its
//! baseline fails, and so does a file whose count fell below it: the baseline
//! only goes down. A test that legitimately arms a production deadline on the
//! real clock takes the `timing-allowed` escape.
//!
//! After lowering counts, rewrite the baseline with
//! `cargo nextest run -p xtask --run-ignored only -E
//! 'test(regenerate_production_deadline_baseline)'`. The regeneration test
//! refuses to raise any file above the committed baseline; it only creates a
//! baseline from scratch when none exists.

// Rust guideline compliant 2026-11-29

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;

use pohunek_test_support::wait::HANG_GUARD;
use xtask::ratchet::{
    contains_word, end_of_ident, format_baseline, ident_before, is_allowed, markers,
    matching_close, on_virtual_time, parse_baseline, starts_word, top_level_arguments,
};
use xtask::test_code::{classify, is_ident, read_sources, skip_whitespace, SourceFile};

/// Workspace-relative path of the committed baseline.
const BASELINE_PATH: &str = "crates/xtask/tests/production_deadline_baseline.txt";

/// Comment keyword that registers a production deadline item (after `// `).
const DEADLINE_MARKER: &str = "production-deadline";

/// Comment keyword that exempts an occurrence (after `// `).
const ALLOWED_MARKER: &str = "timing-allowed";

/// Name fragments that make a constant or binding a budget (lower case).
const BUDGET_WORDS: [&str; 8] = [
    "timeout", "deadline", "grace", "budget", "wait", "bound", "stall", "limit",
];

/// `Duration::from_*` constructors and their length in nanoseconds.
const DURATION_UNITS: [(&str, u128); 4] = [
    ("from_nanos", 1),
    ("from_micros", 1_000),
    ("from_millis", 1_000_000),
    ("from_secs", 1_000_000_000),
];

/// Integer types a millisecond constant may have.
const INT_TYPES: [&str; 12] = [
    "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128", "isize",
];

/// Crate whose constants are test infrastructure, never production deadlines.
const TEST_SUPPORT_PREFIX: &str = "crates/test-support/";

/// Header written at the top of the baseline file.
const BASELINE_HEADER: &str =
    "# Ratchet baseline for tests/production_deadline_ratchet.rs: production\n\
# deadline constants and marked carriers that test code arms on the real\n\
# clock, per file.\n\
# Format: `<workspace-relative path> <count>`. Counts may only go down;\n\
# regenerate with the ignored `regenerate_production_deadline_baseline` test.\n";

/// What a registered name is.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Registration {
    /// A production deadline constant; timer and budget positions count.
    Constant,
    /// A production function marked as taking a deadline to the ambient
    /// clock; call positions count.
    Carrier,
}

/// The production deadline names of the workspace.
#[derive(Debug, Default)]
struct Registry {
    names: BTreeMap<String, BTreeSet<Registration>>,
    /// The files each name was registered from (a marker, or the production
    /// harvest of that file). A file that defines a name itself shadows every
    /// *other* file's registration of it.
    from: BTreeMap<String, BTreeSet<String>>,
}

impl Registry {
    fn registers(&self, name: &str, registration: Registration) -> bool {
        self.names
            .get(name)
            .is_some_and(|kinds| kinds.contains(&registration))
    }

    /// Whether `path` itself registered `name`.
    fn registered_in(&self, name: &str, path: &str) -> bool {
        self.from
            .get(name)
            .is_some_and(|files| files.contains(path))
    }

    fn insert(&mut self, name: &str, registration: Registration, path: &str) {
        if name.is_empty() {
            return;
        }
        self.names
            .entry(name.to_owned())
            .or_default()
            .insert(registration);
        self.from
            .entry(name.to_owned())
            .or_default()
            .insert(path.to_owned());
    }
}

/// Which construct arms the deadline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    TimeoutArgument,
    SleepArgument,
    BudgetField,
    DeadlineCarrier,
    DeadlineHelper,
    DeadlineArgument,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::TimeoutArgument => "timeout() argument",
            Self::SleepArgument => "sleep() argument",
            Self::BudgetField => "budget binding",
            Self::DeadlineCarrier => "marked deadline carrier call",
            Self::DeadlineHelper => "test-local deadline helper call",
            Self::DeadlineArgument => "deadline argument to a budget-named parameter",
        }
    }
}

/// One counted occurrence.
#[derive(Debug, PartialEq, Eq)]
struct Occurrence {
    path: String,
    line: usize,
    kind: Kind,
    /// Byte offset of the occurrence in the file.
    offset: usize,
    /// Whether a paused tokio clock virtualizes the construct.
    virtual_time: bool,
}

/// A `production-deadline` comment that does not name an issue and a reason.
#[derive(Debug, PartialEq, Eq)]
struct MalformedMarker {
    path: String,
    line: usize,
}

/// A valid `production-deadline` marker whose line and the next line name no
/// `const`/`static`/`fn` item.
#[derive(Debug, PartialEq, Eq)]
struct UnregisteredMarker {
    path: String,
    line: usize,
}

/// Result of scanning a set of files.
#[derive(Debug, Default)]
struct Scan {
    counted: Vec<Occurrence>,
    malformed: Vec<MalformedMarker>,
    unregistered: Vec<UnregisteredMarker>,
}

/// Whether `name` contains a budget word (any case).
fn is_budget_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    BUDGET_WORDS.iter().any(|word| lower.contains(word))
}

/// Whether `name` carries a millisecond count.
fn is_millisecond_name(name: &str) -> bool {
    name.ends_with("_ms") || name.ends_with("_MS")
}

/// Value of an integer literal with `_` separators and an optional type
/// suffix such as `u64` or `usize`.
fn int_literal(text: &str) -> Option<u128> {
    let text = text.trim();
    let taken = text
        .bytes()
        .take_while(|byte| byte.is_ascii_digit() || *byte == b'_')
        .count();
    let (digits, suffix) = text.split_at(taken);
    let digits: String = digits.chars().filter(|c| *c != '_').collect();
    let suffix_ok = suffix.is_empty()
        || (suffix.starts_with(['u', 'i'])
            && suffix[1..].bytes().all(|b| b.is_ascii_alphanumeric()));
    if !suffix_ok
        || !digits
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    digits.parse().ok()
}

/// Value of a product of integer literals (`5 * 60`), or `None` when any
/// factor is not a literal.
fn int_product(text: &str) -> Option<u128> {
    text.split('*').try_fold(1_u128, |product, factor| {
        product.checked_mul(int_literal(factor)?)
    })
}

/// Nanoseconds of a `Duration::from_*(<integer product>)` call spanning the
/// whole `value`, or `None`.
fn duration_nanos(value: &str) -> Option<u128> {
    let value = value.trim();
    let open = value.find('(')?;
    let constructor = &value[..open];
    let unit = DURATION_UNITS
        .iter()
        .find(|(name, _)| constructor.ends_with(name))
        .map(|(_, unit)| *unit)?;
    let close = matching_close(value.as_bytes(), open);
    int_product(&value[open + 1..close])
        .and_then(|count| count.checked_mul(unit))
        .filter(|_| close == value.len() - 1 && open < close)
}

/// Nanoseconds of a constant value, or `None` when the value is not a literal
/// the registry accepts: a `Duration::from_*(..)` call, or an integer in
/// milliseconds when the name ends in `_ms`/`_MS`.
fn harvested_nanos(name: &str, value: &str) -> Option<u128> {
    let nanos = duration_nanos(value).or_else(|| {
        is_millisecond_name(name)
            .then_some(value)
            .and_then(int_product)
            .and_then(|ms| ms.checked_mul(1_000_000))
    })?;
    (0 < nanos && nanos < HANG_GUARD.as_nanos()).then_some(nanos)
}

/// Byte offsets of the start of every line (index 0 holds line 1).
fn line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0];
    for (i, byte) in text.bytes().enumerate() {
        if byte == b'\n' {
            starts.push(i + 1);
        }
    }
    starts
}

/// The identifier a `const`, `static` or `fn` definition on `line` declares,
/// skipping a `mut` after `static`.
fn defined_name<'a>(line: &'a str, keyword: &str) -> Option<&'a str> {
    let bytes = line.as_bytes();
    let at = line.find(keyword)?;
    if !starts_word(bytes, at) {
        return None;
    }
    let mut cursor = skip_whitespace(bytes, at + keyword.len());
    if line[cursor..].starts_with("mut ") {
        cursor = skip_whitespace(bytes, cursor + "mut ".len());
    }
    let end = end_of_ident(bytes, cursor);
    let name = &line[cursor..end];
    (name
        .bytes()
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && name != "fn")
        .then_some(name)
}

/// Registers the item a valid `production-deadline` marker names: the
/// definition on the marker's own line (a trailing comment) or on the next
/// non-blank line. Outside test code the marker registers a `const`/`static`
/// as a deadline constant and an `fn` as a carrier. Inside test code it still
/// registers the `const`/`static` — a test-defined budget opts itself into the
/// registry, because the harvest cannot tell a test's own deliberate budget
/// from an unnamed hazard — but never an `fn`: a carrier is production code
/// that takes a deadline to the ambient clock.
///
/// Returns whether the marker names an item at all; a valid marker that names
/// none (a doc comment or an attribute line in between) is reported as a
/// failure by the caller.
fn harvest_marked(
    file: &SourceFile,
    skeleton: &str,
    line: usize,
    starts: &[usize],
    path: &str,
    registry: &mut Registry,
) -> bool {
    for target in [line, line + 1] {
        let Some(&offset) = starts.get(target - 1) else {
            continue;
        };
        let end = skeleton[offset..]
            .find('\n')
            .map_or(skeleton.len(), |n| offset + n);
        let line_text = skeleton[offset..end].trim();
        if line_text.is_empty() {
            continue;
        }
        for (keyword, registration) in [
            ("const", Registration::Constant),
            ("static", Registration::Constant),
            ("fn", Registration::Carrier),
        ] {
            if let Some(name) = defined_name(line_text, keyword) {
                if !file.in_test_code(offset) || registration == Registration::Constant {
                    registry.insert(name, registration, path);
                }
                return true;
            }
        }
        return false;
    }
    false
}

/// Harvests the registry from production code: marked items and budget-shaped
/// constants with literal values below the hang guard. `malformed` collects
/// the malformed `production-deadline` markers and `unregistered` the valid
/// markers that name no item, of every scanned file, including the files whose
/// constants the registry never holds.
fn harvest(
    text_files: &BTreeMap<String, String>,
    classified: &BTreeMap<String, SourceFile>,
    malformed: &mut Vec<MalformedMarker>,
    unregistered: &mut Vec<UnregisteredMarker>,
) -> Registry {
    let mut registry = Registry::default();
    for (path, file) in classified {
        let text = &text_files[path];
        let (valid, bad) = markers(file, text, DEADLINE_MARKER);
        malformed.extend(bad.into_iter().map(|line| MalformedMarker {
            path: path.clone(),
            line,
        }));
        if path.starts_with(TEST_SUPPORT_PREFIX) {
            continue;
        }
        let skeleton = &file.views().skeleton;
        let starts = line_starts(skeleton);
        for line in valid {
            if !harvest_marked(file, skeleton, line, &starts, path, &mut registry) {
                unregistered.push(UnregisteredMarker {
                    path: path.clone(),
                    line,
                });
            }
        }
        harvest_constants(file, path, &mut registry);
    }
    registry
}

/// Registers every production `const`/`static` whose name contains a budget
/// word and whose value is a literal below the hang guard.
fn harvest_constants(file: &SourceFile, path: &str, registry: &mut Registry) {
    let skeleton = &file.views().skeleton;
    let bytes = skeleton.as_bytes();
    for keyword in ["const", "static"] {
        for (offset, _) in skeleton.match_indices(keyword) {
            let end = offset + keyword.len();
            if !starts_word(bytes, offset) || bytes.get(end).copied().is_some_and(is_ident) {
                continue;
            }
            if file.in_test_code(offset) {
                continue;
            }
            let mut name_start = skip_whitespace(bytes, end);
            if skeleton[name_start..].starts_with("mut ") {
                name_start = skip_whitespace(bytes, name_start + "mut".len());
            }
            let name_end = end_of_ident(bytes, name_start);
            let name = &skeleton[name_start..name_end];
            if name.is_empty() || name == "fn" || !is_budget_name(name) {
                continue;
            }
            let Some(colon) = bytes[name_end..]
                .iter()
                .position(|byte| *byte == b':')
                .map(|n| name_end + n)
            else {
                continue;
            };
            let type_start = skip_whitespace(bytes, colon + 1);
            let Some(equals) = bytes[type_start..]
                .iter()
                .position(|byte| matches!(byte, b'=' | b';' | b'{' | b'}'))
                .map(|n| type_start + n)
                .filter(|&at| bytes[at] == b'=')
            else {
                continue;
            };
            let start = equals + 1;
            let end = value_end(bytes, start);
            let type_text = skeleton[type_start..equals].trim();
            let value = skeleton[start..end].trim();
            let type_name = type_text.rsplit("::").next().unwrap_or("").trim();
            let is_duration = type_name == "Duration";
            let is_int = INT_TYPES.contains(&type_name);
            if (is_duration && harvested_nanos(name, value).is_some())
                || (is_int && is_millisecond_name(name))
                    && int_product(value).is_some_and(|ms| 0 < ms && ms < HANG_GUARD.as_millis())
            {
                registry.insert(name, Registration::Constant, path);
            }
        }
    }
}

/// End of the value expression that starts at `start`: the first top-level
/// `,`, `;` or closing bracket.
fn value_end(bytes: &[u8], start: usize) -> usize {
    let mut depth = 0_usize;
    for (i, &byte) in bytes.iter().enumerate().skip(start) {
        match byte {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                if depth == 0 {
                    return i;
                }
                depth -= 1;
            }
            b',' | b';' if depth == 0 => return i,
            _ => {}
        }
    }
    bytes.len()
}

/// Every word-boundary occurrence of a registered name in `skeleton`, sorted
/// by offset. The names borrow from `registry`.
fn registered_occurrences<'a>(skeleton: &'a str, registry: &'a Registry) -> Vec<(usize, &'a str)> {
    let bytes = skeleton.as_bytes();
    let mut found: Vec<(usize, &str)> = Vec::new();
    for name in registry.names.keys() {
        let name: &str = name;
        for (offset, _) in skeleton.match_indices(name) {
            let end = offset + name.len();
            if !starts_word(bytes, offset) || bytes.get(end).copied().is_some_and(is_ident) {
                continue;
            }
            found.push((offset, name));
        }
    }
    found.sort_by_key(|&(offset, _)| offset);
    found.dedup_by_key(|entry| entry.0);
    found
}

/// Every name the `const`/`static`/`fn` definitions of `skeleton` declare
/// themselves (`keywords` picks which), so a file can tell its own items from
/// the cross-file registry. A `'static` lifetime is not a definition.
fn defined_names<'a>(skeleton: &'a str, keywords: &[&str]) -> BTreeSet<&'a str> {
    let bytes = skeleton.as_bytes();
    let mut names = BTreeSet::new();
    for keyword in keywords {
        for (at, _) in skeleton.match_indices(keyword) {
            let end = at + keyword.len();
            if !starts_word(bytes, at) || bytes.get(end).copied().is_some_and(is_ident) {
                continue;
            }
            if *keyword == "static" && at > 0 && bytes[at - 1] == b'\'' {
                continue; // a `'static` lifetime
            }
            let mut name_start = skip_whitespace(bytes, end);
            if *keyword != "fn" && skeleton[name_start..].starts_with("mut ") {
                name_start = skip_whitespace(bytes, name_start + "mut ".len());
            }
            let name_end = end_of_ident(bytes, name_start);
            let name = &skeleton[name_start..name_end];
            if !name.is_empty() && name != "fn" && name != *keyword {
                names.insert(name);
            }
        }
    }
    names
}

/// Brace depth before each byte of `skeleton` (one extra entry at the end).
fn brace_depths(skeleton: &str) -> Vec<usize> {
    let bytes = skeleton.as_bytes();
    let mut depths = Vec::with_capacity(bytes.len() + 1);
    let mut depth = 0_usize;
    for &byte in bytes {
        depths.push(depth);
        match byte {
            b'{' => depth += 1,
            b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    depths.push(depth);
    depths
}

/// The self type of an `impl` header: its last identifier once the `<..>`
/// generic groups are skipped (`impl<T> Trait<T> for Foo<T>` -> `Foo`).
fn impl_self_type(header: &str) -> &str {
    let bytes = header.as_bytes();
    let mut angle = 0_usize;
    let mut last: Option<(usize, usize)> = None;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'<' => angle += 1,
            b'>' => angle = angle.saturating_sub(1),
            _ if angle == 0 && is_ident(bytes[i]) => {
                let start = i;
                let end = end_of_ident(bytes, i);
                last = Some((start, end));
                i = end;
            }
            _ => {}
        }
        i += 1;
    }
    last.map_or("", |(start, end)| &header[start..end])
}

/// The `impl` blocks of `skeleton`: (open brace, close brace, self type name).
/// The self type is the last identifier of the header before its `where`
/// clause, once the generic groups are stripped (`impl<T> Trait<T> for Foo<T>`
/// -> `Foo`). An `impl Trait` in parameter or return position
/// (`f(x: impl FnOnce(..))`, `f(x: &mut impl FnOnce(..))`,
/// `f(x: Option<impl FnOnce(..)>)`, `-> impl Trait`) is a type, not an impl
/// block.
fn impl_blocks(skeleton: &str) -> Vec<(usize, usize, &str)> {
    let bytes = skeleton.as_bytes();
    let mut found = Vec::new();
    for (at, _) in skeleton.match_indices("impl") {
        if !starts_word(bytes, at) || bytes.get(at + 4).copied().is_some_and(is_ident) {
            continue;
        }
        // Skip an `impl Trait` bound in parameter or return position.
        let mut before = at;
        while before > 0 && bytes[before - 1].is_ascii_whitespace() {
            before -= 1;
        }
        let bound = matches!(
            bytes.get(before.wrapping_sub(1)),
            Some(b':' | b'(' | b',' | b'&' | b'<')
        ) || (before >= 2 && &bytes[before - 2..before] == b"->")
            || (before >= 4
                && &bytes[before - 3..before] == b"mut"
                && !is_ident(bytes[before - 4]));
        if bound {
            continue;
        }
        let header_start = skip_whitespace(bytes, at + 4);
        let mut i = header_start;
        let mut angle = 0_usize;
        let open = loop {
            match bytes.get(i) {
                Some(b'<') => angle += 1,
                Some(b'>') => angle = angle.saturating_sub(1),
                Some(b'{') if angle == 0 => break i,
                None => break usize::MAX,
                _ => {}
            }
            i += 1;
        };
        if open == usize::MAX {
            continue;
        }
        let header = &skeleton[header_start..open];
        let header = match header.match_indices("where").find(|(i, _)| {
            starts_word(header.as_bytes(), *i)
                && !header.as_bytes().get(i + 5).copied().is_some_and(is_ident)
        }) {
            Some((i, _)) => &header[..i],
            None => header,
        };
        let self_type = impl_self_type(header).rsplit("::").next().unwrap_or("");
        if self_type.is_empty() {
            continue;
        }
        found.push((open, matching_close(bytes, open), self_type));
    }
    found
}

/// Whether `text` holds a qualified clock construct: an `Instant`, or a
/// timer call (`tokio::time::timeout`/`sleep`, `sleep_until`,
/// `thread::sleep`; deadline arithmetic sits inside those arguments). A
/// `Duration::from_*` constructor alone is a value, not a clock: it only
/// arms a site inside one of these expressions. Bare imported timers are
/// found by `armed_fns` from the call list. An item that never arms a clock
/// only validates, serializes or asserts its budget values — the Hermes
/// policy values — so its budget-named fields, parameters and arguments do
/// not count.
fn arms_clock(skeleton: &str) -> bool {
    contains_word(skeleton, "Instant")
        || skeleton.contains("time::timeout")
        || skeleton.contains("time::sleep")
        || skeleton.contains("sleep_until")
        || skeleton.contains("thread::sleep")
}

/// Whether the file holds a clock token anywhere: `arms_clock`, a sleep call,
/// a bare imported `timeout(..)` call, or a `Duration::from_*` constructor.
/// The constructor counts here only: an integration-test file whose one clock
/// token is a `Duration` still builds the config a called helper hands to
/// code that runs on a clock (the #2169 shape), while the per-item
/// `arms_clock` never lets a constructor arm a site by itself.
fn file_arms_clock(skeleton: &str, call_list: &[Call<'_>]) -> bool {
    arms_clock(skeleton)
        || skeleton.contains("Duration::from_")
        || !sleep_candidates(skeleton).is_empty()
        || (imports_bare_timeout(skeleton)
            && call_list
                .iter()
                .any(|call| call.name == "timeout" && !call.method))
}

/// For each `fn` of `fns`, whether a budget field or deadline argument inside
/// it runs on a clock: its own body arms one, a helper it calls does
/// (transitively), or a caller of it arms one in its own body. A helper that
/// some same-file item calls is armed as well: it builds a config for code
/// that runs on a clock, and its call is the finding (the #2169 shape) — but
/// only in a file that arms a clock somewhere, so a clockless config helper
/// (the Hermes policy values) stays out. The scope is the use site's item, so
/// a clock armed by an unrelated test of the same file never makes this
/// item's budget count. A use site outside every `fn` is never armed by
/// itself; a module-level alias of a registered constant is registered
/// separately, so its uses are judged where they occur.
fn armed_fns(
    skeleton: &str,
    fns: &[FnDef<'_>],
    call_list: &[Call<'_>],
    resolved: &[Option<usize>],
) -> Vec<bool> {
    let bare_timeout = imports_bare_timeout(skeleton);
    let sleeps: Vec<usize> = sleep_candidates(skeleton)
        .into_iter()
        .map(|(offset, _)| offset)
        .collect();
    let own: Vec<bool> = fns
        .iter()
        .map(|def| {
            if def.body.0 >= def.body.1 {
                return false;
            }
            let inside = |offset: usize| def.body.0 < offset && offset < def.body.1;
            arms_clock(&skeleton[def.body.0..def.body.1])
                || sleeps.iter().any(|&offset| inside(offset))
                || (bare_timeout
                    && call_list.iter().any(|call| {
                        call.name == "timeout" && !call.method && inside(call.name_start)
                    }))
        })
        .collect();
    let file_clock = file_arms_clock(skeleton, call_list);
    let mut called = vec![false; fns.len()];
    for callee in resolved.iter().flatten() {
        called[*callee] = true;
    }
    let mut edges: Vec<(usize, usize)> = Vec::new();
    for (call, callee) in call_list.iter().zip(resolved) {
        if let (Some(caller), Some(callee)) = (enclosing_fn(fns, call.name_start), callee) {
            edges.push((caller, *callee));
        }
    }
    // `down`: the item or a helper it calls (transitively) arms a clock.
    // `up`: a transitive caller arms a clock in its own body.
    let mut down = own.clone();
    let mut up = vec![false; fns.len()];
    loop {
        let mut changed = false;
        for &(caller, callee) in &edges {
            if down[callee] && !down[caller] {
                down[caller] = true;
                changed = true;
            }
            if (own[caller] || up[caller]) && !up[callee] {
                up[callee] = true;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    down.iter()
        .zip(&up)
        .zip(&called)
        .map(|((&d, &u), &c)| d || u || (c && file_clock))
        .collect()
}

/// Index of the innermost `fn` whose body holds `offset`.
fn enclosing_fn(fns: &[FnDef<'_>], offset: usize) -> Option<usize> {
    fns.iter()
        .enumerate()
        .filter(|(_, def)| def.body.0 < offset && offset < def.body.1)
        .min_by_key(|(_, def)| def.body.1 - def.body.0)
        .map(|(index, _)| index)
}

/// Module-level `const`/`static` items (outside every `fn`) whose value names
/// a registered constant — `const WAIT_MS: u32 = protocol::MAX_SESSION_WAIT_MS;`
/// — as (offset of the registered name, alias name). A test that uses such an
/// alias reaches the production deadline through it, so the binding is judged
/// by its uses: it counts once when a fn that names the alias is armed and not
/// on virtual time (`alias_use_armed`), and not at all when the alias is unused
/// or only used by items that never arm a clock or run on a paused clock.
fn module_aliases<'a>(
    skeleton: &'a str,
    fns: &[FnDef<'_>],
    occurrences: &[(usize, &str)],
    registry: &Registry,
) -> BTreeMap<usize, &'a str> {
    let bytes = skeleton.as_bytes();
    let mut aliases = BTreeMap::new();
    for &(at, name) in occurrences {
        if !registry.registers(name, Registration::Constant) || enclosing_fn(fns, at).is_some() {
            continue;
        }
        let statement_start = skeleton[..at]
            .rfind([';', '{', '}'])
            .map_or(0, |index| index + 1);
        let statement = &skeleton[statement_start..at];
        let Some(equals) = statement.find('=') else {
            continue;
        };
        let mut words = statement[..equals]
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|word| !word.is_empty())
            .skip_while(|word| *word == "pub" || *word == "crate");
        let Some(keyword) = words.next() else {
            continue;
        };
        if keyword != "const" && keyword != "static" {
            continue;
        }
        let alias = words.find(|word| *word != "mut");
        if let Some(alias) = alias {
            if alias != "_" && !registry.registers(alias, Registration::Constant) {
                let alias_start = statement_start + statement.find(alias).unwrap_or(0);
                if starts_word(bytes, alias_start) {
                    aliases.insert(at, &skeleton[alias_start..alias_start + alias.len()]);
                }
            }
        }
    }
    aliases
}

/// Whether a fn names the module-level `alias` off virtual time (`paused`,
/// evaluated at the use). A test that hands the alias to a daemon RPC argument
/// or a fixture helper names no clock itself — the daemon runs the wait on the
/// real clock — so any named use outside a paused test keeps the binding a
/// finding; an unused alias and one used only by paused tests never count.
fn alias_use_armed(
    skeleton: &str,
    alias: &str,
    fns: &[FnDef<'_>],
    paused: impl Fn(usize) -> bool,
) -> bool {
    let bytes = skeleton.as_bytes();
    skeleton.match_indices(alias).any(|(offset, _)| {
        starts_word(bytes, offset)
            && !bytes
                .get(offset + alias.len())
                .copied()
                .is_some_and(is_ident)
            && enclosing_fn(fns, offset).is_some()
            && !paused(offset)
    })
}

/// Identifiers the `use ..;` statements of `skeleton` bring into scope,
/// over-approximated to every word of the statement.
fn imported_names(skeleton: &str) -> BTreeSet<&str> {
    let bytes = skeleton.as_bytes();
    let mut names = BTreeSet::new();
    for (at, _) in skeleton.match_indices("use ") {
        if !starts_word(bytes, at) {
            continue;
        }
        let end = skeleton[at..].find(';').map_or(skeleton.len(), |n| at + n);
        for word in skeleton[at..end].split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
            if !word.is_empty() && word != "use" && word != "pub" {
                names.insert(word);
            }
        }
    }
    names
}

/// Whether `time::timeout` is imported by a bare `use .. timeout ..` statement.
fn imports_bare_timeout(skeleton: &str) -> bool {
    let bytes = skeleton.as_bytes();
    skeleton.match_indices("use ").any(|(at, _)| {
        if !starts_word(bytes, at) {
            return false;
        }
        let end = skeleton[at..].find(';').map_or(skeleton.len(), |n| at + n);
        let statement = &skeleton[at..end];
        contains_word(statement, "time") && contains_word(statement, "timeout")
    })
}

/// Offsets of registered constant names in the first argument of a
/// `timeout(..)` call.
fn timeout_candidates(
    skeleton: &str,
    occurrences: &[(usize, &str)],
    registry: &Registry,
) -> Vec<usize> {
    let bytes = skeleton.as_bytes();
    let bare = imports_bare_timeout(skeleton);
    let mut found = Vec::new();
    for (offset, _) in skeleton.match_indices("timeout") {
        let end = end_of_ident(bytes, offset);
        if !starts_word(bytes, offset) || end != offset + "timeout".len() {
            continue;
        }
        let open = skip_whitespace(bytes, end);
        if bytes.get(open) != Some(&b'(') {
            continue;
        }
        let mut before = offset;
        while before > 0 && bytes[before - 1].is_ascii_whitespace() {
            before -= 1;
        }
        let qualified = before >= 2
            && &bytes[before - 2..before] == b"::"
            && ident_before(bytes, before - 2) == "time";
        let method = before > 0 && bytes[before - 1] == b'.';
        let definition = ident_before(bytes, before) == "fn";
        let bare_call = bare && !(before >= 2 && &bytes[before - 2..before] == b"::");
        if method || definition || !(qualified || bare_call) {
            continue;
        }
        let close = matching_close(bytes, open);
        let body = &skeleton[open + 1..close];
        let first_end = open + 1 + top_level_arguments(body)[0].len();
        found.extend(
            occurrences
                .iter()
                .filter(|&&(at, name)| {
                    open < at && at < first_end && registry.registers(name, Registration::Constant)
                })
                .map(|&(at, _)| at),
        );
    }
    found
}

/// Sleep calls: `thread::sleep(`, `time::sleep(`, `time::sleep_until(` and
/// bare calls imported from a `thread` or `time` module. The boolean says
/// whether the call is a tokio timer, which a paused clock virtualizes.
fn sleep_candidates(skeleton: &str) -> Vec<(usize, bool)> {
    let bytes = skeleton.as_bytes();
    let mut imported = BTreeMap::new();
    for (at, _) in skeleton.match_indices("use ") {
        if !starts_word(bytes, at) {
            continue;
        }
        let end = skeleton[at..].find(';').map_or(skeleton.len(), |n| at + n);
        let statement = &skeleton[at..end];
        let from_thread = contains_word(statement, "thread");
        if !(from_thread || contains_word(statement, "time")) {
            continue;
        }
        for name in ["sleep", "sleep_until"] {
            if contains_word(statement, name) {
                imported.insert(name, !from_thread);
            }
        }
    }
    let mut found = Vec::new();
    for (offset, _) in skeleton.match_indices("sleep") {
        if !starts_word(bytes, offset) {
            continue;
        }
        let end = end_of_ident(bytes, offset);
        let name = &skeleton[offset..end];
        if name != "sleep" && name != "sleep_until" {
            continue;
        }
        if bytes.get(skip_whitespace(bytes, end)) != Some(&b'(') {
            continue;
        }
        let mut before = offset;
        while before > 0 && bytes[before - 1].is_ascii_whitespace() {
            before -= 1;
        }
        if before > 0 && bytes[before - 1] == b'.' {
            continue;
        }
        let tokio_timer = if before >= 2 && &bytes[before - 2..before] == b"::" {
            match ident_before(bytes, before - 2) {
                "thread" => false,
                "time" => true,
                _ => continue,
            }
        } else if ident_before(bytes, before) == "fn" {
            continue;
        } else if let Some(&tokio_timer) = imported.get(name) {
            tokio_timer
        } else {
            continue;
        };
        found.push((offset, tokio_timer));
    }
    found
}

/// Offsets of registered constant names inside the arguments of a
/// `sleep(..)`/`sleep_until(..)` call, with the call's timer kind.
fn sleep_argument_candidates(
    skeleton: &str,
    occurrences: &[(usize, &str)],
    registry: &Registry,
) -> Vec<(usize, bool)> {
    let bytes = skeleton.as_bytes();
    let mut found = Vec::new();
    for (offset, tokio_timer) in sleep_candidates(skeleton) {
        let open = skip_whitespace(bytes, end_of_ident(bytes, offset));
        let close = matching_close(bytes, open);
        found.extend(
            occurrences
                .iter()
                .filter(|&&(at, name)| {
                    open < at && at < close && registry.registers(name, Registration::Constant)
                })
                .map(|&(at, _)| (at, tokio_timer)),
        );
    }
    found
}

/// Offsets of registered constant names on the right-hand side of a
/// budget-named struct field, assignment, `const`/`static` or `let` binding.
fn budget_rhs_candidates(
    skeleton: &str,
    occurrences: &[(usize, &str)],
    registry: &Registry,
) -> Vec<usize> {
    let bytes = skeleton.as_bytes();
    let mut found = Vec::new();
    for (punct, &byte) in bytes.iter().enumerate() {
        if byte == b':'
            && (bytes.get(punct + 1) == Some(&b':') || (punct > 0 && bytes[punct - 1] == b':'))
        {
            continue;
        }
        let is_assignment = byte == b'=';
        if byte != b':' && !is_assignment {
            continue;
        }
        if is_assignment {
            let preceded = punct > 0 && b"=!<>+-*/%&|^".contains(&bytes[punct - 1]);
            let followed = matches!(bytes.get(punct + 1), Some(b'=' | b'>'));
            if preceded || followed {
                continue;
            }
        }
        let name = ident_before(bytes, punct);
        if name.is_empty() || !is_budget_name(name) {
            continue;
        }
        let name_start = skeleton[..punct].trim_end().len() - name.len();
        if is_assignment {
            let field_access = skeleton[..name_start].trim_end().ends_with('.');
            let let_binding = matches!(ident_before(bytes, name_start), "let" | "mut");
            if !field_access && !let_binding {
                continue;
            }
        }
        let start = skip_whitespace(bytes, punct + 1);
        let end = value_end(bytes, start);
        found.extend(
            occurrences
                .iter()
                .filter(|&&(at, occ)| {
                    start <= at && at < end && registry.registers(occ, Registration::Constant)
                })
                .map(|&(at, _)| at),
        );
    }
    found
}

/// Offsets of registered carrier names in call position: the name followed by
/// `(`, not a definition (`fn name(`).
fn carrier_candidates(
    skeleton: &str,
    occurrences: &[(usize, &str)],
    registry: &Registry,
) -> Vec<usize> {
    let bytes = skeleton.as_bytes();
    let mut found = Vec::new();
    for &(at, name) in occurrences {
        if !registry.registers(name, Registration::Carrier) {
            continue;
        }
        let open = skip_whitespace(bytes, end_of_ident(bytes, at));
        if bytes.get(open) != Some(&b'(') {
            continue;
        }
        let mut word_start = at;
        while word_start > 0 && bytes[word_start - 1].is_ascii_whitespace() {
            word_start -= 1;
        }
        if ident_before(bytes, word_start) == "fn" {
            continue;
        }
        found.push(at);
    }
    found.sort_unstable();
    found.dedup();
    found
}

/// A `fn` definition of a file: its name, its parameter names, the byte span
/// of its body and the self type of the `impl` block that defines it (`None`
/// for a free `fn`).
struct FnDef<'a> {
    name: &'a str,
    params: Vec<&'a str>,
    /// Span of the body braces; `(0, 0)` when the item declares no body.
    body: (usize, usize),
    /// Self type of the directly enclosing `impl` block, if any.
    impl_type: Option<&'a str>,
}

/// The name a parameter declares (`timeout: Duration` -> `timeout`), empty
/// when it declares none (`&self`).
fn param_name(param: &str) -> &str {
    let bytes = param.as_bytes();
    for (i, &byte) in bytes.iter().enumerate() {
        if byte == b':' && bytes.get(i + 1) != Some(&b':') && i > 0 && bytes[i - 1] != b':' {
            return ident_before(bytes, i);
        }
    }
    ""
}

/// Every `fn` definition in `skeleton` — functions and methods of any
/// visibility — with parameter names, the byte span of the body and the self
/// type of the directly enclosing `impl` block (a `fn` at the impl body's top
/// level). `impls` and `depths` come from [`impl_blocks`] and [`brace_depths`].
fn fn_definitions<'a>(
    skeleton: &'a str,
    impls: &[(usize, usize, &'a str)],
    depths: &[usize],
) -> Vec<FnDef<'a>> {
    let bytes = skeleton.as_bytes();
    let mut found = Vec::new();
    for (at, _) in skeleton.match_indices("fn") {
        if !starts_word(bytes, at) || bytes.get(at + 2).copied().is_some_and(is_ident) {
            continue;
        }
        let name_start = skip_whitespace(bytes, at + 2);
        let name_end = end_of_ident(bytes, name_start);
        let name = &skeleton[name_start..name_end];
        if name.is_empty() || name == "fn" {
            continue; // a fn-pointer type `fn(..)`, not a definition
        }
        let mut cursor = skip_whitespace(bytes, name_end);
        if bytes.get(cursor) == Some(&b'<') {
            // Skip the generic parameter list `<..>`.
            let mut depth = 0_usize;
            let mut i = cursor;
            while i < bytes.len() {
                match bytes[i] {
                    b'<' => depth += 1,
                    b'>' => {
                        depth -= 1;
                        if depth == 0 {
                            i += 1;
                            break;
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
            cursor = skip_whitespace(bytes, i);
        }
        if bytes.get(cursor) != Some(&b'(') {
            continue;
        }
        let params_close = matching_close(bytes, cursor);
        let mut params = Vec::new();
        for argument in top_level_arguments(&skeleton[cursor + 1..params_close]) {
            let argument = argument.trim();
            if matches!(argument, "self" | "&self" | "&mut self" | "mut self") {
                continue;
            }
            params.push(param_name(argument));
        }
        // The body is the first `{` outside parentheses and brackets after the
        // parameter list; a `;` first means a declaration without a body.
        let mut depth = 0_usize;
        let mut i = params_close + 1;
        let body = loop {
            match bytes.get(i) {
                Some(b'(' | b'[') => depth += 1,
                Some(b')' | b']') => depth = depth.saturating_sub(1),
                Some(b'{') if depth == 0 => break (i, matching_close(bytes, i)),
                Some(b';') if depth == 0 => break (0, 0),
                None => break (0, 0),
                _ => {}
            }
            i += 1;
        };
        // The fn belongs to an impl only when it sits at that impl body's top
        // level; a fn nested inside another fn is a free item.
        let impl_type = impls
            .iter()
            .rev()
            .find(|(open, close, _)| *open < at && at < *close && depths[at] == depths[*open] + 1)
            .map(|(_, _, self_type)| *self_type);
        found.push(FnDef {
            name,
            params,
            body,
            impl_type,
        });
    }
    found
}

/// A call in `skeleton`: the callee name, the offset of the name and the
/// offset of the opening parenthesis, plus how the callee is qualified —
/// `Qual::name(` carries the qualifier, `x.name(` is a method call.
/// Definitions (`fn name(`) are not included.
struct Call<'a> {
    name: &'a str,
    name_start: usize,
    open: usize,
    qualifier: Option<&'a str>,
    method: bool,
}

/// Every call site of `skeleton`.
fn calls(skeleton: &str) -> Vec<Call<'_>> {
    let bytes = skeleton.as_bytes();
    let mut found = Vec::new();
    for (open, &byte) in bytes.iter().enumerate() {
        if byte != b'(' {
            continue;
        }
        let mut name_end = open;
        while name_end > 0 && bytes[name_end - 1].is_ascii_whitespace() {
            name_end -= 1;
        }
        let mut name_start = name_end;
        while name_start > 0 && is_ident(bytes[name_start - 1]) {
            name_start -= 1;
        }
        if name_start == name_end {
            continue;
        }
        let mut before = name_start;
        while before > 0 && bytes[before - 1].is_ascii_whitespace() {
            before -= 1;
        }
        if ident_before(bytes, before) == "fn" {
            continue; // a definition
        }
        let method = before > 0 && bytes[before - 1] == b'.';
        let qualifier = if !method && before >= 2 && &bytes[before - 2..before] == b"::" {
            let qualifier = ident_before(bytes, before - 2);
            (!qualifier.is_empty()).then_some(qualifier)
        } else {
            None
        };
        found.push(Call {
            name: &skeleton[name_start..name_end],
            name_start,
            open,
            qualifier,
            method,
        });
    }
    found
}

/// Resolves a call to the index of the `FnDef` it names, when that is
/// unambiguous: a bare `name(` or a `crate::`/`super::`/`self::` path call
/// resolves to the one free `fn` of that name; `Qual::name(` resolves to the
/// one associated `fn` of the impl block of `Qual` (`Self` at the call site's
/// own impl); a method call `x.name(` resolves only when the file defines or
/// imports no other item of that name.
fn resolve_call<'a>(
    call: &Call<'a>,
    fns: &[FnDef<'a>],
    impls: &[(usize, usize, &'a str)],
    imported: &BTreeSet<&str>,
    const_static: &BTreeSet<&str>,
) -> Option<usize> {
    let impl_at = |offset: usize| {
        impls
            .iter()
            .rev()
            .find(|(open, close, _)| *open < offset && offset < *close)
            .map(|(_, _, self_type)| *self_type)
    };
    let free = |fns: &[FnDef<'a>]| -> Vec<usize> {
        (0..fns.len())
            .filter(|&i| fns[i].name == call.name && fns[i].impl_type.is_none())
            .collect()
    };
    match (call.qualifier, call.method) {
        (None | Some("crate" | "super" | "self"), false) => {
            let free = free(fns);
            (free.len() == 1).then(|| free[0])
        }
        (Some(qualifier), false) => {
            let self_type = if qualifier == "Self" {
                impl_at(call.name_start)?
            } else {
                qualifier
            };
            let assoc: Vec<usize> = (0..fns.len())
                .filter(|&i| fns[i].name == call.name && fns[i].impl_type == Some(self_type))
                .collect();
            (assoc.len() == 1).then(|| assoc[0])
        }
        (None, true) => {
            let assoc: Vec<usize> = (0..fns.len())
                .filter(|&i| fns[i].name == call.name && fns[i].impl_type.is_some())
                .collect();
            let types: BTreeSet<&str> = assoc.iter().filter_map(|&i| fns[i].impl_type).collect();
            (assoc.len() == 1
                && types.len() == 1
                && !fns
                    .iter()
                    .any(|def| def.name == call.name && def.impl_type.is_none())
                && !const_static.contains(call.name)
                && !imported.contains(call.name))
            .then(|| assoc[0])
        }
        (Some(_), true) => None,
    }
}

/// The candidates that do not depend on the flagged helpers: timer, sleep,
/// budget, carrier and deadline-argument positions. `resolved[i]` is the
/// `FnDef` index call `call_list[i]` resolves to, when unambiguous. Budget
/// fields and deadline arguments count only at a use site whose item arms a
/// clock (`armed`, from `armed_fns`): config values that are only validated,
/// serialized or asserted never run on a clock.
fn base_candidates(
    skeleton: &str,
    occurrences: &[(usize, &str)],
    registry: &Registry,
    fns: &[FnDef<'_>],
    call_list: &[Call<'_>],
    resolved: &[Option<usize>],
    armed: &dyn Fn(usize) -> bool,
) -> Vec<(usize, Kind, bool)> {
    let bytes = skeleton.as_bytes();
    let mut candidates: Vec<(usize, Kind, bool)> =
        timeout_candidates(skeleton, occurrences, registry)
            .into_iter()
            .map(|at| (at, Kind::TimeoutArgument, true))
            .collect();
    candidates.extend(
        sleep_argument_candidates(skeleton, occurrences, registry)
            .into_iter()
            .map(|(at, tokio_timer)| (at, Kind::SleepArgument, tokio_timer)),
    );
    candidates.extend(
        budget_rhs_candidates(skeleton, occurrences, registry)
            .into_iter()
            .filter(|&at| armed(at))
            .map(|at| (at, Kind::BudgetField, true)),
    );
    // A carrier runs on the std clock with a blocking run, which a paused
    // tokio clock does not virtualize, so it is never exempted by
    // `start_paused` — treated like `thread::sleep`.
    candidates.extend(
        carrier_candidates(skeleton, occurrences, registry)
            .into_iter()
            .map(|at| (at, Kind::DeadlineCarrier, false)),
    );
    // A registered constant in the argument position of a budget-named
    // parameter of a call to a function defined in the same file: the
    // `capabilities.rs:1576` shape (a pre-existing probe call site from
    // b26d8edf1). Virtualized like a tokio timer unless the call also hands
    // the callee's clock parameter the ambient `Instant::now` — then the
    // deadline runs on the real clock and is never virtualized. Counts only
    // in a file that arms a clock.
    for (call, def_index) in call_list.iter().zip(resolved) {
        let Some(def_index) = def_index else {
            continue;
        };
        let def = &fns[*def_index];
        let close = matching_close(bytes, call.open);
        let body = &skeleton[call.open + 1..close];
        let arguments = top_level_arguments(body);
        let clock_parameter = def.params.iter().position(|param| {
            let lower = param.to_ascii_lowercase();
            lower == "now" || lower == "clock" || lower.ends_with("_now") || lower.contains("clock")
        });
        let ambient_clock = clock_parameter.and_then(|clock_index| {
            arguments
                .get(clock_index)
                .filter(|argument| contains_word(argument, "Instant"))
        });
        if clock_parameter.is_some() && ambient_clock.is_none() {
            // The call hands the callee's clock parameter an injected clock
            // instead of the ambient `Instant::now`: nothing is armed on the
            // ambient clock, so the call is not a finding at all.
            continue;
        }
        for (index, param) in def.params.iter().enumerate() {
            if !is_budget_name(param) {
                continue;
            }
            let Some(argument) = arguments.get(index) else {
                continue;
            };
            let argument_start = argument.as_ptr() as usize - skeleton.as_ptr() as usize;
            let argument_end = argument_start + argument.len();
            candidates.extend(
                occurrences
                    .iter()
                    .filter(|&&(at, name)| {
                        argument_start <= at
                            && at < argument_end
                            && armed(at)
                            && registry.registers(name, Registration::Constant)
                    })
                    .map(|&(at, _)| (at, Kind::DeadlineArgument, ambient_clock.is_none())),
            );
        }
    }
    candidates
}

/// Scans `files` (workspace-relative path to text).
fn scan_files(files: &BTreeMap<String, String>) -> Scan {
    scan_with_registry(files).0
}

/// Scans `files`, also returning the harvested registry.
fn scan_with_registry(files: &BTreeMap<String, String>) -> (Scan, Registry) {
    let classified = classify(files);
    let mut malformed = Vec::new();
    let mut unregistered = Vec::new();
    let registry = harvest(files, &classified, &mut malformed, &mut unregistered);
    let mut scan = Scan {
        malformed,
        unregistered,
        ..Scan::default()
    };
    for (path, file) in &classified {
        let text = &files[path];
        let (valid_allowed, _) = markers(file, text, ALLOWED_MARKER);
        let skeleton = &file.views().skeleton;
        // A name the file defines itself shadows the cross-file registry
        // unless this same file registered it (its own marker or its own
        // production harvest).
        let local = defined_names(skeleton, &["const", "static", "fn"]);
        let depths = brace_depths(skeleton);
        let impls = impl_blocks(skeleton);
        let fns = fn_definitions(skeleton, &impls, &depths);
        let occurrences: Vec<(usize, &str)> = registered_occurrences(skeleton, &registry)
            .into_iter()
            .filter(|&(_, name)| !local.contains(name) || registry.registered_in(name, path))
            .collect();
        let call_list = calls(skeleton);
        let imported = imported_names(skeleton);
        let const_static = defined_names(skeleton, &["const", "static"]);
        let resolved: Vec<Option<usize>> = call_list
            .iter()
            .map(|call| resolve_call(call, &fns, &impls, &imported, &const_static))
            .collect();
        let armed = armed_fns(skeleton, &fns, &call_list, &resolved);
        let alias_bindings = module_aliases(skeleton, &fns, &occurrences, &registry);
        let base = base_candidates(
            skeleton,
            &occurrences,
            &registry,
            &fns,
            &call_list,
            &resolved,
            &|at| match enclosing_fn(&fns, at) {
                Some(index) => armed[index],
                None => alias_bindings.get(&at).is_some_and(|alias| {
                    alias_use_armed(skeleton, alias, &fns, |offset| {
                        on_virtual_time(file, offset)
                    })
                }),
            },
        );
        // A `fn` whose body already holds a finding arms a real-clock
        // deadline, so its calls in test code are findings too. Iterate to a
        // fixed point so chains (`Rig::start` -> `Rig::start_with`) propagate.
        // The call inherits the helper's clock: only when every finding in
        // the helper's body is a tokio timer (virtualizable by `start_paused`)
        // may the caller's paused clock virtualize the call; a carrier, a
        // deadline argument or a `thread::sleep` inside the helper runs on
        // the std clock and is never virtualized.
        let mut flagged: BTreeMap<usize, bool> = BTreeMap::new();
        let counted = loop {
            let mut candidates = base.clone();
            for (call, def_index) in call_list.iter().zip(&resolved) {
                if let Some(def_index) = def_index {
                    if let Some(&virtual_time) = flagged.get(def_index) {
                        candidates.push((call.name_start, Kind::DeadlineHelper, virtual_time));
                    }
                }
            }
            candidates.sort_by_key(|entry| entry.0);
            candidates.dedup_by_key(|entry| entry.0);
            let mut counted = Vec::new();
            for (offset, kind, virtual_time) in candidates {
                let line = file.line_of(offset);
                let exempt = virtual_time && on_virtual_time(file, offset);
                if file.in_test_code(offset) && !exempt && !is_allowed(&valid_allowed, line) {
                    counted.push(Occurrence {
                        path: path.clone(),
                        line,
                        kind,
                        offset,
                        virtual_time,
                    });
                }
            }
            let mut next: BTreeMap<usize, bool> = BTreeMap::new();
            for (index, def) in fns.iter().enumerate() {
                if def.body.0 >= def.body.1 {
                    continue;
                }
                let inside: Vec<&Occurrence> = counted
                    .iter()
                    .filter(|o| def.body.0 <= o.offset && o.offset < def.body.1)
                    .collect();
                if !inside.is_empty() {
                    next.insert(index, inside.iter().all(|o| o.virtual_time));
                }
            }
            if next == flagged {
                break counted;
            }
            flagged = next;
        };
        scan.counted.extend(counted);
    }
    (scan, registry)
}

/// Counted occurrences per file.
fn counts(scan: &Scan) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for occurrence in &scan.counted {
        *counts.entry(occurrence.path.clone()).or_insert(0) += 1;
    }
    counts
}

/// Failure messages for `scan` measured against `baseline`; empty when the
/// ratchet holds.
fn evaluate(scan: &Scan, baseline: &BTreeMap<String, usize>) -> Vec<String> {
    let mut failures = Vec::new();
    for marker in &scan.malformed {
        failures.push(format!(
            "{}:{}: malformed production-deadline marker; write `// {DEADLINE_MARKER}: \
             #<issue> <reason>` with an issue number and a non-empty reason",
            marker.path, marker.line
        ));
    }
    for marker in &scan.unregistered {
        failures.push(format!(
            "{}:{}: a valid production-deadline marker names no item; put it on the \
             const/static/fn line itself or directly above it — a doc comment or an \
             attribute line in between registers nothing",
            marker.path, marker.line
        ));
    }
    let current = counts(scan);
    for (path, &count) in &current {
        let allowed = baseline.get(path).copied().unwrap_or(0);
        if count > allowed {
            let mut message = format!(
                "{path}: {count} production deadline(s) armed on the real clock in test code, \
                 baseline allows {allowed}:\n"
            );
            let mut std_clock = false;
            for occurrence in scan.counted.iter().filter(|o| &o.path == path) {
                let _ = writeln!(
                    message,
                    "  {}:{}: {}",
                    occurrence.path,
                    occurrence.line,
                    occurrence.kind.label()
                );
                std_clock |= !occurrence.virtual_time;
            }
            message.push_str(
                "  Fix: run the test on virtual time (`#[tokio::test(start_paused = true)]`) for \
                 a tokio timer, or inject a clock or budget through the code under test. Never \
                 lengthen the deadline. ",
            );
            if std_clock {
                message.push_str(
                    "A carrier — and a deadline handed to a budget-named parameter together \
                     with the ambient `Instant::now` — runs on the std clock (`Instant` with a \
                     blocking run), which `start_paused` does not virtualize; inject a clock \
                     through the carrier's signature instead. A test-local helper call \
                     inherits the clock of the findings in the helper's body. ",
                );
            }
            message.push_str(
                "A test that legitimately arms a production deadline on the real clock takes a \
                 `// timing-allowed: #<issue> <reason>` comment on or above the line.",
            );
            failures.push(message);
        }
    }
    for (path, &allowed) in baseline {
        let count = current.get(path).copied().unwrap_or(0);
        if count < allowed {
            failures.push(format!(
                "{path}: {count} deadline(s) found but the baseline allows {allowed}; lower the \
                 baseline to {count} (the ratchet only goes down). Rewrite it with `cargo \
                 nextest run -p xtask --run-ignored only -E \
                 'test(regenerate_production_deadline_baseline)'`."
            ));
        }
    }
    failures
}

fn baseline_file() -> std::path::PathBuf {
    pohunek_test_support::workspace_root().join(BASELINE_PATH)
}

fn scan_workspace() -> (Scan, Registry) {
    let files = read_sources(&pohunek_test_support::workspace_root())
        .unwrap_or_else(|e| panic!("read workspace sources: {e}"));
    scan_with_registry(&files)
}
#[test]
fn test_code_stays_within_the_production_deadline_baseline() {
    let text =
        fs::read_to_string(baseline_file()).unwrap_or_else(|e| panic!("read {BASELINE_PATH}: {e}"));
    let (scan, registry) = scan_workspace();
    // The carrier rule must be exercised on the real tree, not only on the
    // fixtures below: the workspace registry holds the marked production
    // carrier (a pre-existing call site from daaf6049a).
    assert!(
        registry.registers("validate_definition_launch", Registration::Carrier),
        "the workspace registry holds no marked real carrier"
    );
    let failures = evaluate(&scan, &parse_baseline(&text));
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

#[test]
#[ignore = "rewrites the committed baseline; run it after removing deadline reaches"]
fn regenerate_production_deadline_baseline() {
    let current = counts(&scan_workspace().0);
    if let Ok(text) = fs::read_to_string(baseline_file()) {
        let committed = parse_baseline(&text);
        let raised: Vec<_> = current
            .iter()
            .filter(|&(path, &count)| count > committed.get(path).copied().unwrap_or(0))
            .map(|(path, _)| path.as_str())
            .collect();
        assert!(
            raised.is_empty(),
            "the baseline only goes down; remove the new deadline reaches in {raised:?}"
        );
    }
    fs::write(baseline_file(), format_baseline(BASELINE_HEADER, &current))
        .unwrap_or_else(|e| panic!("write {BASELINE_PATH}: {e}"));
}

/// Scan of one file at `path`.
fn scan_one(path: &str, text: &str) -> Scan {
    scan_files(&BTreeMap::from([(path.to_owned(), text.to_owned())]))
}

const DEMO: &str = "crates/demo/src/lib.rs";

/// The production header of a fixture: the marked carrier (a pre-existing
/// call site from daaf6049a), the harvested probe deadline, read timeout and
/// #2169 default deadline, an unmarked injected-clock variant and a
/// production caller.
const PRODUCTION: &str = "\
// production-deadline: #499 pre-existing carrier (daaf6049a) arms the probe deadline on the ambient clock
fn validate_definition_launch(definition: &Definition, spawn: Spawn, environment: &Env) -> Scan {
    validate_definition_launch_with_clock(definition, spawn, environment, VERSION_PROBE_TIMEOUT, &Instant::now)
}

const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

fn validate_definition_launch_with_clock(definition: &Definition, spawn: Spawn, environment: &Env, timeout: Duration, now: &impl Fn() -> Instant) -> Scan { todo!() }

/// The unmarked injected-clock variant a test calls instead of the carrier.
fn validate_with_clock(config: &Config, clock: &impl Fn() -> Instant) -> Scan { todo!() }

fn production_caller(config: &Config) -> Scan {
    validate_definition_launch(&config.definition, config.spawn, &config.env)
}

const READ_TIMEOUT: Duration = Duration::from_millis(250);

const DEFAULT_DEADLINE: Duration = Duration::from_secs(15);
";

/// The first statement of a fixture test body: the production header holds its
/// lines, `fixture` adds one blank line, the attribute and the `fn` line
/// follow, then the statement.
fn statement_line() -> usize {
    PRODUCTION.lines().count() + 4
}

fn lines(scan: &Scan) -> Vec<(usize, Kind)> {
    scan.counted.iter().map(|o| (o.line, o.kind)).collect()
}

/// One-based line of the first line whose trimmed text equals `needle`.
fn line_of(text: &str, needle: &str) -> usize {
    text.lines()
        .enumerate()
        .find(|(_, line)| line.trim() == needle)
        .map_or(0, |(index, _)| index + 1)
}

/// A `#[test]` function whose body is `statements`.
fn in_test(statements: &str) -> String {
    format!("#[test]\nfn f() {{\n{statements}\n}}\n")
}

/// A `#[tokio::test(start_paused = true)]` function.
fn in_paused_test(statements: &str) -> String {
    format!("#[tokio::test(start_paused = true)]\nasync fn f() {{\n{statements}\n}}\n")
}

fn fixture(test: &str) -> String {
    format!("{PRODUCTION}\n{test}")
}

#[test]
fn a_marked_carrier_called_from_a_real_clock_test_fails() {
    let text = fixture(&in_test(
        "    validate_definition_launch(&definition, spawn, &env);",
    ));
    let scan = scan_one(DEMO, &text);
    let line = statement_line();
    assert_eq!(lines(&scan), [(line, Kind::DeadlineCarrier)], "{scan:?}");
    let failures = evaluate(&scan, &BTreeMap::new());
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(
        failures[0].contains(&format!(
            "crates/demo/src/lib.rs:{line}: marked deadline carrier call"
        )),
        "{}",
        failures[0]
    );
    // The fix hint names the std-clock rule: a carrier is not exempted by
    // `start_paused`.
    assert!(
        failures[0].contains("start_paused")
            && failures[0].contains("does not virtualize")
            && failures[0].contains("timing-allowed"),
        "{}",
        failures[0]
    );
}

#[test]
fn a_carrier_is_never_exempted_by_start_paused() {
    let text = fixture(&in_paused_test(
        "    validate_definition_launch(&definition, spawn, &env).await;",
    ));
    assert_eq!(
        lines(&scan_one(DEMO, &text)),
        [(statement_line(), Kind::DeadlineCarrier)],
        "the std-clock carrier must stay counted on a paused clock"
    );
}

#[test]
fn the_fixed_carrier_shape_injects_a_clock_or_takes_the_escape() {
    let injected = fixture(&in_test("    validate_with_clock(&config, &Instant::now);"));
    assert!(scan_one(DEMO, &injected).counted.is_empty());
    let escaped = fixture(&in_test(
        "    // timing-allowed: #499 pre-existing carrier call site; the probe budget only bounds a hung fake agent\n    \
         validate_definition_launch(&definition, spawn, &env);",
    ));
    assert!(scan_one(DEMO, &escaped).counted.is_empty());
}

/// The helper chain of the real #2169 file
/// (`crates/daemon/tests/health_socket/project_candidates.rs`), but with an
/// explicit budget-field base finding in the test-local `Rig::start_with`
/// helper — the real file's base finding is the `..Default::default()` reach,
/// which no lexical rule flags (see `DEFAULT_CONFIG_REACH` below).
const RIG: &str = "\
#[cfg(test)]
mod tests {
    use super::*;

    struct Rig {
        config: Config,
    }

    impl Rig {
        async fn start(tag: &str) -> Self {
            Self::start_with(tag, |_| {}).await
        }

        async fn start_with(tag: &str, configure: impl FnOnce(&mut Config)) -> Self {
            let mut config = Config { deadline: DEFAULT_DEADLINE };
            configure(&mut config);
            Rig { config }
        }
    }

    #[test]
    fn a_scenario() {
        let rig = Rig::start(\"pcand\");
        assert_eq!(rig.config.deadline, DEFAULT_DEADLINE);
    }
}
";

/// The fixed #2169 shape — what the real file does since its review: the
/// helper bounds the scan with the sanctioned `HANG_GUARD` instead of the
/// production default.
const RIG_FIXED: &str = "\
#[cfg(test)]
mod tests {
    use super::*;

    struct Rig {
        config: Config,
    }

    impl Rig {
        async fn start(tag: &str) -> Self {
            Self::start_with(tag, |_| {}).await
        }

        async fn start_with(tag: &str, configure: impl FnOnce(&mut Config)) -> Self {
            // Far above any host load; only the scenario about time lowers it.
            let mut config = Config { deadline: HANG_GUARD };
            configure(&mut config);
            Rig { config }
        }
    }

    #[test]
    fn a_scenario() {
        let rig = Rig::start(\"pcand\");
        assert_eq!(rig.config.deadline, HANG_GUARD);
    }
}
";

#[test]
fn the_2169_helper_shape_makes_its_callers_findings() {
    let text = format!("{PRODUCTION}\n{RIG}");
    let scan = scan_one(DEMO, &text);
    let binding = line_of(
        &text,
        "let mut config = Config { deadline: DEFAULT_DEADLINE };",
    );
    let chain = line_of(&text, "Self::start_with(tag, |_| {}).await");
    let scenario = line_of(&text, "let rig = Rig::start(\"pcand\");");
    assert!(
        binding > 0 && chain > 0 && scenario > 0,
        "the fixture needles vanished: {binding} {chain} {scenario}"
    );
    assert_eq!(
        lines(&scan),
        [
            (chain, Kind::DeadlineHelper),
            (binding, Kind::BudgetField),
            (scenario, Kind::DeadlineHelper),
        ],
        "{scan:?}"
    );
    let failures = evaluate(&scan, &BTreeMap::new());
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(
        failures[0].contains("test-local deadline helper call"),
        "{}",
        failures[0]
    );
}

#[test]
fn the_fixed_2169_helper_bounds_the_scan_and_passes() {
    let text = format!("{PRODUCTION}\n{RIG_FIXED}");
    let scan = scan_one(DEMO, &text);
    assert!(scan.counted.is_empty(), "{scan:?}");
}

/// The production side of the real #2169 reach: `DEFAULT_DEADLINE` is
/// harvested (budget-named literal below the hang guard) and
/// `CandidateConfig::default()` hands it to every candidate scan — the
/// `a58cb6840^:crates/daemon/src/project/candidates.rs:83-92` path.
const DEFAULT_CONFIG_PRODUCTION: &str = "\
/// Time the whole candidate scan may take.
const DEFAULT_DEADLINE: Duration = Duration::from_secs(15);

pub struct CandidateConfig {
    pub deadline: Duration,
}

impl Default for CandidateConfig {
    fn default() -> Self {
        Self { deadline: DEFAULT_DEADLINE }
    }
}

pub struct SessionRegistryConfig {
    pub shell_command: String,
    pub store_path: Option<PathBuf>,
    pub candidates: CandidateConfig,
}

impl Default for SessionRegistryConfig {
    fn default() -> Self {
        Self {
            shell_command: String::new(),
            store_path: None,
            candidates: CandidateConfig::default(),
        }
    }
}
";

/// The real pre-fix #2169 test file, copied from
/// `a58cb6840^:crates/daemon/tests/health_socket/project_candidates.rs:51-63`:
/// `Rig::start_with` never names `DEFAULT_DEADLINE` — the deadline comes in
/// through `..SessionRegistryConfig::default()`.
const DEFAULT_CONFIG_REACH: &str = "\
#[cfg(test)]
mod tests {
    use super::*;

    struct Rig {
        config: SessionRegistryConfig,
    }

    impl Rig {
        async fn start(tag: &str) -> Self {
            Self::start_with(tag, |_config| {}).await
        }

        async fn start_with(tag: &str, configure: impl FnOnce(&mut SessionRegistryConfig)) -> Self {
            let mut config = SessionRegistryConfig {
                shell_command: hermetic_shell(),
                store_path: Some(state.join(\"metadata.jsonl\")),
                ..SessionRegistryConfig::default()
            };
            configure(&mut config);
            Rig { config }
        }
    }

    #[test]
    fn a_scenario() {
        let rig = Rig::start(\"pcand\");
        assert!(rig.config.candidates.deadline > Duration::ZERO);
    }
}
";

#[test]
fn the_2169_default_config_reach_is_a_known_gap_and_is_not_flagged() {
    // Known gap tracked on #2181: the deadline reaches the test through a
    // `..T::default()` config, so the test file names no registered constant
    // and the lexical ratchet scans it clean — like its real fixed version,
    // which bounds the scan explicitly. Flagging the `..T::default()` reach
    // is a design question on #2181 (syn/rust-analyzer resolution, or an
    // opt-in carrier marker), not a lexical rule.
    let text = format!("{DEFAULT_CONFIG_PRODUCTION}\n{DEFAULT_CONFIG_REACH}");
    let (scan, registry) = scan_with_registry(&BTreeMap::from([(DEMO.to_owned(), text)]));
    assert!(
        registry.registers("DEFAULT_DEADLINE", Registration::Constant),
        "the production default deadline is not even in the registry: {registry:?}"
    );
    assert!(scan.counted.is_empty(), "{scan:?}");
}

#[test]
fn a_name_the_file_defines_itself_shadows_the_cross_file_registry() {
    // `crates/cli/src/service/settings.rs:74` registers `SWEEP_GRACE`; a file
    // that defines its own `SWEEP_GRACE` (like
    // `crates/daemon/tests/systemd_durable_worker.rs:71` and the test-local one
    // in `crates/daemon/src/session/reconcile.rs`) refers to its own namesake,
    // so its uses are not counted through the cross-file entry.
    let production = "crates/demo/src/settings.rs";
    let registry_entry = "pub const SWEEP_GRACE: Duration = Duration::from_secs(5);\n";
    let local = "#[test]\n\
                 fn f() {\n\
                     const SWEEP_GRACE: Duration = Duration::from_millis(300);\n\
                     tokio::time::timeout(SWEEP_GRACE, fut).await;\n\
                     let config = Config { sweep_grace: SWEEP_GRACE };\n\
                 }\n";
    let files = BTreeMap::from([
        (production.to_owned(), registry_entry.to_owned()),
        (DEMO.to_owned(), local.to_owned()),
    ]);
    let (scan, registry) = scan_with_registry(&files);
    assert!(registry.registers("SWEEP_GRACE", Registration::Constant));
    assert!(
        scan.counted.iter().all(|o| o.path != DEMO),
        "the local namesake must shadow the cross-file entry: {scan:?}"
    );
    // A marker in the file itself registers the local name: the opt-in, so
    // both uses count again.
    let marked = local.replace(
        "const SWEEP_GRACE: Duration = Duration::from_millis(300);",
        "// production-deadline: #495 the local sweep grace this scenario arms\n\
         const SWEEP_GRACE: Duration = Duration::from_millis(300);",
    );
    let files = BTreeMap::from([
        (production.to_owned(), registry_entry.to_owned()),
        (DEMO.to_owned(), marked),
    ]);
    let (scan, _) = scan_with_registry(&files);
    assert_eq!(
        lines(&scan),
        [(5, Kind::TimeoutArgument), (6, Kind::BudgetField)],
        "the marked local namesake opts itself in: {scan:?}"
    );
}

/// The `systemd_durable_worker.rs` collision: `Fixture::new` is an associated
/// `fn` of `impl Fixture`, so flagging it must not make every `Vec::new(` /
/// `Command::new(` in the file count.
const ASSOC_NEW: &str = "\
#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        config: Config,
    }

    impl Fixture {
        fn new() -> Self {
            Fixture { config: Config { deadline: DEFAULT_DEADLINE } }
        }
    }

    #[test]
    fn a_scenario() {
        let fixture = Fixture::new();
        let args: Vec<String> = Vec::new();
        let mut command = Command::new(\"tool\");
        command.arg(\"run\");
        assert_eq!(fixture.config.deadline, DEFAULT_DEADLINE);
    }
}
";

#[test]
fn an_associated_helper_counts_only_through_its_own_impl() {
    let text = format!("{PRODUCTION}\n{ASSOC_NEW}");
    let scan = scan_one(DEMO, &text);
    let binding = line_of(
        &text,
        "Fixture { config: Config { deadline: DEFAULT_DEADLINE } }",
    );
    let call = line_of(&text, "let fixture = Fixture::new();");
    assert!(binding > 0 && call > 0, "the fixture needles vanished");
    assert_eq!(
        lines(&scan),
        [(binding, Kind::BudgetField), (call, Kind::DeadlineHelper)],
        "only Fixture::new counts, never Vec::new/Command::new: {scan:?}"
    );
}

/// A production header that registers a deadline without arming a clock: an
/// integer `_ms` constant needs no `Duration::from_*` call.
const MS_ONLY_PRODUCTION: &str = "const READ_TIMEOUT_MS: u64 = 250;\n";

#[test]
fn a_config_only_budget_field_is_not_flagged_but_the_armed_one_is() {
    // The Hermes policy shape: a budget value that is only validated,
    // serialized or asserted arms no clock, so the field does not count.
    let config_only = format!(
        "{MS_ONLY_PRODUCTION}\n{}",
        in_test(
            "    let config = Config { stop_grace_ms: READ_TIMEOUT_MS };\n    \
             assert_eq!(config.stop_grace_ms, READ_TIMEOUT_MS);"
        )
    );
    let scan = scan_one(DEMO, &config_only);
    assert!(
        scan.counted.is_empty(),
        "a config-only budget field in a file that never arms a clock: {scan:?}"
    );
    // The same field in a file that arms a clock counts again.
    let armed = format!(
        "{MS_ONLY_PRODUCTION}\n{}",
        in_test(
            "    let config = Config { stop_grace_ms: READ_TIMEOUT_MS };\n    \
             tokio::time::timeout(Duration::from_millis(50), fut).await;"
        )
    );
    let field = line_of(
        &armed,
        "let config = Config { stop_grace_ms: READ_TIMEOUT_MS };",
    );
    assert!(field > 0, "the fixture needle vanished");
    let scan = scan_one(DEMO, &armed);
    assert_eq!(
        lines(&scan),
        [(field, Kind::BudgetField)],
        "the armed file's budget field must count: {scan:?}"
    );
}

#[test]
fn the_arms_clock_gate_is_scoped_to_the_use_site_not_the_file() {
    // Three items of one file: a config-only test, a module-level alias used
    // by a paused test, and an unrelated test that arms the clock. Only the
    // item that arms a clock itself (or through a helper) counts.
    let text = format!(
        "{MS_ONLY_PRODUCTION}\n\
         #[cfg(test)]\n\
         mod tests {{\n\
         const ALIAS_BUDGET: u64 = READ_TIMEOUT_MS;\n\
         \n\
         #[test]\n\
         fn config_only() {{\n\
         \x20   let config = Config {{ stop_grace_ms: READ_TIMEOUT_MS }};\n\
         \x20   assert_eq!(config.stop_grace_ms, READ_TIMEOUT_MS);\n\
         }}\n\
         \n\
         #[test]\n\
         fn unrelated_clock() {{\n\
         \x20   tokio::time::timeout(Duration::from_millis(50), fut).await;\n\
         }}\n\
         \n\
         #[test]\n\
         fn armed_directly() {{\n\
         \x20   let config = Config {{ stop_grace_ms: READ_TIMEOUT_MS }};\n\
         \x20   tokio::time::timeout(Duration::from_millis(50), fut).await;\n\
         }}\n\
         \n\
         fn armed_helper() -> Config {{\n\
         \x20   tokio::time::sleep(Duration::from_millis(1)).await;\n\
         \x20   Config {{ stop_grace_ms: READ_TIMEOUT_MS }}\n\
         }}\n\
         \n\
         #[test]\n\
         fn calls_armed_helper() {{\n\
         \x20   armed_helper();\n\
         }}\n\
         }}\n"
    );
    let direct = line_of(
        &text,
        "let config = Config { stop_grace_ms: READ_TIMEOUT_MS };",
    );
    let helper = line_of(&text, "Config { stop_grace_ms: READ_TIMEOUT_MS }");
    assert!(direct > 0 && helper > 0, "the fixture needles vanished");
    let scan = scan_one(DEMO, &text);
    let budget_lines: Vec<usize> = scan
        .counted
        .iter()
        .filter(|o| o.kind == Kind::BudgetField)
        .map(|o| o.line)
        .collect();
    // `config_only` (a file-level gate would count it), the module-level
    // alias and `unrelated_clock` stay out; the directly armed test and the
    // armed helper count.
    let armed_direct = text
        .lines()
        .enumerate()
        .filter(|(_, l)| l.trim() == "let config = Config { stop_grace_ms: READ_TIMEOUT_MS };")
        .map(|(i, _)| i + 1)
        .nth(1)
        .expect("second binding");
    let armed_helper = text
        .lines()
        .position(|l| l.trim() == "Config { stop_grace_ms: READ_TIMEOUT_MS }")
        .expect("helper return")
        + 1;
    assert_eq!(
        budget_lines,
        [armed_direct, armed_helper],
        "budget fields must count per use site: {scan:?}"
    );
}

/// Number of budget-binding findings of `scan`.
fn budget_findings(scan: &Scan) -> usize {
    scan.counted
        .iter()
        .filter(|o| o.kind == Kind::BudgetField)
        .count()
}

#[test]
fn a_called_config_helper_is_flagged_only_in_a_file_that_arms_a_clock() {
    // The #2169 shape: the helper builds a config with a production deadline
    // and no clock token of its own; its call is the finding when the file
    // arms a clock anywhere, and it is a known gap in a clockless file.
    let clockless = format!(
        "{MS_ONLY_PRODUCTION}\n#[cfg(test)]\nmod tests {{\n\
         fn rig() -> Config {{ Config {{ stop_grace_ms: READ_TIMEOUT_MS }} }}\n\
         #[test]\nfn a_scenario() {{ rig(); }}\n}}\n"
    );
    assert!(
        scan_one(DEMO, &clockless).counted.is_empty(),
        "a clockless file is the known gap: {:?}",
        scan_one(DEMO, &clockless)
    );
    let clocked = clockless.replace(
        "#[test]\nfn a_scenario",
        "#[test]\nfn unrelated() { let _t = Instant::now(); }\n#[test]\nfn a_scenario",
    );
    let scan = scan_one(DEMO, &clocked);
    assert_eq!(
        scan.counted.iter().map(|o| o.kind).collect::<Vec<_>>(),
        [Kind::BudgetField, Kind::DeadlineHelper],
        "a called helper in a clock-arming file must be flagged: {scan:?}"
    );
}

#[test]
fn a_duration_only_integration_file_keeps_the_helper_shape() {
    // The real #2169 file is an integration-test file whose only clock token
    // is a `Duration::from_secs`; its production header lives in another file.
    let rig_file = RIG.replace(
        "let rig = Rig::start(\"pcand\");",
        "let rig = Rig::start(\"pcand\");\n        let _wait = Duration::from_secs(1);",
    );
    assert_ne!(rig_file, RIG, "the fixture must carry the Duration token");
    let files = BTreeMap::from([
        (DEMO.to_owned(), PRODUCTION.to_owned()),
        ("crates/demo/tests/rig.rs".to_owned(), rig_file),
    ]);
    let scan = scan_files(&files);
    let kinds: Vec<Kind> = scan
        .counted
        .iter()
        .filter(|o| o.path == "crates/demo/tests/rig.rs")
        .map(|o| o.kind)
        .collect();
    assert!(
        kinds.contains(&Kind::DeadlineHelper) && kinds.contains(&Kind::BudgetField),
        "a Duration-only file must keep the helper-shape findings: {scan:?}"
    );
}

#[test]
fn a_module_level_alias_counts_once_through_a_real_clock_use_only() {
    let wrap = |body: &str| {
        format!(
            "{MS_ONLY_PRODUCTION}\n#[cfg(test)]\nmod tests {{\n\
             const WAIT_MS: u64 = READ_TIMEOUT_MS;\n{body}}}\n"
        )
    };
    let used = wrap("#[test]\nfn a_scenario() {\n    send(Some(WAIT_MS));\n}\n");
    assert_eq!(
        budget_findings(&scan_one(DEMO, &used)),
        1,
        "an alias used by a real-clock test is one finding"
    );
    let paused = wrap(
        "#[tokio::test(start_paused = true)]\nasync fn a_scenario() {\n    send(Some(WAIT_MS));\n}\n",
    );
    assert_eq!(
        budget_findings(&scan_one(DEMO, &paused)),
        0,
        "an alias used only by a paused test is the issue's design false positive"
    );
    let unused = wrap("#[test]\nfn a_scenario() {}\n");
    assert_eq!(
        budget_findings(&scan_one(DEMO, &unused)),
        0,
        "an unused alias is not a finding"
    );
}

#[test]
fn a_duration_constructor_alone_does_not_arm_a_site() {
    let budget = "    let config = Config { stop_grace_ms: READ_TIMEOUT_MS };\n";
    let constructor = format!(
        "{MS_ONLY_PRODUCTION}\n{}",
        in_test(&format!(
            "{budget}    let step = Duration::from_millis(READ_TIMEOUT_MS);"
        ))
    );
    assert_eq!(
        budget_findings(&scan_one(DEMO, &constructor)),
        0,
        "a Duration value is not a clock"
    );
    let armed = format!(
        "{MS_ONLY_PRODUCTION}\n{}",
        in_test(&format!("{budget}    let started = Instant::now();"))
    );
    assert_eq!(budget_findings(&scan_one(DEMO, &armed)), 1);
}

#[test]
fn bare_imported_timers_arm_a_site() {
    let budget = "    let config = Config { stop_grace_ms: READ_TIMEOUT_MS };\n";
    for (import, call) in [
        ("use tokio::time::timeout;", "timeout(limit, fut).await;"),
        ("use std::thread::sleep;", "sleep(limit);"),
    ] {
        let text = format!(
            "{MS_ONLY_PRODUCTION}\n{import}\n{}",
            in_test(&format!("{budget}    {call}"))
        );
        assert_eq!(
            budget_findings(&scan_one(DEMO, &text)),
            1,
            "`{import}` then `{call}` arms the budget field"
        );
        let unrelated = format!("{MS_ONLY_PRODUCTION}\n{import}\n{}", in_test(budget));
        assert_eq!(
            budget_findings(&scan_one(DEMO, &unrelated)),
            0,
            "an import without a call arms nothing"
        );
    }
}

/// An `impl Trait` in parameter position (`impl FnOnce(..)`, `&mut impl ..`,
/// `Option<impl ..>`, as in the real #2169 `Rig::start_with`) is a type, not
/// an impl block: it must not shadow the real `impl Rig` when resolving
/// `Self::` calls inside the fn body.
const IMPL_PARAM: &str = "\
#[cfg(test)]
mod tests {
    use super::*;

    struct Rig {
        config: Config,
    }

    impl Rig {
        fn start_with(tag: &str, configure: impl FnOnce(&mut Config)) -> Self {
            let mut config = Config { deadline: DEFAULT_DEADLINE };
            configure(&mut config);
            let _again = Self::armed();
            Rig { config }
        }

        fn patch_with(patch: &mut impl FnOnce(&mut Config)) -> Self {
            let mut patch_config = Config { deadline: DEFAULT_DEADLINE };
            patch(&mut patch_config);
            let _patched = Self::armed();
            Rig { config: patch_config }
        }

        fn build_with(build: Option<impl FnOnce(&mut Config)>) -> Self {
            let mut built = Config { deadline: DEFAULT_DEADLINE };
            let _built = Self::armed();
            let _ = build;
            Rig { config: built }
        }

        fn armed() -> Config {
            Config { deadline: DEFAULT_DEADLINE }
        }
    }

    #[test]
    fn a_scenario() {
        let rig = Rig::start_with(\"pcand\", |_| {});
        assert_eq!(rig.config.deadline, DEFAULT_DEADLINE);
    }

    #[test]
    fn a_mut_scenario() {
        let mut patch = |_: &mut Config| {};
        let patched = Rig::patch_with(&mut patch);
        assert_eq!(patched.config.deadline, DEFAULT_DEADLINE);
    }

    #[test]
    fn an_option_scenario() {
        let built = Rig::build_with(Some(|_: &mut Config| {}));
        assert_eq!(built.config.deadline, DEFAULT_DEADLINE);
    }
}
";

#[test]
fn an_impl_trait_parameter_is_not_an_impl_block() {
    let text = format!("{PRODUCTION}\n{IMPL_PARAM}");
    let scan = scan_one(DEMO, &text);
    let binding_a = line_of(
        &text,
        "let mut config = Config { deadline: DEFAULT_DEADLINE };",
    );
    let binding_b = line_of(&text, "Config { deadline: DEFAULT_DEADLINE }");
    let armed_call = line_of(&text, "let _again = Self::armed();");
    let scenario = line_of(&text, "let rig = Rig::start_with(\"pcand\", |_| {});");
    let mut_binding = line_of(
        &text,
        "let mut patch_config = Config { deadline: DEFAULT_DEADLINE };",
    );
    let mut_armed = line_of(&text, "let _patched = Self::armed();");
    let option_binding = line_of(
        &text,
        "let mut built = Config { deadline: DEFAULT_DEADLINE };",
    );
    let option_armed = line_of(&text, "let _built = Self::armed();");
    let mut_scenario = line_of(&text, "let patched = Rig::patch_with(&mut patch);");
    let option_scenario = line_of(
        &text,
        "let built = Rig::build_with(Some(|_: &mut Config| {}));",
    );
    assert!(
        binding_a > 0
            && binding_b > 0
            && armed_call > 0
            && scenario > 0
            && mut_binding > 0
            && mut_armed > 0
            && option_binding > 0
            && option_armed > 0
            && mut_scenario > 0
            && option_scenario > 0,
        "the fixture needles vanished: {binding_a} {binding_b} {armed_call} {scenario} \
         {mut_binding} {mut_armed} {option_binding} {option_armed} {mut_scenario} \
         {option_scenario}"
    );
    assert_eq!(
        lines(&scan),
        [
            (binding_a, Kind::BudgetField),
            (armed_call, Kind::DeadlineHelper),
            (mut_binding, Kind::BudgetField),
            (mut_armed, Kind::DeadlineHelper),
            (option_binding, Kind::BudgetField),
            (option_armed, Kind::DeadlineHelper),
            (binding_b, Kind::BudgetField),
            (scenario, Kind::DeadlineHelper),
            (mut_scenario, Kind::DeadlineHelper),
            (option_scenario, Kind::DeadlineHelper),
        ],
        "Self::armed() inside impl-Trait-parameter fns must still resolve to impl Rig: {scan:?}"
    );
}

/// The `capabilities.rs:1576` shape: a test-local probe runner with a
/// budget-named `timeout` parameter, called with the production
/// `VERSION_PROBE_TIMEOUT` and the ambient clock.
const PROBE: &str = "\
#[cfg(test)]
mod tests {
    use super::*;

    fn run_semver_probe(
        path: &Path,
        timeout: Duration,
        seeded_env: &[(&str, &str)],
        now: &impl Fn() -> Instant,
    ) -> Probe {
        todo!()
    }

    #[test]
    fn the_probe_isolation_scenario() {
        let tool = Path::new(\"tool\");
        let outcome = run_semver_probe(&tool, VERSION_PROBE_TIMEOUT, &[], &Instant::now);
        assert!(matches!(outcome, Probe::Output(_)));
    }

    #[test]
    fn an_injected_clock_and_a_local_budget_are_not_findings() {
        let timeout = Duration::from_secs(8);
        let start = Instant::now();
        let clock = move || start;
        let tool = Path::new(\"tool\");
        let outcome = run_semver_probe(&tool, timeout, &[], &clock);
        assert!(matches!(outcome, Probe::TimedOut));
    }
}
";

#[test]
fn a_deadline_argument_to_a_budget_named_parameter_fails() {
    let text = format!("{PRODUCTION}\n{PROBE}");
    let scan = scan_one(DEMO, &text);
    let call = line_of(
        &text,
        "let outcome = run_semver_probe(&tool, VERSION_PROBE_TIMEOUT, &[], &Instant::now);",
    );
    assert!(call > 0, "the fixture needle vanished");
    assert_eq!(
        lines(&scan),
        [(call, Kind::DeadlineArgument)],
        "the capabilities.rs:1576 shape must be flagged, the injected-clock call must not: {scan:?}"
    );
}

#[test]
fn the_fixed_probe_call_takes_the_escape_or_the_sanctioned_bound() {
    let escaped = format!(
        "{PRODUCTION}\n{}",
        PROBE.replace(
            "        let outcome = run_semver_probe(&tool, VERSION_PROBE_TIMEOUT, &[], &Instant::now);",
            "        // timing-allowed: #964 pre-existing probe call site (b26d8edf1); the fixture probe answers at once\n        \
             let outcome = run_semver_probe(&tool, VERSION_PROBE_TIMEOUT, &[], &Instant::now);"
        )
    );
    assert!(scan_one(DEMO, &escaped).counted.is_empty());
    let bounded = format!(
        "{PRODUCTION}\n{}",
        PROBE.replace(
            "run_semver_probe(&tool, VERSION_PROBE_TIMEOUT, &[], &Instant::now)",
            "run_semver_probe(&tool, HANG_GUARD, &[], &Instant::now)"
        )
    );
    assert!(scan_one(DEMO, &bounded).counted.is_empty());
}

#[test]
fn a_production_caller_and_an_unmarked_carrier_are_not_findings() {
    let text = fixture(&in_test("    validate_with_clock(&config, &Instant::now);"));
    let scan = scan_one(DEMO, &text);
    assert!(scan.counted.is_empty(), "{scan:?}");
    // The production caller's own carrier call is not scanned: production
    // code is never a finding.
    let caller_line = line_of(
        &text,
        "validate_definition_launch(&config.definition, config.spawn, &config.env)",
    );
    assert!(caller_line > 0, "the production caller vanished");
    assert!(
        scan.counted.iter().all(|o| o.line != caller_line),
        "the production caller's line {caller_line} must not be counted: {scan:?}"
    );
}

#[test]
fn a_harvested_constant_in_a_timer_argument_fails() {
    let line = statement_line();
    let timeout = fixture(&in_test(
        "    tokio::time::timeout(VERSION_PROBE_TIMEOUT, fut).await;",
    ));
    assert_eq!(
        lines(&scan_one(DEMO, &timeout)),
        [(line, Kind::TimeoutArgument)]
    );
    let sleep = fixture(&in_test(
        "    tokio::time::sleep(READ_TIMEOUT.min(deadline - now)).await;",
    ));
    assert_eq!(
        lines(&scan_one(DEMO, &sleep)),
        [(line, Kind::SleepArgument)]
    );
    let thread = fixture(&in_test("    std::thread::sleep(READ_TIMEOUT);"));
    assert_eq!(
        lines(&scan_one(DEMO, &thread)),
        [(line, Kind::SleepArgument)]
    );
}

#[test]
fn the_claude_package_shape_is_exempt_only_by_a_marker_on_or_above_the_line() {
    let allowed = fixture(&in_test(
        "    // timing-allowed: #495 record-only window for a Stop that may never come\n    \
         tokio::time::timeout(VERSION_PROBE_TIMEOUT, fut).await;",
    ));
    assert!(scan_one(DEMO, &allowed).counted.is_empty());
    // The #2603 lesson: a marker inside a `///` doc comment exempts nothing.
    let doc_comment = fixture(&in_test(
        "    /// timing-allowed: #495 record-only window for a Stop that may never come\n    \
         tokio::time::timeout(VERSION_PROBE_TIMEOUT, fut).await;",
    ));
    assert_eq!(
        lines(&scan_one(DEMO, &doc_comment)),
        [(statement_line() + 1, Kind::TimeoutArgument)]
    );
}

#[test]
fn a_budget_binding_that_receives_the_production_constant_fails_and_a_read_does_not() {
    let line = statement_line();
    let field = fixture(&in_test(
        "    let config = Config { stop_grace: VERSION_PROBE_TIMEOUT, ..Default::default() };\n    \
         let _armed = Instant::now();",
    ));
    assert_eq!(lines(&scan_one(DEMO, &field)), [(line, Kind::BudgetField)]);
    let aliased = fixture(&in_test(
        "    const WAIT: Duration = VERSION_PROBE_TIMEOUT;\n    let _armed = Instant::now();",
    ));
    assert_eq!(
        lines(&scan_one(DEMO, &aliased)),
        [(line, Kind::BudgetField)]
    );
    let read = fixture(&in_test(
        "    assert_eq!(config.stop_grace, VERSION_PROBE_TIMEOUT);",
    ));
    assert!(scan_one(DEMO, &read).counted.is_empty());
}

#[test]
fn thread_sleep_of_a_marked_deadline_stays_counted_on_a_paused_clock() {
    let line = statement_line();
    let text = fixture(&in_paused_test("    std::thread::sleep(READ_TIMEOUT);"));
    assert_eq!(lines(&scan_one(DEMO, &text)), [(line, Kind::SleepArgument)]);
    let tokio = fixture(&in_paused_test(
        "    tokio::time::sleep(READ_TIMEOUT).await;",
    ));
    assert!(scan_one(DEMO, &tokio).counted.is_empty());
}

#[test]
fn a_malformed_production_deadline_marker_fails() {
    let text = "// production-deadline the default budget\n\
                const LOOSE: Duration = Duration::from_secs(1);\n\
                \n\
                #[test]\n\
                fn f() {\n\
                    assert_eq!(LOOSE, LOOSE);\n\
                }\n";
    let scan = scan_one(DEMO, text);
    assert!(scan.counted.is_empty(), "{scan:?}");
    let failures = evaluate(&scan, &BTreeMap::new());
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(failures[0].contains("malformed production-deadline marker"));
    assert!(failures[0].contains("crates/demo/src/lib.rs:1"));
}

#[test]
fn a_valid_marker_that_names_no_item_fails() {
    // A doc comment between the marker and the item: blanked in the skeleton,
    // so the marker registers nothing and must be reported.
    let doc_comment = "// production-deadline: #499 the probe deadline\n\
                       /// A doc comment in between.\n\
                       const PROBE: Duration = Duration::from_secs(2);\n\
                       \n\
                       #[test]\n\
                       fn f() {\n\
                           assert_eq!(PROBE, PROBE);\n\
                       }\n";
    let scan = scan_one(DEMO, doc_comment);
    assert!(scan.counted.is_empty(), "{scan:?}");
    assert_eq!(
        scan.unregistered,
        [UnregisteredMarker {
            path: DEMO.to_owned(),
            line: 1,
        }]
    );
    let failures = evaluate(&scan, &BTreeMap::new());
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(
        failures[0].contains("names no item") && failures[0].contains("crates/demo/src/lib.rs:1"),
        "{}",
        failures[0]
    );
    // An attribute between the marker and the item registers nothing either.
    let attribute = "// production-deadline: #499 the probe deadline\n\
                     #[must_use]\n\
                     fn probe() -> Duration {\n\
                         Duration::from_secs(2)\n\
                     }\n\
                     \n\
                     #[test]\n\
                     fn f() {\n\
                         assert_eq!(probe(), probe());\n\
                     }\n";
    let scan = scan_one(DEMO, attribute);
    assert!(scan.counted.is_empty(), "{scan:?}");
    assert_eq!(scan.unregistered.len(), 1, "{scan:?}");
    assert_eq!(scan.unregistered[0].line, 1);
}

#[test]
fn a_marked_alias_without_a_budget_name_is_registered() {
    // The file arms a clock (the timer call), so the budget field counts.
    let text = "// production-deadline: #2139 the stop grace the session default applies\n\
                const SESSION_DEFAULT: Duration = pohunek_service_config::DEFAULT_STOP_GRACE;\n\
                \n\
                #[test]\n\
                fn f() {\n\
                    let config = Config { stop_grace: SESSION_DEFAULT };\n\
                    tokio::time::timeout(Duration::from_millis(50), fut).await;\n\
                }\n";
    assert_eq!(lines(&scan_one(DEMO, text)), [(6, Kind::BudgetField)]);
}

#[test]
fn a_marked_test_defined_constant_enters_the_registry_and_an_unmarked_one_does_not() {
    let unmarked = "#[test]\n\
                    fn f() {\n\
                        const TEST_WINDOW: Duration = Duration::from_secs(30);\n\
                        tokio::time::timeout(TEST_WINDOW, fut).await;\n\
                    }\n";
    // A test's own budget stays outside the registry until it opts in: the
    // harvest cannot tell a deliberate budget from an unnamed hazard.
    assert!(scan_one(DEMO, unmarked).counted.is_empty());
    let (_, registry) =
        scan_with_registry(&BTreeMap::from([(DEMO.to_owned(), unmarked.to_owned())]));
    assert!(!registry.registers("TEST_WINDOW", Registration::Constant));

    // The marker is the opt-in: the timer use becomes a counted finding.
    let marked = "#[test]\n\
                  fn f() {\n\
                      // production-deadline: #495 the record-only window this scenario arms\n\
                      const TEST_WINDOW: Duration = Duration::from_secs(30);\n\
                      tokio::time::timeout(TEST_WINDOW, fut).await;\n\
                  }\n";
    assert_eq!(lines(&scan_one(DEMO, marked)), [(5, Kind::TimeoutArgument)]);
}

#[test]
fn a_marker_on_a_test_defined_fn_never_registers_a_carrier() {
    let text = "#[test]\n\
                fn f() {\n\
                    // production-deadline: #2169 a test-local helper is never a carrier\n\
                    fn start_with() {}\n\
                    start_with();\n\
                }\n";
    let (scan, registry) =
        scan_with_registry(&BTreeMap::from([(DEMO.to_owned(), text.to_owned())]));
    assert!(
        !registry.registers("start_with", Registration::Carrier),
        "{scan:?}"
    );
    assert!(scan.counted.is_empty(), "{scan:?}");
}

/// The real named-constant timer shape the module doc cites: the record-only
/// window of the P2.3 scenario in `crates/cli/tests/claude_package.rs`, armed
/// in a `tokio::time::timeout` first argument. The assertions read the real
/// file, not a fixture, so the ratchet provably flags the shape the docs name.
#[test]
fn the_real_claude_package_record_window_is_registered_and_flagged() {
    let path = "crates/cli/tests/claude_package.rs";
    let text = fs::read_to_string(pohunek_test_support::workspace_root().join(path))
        .unwrap_or_else(|e| panic!("read {path}: {e}"));
    let (_, registry) = scan_with_registry(&BTreeMap::from([(path.to_owned(), text.clone())]));
    assert!(
        registry.registers("RECORD_WINDOW", Registration::Constant),
        "the real record-only window is not in the registry"
    );
    // As committed, the sanctioned `timing-allowed` escape absorbs the flag.
    let committed = scan_one(path, &text);
    assert!(committed.counted.is_empty(), "{committed:?}");
    // Without the escape the flag is real: exactly one counted occurrence,
    // on the `RECORD_WINDOW,` timer-argument line.
    let without_escape: String = text
        .lines()
        .filter(|line| !line.contains(&format!("// {ALLOWED_MARKER}:")))
        .collect::<Vec<_>>()
        .join("\n");
    let line = without_escape
        .lines()
        .enumerate()
        .find(|(_, line)| line.trim() == "RECORD_WINDOW,")
        .map_or(0, |(index, _)| index + 1);
    assert!(line > 0, "the real RECORD_WINDOW timer argument vanished");
    let scan = scan_one(path, &without_escape);
    assert_eq!(
        lines(&scan),
        [(line, Kind::TimeoutArgument)],
        "the real timeout(RECORD_WINDOW, ..) shape is not flagged"
    );
    let failures = evaluate(&scan, &BTreeMap::new());
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(
        failures[0].contains("timeout() argument"),
        "{}",
        failures[0]
    );
}

#[test]
fn occurrences_above_the_baseline_fail_and_lowered_counts_must_lower_it() {
    let text = fixture(&in_test(
        "    validate_definition_launch(&definition, spawn, &env);",
    ));
    let scan = scan_one(DEMO, &text);
    let raised = evaluate(&scan, &BTreeMap::from([(DEMO.to_owned(), 0)]));
    assert_eq!(raised.len(), 1);
    let lowered = evaluate(&scan, &BTreeMap::from([(DEMO.to_owned(), 2)]));
    assert!(
        lowered[0].contains("lower the baseline to 1"),
        "{}",
        lowered[0]
    );
    assert!(
        lowered[0].contains("regenerate_production_deadline_baseline"),
        "{}",
        lowered[0]
    );
}
