---
kind: changed
breaking: true
---
When a repository's `.pohunek/` scripts are new or have changed, `session new` shows them and asks once whether to run them. Scripts you already use keep running. A start without a terminal leaves unanswered scripts off and says so; `pohunek project hooks <project>` answers for it. Scripts in a folder without a git repository, or larger than 64 KiB, no longer run. `--no-repo-hooks` also covers submodules; the `session diff` of such a session shows a submodule in the short form, names moved submodule commits, and no longer marks uncommitted work inside a submodule with `-dirty`.
