---
kind: security
---
Ed25519 signing and verification of runtime catalogs, plugin indexes and
approval keys use `ed25519-dalek` 3.0 with `curve25519-dalek` 5.1.0, which fixes
the AVX-512 scalar multiplication bug of RUSTSEC-2026-0620. Key, key id and
signature formats are unchanged: catalogs, indexes and anchors signed by earlier
releases verify as before, and the same key signs the same bytes.
([#2618](https://github.com/zajca/pohunek/issues/2618))
