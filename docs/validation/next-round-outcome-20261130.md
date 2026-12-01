# 六条性能主线：本轮交付、回退和遗留总表

> 2026-12-01 follow-up: the three legacy conformance failures are resolved; Apple/Linux each pass566, fail0, ignore7. See [prctl and fixture completion](prctl-conformance-20261201.md). Earlier receipts below remain historical.

> 2026-12-01 update: the four previously open mechanisms are now implemented.
> See [current delivery, scoped fallbacks, costs and remaining failures](../validation/four-gaps-20261201.md).
> The original results and chronology below remain historical evidence.

本轮已逐子阶段完成实现、定向验证、交错对照或明确的可行性审计，并配对发布到四个产品。
**这不代表原计划的所有功能和性能数字均已达标。** 下表是本轮收口状态；阶段文档中的
“下一阶段待做”保留当时语境，以本表为当前索引。输入指纹、所有者修订和推进记录见
[执行台账](../roadmap/next-round-acceleration-20261130.md)。此前 JIT、解释器、Thunk、
内存 Phase 0–5 的历史结果仍保存在 Trames 根仓库的 `acceleration-round-summary-20261130.md`，
不以本轮新口径覆盖历史失败。

## 交付及未达标矩阵

各阶段基线不同，不把收益相乘；除明确标为最终刷新者，数字属于所链接的冻结阶段。

