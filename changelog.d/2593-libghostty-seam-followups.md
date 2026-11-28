---
kind: fixed
---
libghostty seam follow-ups: a rejected terminal resize is logged instead of silently dropped, a failing libghostty screen read degrades to an error snapshot (screen clear included, current size reported) instead of panicking under the worker's output lock, and the sys crate no longer exposes its raw `ffi` module outside the crate. The changelog contract fixtures now include a fragment that carries its own issue link, rendered with that link exactly once (#2479). ([#2593](https://github.com/zajca/pohunek/issues/2593), [#2479](https://github.com/zajca/pohunek/issues/2479))
