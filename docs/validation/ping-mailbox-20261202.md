# Debian ping and continuous mailbox presentation — 2026-12-02

Scope: the owner's iPad Debian ping “protocol not available” report and vkmark's high score with only one or two visible frames per scene. This is focused follow-up validation, not the deferred final release QA round. Android and physical-device testing remain outside this run.

## Changes

- Route native-backed ICMP ping/raw sockets through the existing Linux packet stack and native unprivileged ICMP gateway. This preserves Linux RECVERR/timestamp options, identifiers and datagram framing without changing host TCP/UDP paths.
- Accept Linux MSG_CONFIRM for datagram/raw sends as a neighbour-reachability hint. Original Debian iputils uses it after IPv6 replies; rejecting it caused alternating send failures.
- Retain one completed mailbox candidate (or the oldest unfinished candidate) alongside the newest submission. Promote the newest completed candidate before the next FIFO boundary. Continuous production can no longer keep replacing all candidates with unfinished fences. At most two mailbox queue leases are retained; producer/UI ownership, FIFO acknowledgement and the existing resource budget remain intact. No additional thread, readback, lock or polling timer is introduced.
- Extend the debug iPad vkmark probe from three 0.1-second scenes to 2/1/1 seconds. Require at least 12 frame completions/presentations and six advancing samples spaced at least 250ms apart. Benchmark score or a single completed frame is insufficient.

## Reproduction and regression evidence

Receipts are under `target/ping-repro-20261202/` in the iPad repository.

- Original Debian `iputils-ping 20240905-3` with its original GNU loader/libraries reproduced IPv6 fatal `IPV6_RECVERR: Protocol not available` and IPv4 packet-layout loss on the previous runtime. Package checksums and inputs are in `debian-package-inputs.json`.
- The continuous-mailbox regression fails before the queue correction (`mailbox-before.log`). The ICMP regression fails before Linux-option routing, then fails with NetError(95) on MSG_CONFIRM before that correction (`msg-confirm-before.log`).
- Apple and Linux network suites: each 219 unit + 15 integration tests passed, including both IP families, raw/ping framing, timestamps and repeated MSG_CONFIRM sends.
- Wayland unit suites: Apple 43 passed; Linux 42 passed. Original Wayland C-client integration on Apple: six passed, including FIFO readiness, mailbox replacement and producer/UI leases through server teardown.
- Runtime execution-boundary checks passed.
- An exploratory Apple invocation including every ignored test additionally selected three Linux GTK tests. They could not load `libgtk-3.so.0` on macOS; the applicable Apple unit and original C-client suites above were run separately and passed.

## Final functional results

- Original Debian iputils IPv4 and IPv6: five loopback requests each, zero loss. BusyBox IPv4/IPv6: three each, zero loss. Original Debian IPv4 to external `1.1.1.1`: three replies, zero loss, 195–226ms. All five cases exited zero (`final-original-ping-results.json`, `final-*.stdout/stderr`). GNU binaries ran on the shared software interpreter using their original loader/libraries. IPv4 iputils still prints its optional IP_RETOPTS warning; this does not prevent sends/replies.
- iPad Air M4 simulator: `LocalWaylandTests/testOriginalGuestClientsNativeIMEAndVkcubeReachMetalDrawables` passed, xcodebuild exit zero. Original vkmark completed 243 Metal drawables with 18 advancing quarter-second samples; original vkcube completed 27. Window resize, SHM, IME switching and hide/restore also passed. No pixel copies in production presentation. Receipt: `ipad-vkmark-motion.xcresult` and `ipad-vkmark-motion.log`.
- Simulator feedback reports GPU completion, not physical scanout: `presented=0` is expected and is not counted as device display evidence. The owner's physical iPad has not been updated by this run.
- Xcode's optional post-test simulator diagnostic collection logged a missing simctl lookup; the test itself passed and xcodebuild returned zero.
- The separate newly reported physical-iPad idle CPU issue is investigated independently; these results do not assert that it is fixed.
