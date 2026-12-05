## Unreleased (2026-12-05, first resumed reconnect retry line, #2712)

- The attach loop decides whether a reconnect resumes from the resume memory
  the stream left, not from the empty memory the first stream started with, and
  drops the memory first on a terminal too short for the menu. The first
  reconnect of a framed attach therefore prints no stderr retry line when the
  next attach presents a resume point. A later reconnect after a stream that
  left no resume point (a gap, a new runtime identity or a cut repaint) starts
  from a snapshot and prints the line once; it is pinned by
  `a_later_reconnect_after_a_gap_prints_the_retry_line_once`.
