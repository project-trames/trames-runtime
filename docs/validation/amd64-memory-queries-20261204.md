# amd64 映射查询、advice 与写回能力

2026-12-04，独立 `research/amd64-kvm`。前置状态：Debian 包安装和审计完成，
Python 3.13.5 在 mmap.flush() 返回 ENOSYS；Node v20.19.2 的应用用例触发
shared madvise 分支 `original mapping capability` panic。版本显示成功不等于应用通过。

原因与修复：

- amd64 原始 msync 26 未路由到共享写回 227；现在接入原 retained 资源写回，
  flags 按 Linux int 截断，raw entry 保留供 seccomp/trace。mincore 27 与 madvise 28
  也用于 solo 入口；Session 原路由 232/233 不变。
- X86_64UserMemory 原先没有转发 validate_mapped/resident/prepare_sync/advise_fork/
  range_locked/numa_mode_at/mapping_owner，丢失了原 Memory/View 的可选能力。
  现在保留真实提供者能力：View 对结构修改仍返回 None，原 mm 完成该修改；缺失
  能力的嵌入仍在副作用前 defer，不伪造成功。查询不 fault-in 或新增 guest RAM。
- msync/mincore/non-discard madvise 通过原 CpuMemory::user_pointer 选择地址处理；
  不再无条件使用 ARM top-byte stripping。amd64 映射范围在原用户视图边界拒绝，
  不把带高位地址当成低位映射。discard 路径使用既有 A::mapping_address/fits，ARM
  mapping_fits 编译为恒真，原地址/错误处理保留。

所有选择均为编译期泛型，未添加运行时 ISA 分派、新锁、协调线程或软件 CPU。
原权限、COW、映射 journal、writeback resource lifetime、取消与唤醒保持不变。

定向验证：

- Memory user ABI 5 项通过，包含原始 Memory 与 View 的能力、锁页/NUMA 元数据、
  residency、不分配观察页、原 mm custody、非法地址不改变底层 bytes/policy。
- Linux 默认 ARM 与 guest-amd64：各 30 项 ABI、4 项共享查询、8 项原写回资源/
  取消/错误/关闭测试通过。原“unsupported 28”测试改用仍未接入的 29；madvise
  已实现，不能继续期待 ENOSYS。
- 原生 Linux oracle 通过：匿名/共享/private COW、msync flags 截断与 EINVAL、
  锁页 INVALIDATE EBUSY、tagged mapping ENOMEM、mincore bitmap、普通/hugepage/
  dump/fork advice、DONTFORK 后子进程 mincore ENOMEM、DONTNEED 真正清零。
  同一 ELF 会在 Linux 产品仓库的 KVM Session 做对照，不能用原生结果代替硬件验收。
  原生 service 28ms、CPU 16ms、peak 1.7M、swap 0B，产物在 Mac 编译。

Linux 产品保存固定 Runtime pin、完整构建与 PVE 日志、Python/Node 重试的实际
退出结果。此处未声称应用验收已通过，最终结果需以该批记录为准。
