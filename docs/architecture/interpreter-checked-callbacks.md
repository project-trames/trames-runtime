# Checked tails after provider erasure

4.5B keeps one ALL table, and adds fifteen const-tag checked callbacks to the
cold provider vtable. Each checked tail loads its compile-time selected function
pointer: it no longer crosses the dynamic execute_cold tag switch on every
checked instruction. Exact-credit drain calls those same non-inlined callback
bodies for memory/extension operations. Pure exact-drain tags use one separate
provider-free switch and the valid PureMemory provider, avoiding another copy
of the pure arithmetic implementation for each provider.

Checked callback indices are a const match over the actual decoded tags. The
existing primitive/pair aliases28..43 map22/23; checked extension aliases56..60
map their original decoded operations. No guest bytes construct a function
pointer/index and no new unsupported tag becomes reachable. Cold CPU/provider
loans remain synchronous as in 4.5A; no extra ordinary permission checks, fences
or buffers. Page admission, declined-page tags, precise writeback/fault/credit,
local reservations and code invalidation use the original operations.

No CHECKED dispatcher table is added: data=None CodePages already encode checked
tags. A data=Some declined page can still enter its fast handler and expand again
in checked fallback; removing that remaining chain requires an ABI/layout change
or a qualified row-rewrite protocol. This phase does not pretend it disappeared.
The vtable adds120B/provider; pure-cold sharing reduces text, but call boundaries
and layout can still regress individual workloads. Existing CPU flags remain;
sharing itself rolls back by paired source/product pins, no new fine variable.
