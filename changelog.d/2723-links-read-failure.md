---
kind: fixed
---
A failed libghostty read while `session.screen` collects links is reported as a typed error (`session_terminal_unavailable`, until the next resize or screen-buffer switch rebuilds the hyperlink record) instead of panicking the worker's terminal seam, and the screen never answers with a link list that silently lacks links. ([#2723](https://github.com/zajca/pohunek/issues/2723))
