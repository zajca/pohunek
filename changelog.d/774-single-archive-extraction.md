---
kind: changed
---
The heavy CI lane extracts the nextest archive once per job instead of once per `scripts/test-partitions` invocation. A later invocation in the same checkout reuses the extraction only after it matches the archive's SHA-256 and the extracted metadata recorded when the extraction succeeded; a different, changed or interrupted extraction is extracted again. ([#774](https://github.com/zajca/pohunek/issues/774))
