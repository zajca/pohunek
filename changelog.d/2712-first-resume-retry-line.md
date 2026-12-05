---
kind: fixed
---
A framed attach that reconnects after a lost stream decides whether to print the `[pohunek] attach stream closed; retrying session ...` line from the resume point the lost stream left. The first reconnect, which resumes from the offset the stream applied, no longer prints it, and a later reconnect after a stream that left no resume point (a gap, a new worker identity, a cut repaint, or a terminal too short for the menu) prints it once. ([#2712](https://github.com/zajca/pohunek/issues/2712))
