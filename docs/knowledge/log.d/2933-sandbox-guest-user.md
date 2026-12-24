## Unreleased (2026-12-23, the owner inside a sandbox, #2933)

The program of a sandboxed session runs as the owner: their account name,
numbers and home path, with `sudo` without a password. The launch plan carries
the account; the guest writes it in place of any the image has with the same
name or number. An export writes its objects apart from the repository.
