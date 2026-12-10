---
kind: added
---
Each `clients` entry of `attach_ownership` in a `session.inspect` response carries the `stream_id` its `session.attach` returned, so an attached client finds its own entry and reads `owner` without a `session.resize` probe. The `owner` entry never carries it, because it can name an unredeemed `take` token. The protocol version stays 5. ([#2792](https://github.com/zajca/pohunek/issues/2792))
