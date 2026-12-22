## Unreleased (2026-12-22, Firecracker provider and launch gate, #2929)

`pohunek-sandbox` has a Firecracker provider for Linux x86_64 and a binary with
the supervisor role `run`. Setup checks the SHA-256 of every host file and that
KVM applies the CPU template of the processor vendor; a launch compares each
file's stamp. The supervisor lets the guest go on only after its report shows
neither SVM nor VMX. Nothing starts a sandboxed session yet. The Intel template
has run on an Intel processor in CI, where the guest reported neither bit.

A file the launch opened and checked reaches the jail bound by its descriptor
(bubblewrap with `--ro-bind-fd`), and otherwise bound by its path under
directories only the owner can write, with the jail held until the file seen
inside has the same device and inode. The provider's readiness names which of
the two it uses. Ubuntu 24.04 uses the descriptor since its security update of
bubblewrap 0.9.0.

The supervisor records the processor bits the guest reported in the instance's
`gate.json`.

Where bubblewrap cannot create a user namespace the provider reports the reason
and a remedy; with `kernel.apparmor_restrict_unprivileged_userns=1` the remedy
is an AppArmor profile that allows `userns` for `/usr/bin/bwrap`. The remedy
has not run on an Ubuntu host.
