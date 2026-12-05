# Android fork checkpoint isolation (2026-12-05)

## Failure and correction

Mac Android cold starts regressed into SystemUI ANRs after the shared live vDSO
clock implementation (`1ae09e7a`). The fixed, read-only clock allocation survives
Zygote forks, but inherited the default non-isolated mapping commit policy.
Its physical page identity consequently coupled otherwise independent address
spaces: local mmap/mprotect/madvise operations unnecessarily checkpointed fork
peers and rebuilt their snapshots.

The clock backing now declares a stable metadata domain and isolated mapping
commits. Host clock/entropy writes retain their existing atomic seqlock protocol;
unmapping or replacing a guest alias changes only that process's mapping. The
retained allocation and other processes' read-only aliases remain valid. This
adds no locks, threads, guest access checks, or timeout changes.

## Validation

The new `forked_clock_aliases_keep_independent_mapping_commit_scopes` regression
fails before the fix. It checks independent commit scopes, live clock updates,
read-only guest permissions, and a parent's replacement mapping while a child's
original snapshot continues observing clock updates.

Apple all-feature trames-linux tests: 621 passed, one ignored; integration tests:
nine passed; compile-fail doctest: one passed. All-target/all-feature Clippy passed
with warnings denied for the workspace package. The aarch64 Linux musl
all-target/all-feature check passed.

Native HVF Android comparison used the same private store copy, twelve vCPUs,
Vulkan, network disabled, and 180-second observation windows. The candidate
contains only this change over Runtime `29252425`. No APK/data reset or increased
Android timeout was used. Counts cover different amounts of completed guest work
and are diagnostic totals, not normalized microbenchmark scores.

| Metric | Before | After |
| --- | ---: | ---: |
| Parallel memory time, microseconds | 116385847 | 42689457 |
| Mapping checkpoint groups | 282701 | 257317 |
| Address spaces checkpointed | 561732 | 257317 |
| Backing domain checks | 256721722 | 47771653 |
| Backing page checks | 110723011 | 20479123 |

Before: SystemUI ANR during startup. After: boot completed, Launcher focused,
startup animation stopped at 53.443 seconds, and no ANR/crash events during the
three-minute run. A guest screencap shows the complete Launcher without an ANR
dialog. Core service PIDs were system_server 243, SystemUI 404, SurfaceFlinger 92.

Local evidence: `target/mac-waydroid-20261205/followup/clock-before.log`,
`clock-linux-all.log`, `clock-linux-arm-check.log`, `clock-clippy.log`,
`current-second-stage-profile.log`, `clock-profile.log`, `clock-final-events.log`,
and `clock-desktop.png` in the product workspace. Installation acceptance is
recorded separately in the Mac product validation report.
