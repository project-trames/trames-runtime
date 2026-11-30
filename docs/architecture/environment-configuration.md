# Environment configuration

An environment is declared by a versioned TOML manifest. The shared
`trames-distro::environment` model is used by both products; native UIs call the
Rust codec instead of implementing another TOML parser.

An explicitly selected host profile is authoritative. Without one, the runtime
reads `/etc/trames/env.toml` from the installed guest filesystem, using product
and image defaults for omitted fields. A registered environment's host identity
and image provenance cannot be replaced by guest declarations. Unknown fields
and unsupported versions are errors. There is no legacy configuration reader or
migration path. Existing stores can receive newly authored host profiles.

```toml
version = 1

[environment]
name = "work"
uuid = "5c9c4027-e8e3-459f-b512-7a3bf15f76f6"
type = "linux" # linux | android

[image]
distribution = "debian" # alpine | debian | custom | android
# source = "/absolute/path/to/rootfs.tar.gz" # directory/archive for initial import

[resources]
cpus = "all" # or a positive integer
memory = "auto" # or, for example, "4GiB"; never preallocates that amount

[network]
mode = "host" # host | bridge | none
# bridge = "development" # required only with mode = "bridge"
# publish = [{ protocol = "tcp", host = "127.0.0.1:8080", guest = 80 }]

[components]
vulkan = true
vaapi = false
thunking = "auto"
audio = false
audio_input = false

[boot]
mode = "shell" # shell | systemd | android

[session]
shell = ["/bin/sh", "-l"]
cwd = "/root"

[display]
windows = true

[[mounts]]
share = "project"
target = "/work"
readonly = false

[interop.clipboard]
enabled = true

[interop.files]
enabled = true
shares = ["project"]

[interop.mounts]
enabled = true
shares = ["project"]
```

Android defaults to its own init and `/system/bin/sh` sessions. Linux shell and
systemd boot share the same kernel. Init preparation remains an explicit product
operation. Memory is backed on demand; `auto` does not reserve a RAM-sized
buffer. Locale remains a property of the guest distribution.

## Independent host grants

A manifest requests capabilities. Host-owned grants are separately bound to the
registered UUID. Effective authority is the intersection of the request, the
host grant, and platform support. For example:

```toml
environment_uuid = "5c9c4027-e8e3-459f-b512-7a3bf15f76f6"

[grant]
clipboard = true
host_ui = false
host_cli = false
host_exec = false
files = true
ports = false
mounts = true

[grant.shares.project]
host = "/Users/example/Projects"
readonly = false
```

Owner-created environments retain the product's existing clipboard default;
other host command capabilities are opt-in. Grants are not guest files and are not included in portable backups. Guest
paths cannot create host authority, including with `mknod`. Static mounts need
an independently granted share; `interop.mounts` additionally controls dynamic
mount commands. Read-only grants remain read-only when the guest requests a
writable mount. Ordinary file I/O uses the existing hostfs resources without
command RPCs or additional per-operation grant checks.

### Planned default-policy revision (2026-11-16)

The owner clarified that the next host/guest CLI should default all supported
interoperability permissions to allowed, with host-only allow/deny operations
and read-only guest permission inspection. New local authorization records and
generated profiles must follow those host defaults; explicit denials and
read-only scopes remain intact. The grant example above illustrates an
explicitly restricted profile, not that proposed default template.

Permitted file copies must work in both directions without requiring a visible
mount or a separate mount-control grant. Host-created shares default to
read/write unless restricted. An omitted share allowlist is proposed to mean
all registered shares; an explicit empty list means none. Current code still
uses an empty Vec and opt-in host permissions, so this requires implementation.
See the [paired host/guest CLI design](guest-cli.md) for the command symmetry,
authority boundary and direct reuse of the existing file data path. This
proposal has not changed live environments or current default code.

## Control devices