| 主线 / 子阶段 | 已交付 | 未达标、回退或未实现 | 证据 |
| --- | --- | --- | --- |
| VFS 0/1 | 固定基线；WAL02/v5 逻辑操作、持有 WAL FD、普通操作延迟持久化、Rust/Swift 新旧读取 | M1 元数据661× Apple /1615× Linux，超过50×；Apple 私盘 stat 吞吐−9%保留；8MiB显式sync293/1397ms，冷边界并非免费 | [P1](vfs-phase1-20261130.md) |
| VFS 2 | hostfs 命名空间代次只随实际修改变化；分量缓存和原生查找优化 | 热 stat1.074× Apple未到3×，Linux3.182×；不能凭不完整ctime判断省略ACL读取；Apple多核扩展仍有缺口 | [P2](vfs-phase2-20261130.md) |
| VFS 3 | 64KiB worker读缓冲池、同步就绪内联结果、原OFD生命周期修复 | read/pread提升不足1.5×；大读仍约1.5次分配/操作；已有同步/预算/暂停路径保留 | [P3](vfs-phase3-20261130.md) |
| VFS 4 | lib6847→1718行，7模块纯结构拆分及哈希证明 | 结构拆分无额外性能收益承诺；完整sync仍遍历已准入文件，未做dirty-only specialization；Swift目录改名回放仍O(namespace) | [P4](vfs-phase4-20261130.md) |
| Memory 2A | 稳定私有/只读RAM缓存指针，普通AArch64定宽读取 | B2 ReadOnly耗时−64.2/−66.8%，通过；原始B3的Apple2.8–4×目标未全面通过；32B行及spare表有真实占用 | [2A](memory-2a-20261130.md) |
| Memory 2B-1 | 完整空闲准入时选择8个128B stripe，捕获原锁域，不逐写计数 | 合格独立B4对照4.83–8.62×；原始未准入B4仍未过3×；不是运行中碰撞自适应提升；每个选中页约1KiB stripe分配，头部也有成本；两版失败布局保留 | [2B-1](memory-2b1-20261130.md) |
| Memory 2B-2 | canonical行、原租约下raw标量、短FnOnce回调栈暂存、实际地址原子操作 | **未实现所有共享标量零RMW**；长/不透明回调仍需原协议；不能从移除slice推出原子线性化。原始与合格基准分别保留 | [2B-2](memory-2b2-20261130.md) |
| JIT 3.5A | span命中内联、分组权限/热度修正 | gzip2.639×native，未达1.70；旧微基准负值保留；SpanCache112→144B | [A](jit-35a-20261130.md) |
| JIT 3.5B | 小步长、多路早退页内指针窗口 | 仅已识别结构CFG，不是任意菱形图；gzip2.620×native、未达标；私有扫描1.381×native仍未到1.30 | [B](jit-35b-20261130.md) |
| JIT 3.5C | 区域冷GPR提升，所有冷出口/桥接恢复原ABI | gzip2.643×native，吞吐约−0.47%保留；并非整个x19–x28区间均属冷寄存器 | [C](jit-35c-20261130.md) |
| JIT 3.5D | Shared-primary及一般受限CFG共享批租约 | 最近一次完整1.30矩阵**10/12**，两个共享stream仍失败；gzip2.673×native；≤4页、≤16384指令租约可让其他写者等待更久，零RMW只在合格租约内部；初版队列/测试/回执问题及修复保留 | [D](jit-35d-20261130.md) |
| Interpreter 4.5A/B | 唯一64-handler主体、非泛型State、const-tag checked回调 | 最近完整gzip11.286×native，未到8.5–9.5；部分checked/共享单元仍负回退；data=Some且declined的二次展开仍在；+8B State、152B/provider静态表 | [A](interpreter-45a-20261130.md)、[B](interpreter-45b-20261130.md) |
| Interpreter 4.5C | 可行性审计，保留原可用私有DataTlb | **未实现无租约共享DataTlb**，不能以重复Guarded缓存冒充零RMW借用 | [C](interpreter-45c-20261130.md) |
| Vulkan 5.5A | 平铺pending依赖索引、End时收集必要root、紧凑Vec区间；修复re-Begin旧summary | 1024-root录制1.178/1.163×提升；Apple相对旧off仍+36.3%耗时，未回到+5%；匹配submit38.316/14.901×未到50×，旧匹配基线已低于50；历史79×不是可互换基线 | [5A](thunk-55a-20261130.md) |
| Vulkan 5.5B | >=128B已拥有CPU staging与shadow相等时跳过word merge，保存GPU字节 | staged1.34–1.68×；**不是真正O(1)页级脏token**，仍读取/扫描输入，View仍不能提供可靠token；尾部首次变脏可能先比较再merge，尾脏额外开销尚未单独测量；稀疏/密集负值保留 | [5B](thunk-55b-20261130.md) |
| Thunk 5.5C | JIT四条已到达MOV/MOV/MOV/HLT前缀终端；无数据指针的代码身份RET缓存 | enabled组件1.068–1.125×；关闭融合的部分控制负值保留，融合也并非总比关闭快；gzip350.596→352.107ms，2.622×native仍未达1.70；**未实现不退出run_borrowed的trampoline/IBTC或Session/DataTlb/Span保活** | [5C](thunk-55c-20261130.md) |
| Engineering 6A | 地址、quota、I/O范围及部分日志/计数器审计 | **全局overflow-checks仍true**；journal、resident跨对象合计等证明未闭合；false-profile独立A/B未执行，不能宣称10–20%体积/5–15%性能收益 | [6A](engineering-6a-20261130.md) |
| Engineering 6B | 删除17个细变量且无别名；删3个Snapshot配置字段/热分支；子系统粗开关 | 112进程对照保留Apple原始B3四worker吞吐−9.77%、GuardedB2−6.19%及空录制等负值；原因未定位。粗开关是宿主进程范围，尚非内存/Vulkan/VFS逐环境manifest flags | [6B](engineering-6b-20261130.md) |
| Engineering 6C | 五个触及文件外置测试主体、哈希/重建证明；清理全部三项历史memory测试lint警告 | Process6250、Direct3266、nativeJIT4014行仍较大，后续仍可按职责拆分；无结构性能收益承诺 | [6C](engineering-6c-20261130.md) |

**最终刷新后的解释器链接.text增量**：Apple51,744B（50.53125KiB），Linux51,280B
（50.078125KiB），均通过<64KiB；距期望<50KiB仍差544/80B。使用当前相同依赖与精确
原始解释器32文件对照，替代4.5B旧绝对值。不是原生RX缓存体积，也不是关闭溢出检查的结果。
最终没有重跑每个子系统的所有历史计时矩阵；按范围复用时，明确保留原阶段的指标归属。

