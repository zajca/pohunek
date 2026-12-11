---
kind: changed
---
The owner-private host-state primitives and record codecs move from `crates/daemon/src/host_state/` into a new internal workspace crate `pohunek-host-state` (`crates/host-state/`); the daemon re-exports it at the historical `pohunek_daemon::host_state` path, so no call site, persisted format version, fixture, or on-disk record changes. ([#2759](https://github.com/zajca/pohunek/issues/2759))
