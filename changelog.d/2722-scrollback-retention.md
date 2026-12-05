---
kind: changed
---
The libghostty-backed session worker retains 1 MiB of terminal scrollback per session instead of 8 MiB. The only reader of that history is the library's own resize (shrinking the row count and growing it back restores the rows), and 1 MiB (about 1,050 rows of 80 columns) is the smallest effective limit that covers it; `session.screen`, `session.read`, the attach repaint and `session.search` never read history. A 64 MiB flood into a 24x80 terminal measured 1.0 MiB resident against 8.2 MiB before. ([#2722](https://github.com/zajca/pohunek/issues/2722))
