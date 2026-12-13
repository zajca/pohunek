---
kind: fixed
---
`session.detach` and the redeem of a minted attach stream are now rights-checked against the stream's session, like `session.attach`: a caller inside another session's tree without a right over the stream's session cannot detach or redeem it. A denied detach returns the same `detached: false` shape as an unknown stream and leaves the stream live; a denied redeem returns typed `session_right_denied` without consuming the token, and both are audited. Minted stream ids are now opaque `a-` ids with 32 hex digits from the operating-system entropy source instead of a sequence, and an expired token answers the typed token error rather than a rights refusal. The protocol version stays 5. ([#2809](https://github.com/zajca/pohunek/issues/2809))
