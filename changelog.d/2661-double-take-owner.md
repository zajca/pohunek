---
kind: fixed
---
Two `take` tokens minted before either redeems no longer leave the session
owned by a stream that never connected (#2661). Previously the second take
overwrote the single displaced-owner slot, so when both tokens expired the
daemon restored the first take as a phantom owner: `session.inspect` reported
it `connected: true` even though no client held it, and every later `auto`
attach attached as a viewer. The daemon now keeps the displaced owners as an
ordered chain, so after the stacked takes are released the session returns to
the connected owner that the takes displaced, with its input and geometry
restored; the chain is cleared once that owner's own token redeems, so it
never grows with the session's handover history.
([#2661](https://github.com/zajca/pohunek/issues/2661))
