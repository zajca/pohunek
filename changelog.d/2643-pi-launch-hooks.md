---
kind: added
---
Pi sessions get their launch hook per launch: the Pi package 1.5.0 (handler
`pi-launch-hook-v1`, daemon 0.46.0 or newer) writes a session-private Pi
extension and starts Pi with `-e <extension>`, so a fresh host needs no
`pohunek integration install` and nothing is written into `~/.pi/agent`. Your
own Pi extensions keep loading beside it, and `--no-extensions` does not drop
the injected one. The extension reports the native session id and prompt
acceptance from the Pi root process, including the positional initial prompt
and a `/reload`; the reload shutdown keeps the claim for the replacement
runtime. The worker verifies it with the
`RootInProcess` launch rule, so a descendant cannot claim the session. Pi's
activity still comes from its program-status records and screen rules, and the
extension draws nothing. A repeated identity report that carries the same
detector configuration leaves the detector's held record in place, so the
first idle record is not lost. A handler that does not read the config home
adds no setup gap for a missing or symlinked Pi home, and a `~` value of
`PI_CODING_AGENT_DIR` no longer refuses the launch. Package selection treats
the 1.4.0 version without an integration and the 1.5.0 launch hook as
compatible, so a live 1.4.0 session keeps its pin while 1.5.0 serves new
sessions. `doctor` reports no hook asset drift for this handler.
([#2643](https://github.com/zajca/pohunek/issues/2643))
