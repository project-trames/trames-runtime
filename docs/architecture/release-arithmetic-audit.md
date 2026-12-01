# Release arithmetic boundaries

The release profile uses explicit boundary arithmetic rather than a global
panic as input validation. This audit covers the owning paths below; Rust slice
bounds, alignment and authority checks remain enabled when overflow checks are
disabled. Guest arithmetic uses its architectural wrapping/flag implementations.
No ordinary-store metadata, lock or fence is added by this change.

| Owning boundary | Range and failure rule |
| --- | --- |
| Memory::end/mapping_end | checked address+length, ADDRESS_LIMIT, guest page alignment before map/resize/access |
| cpu_memory::page_span, pin/user-copy/process-transfer | checked end/resume offset; complete page/range validation before raw pointer export |
| residency::Budget::take, cgroup::try_charge | checked addition before quota debit; reservation page-byte multiply checked; refunds bound to original charge |
| resident/peak reporting | cross-provider/local totals saturate; saturation cannot wrap a large report into spare budget |
| Vfs::check_io_range | checked offset+count <=i64::MAX before read/write cursor; progress <= original count; retry never grows accepted range |
| SharedFile::write_at/with_charge_and_pin | checked usize conversion/addition <=MAX_SHARED_LENGTH before write_part; per-window offset/progress bounded by this accepted end |
| SharedFile::read_at | size=min(count,len-offset), size>0 implies offset<len<=isize::MAX; offset+size<=len; no redundant per-byte check |
| journal decoder | input <=MAX_MANIFEST; bounded node/path counts and per-record fields; checked aggregate length/references |
| journal Image mutation | checked length/ref additions/subtractions inside existing undo transaction; failure restores nodes/paths/sequence/derived length |
| WAL append | checked final length before admission/apply/write; write/rollback retain original atomic publication/error path |
| Vulkan words/words32/stack64 and descriptors | checked count*stride*width before allocation/guest access; output byte count checked; array element fields bounded by source/destination layout validation |
| Epoll scatter | one top-byte normalization, original epoll_count and address-limit validation; valid tuple-slice length bounds stride*index additions even for public callers |
| native allocator transport | validates write widths and all output ranges before mutation; guest address/allocator layout validation stays in original source adapter |
| memory/code/cache epochs | explicit wrapping_add or atomic fetch_add (wrapping by definition); resets/identity checks retain their original ownership contract |

Derived journal counters use checked errors even though valid manifests and
bounded namespace mutation normally make overflow unreachable. This closes
reliance on a global panic and preserves transaction rollback. The regression
injects near-usize::MAX derived state to verify refusal before publication and
exact rollback, rather than testing only a normal small sum.

Other ordinary iterator/cursor arithmetic is bounded by an already validated
slice/container extent, element width, guest architectural field, or allocation
limit. Disabling overflow checks does not remove Rust indexing panics, checked
input arithmetic, guest permissions, provider errors, explicit atomics or guest
wrapping arithmetic. Native C and generated AArch64 were already outside Rust's
profile overflow instrumentation; no new assumption about them is introduced.

The audit/hardening commit retains overflow checks. A separate profile-only
commit changes the default and records Apple/Linux functional and matched
performance receipts; do not conflate the two baselines or claim the predicted
percentage improvement in advance.
