---
kind: added
---
The daemon watches host memory pressure on Linux and raises one `system` notification when the host enters a warning or critical level, naming the signals crossed and the top sessions by id and agent kind. The optional `[memory_bounds]` and `[memory_watch]` tables in `service.toml` cap worker and session memory through systemd and tune the watcher, and `pohunek doctor` reports both. ([#425](https://github.com/zajca/pohunek/issues/425))
