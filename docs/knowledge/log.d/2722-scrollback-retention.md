## Unreleased (2026-12-05, libghostty scrollback retention, #2722)

- The libghostty-backed terminal retains 1 MiB of scrollback
  (`SCROLLBACK_MAX_BYTES`) instead of the 8 MiB inherited from the spike. No
  product surface reads history: `visible_text`, the attach and gap repaint,
  `session.screen` and `session.read` cover the active rows, and
  `session.search` scans the raw output ring. The one reader is the library's
  resize, which pushes rows into history on a row shrink and restores them on
  the grow back (probed: 4 rows shrunk to 2 and grown to 4 show `row-3`,
  `row-4` with no history and all four with it). Pages are about 400 KB and
  the limit rounds up to whole pages, so 1 MiB (about 1,050 rows of 80
  columns) is the smallest effective non-zero value. Measured on a 64 MiB
  flood into a 24x80 terminal: 11,938 rows and 8.2 MiB resident at 8 MiB,
  1,051 rows and 1.0 MiB at 1 MiB (512 KiB gives the same), 0 rows and 0.1 MiB
  at 0. The limit grows only with a product history reader or a window taller
  than the retained rows.