## 不能直接按提案落地的具体原因

共享零RMW需要兼顾实际原子操作：不透明fetch-add回调先读0，普通store写100，回调再写1，
会得到真机原子操作不能产生的最终1（合法串行结果是100或101）。删除Rust slice并不能修复此问题；
现有FnOnce不能通过重试补救。保留原精确区域租约，不加算法级/全局锁或新竞态错误码。

页级dirty/version在已发出的缓存写许可下不一定再次变化。仅清除sticky dirty再观察会漏掉
后续写者，不能把这种token当作完整写观察。当前5B扫描已拥有的staging，比无证明跳过可靠，
同时不引入普通store计数器/RMW/屏障。将来需要完整写者准入/撤销/退休契约。

Native保活必须依据真实副作用：Vulkan op79会写guest输出。`query`、`strlen`、`memcmp`
名称不能证明故障、materialization、代码/数据别名和回收不发生。当前CPU/provider借用仍在
Registry/Vulkan效果前结束；只保留已验证代码身份元数据，未按函数名称白名单保留数据指针。

## 配置迁移与回退

[完整迁移表](../architecture/acceleration-configuration.md)列出17个删除的变量。
旧变量不再生效，不保留别名。保留CPU环境`[flags]`、native timing、CPU统计和driver诊断；
剩余`TRAMES_MEMORY_FAST_PATHS`、`TRAMES_VULKAN_FAST_PATHS`、`TRAMES_VFS_FAST_PATHS`
均在冷准入读取，修改后重启宿主进程。尚未增加逐VM memory/Vulkan/VFS flags，也没有
通过修改进程全局环境变量伪装逐VM隔离。

Memory粗关闭不恢复已固定的表容量/版本/复用策略；完整回退用配对Runtime和产品pin。
Vulkan粗关闭可拒绝可选dedicated MAP_SHARED导入，保留普通分配路径，不承诺关闭后所有
可选能力仍存在。CPU区域/融合选项变化按既有语义撤销旧代码缓存。

**存储禁止直接降级旧writer/reader**：WAL02/v5镜像需要相容的新读取器；保留备份及升级的
读取/恢复支持，优先前向修复或验证后的选择性回退，必要时走验证过的导出/导入。
不截断WAL强制打开，不恢复StrictPerOp。普通磁盘操作不逐次fsync；显式guest同步、
O_SYNC/O_DSYNC、阈值checkpoint和有序最后owner关闭才承担持久化边界。普通guest FD close
不是新刷盘边界。完整sync和目录清理仍有真实成本。

## 验证边界与资料位置

每个语义阶段的源/产物哈希、四轮原始样本、初版失败、负控制、CPU/RSS和回退限制位于相应
回执及其manifest。6C只有测试结构变化，以正文哈希/精确重建、双宿主编译和定向运行验证，
复用6B四产品/iOS与未变生产代码的计时，不重复完整CPU/网络/GPU验收。
最终memory全目标严格lint不再保留例外；571项conformance命名空间未减少。

Apple原生JIT未编译，Apple相关测试是解释器/fallback证据；Linux JIT是真正AArch64原生路径。
MacHVF/LinuxKVM产品检查不代表软件CPU性能验收。Linux是现有Lima VM，和Apple共用物理宿主；
测试期间两宿主不并行跑计时/构建。iOS device/simulator是编译检查，没有新的真机安装或
设备性能验收。TSan只覆盖可仪器化Rust/std路径，不能声称完全覆盖asm字节访问。
B5注册查表<10ns与历史完整信号往返分别保留，不把未证实的“物理下限”当作通过依据。
旧memory-hot和neutral用例同时保留，也未把双峰现象归因于尚未证明的硬件机制。

后续优先缺口：共享原子/普通写统一的零RMW契约、可靠页级写观察、typed native continuation、
Apple hostfs与原始共享读回退、gzip应用目标、录制+5%/submit50×门槛，以及全局算术审计闭合。
这些是下一轮明确输入，不属于本轮已经通过的结论。
