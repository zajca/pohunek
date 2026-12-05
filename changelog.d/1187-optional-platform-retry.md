---
kind: fixed
---
`cargo xtask compat stage-upstream` retries an npm install that exits 0 but skipped an optional platform package. npm treats a failed fetch of an optional dependency as a warning, so a registry stall used to leave the host's native package out and fail the stage later at the `--version` probe or the digest check. After `npm ci` the stage now requires every lockfile entry marked `optional: true` that names a platform and whose `os`, `cpu` and `libc` fields match the host to be installed, and a missing one enters the existing `npm ci` retry loop. When the attempts run out the error names the package and the platform. Packages for other platforms are not required. ([#1187](https://github.com/zajca/pohunek/issues/1187))
