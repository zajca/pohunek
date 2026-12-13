---
kind: fixed
breaking: false
---
A session worker whose launch-claim retry was slow no longer stops accepting new connections while the retry runs. The retry still holds the session state lock for its whole run, so a request that needs the state waits for it to finish, but a new connection is accepted immediately and its handler starts right away.
