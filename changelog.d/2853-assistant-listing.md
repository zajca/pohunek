---
kind: changed
---

- The assistant launch note is now answered by the serving daemon: `assistant.materialize` carries an additive `listed` field with the version the daemon's verified stored plugin index lists for its own core and platform, or the reason none could be listed (`no_stored_index`, `expired`, `unverified`, `not_listed_for_core`, `not_listed_for_platform`). The CLI no longer reads a local stored index copy for the launch note, so a remote launch is answered about the remote host, and a bundle built for a newer core minor than the daemon's carries a note naming both cores (`predicate=assistant-listing`).
