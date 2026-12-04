---
kind: fixed
---
`pohunek setup` and the service upgrade give the hook install of each agent home and the final daemon health check the same 30 s response budget as the rest of setup, instead of the client's 5 s default: on a loaded host a hook install could end with `timed out after 5s waiting for a daemon response` after the service was already installed. ([#2595](https://github.com/zajca/pohunek/issues/2595))