| Device | Requested capability | Purpose |
| --- | --- | --- |
| `/dev/trames/info` | Always available when the product attaches controls | Protocol discovery |
| `/dev/trames/clipboard` | `interop.clipboard` | Host text clipboard read/write |
| `/dev/trames/host-control` | `interop.host_ui` or `interop.host_cli` | Host UI actions or delegated Trames CLI |
| `/dev/trames/host-exec` | `interop.host_exec` | Explicit host argv execution |
| `/dev/trames/file-transfer` | `interop.files` | Authorized file/share control |
| `/dev/trames/port-forward` | `interop.ports` | Private-network port publication |
| `/dev/trames/mount-control` | `interop.mounts` | Mount authorized share aliases |

Unsupported or ungranted devices are absent. Open handles also enforce revoked
method authority. A UI/clipboard grant does not grant host CLI or execution.
Control devices use bounded, versioned NDJSON messages and existing resource
readiness. They are not a data plane for Vulkan, VA-API, thunking, or bulk files.
Clipboard control text uses the existing bounded RPC format; Wayland clipboard
transfers retain their streaming pipe path.

The guest `trames` helper provides `info`, `clipboard`, `files`, `host-cli`,
`host-exec`, and `rpc DEVICE METHOD JSON_PARAMS`. Host command output is returned
in streaming JSON frames. Host CLI delegation is limited to read-only settings
and this environment's lifecycle; it cannot modify grants, run debug backends,
or administer other environments. General host administration requires the
separate host-exec grant.

A [proposed paired host/guest CLI](guest-cli.md) specifies grouped commands,
human/JSON output, stream behavior and diagnostics. That proposal is not the
currently deployed helper and does not change these permissions or device paths.

## Network topology and execution

`host` is the default and uses native host sockets. Port binds have the host's
normal loopback/wildcard visibility and collision rules. No port publisher is
inserted in this path.

On Mac, named Trames networks connect independent environment processes using
private Unix datagram links and the existing userspace IP stack. Networks can
reuse the same private addresses and ports independently. The initial private
address plan is `10.0.0.0/24` and `fd00::/64`; registered UUIDs retain their address.
Optional NAT and TCP/UDP publication reuse the existing native gateway. Network
definitions, memberships and endpoint directories belong to Trames, not to a
macOS bridge. No host interface, route, privileged daemon, or service thread is
created.

Cold configuration and control work stays outside normal syscall execution.
Guest I/O retains original resource ownership and readiness. Native API calls
continue through their existing CPU interception ABI. Blocked control requests
return their execution slot; host subprocess pipes and exit events use the
existing embedding wait loop. The embedding retains one host control view
of the original environment namespace and network before execution starts. It
holds no guest task/mm admission across callbacks and keeps no guest open file
descriptions alive; host subprocess output cannot block an unrelated guest mmap.

Platform support is explicit: iPad reads the same manifest and authorization
schema, while arbitrary host execution and Mac network/mount administration are
not exposed. Security-scoped Files operations remain handled by the iPad host
adapter. An unsupported bridge attachment fails at startup rather than silently
using host networking.

## Software CPU performance flags

The environment `[flags]` table keeps `jit_stats = false` and enables
`jit_cooperative`, `jit_regions`, `jit_memory_groups`, `jit_index_spans`,
`jit_loop_alignment`, `jit_shared_memory` and `jit_shared_batches` by default.
The shared-memory flag selects inline, region-owned access to ordinary resident
RAM; the batch flag admits bounded affine loops under the same region protocol.
These are cold compilation/entry choices, not per-instruction configuration
lookups. Changing a code-shape option revokes that worker's old compiled cache.
Unsupported CPU backends ignore JIT options and never link executable-memory code.

`interpreter_data_tlb = true` enables worker-private, slice-scoped software data
page loans and fixed-width load/store handlers. It needs no executable memory or
4KiB host alias, including on Apple 16KiB hosts. Shared/guarded, file-backed,
executable-write, userfault and unsupported providers retain checked memory
operations. Setting it false selects the original checked handlers at code-page
admission; no flag lookup occurs on a TLB hit.

