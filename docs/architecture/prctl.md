# Guest prctl

The existing prctl syscall is extended with these commands. All state belongs to
the virtual guest task/image. No host `prctl`, process-wide priority change,
coordinator thread or ordinary-memory barrier is introduced.

| Command | Semantics |
| --- | --- |
| PR_GET/SET_TIMING (13/14) | Statistical timing (0); other SET modes return EINVAL |
| PR_SET/GET_TIMERSLACK (29/30) | Per-thread relaxed scalar state; default50,000ns; setting0 restores this thread's inherited default; RT/deadline SET is ignored |
| PR_TASK_PERF_EVENTS_DISABLE/ENABLE (31/32) | Controls events opened by this thread, including remote/CPU targets and inherited branches; it does not select every event observing this thread |
| PR_GET_TID_ADDRESS (40) | Copies the original thread's current clear_child_tid pointer as one64-bit put_user-style output |
| PR_GET_AUXV (0x41555856) | Copies min(buffer size,saved capacity), returns full saved capacity, accepts a zero-size query without touching the pointer; zero-fills unused capacity |

The AArch64 saved-auxv base capacity follows Linux v6.12 (22 base+2 arch+NULL
pairs=400B). A longer Trames transport vector is retained in full. This differs
from the size of a newer host kernel's vector (the local Linux reference probe
returns432B); the guest does not inherit the host's kernel build configuration.
The ordinary `/proc/auxv` image remains terminated at its existing AT_NULL pair.

Timer slack is an allowed delay, not a required delay. Existing exact wakeup
boundaries remain within the requested window; this change adds no coalescing or
per-wakeup work. Fork/clone copies the parent's current slack into both child
current/default values; child changes are independent. Exec preserves it.

Saved auxv is held in an immutable Arc<Vec<u8>>. Fork and worker snapshots clone
that ownership without copying bytes; unpublished loader/credential updates use
copy-on-write. PR_GET_AUXV and PR_GET_TID_ADDRESS use the existing CopiedOutput /
TaskCopyCall continuation, so faults preserve already published prefixes and do
not replay accepted effects. Mutation and query share source/solo resources;
seccomp still evaluates the original syscall entry once before effects.

Perf ownership is a lazy weak-event registry on the original ProcessView. Each
open registers the actual creator before FD publication. prctl snapshots that
registry, releases its metadata lock, then uses the original object-level event
control and inherited-family protocol. No new algorithm/global lock or target-
PID mirror substitutes for the real event resource. An inherited/shared FD does
not make its receiving thread the creator. Closed-event weak entries are pruned
on subsequent opens and disappear with the owning task.

Existing pdeathsig, comm, dumpability, seccomp, capability/securebits/ambient,
no_new_privs, subreaper, ptracer, supported SME VL and anonymous VMA-name handlers
remain. Unsupported architecture controls and MM/security mechanisms (including
SVE/MTE/PAC modes not provided by the CPU, PR_SET_MM mutation, THP/MDWE/KSM and
syscall-user-dispatch controls) still decline with their existing ABI errors.
This is a documented extension of the supported prctl family, not a claim that
every Linux version's option is implemented.

Costs: scheduling adds two64-bit slack fields per task. ProcessView has a lazy
weak-registry header and one weak reference per live opened event; storage is
allocated only for perf users. Snapshot adds one Arc pointer; a loaded image owns
one shared auxv allocation. Faultable AUXV output copies only the accepted bounded
result; an eight-byte TID output remains inline. No per-instruction/store work,
extra disk sync or new worker/service thread is added.

Linux references: [kernel/sys.c](https://github.com/torvalds/linux/blob/v6.12/kernel/sys.c),
[prctl UAPI](https://github.com/torvalds/linux/blob/v6.12/include/uapi/linux/prctl.h),
[perf creator/child control](https://github.com/torvalds/linux/blob/v6.12/kernel/events/core.c),
[AArch64 auxvec](https://github.com/torvalds/linux/blob/v6.12/arch/arm64/include/uapi/asm/auxvec.h).
[Validation, fixed fixtures and remaining limits](../validation/prctl-conformance-20261201.md).
