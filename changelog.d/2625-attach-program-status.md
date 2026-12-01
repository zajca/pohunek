---
kind: added
---
`pohunek attach` emits the attached session's live agent state to its own
terminal as OSC 7501 program-status records (Rex and other terminals that
implement the protocol render them): `working` → `state=working`, `blocked`
with a reported wait → `state=blocked:kind=permission|question|auth`, the first
idle → `state=idle`, an idle after a turn → `state=done`, a session that exited
or was lost → `state=error`, and a purposeful detach → `state=clear`. Every
record carries `app=pohunek` and the runtime id as a `runtime=` pair, and
provider subagents are reported as child records `id=sub/<subagent-id>`. The
records are client output only — they never enter the attach stream, so the
agent never sees them — and the state comes from the daemon's live detection,
never from the client's screen. Set `attach_program_status=false` in
`attach.conf` to turn the emission off. ([#2625](https://github.com/zajca/pohunek/issues/2625))
