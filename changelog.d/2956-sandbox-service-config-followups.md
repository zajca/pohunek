---
kind: fixed
---
Upgrading a schema-7 `service.toml` that contains `[sandbox]` is now refused instead of silently dropping the section, matching schemas 2–6. Unknown keys inside `[sandbox]` are now escaped and length-bounded in error messages, valid `[sandbox]` sections compare equal regardless of key order or raw TOML formatting, and `pohunek sandbox take` documentation now notes that a branch standing at the exact snapshot of an earlier `--uncommitted` take is replaced without a flag. ([#2956](https://github.com/zajca/pohunek/issues/2956))
