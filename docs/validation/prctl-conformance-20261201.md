# prctl extension and conformance fixture fixes — 2026-12-01

Base Runtime `670cee373689f048be30a085fc764d383588c320`.

The three previously unresolved tests keep their original ABI, policy-count and
no-checkpoint assertions. Their fixtures now distinguish actual task completion
from a global epoch's instruction/syscall total. Diagnostic runs showed a peer
still at its entry PC while another task had already produced the expected total;
one later run observed491 completed calls in one task and only4 in its peer.
A bounded cohort is not a guarantee of an equal per-task slice.

Each task writes a guest register completion marker after copying the syscall
result. Tests wait for every task to complete plus the original total >100 where
required, with a bounded number of epochs. Epoch limits advance relative to the
current instruction count and provide room for normal worker quanta; reusing an
already exhausted absolute limit cannot advance a peer. The condition does not
wait for a *correct* return value: original expected results are checked afterward.
No scheduler priority, fairness promise, production lock or syscall behavior was
changed just to make a test pass.

The complete suite exposed the same issue in scheduling and dup/close fixtures,
and a TSYNC cancellation test inspected policy before its accepted operation had
completed. These use explicit completion markers too; accepted-filter contents,
one-entry policy evaluation and original asynchronous resumption assertions remain.
The new prctl source fixture also includes the concurrent peer needed by the
existing bounded parallel admission contract.

A later Linux full run also exposed three socket-completion waits and a VM
quiescence gate. All four passed an isolated rerun on the same binary, so no
production socket/MM defect is inferred. The fixed-two-round accept assertion
now waits for both actual copyouts; the two socket progress checks have adequate
cohort room and a bounded10s functional wait. The VM backing destructor previously
waited3s while its observer was allowed5s; its gate now outlasts that observation.
All FD, policy-once, unrelated-VM progress and quiescence assertions remain. The
shared-readonly-library variant additionally needed to establish that its peer
had started before testing whether a commit stopped it. A private host/guest start
latch now waits for the observed actors' first progress without introducing an
alias between their VMs. The existing observer cancels on unwind, so a failed
handshake cannot leave drive running indefinitely. Post-commit progress and
quiescence expectations are unchanged.

## Implemented prctl coverage

Eight new command numbers: GET/SET_TIMING, SET/GET_TIMERSLACK,
TASK_PERF_EVENTS_DISABLE/ENABLE, GET_TID_ADDRESS, GET_AUXV. Existing names,
pdeathsig, subreaper, seccomp, dumpability and capability controls stay in place.
See [the exact ABI, ownership, costs and unsupported options](../architecture/prctl.md).

Tests cover actual guest instruction/SVC execution with one/four worker slots,
filtered/unfiltered entry, errors and zero-size AUXV query, faulted output resume
without replaying prefixes, original64-bit clear-tid pointers, slack inheritance/
reset/exec and RT behavior, and perf creator-vs-target/inherited-family selection.
AUXV image ownership is shared immutably rather than copied at each dispatch.

## Verification

Final Apple and Linux runs each pass **566 tests, 0 failures, 7 manual ignored**.
Both run the same complete interpreter conformance target with
`RUSTFLAGS=--cfg trames_interpreter_conformance`, release/overflow=false,
`--test-threads=1`. Each host additionally passes10 fresh processes covering the
same11 intermittent/new-prctl cases:20 processes and220 case executions, no
failed repetitions. An earlier Apple10x10 cohort is retained separately and is
not added to the final20-process count.

[Evidence, exact source hashes and all attempts](prctl-conformance-20261201/manifest.json).
Manual ignored tests are not counted as passes.

Related Runtime library checks use default package features: kernel206;
Linux ABI549 plus1 ignored; VFS1257 plus2 ignored on each host. Apple's initial
sandbox run denied local sockets (29 Linux and14 VFS/clock cases); the *same*
failed cases pass with the needed local-host permission. Their initial failures
and permitted reruns are retained, not silently discarded. Production strict
clippy passes both hosts. Four product compile checks and iOS device/simulator
FFI checks pass. Test-only progress changes after these checks reuse unchanged
production checks.

No new full application performance/gzip/GPU acceptance matrix or new iPad
installation is claimed. The earlier build56 has the preceding Runtime and its
wireless install remains uncompleted; this change does not relabel that receipt.
Other historical performance misses remain in their original acceleration matrix.

## Rollback and costs

These are syscall compatibility semantics, not speculative hot-path toggles.
Roll back with paired Runtime/product revisions and regenerated notices. Preserve
newer storage compatibility and deferred ordinary durability. No new user flag,
per-store RMW, ordinary-memory barrier, disk flush or coordination thread is added.
Metadata/copy costs and unsupported options are explicit in the architecture page.

Failed compile attempts, earlier intermittent assertions, sandbox socket errors
and final runs remain distinguishable in the evidence manifest. One early build
log was accidentally shared by overlapping queued commands and contains sparse
NUL regions; it is kept as an incomplete attempt, not used for final validation.
Final host runs use independent logs.
