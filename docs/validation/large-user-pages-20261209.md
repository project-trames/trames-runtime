# x86 2MiB user leaves · 2026-12-09

基于Runtime0c98478d，WHPX性能方案Phase3B。
Tables新增map_user_2m/split_user_2m/unmap_user_range等可复用接口，VA/GPA对齐及物理
宽度验证与原4KiB路径共用。统一2MiB extent可用一个PS PDE，少一级PT/512个叶写。

局部map自动拆分；局部unmap使用带allocator的新范围接口。先分配并完整初始化512条
旧物理/权限叶，再发布PT指针；失败保持原大页。W/U/NX、A/D和cache/PAT属性保留，
large PAT bit12转换为PTE bit7。完整2MiB撤销无需分配；clear_users同时处理大小页并
保留supervisor映射。原4KiB unmap_user接口/现有KVM调用保持原用途；大页调用者使用
可拆分的范围接口。删除路径用固定深度索引，清空使用首项迭代，不逐页创建path Vec。

被替换PT/空父表进入原retired队列，直到transport实际Full-TLB ACK。Windows对旧大页
修改和PT退休都请求Full，取消不充当ACK；不加入额外全局锁、普通访存屏障或服务线程。
传输仍按停核/entry可见性约定访问自己的control pages。用户字节及计费/COW准入仍由
原Memory决定，不扩大RW权限来构造大页。CPUID/扩展FP状态属于后续阶段。

验证：Apple、Linux原生、Windows release页表库均10 passed（含新增5项）。
新增用例检查实际PS值/table_pages=3、512页membership、AD/PAT/NX拆分与邻页、单页
撤销、split OOM不改变旧PDE、整块撤销零分配、替换旧PT保留至ACK、supervisor保留、
错误对齐/物理宽度无部分准入。Apple all-targets strict clippy、产品workspace check通过。

Windows WHPX普通/profiler完整60 passed /1 ignored，strict clippy通过；真实vCPU
读取2MiB映射，再拆分/合并，取消时旧PT保留，实际monitor ACK后释放。既有局部
madvise/RO、旧root/journal过期的Sparse孔洞、fork/COW、byte gates/waiter与信号FP仍通过。
只读96页跨64KiB预映射、RW复用不扩大external epoch/不加载未驻留页由产品层回归覆盖。

Linux原生另跑现有单vCPU/2MiB RAM的KVM smoke：2次syscall roundtrip、寄存器/IRETQ、
supervisor #PF、pending IO通过。它核验原4KiB transport兼容，不冒充Linux大页硬件
执行、完整Linux Runtime或20核性能测试。没有在节点安装编译器或更改现有服务。

[源码SHA、三平台库测试、Windows全部回归、KVM兼容日志](large-user-pages-20261209/evidence.zip)。
Windows Firefox墙钟/完整profiler与配对pin随产品量化记录。共享Memory源码未变，复用
前阶段Apple366/Linux353/Windows318通过（各另3 ignored），未因文档重复运行完整验收。
