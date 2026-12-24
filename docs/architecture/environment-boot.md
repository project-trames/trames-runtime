# Distribution import and optional systemd boot

The iPad interpreter and Mac HVF products share the same Linux process kernel.
`trames-distro` now owns the cold rootfs archive/directory importer, Debian package
profiles and systemd container preparation. Mac retains its CLI registry and stop
monitor integration; iPad retains its Files picker, environment catalog and app
lifecycle. No extra execution, resource-service or coordinator thread is added.

Pinned Alpine and Debian archives retain SHA-256 verification. Custom imports
snapshot archive/directory bytes, optionally verify a digest, validate paths and
links, and stream regular files into an unpublished VFS store. Nothing is
extracted into the host filesystem. Selected entrypoints must be executable Linux
ARM64 ELF files or scripts. Shell mode requires `/bin/sh`; systemd mode requires
original systemd, D-Bus and `setsid`. New imported environments renew an existing
machine identity once; ordinary restarts preserve it.

Systemd receives per-boot tmpfs/devpts, a guest console and the existing container
notify interface. Module loading and Linux seat management retain the established
container policy. Original service units keep their namespace, capability and
syscall protections. iPad's multi-terminal console launcher opens a per-boot FIFO
from the getty service, because PID 1 closes inherited numeric descriptors. This
uses the existing PTY masters and guest `setsid` shells; data is not proxied through
a new service thread. The app pauses the Linux scheduler in the background.

Masked `epoll_pwait` continuations retain their signal-mask authority on the
kernel owner. An asleep owner does not stop unrelated worker contexts: the
existing control boundary peeks at events, unmasked signals and the timeout
before joining. This observation preserves edge/one-shot watches and their
delivery cursor. The normal owner call still consumes events and restores the
temporary mask. No new polling loop, worker or syscall-filter exception is used.

`RLIMIT_NOFILE` is process-owned and inherited across fork/exec, shared by threads
independently of CLONE_FILES. The existing capability rules govern hard-limit
increases. `/proc/PID/limits` reports the values. Descriptor membership retains its
free-interval allocator; new allocations/duplication apply the caller's live soft
limit, including the worker FD fast path. Reducing a limit does not close existing
higher descriptors. Only allocation reads the relaxed atomic limit; ordinary
read/write, memory access and native calls gain no synchronization or check.

Bundled iPad Mesa/Xwayland/ICD binaries currently target musl. The frontend must
not inject those libraries into a glibc image. Debian/custom images retain their
own loaders and graphical libraries; the shared Wayland server remains available.

## Desktop Guest resources

Mac HVF and Windows WHPX use the same launch protocol. Hosted remains the
default. Build the desktop monitor and its product image from the same Runtime
revision. A single image serves multiple launch sizes. For example, an image
built with `arm_session.py OUT --product --cpus 8 --memory-mib 16384`
(add `--amd64` for Windows) can start both of these sessions.

```sh
trames env run work --kernel guest --offline --cpus 1 --memory-mib 769 -- /bin/true
trames env start work --kernel guest --host --shares --cpus 3 --memory-mib 3072 \
  --publish tcp,127.0.0.1:18080,8080 --publish udp,127.0.0.1:15353,5353
trames env stop work
```

Use `env start` for systemd. Repeat the desired options on `env restart`.
The foreground command requires a shell environment. Supply `--memory-mib`
when the environment has automatic memory and no concrete memory limit.

* `--offline` leaves Linux loopback available. `--outbound` adds the existing
  packet gateway and DNS. Both exclude host service aliases and publication.
* `--host` adds access to host loopback services through `host.trames`
  (192.0.2.2 and 2001:db8::2). This authorizes connections to host services
  even when no ports are published. Guest 127.0.0.1 and ::1 stay local.
  Both online modes require `network.mode = "host"`. Host services also
  require the instance's ports request and the owner's matching ports grant.
* Each `--publish` following `--host` binds a literal host socket address
  to a port on the Guest Ethernet interface. For IPv6 use brackets around
  the address. Use host loopback for local clients. A wildcard host bind can
  expose the service to other machines. The service inside Linux must listen
  on its Ethernet address or a wildcard. Guest loopback-only services remain
  private. These launch mappings are separate from saved bridge publications.
  A bind failure drops the entire gateway, including earlier binds.
* `--shares` resolves configured mount targets through the existing
  [host grants](environment-configuration.md#independent-host-grants).
  Both the request and the UUID-bound owner grant must enable mounts. Use
  canonical host directories and non-root targets. A read-only setting on
  either side wins. The monitor owns the handles. Only a mount index, target,
  access mode, and individual native FUSE requests and replies reach Linux.
  Reparse points, symlink traversal, multiply linked regular files and
  special files are outside the portable directory export contract.

The launcher selects the smallest sufficient template by its board header.
The linked CPU banks and supervisor aperture are capacities. The monitor
validates the requested prefix before committing RAM or starting vCPUs.
Only active vCPUs receive queues and device windows. The launch grant also
bounds second-stage RAM, including any prebuilt expansion aperture. An old
image requires its original exact size and cannot accept new device records.
Larger requests need a larger template and a sufficient environment grant.
No request silently changes deployment or increases the instance limit.

For a disposable Alpine with two configured directories at `/qa-rw` and
`/qa-ro`, run `python3 tests/abi/guest/session_product_grants.py CLI NAME RW_DIR RO_DIR`.
The read-only setting should come from the owner grant. The test uses local
ephemeral listeners and checks visibility, rollback and release across boots.

For a disposable Alpine with Docker, Python 3 and the ports grant, run
`python3 tests/abi/guest/session_product_apps.py CLI NAME --docker-published`
(add `--amd64` on Windows). This reuses the Docker release workload and
its deadlines. Docker binds port 18080 inside Linux. The desktop gateway
binds an ephemeral port on host loopback. A host-network container contacts
the desktop test server, which requests a token from the bridge container
through the published port. Use `--docker` to test only the in-Guest path.
