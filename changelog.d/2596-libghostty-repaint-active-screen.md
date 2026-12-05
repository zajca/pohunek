---
kind: fixed
---
The libghostty screen model repaints only the active screen rows on attach and gap, instead of replaying the whole retained scrollback under the worker's output lock: a 5000-line flood that repainted 405,103 bytes now repaints 1,966. ([#2596](https://github.com/zajca/pohunek/issues/2596))
