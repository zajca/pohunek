---
kind: changed
---
The descriptor key set a core accepts is now snapshot-guarded at test time: a daemon test drives every descriptor and detection-manifest `Raw*` type through a recording deserializer and compares the derived key paths, value shapes, enum variants and requiredness (decided by withhold drives inside the recorder) with an append-only snapshot, `crates/daemon/src/agent/host/fixtures/descriptor-keys.txt`. A key, variant or shape change lands only with the feature that owns it, and an optional key made required at the serde level is always red. The guard is test-only and never refuses a published descriptor at load. ([#2829](https://github.com/zajca/pohunek/issues/2829))
