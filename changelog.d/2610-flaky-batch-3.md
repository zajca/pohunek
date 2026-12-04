---
kind: fixed
---
The resumed-session repository-hooks scenario of the daemon test suite waits for the relaunched fixture agent to record its git environment before it asserts the launches, so it no longer fails on a slow runner that answered the resume before the agent's script had started. No product behavior changes. ([#2610](https://github.com/zajca/pohunek/issues/2610))
