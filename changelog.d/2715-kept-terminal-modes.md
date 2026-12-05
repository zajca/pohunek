---
kind: fixed
---
An attach onto a terminal the previous stream kept now resets the terminal modes before the snapshot repaint even when it presents no resume point (a terminal resized below the menu minimum between two streams). The repaint only switches modes on, so mouse tracking, bracketed paste or application cursor keys that the old stream set and the session had since turned off used to stay on after the reconnect; a raw stream answered to such an attach resets them before its first byte as well. ([#2715](https://github.com/zajca/pohunek/issues/2715))
