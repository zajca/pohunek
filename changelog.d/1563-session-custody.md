---
kind: changed
---
The metadata store is schema 25: a session record can say which host owns the
session, and the store keeps a record of each move. The daemon migrates an older
store at start and keeps a copy of it; an older daemon refuses a store written by
this one, so a downgrade is not supported.
([#1563](https://github.com/zajca/pohunek/issues/1563))