`interpreter_cooperative = true` allows an unbounded worker session to settle
scheduling credit at backedges, external targets and page sentinels. Forward-only
progress may execute at most 1023 extra instructions; zero credit executes none.
Public explicit-budget entry points, finite worker limits, debugger steps and
active perf pacing retain exact retirement. Setting it false also makes ordinary
worker credit exact. This changes the existing interpreter's scheduling policy,
without selecting another backend.

`interpreter_cached_extensions = true` predecodes common virtual system reads,
scalar S/D floating point, libc AdvSIMD, CRC and ordered/contiguous structure
memory operations in the same interpreter. Setting it false retains the original
checked decoders for those families. It is a code-page admission option; toggling
it discards incompatible decoded pages without a per-instruction flag lookup.
The `host-cost` example also accepts `TRAMES_INTERPRETER_CACHED_EXTENSIONS=0`.

`interpreter_fusion = true` combines reached same-page TST/conditional-branch,
load/CBZ-or-CBNZ and compatible 64-bit pair transfers, plus the existing arithmetic
flag/branch pairs. Disabling it changes cold decode admission without a hot flag
lookup. Explicit budgets remain exact; a one-instruction remainder executes only
the original first instruction. Cooperative worker credit keeps its existing
bounded block policy. `host-cost` accepts `TRAMES_INTERPRETER_FUSION=0`.

`native_stub_fusion = true` enables reached interpreter MOV-prefix fusion,
software-engine native RET completion, and synchronous Registry/Vulkan calls
within the worker's CPU fragment. Setting it false restores the original worker
boundaries and CPU RET path. CPU operand loans still end before every native
operation; only the userfault access scope is reused. Stepping and perf/overlap
instrumentation retain their observation boundaries. At most 32 completed calls
run before returning to the existing worker control/timer checks; finite credit
continues there without a new quantum or discarded instructions. Video/audio,
asynchronous GPU waits and source checkpoints retain their original dispatch.

Memory allocation/export switches are cold **host process** environment options:
`TRAMES_MEMORY_ANONYMOUS_WINDOWS=0` restores the old physical-slot eligibility
(4KiB native-code CPU aliases); default-on extends contiguous physical windows
to Apple 16KiB pages and interpreter-only builds. `TRAMES_MEMORY_DIRECT_EXPORTS=0`
restores protected-only page/span admission for JIT bounded scalar/region paths.
Default-on software DirectPage loans reuse interpreter permissions and private
ownership, with per-access page bounds in generated scalar code. These values
are cached at startup; they do not add ordinary load/store checks. Interpreter
software loans retain their existing flag and behavior. Variable-length MOPS and
NativeOperand remapping continue to require protected aliases. These two host
switches are process-wide, rather than per-VM manifest flags.


Additional cold host-process memory options (cached on first use):

- `TRAMES_MEMORY_VIEW_TLB_SLOTS`: 256, 512, 1024, 2048 or 4096; default 2048.
  Invalid values select the default. Software View tables use this capacity;
  hardware snapshots and the coordinator retain 256. A row is 24 bytes, so the
  default box is 48KiB. Selecting 1024 uses 24KiB, and 256 uses 6KiB.
- `TRAMES_MEMORY_TLB_REUSE=0` disables snapshot-local box/hot-row recycling.
  Default on retains up to 64 actor tables per snapshot. Snapshot epoch and
  hardware-mode changes clear incompatible rows before reuse.
- `TRAMES_MEMORY_IDEMPOTENT_EXPORTS=0` restores full dirty/monitor publication
  on every private write-page export. Default on skips repeated publication only
  for fully dirty, non-executable private pages with no initialized monitor.
  Ordinary stores, executable invalidation and monitored writes retain their
  existing protocol. This flag is read at snapshot admission, not per store.

`TRAMES_MEMORY_LAZY_VERSIONS=0` restores eager ConcurrentPage version updates;
default on skips them only for anonymous data writes with no code/backing/hardware
observer and no software monitor in the actual written 64B regions. The option
is captured in Snapshot at admission. Existing public SharedPage slice writes
still update versions. It is independent of repeated-export reuse: disabling both
this option and TRAMES_MEMORY_IDEMPOTENT_EXPORTS restores both eager mechanisms.
