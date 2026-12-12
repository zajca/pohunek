---
kind: fixed
---
Terminal replies from the worker, such as the answer to a cursor-position query, no longer land between a typed line and its Enter: the worker writes such a reply only before or after a whole input, never in the middle, so a foreground program gated on the typed text reads the Enter where it belongs instead of the first byte of the reply. ([#2881](https://github.com/zajca/pohunek/issues/2881))
