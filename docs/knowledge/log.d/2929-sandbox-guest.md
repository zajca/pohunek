## Unreleased (2026-12-22, sandbox guest helper and session, #2929)

`pohunek-sandbox-guest` is the guest's `/init`, linked statically for
`x86_64-unknown-linux-musl` and packed into the initial ramdisk. It passes the
launch gate before it mounts a disk, puts an overlay on the session disk over
the read-only root image and runs the program on a terminal of its own. The
supervisor puts its terminal into raw mode, carries input, output and resizes,
turns `SIGTERM`, `SIGINT` and `SIGHUP` into a stop with a grace period, and
exits with the program's status.

After the gate the supervisor reads bounded control messages and terminal bytes
of the guest itself. Release builds do not ship the helper or the initial
ramdisk yet.
