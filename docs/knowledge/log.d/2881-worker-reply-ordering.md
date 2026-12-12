## Unreleased (2026-12-12, worker query replies serialized against immediate fragment steps, #2881)

- Worker-originated terminal replies (answers to cursor-position and similar
  queries) take a reply gate that a control plan holds between two fragments
  that follow each other without a delay, so a reply never lands between a
  body fragment and the fragment that follows it immediately. A program gated
  on the typed body of a single-plan input therefore reads the submit Enter
  where it belongs instead of the first byte of the reply. The gate is free
  during a fragment's `delay_after`, where a probe reply must still land
  while the plan pauses. Inputs for runtimes with a configured submit delay
  are written by the daemon as two separate one-fragment plans (body, delay,
  Enter) so the agent activity can be re-checked before Enter; a reply can
  still land in that gap, and that behaviour is unchanged.
- The attach-query scenario fixture is a single Python process that owns the
  terminal, discards until the gate byte and then until CR, reads exactly six
  reply bytes, and stays alive holding the terminal. The raw-stream marker
  reader now preserves bytes coalesced after a marker for the next read.
