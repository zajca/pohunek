---
kind: fixed
---
On macOS, launchd worker retirement now records captured process-group members (PID and start identity) durably before `bootout` so a retirement interrupted before teardown finishes is completed by the next `retire`, without signalling reused PIDs and failing closed on corrupt or unsafe state. ([#2924](https://github.com/zajca/pohunek/issues/2924))
