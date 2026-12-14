---
kind: fixed
---
An attach stream that dropped output to a `Gap` and then receives a snapshot repaint resets the terminal modes in front of that repaint, also when the previous attach did not keep the terminal: mouse tracking, focus reporting and the alternate screen that the dropped output turned off no longer stay on. With the attach menu open, the reset is replayed with the repaint at the close instead of landing on the terminal under the dialog. ([#2728](https://github.com/zajca/pohunek/issues/2728))
