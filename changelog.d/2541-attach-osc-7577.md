---
kind: added
---
`pohunek attach` reports itself to the terminal through OSC 7577 (Program Resume Protocol): when the terminal set `OSC7577_TOKEN` in the attach's environment, the client sends one report naming its own absolute path, `attach` and the session target as the resume command right after the stream is up, and `clear=1` when the user detaches on purpose. Without the token the attach sends nothing, and the token never leaves the environment. The report is a hint a terminal may ignore; pohunek's own resume binding stays the source of truth for sessions. ([#2541](https://github.com/zajca/pohunek/issues/2541))
