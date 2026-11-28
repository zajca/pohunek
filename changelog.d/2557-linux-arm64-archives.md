---
kind: added
---
The release publishes Linux Arm64 archives: `pohunek-cli-<v>-aarch64-unknown-linux-gnu.tar.gz` and `pohunek-daemon-<v>-aarch64-unknown-linux-gnu.tar.gz` and their musl counterparts, built natively on the Arm64 Ubuntu 24.04 image with the same deterministic packaging, manifest, signing state and per-target attestation as the other archives. The compatibility matrix and every official runtime package now declare the two Arm64 Linux targets, and the release evidence runs the compatibility rows and the network-isolated archive smoke on them. CI runs the worker and platform contract tests (and the `install-daemon.sh` daemon packaging suite) on an Arm64 Linux runner. The Linux plugin kit bundle stays x86_64-only. ([#2557](https://github.com/zajca/pohunek/issues/2557))
