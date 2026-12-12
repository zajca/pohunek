## Unreleased (2026-12-12, worker query replies serialized against whole input plans, #2881)

- Worker-originated terminal replies (answers to cursor-position and similar
  queries) are written through the plan lock like a one-fragment control plan,
  so a reply lands before a whole input plan or after it, never between its
  fragments. A program gated on the typed body of a single-plan input
  therefore reads the submit Enter where it belongs instead of the first byte
  of the reply. Inputs for runtimes with a configured submit delay are written
  by the daemon as two separate one-fragment plans (body, delay, Enter) so the
  agent activity can be re-checked before Enter; a reply can still land in
  that gap, and that behaviour is unchanged.
- The attach-query scenario fixture is a single Python process that owns the
  terminal, discards until the gate byte and then until CR, reads exactly six
  reply bytes, and stays alive holding the terminal. The raw-stream marker
  reader now preserves bytes coalesced after a marker for the next read.
