---
kind: fixed
---
Terminal replies from the worker, such as the answer to a cursor-position query, no longer land between the fragments of a single-plan input that follow each other without a delay, so a foreground program gated on the typed text reads the Enter where it belongs instead of the first byte of the reply. A reply can still land during a fragment's configured delay and between the two writes of a delayed-submit input (runtimes with a configured submit delay). ([#2881](https://github.com/zajca/pohunek/issues/2881))
