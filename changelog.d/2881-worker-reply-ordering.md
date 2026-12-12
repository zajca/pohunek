---
kind: fixed
---
Terminal replies from the worker, such as the answer to a cursor-position query, no longer land between the fragments of a single-plan input: the worker writes such a reply only before or after a whole input plan, never between its fragments, so a foreground program gated on the typed text reads the Enter where it belongs instead of the first byte of the reply. Inputs whose body and Enter are written as two separate plans with the submit delay between them (runtimes with a configured submit delay) keep today's behaviour: a reply can still land in that gap. ([#2881](https://github.com/zajca/pohunek/issues/2881))
