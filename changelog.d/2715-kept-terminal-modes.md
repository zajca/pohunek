---
kind: fixed
---
An attach onto a terminal the previous stream kept now resets the terminal modes before the snapshot repaint even when it presents no resume point (a terminal resized below the menu minimum between two streams), and again before every later repaint of the same stream. The repaint writes keypad, cursor-key and bracketed-paste modes absolutely but never switches mouse tracking, mouse encoding, the alternate screen, focus reporting or synchronized output off, so those stayed on after the reconnect when the old stream had set them and the session had since turned them off; a raw stream answered to such an attach resets them before its first byte as well. ([#2715](https://github.com/zajca/pohunek/issues/2715))
