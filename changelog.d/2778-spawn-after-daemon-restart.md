---
kind: fixed
---
A session that survived a daemon restart can start sessions again. The spawn guard compared the daemon instance id a request carried with the id of the answering process, and that id is minted per process (`d-<pid>-<nanos>-<seq>`), while a surviving session keeps the id of the daemon that started it - so after any restart every `session.new` from a session started before it was refused with `session_right_denied reason=origin_mismatch`. The guard now checks the claimed instance against the instance recorded for that session and still refuses a claim on another session. The daemon also stops logging the unfilled `session runtime is {runtime.state}: {reason}` text and no longer reports a plain file inside a session temporary-directory root as a failed directory deletion.
