## Unreleased (2026-12-29, durable launchd retirement records, #2924)

The macOS launchd worker backend now persists captured process-group members
(PID and same-boot start identity) and `ExitTimeOut` atomically in
`<definitions>/.<label>.retirement` (`0o600`) before running `bootout`
(`crates/platform/src/supervisor/launchd/retirement.rs`). If retirement is
interrupted after `bootout` or fails before group teardown finishes, the next
`retire` of the same job loads that record, merges any live matching members,
ends surviving members while verifying start identity immediately before every
signal so a reused PID is never signalled, and removes the record only once
every member is confirmed gone. A corrupt, partial, mismatched, oversized, or
unsafe record fails closed before `bootout` or any signal. While a valid
`.<label>.retirement` exists for an absent label, `inspect` and
`discover`/`discover_strict` report the worker as `ServiceState::Stopping`
(using any usable stored definition) and `start` refuses registration;
`discovery::classify` puts invalid retirement records in `rejected`, and
`inspect`/`start`/`retire` fail closed on them.
