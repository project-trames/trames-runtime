# Engineering 6A — release arithmetic gate remains open

> 2026-12-01 update: the four previously open mechanisms are now implemented.
> See [current delivery, scoped fallbacks, costs and remaining failures](../validation/four-gaps-20261201.md).
> The original results and chronology below remain historical evidence.

Runtime base1488f25f. **No global overflow-checks switch is shipped.** Root,
Runtime and all Mac/Linux/Android workspace release profiles remain true.
No false-profile performance gain, text reduction, safety audit completion or
independent false-profile A/B is claimed. No production code changed in6A;
5C validation is reused without repeating CPU/network/GPU suites.

Selected source review (exact hashes in [inventory](engineering-6a-20261130/source.json)):

| Boundary | Existing explicit condition | Status |
| --- | --- | --- |
| Memory end/mapping_end | checked_add, ADDRESS_LIMIT and alignment | inspected |
| Memory Budget.take / cgroup try_charge | checked_add filtered against quota | inspected |
| CgroupReservation.new | checked_mul page bytes before charging | inspected |
| User copy / process transfer | checked_add at resumed page offsets | inspected |
| Vfs.check_io_range | checked_add and i64::MAX before cursor creation | inspected |
| File read/write cursors | additions bounded by original validated range and actual progress | caller invariant inspected; not a whole-Vfs proof |
| WAL replay | checked record end/length; checked sequence progression | inspected |
| Memory revisions / TLB epochs | explicit wrapping_add | inspected examples; not exhaustive counters |
| Epoll buffer | count bounded and address-limit subtraction before scatter | inspected caller; standalone public scatter still depends on validated input |

Specific unclosed proof obligations: journal Image.apply/add_path reference and
encoded_len additions derive from multiple inode/path mutations; State.wal_len
uses += scratch.len after append and needs a complete threshold/compaction/error
transition bound. Residency combines local.used with all native resident ranges
using ordinary addition/sum, whose disjoint/total bounds span HardwareRange
providers. Vulkan descriptor count*8 and array-offset additions depend on words,
room and layout validation in other functions. SharedFile offset+size operations
are guarded by file-size/range invariants spread across sparse/native backends.
These are **not asserted vulnerabilities**: a non-checked operator alone does not
prove overflow is reachable. They are unresolved prerequisites to changing every
crate's arithmetic semantics, including untouched dependencies and product code.
A selected-site review plus passing normal tests cannot substitute for that
proof. This phase does not add per-access defensive checks, fences or counters.

Deferred exact plan step: complete the above ownership/range/error-path audit,
then a separate false-profile-only commit with Apple/Linux JIT+interpreter text,
Memory B2/B3/B4, VFS and real-app four-cohort receipts before product pairing.
That A/B was **not run** because its shipping prerequisite remains open; the
plan's proposed10–20% text/5–15% speed figures are not measured results.
Rollback: none required, release semantics unchanged. Continue6B configuration
and6C pure structure; final delivery must list6A as unimplemented, not passed.
