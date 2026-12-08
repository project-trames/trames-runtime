# Raw hardware transfers / amd64 · 2026-12-09

WHPX performance plan Phase2B，共享Runtime基于70bebc27。

amd64 raw::copy新增64字节SSE2循环，四次MOVDQU加载后四次存储；无AVX依赖，
不构造guest字节Rust引用、不越界预读，不添加普通访问屏障。尾部仍精确8/4/2/1字节；
小于64字节的CPU标量访存宽度不变。与原AArch64 bulk路径相同，普通bulk传输没有
整体原子性保证；允许硬件竞争产生的中间guest字节值，权限、分配与生命周期仍由原边界保证。

硬件View的typed AtomicOp在amd64上对1/2/4/8字节使用原region guard和LOCK CMPXCHG，
只重试具名纯算子，与硬件vCPU竞争时保持实际CPU RMW语义。原readonly/对齐/EOF/
COW-residency检查和dirty/publication保留；无额外全局锁或服务线程。16字节因
CMPXCHG16B是可选能力继续走原借用。opaque FnOnce回调、对外Rust切片、软件exclusive
reservation、DMA/relocation/cold export的真实独占仍保留，不重放任意回调。

审计确认生产SharedPage copy_read/copy_write和snapshot已走raw_lock，COW源拷贝复用snapshot。
计划所指hardware_shared.rs约501行是测试fixture；没有修改它冒充生产性能改进。

验证：Apple366 passed /3 ignored；Linux原生root@pve.lan的amd64静态测试353/3；
Windows release库测试318/3。Apple产品workspace check通过，Apple与Linux native-code
库strict clippy通过。新增保护页用例覆盖前后guard、0..257与整页边界，验证没有过读/
过写；现有不对齐与邻居canary用例复用。Typed算子覆盖所有variant、宽度、失败/成功CAS、
readonly/无效地址；与不拿host region锁的原生LOCK ADD actor竞争各20000次，总数40000，
hardware borrow为0。原COW/futex/软件reservation测试仍通过。

Windows首次无--lib命令会尝试编译原有Unix-only examples（sysconf/_SC_PAGESIZE等），
改为明确库测试范围后通过；未把examples描述为已跨平台验证，也未改动无关示例代码。

Windows同机独立固定工作量：每项128MiB，source+1/destination+3不对齐，4轮交错旧/新
执行顺序，rustc -O target-cpu=x86-64。中位数旧/新加速：64B1.997×、256B1.094×、
4KiB1.792×、64KiB1.259×。这是重复cache工作量/单线程函数诊断，不等于应用墙钟或
全核吞吐收益，没有据此降低guest核心数。

[源SHA、三平台测试/检查日志与原始microbenchmark](raw-hardware-transfers-20261209/evidence.zip)。
Windows WHPX真实vCPU并发回归及Firefox量化随产品配对pin记录；尚未据此宣称3–5秒目标达成。
