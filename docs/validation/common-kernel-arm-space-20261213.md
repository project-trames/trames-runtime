# ARM64 KVM 与 HVF 共用地址空间

2026-12-13 · Runtime `dfc9566c` · [通用内核 M2](../roadmap/trames-kernel-tramix-20261213.md) · [上一批跨执行器测试](common-kernel-concurrent-20261213.md)

## 同一套状态

[SharedSpace](../../crates/trames-aarch64/src/space.rs) 把一份 TTBR0、原地址空间对应的 TLB 确认域、写授权集合和版本检查放在一起。ARM64 KVM 和 HVF 通过静态类型提供本机 VM、控制页、取消执行、指令缓存维护、错误转换和诊断。普通构建不持有诊断计数器。

- 版本、发布身份与大页模式全部匹配时直接复用。需要同步时只由实际获得准备权的线程处理，锁内复查一次。按映射变更区间筛选需要更新的写授权，释放授权表的读锁后才读取页表分块，避免与缺页路径出现反向锁序。
- 在线撤销先清除旧页表项，再移除范围内的写授权。在运行的 vCPU 须实际确认失效，已停止的 vCPU 必须在再次进入用户页表前执行规定的失效操作。旧物理页和控制页沿用原有的硬件确认与回收规则。
- 同步统计来自实际处理过的区间、页表项和授权，不为采样再次查询页表。HVF 诊断用例记录 32 次同步、21 次叶项检查、13 次撤销和 22 次分块检查。调度会影响次数，测试不依赖固定总数。

这次合并消除了两个后端对同一套 ARM64 策略的重复实现。页表仍在 Hosted 中维护。持续写授权仍沿用原有的保守脏页发布，不能把本次改动作为硬件精确脏位跟踪或 Guest 内核的性能结果。

## 稀疏页表回收用例

在旧提交 `cc91f200` 和迁移后的实现上，旧测试都在尝试在线解除单页映射时返回 `None`。原测试把三处不同子树各映射 4 KiB。[Memory::map](../../crates/trames-memory/src/lib.rs) 对不超过 64 KiB 的区域预建直接描述符，[在线编辑](../../crates/trames-memory/src/parallel/edit.rs) 对这些页要求收回视图。失败发生在页表回收之前。

[修改后的测试](../../crates/trames-kvm/src/aarch64/engine.rs) 对相同三个地址分别测试 4 KiB 和 128 KiB 映射，各只安装一个 4 KiB 叶项。小映射须拒绝在线操作，保留原叶项和代次，再收回视图、提交并解除映射。稀疏映射必须在线接受操作。两条路径都要保留原地址空间、推进失效代次、读回准确的缺页地址，最终映射数和待回收数均为零。没有放宽生产准入条件。

## 验证

Linux ARM64 上分别指定 `TRAMES_KVM_TRANSPORT=smccc` 和 `TRAMES_KVM_TRANSPORT=mmio`，各运行 16 个 KVM 硬件用例和 1 个共享撤销用例。两轮全部通过。复测时需要 4 KiB 宿主页和可用的 KVM。

```sh
cargo test --locked -p trames-kvm --lib --test revocation -- --ignored \
  --test-threads=1 joined_mapping_revocation anonymous_blocks block_writes \
  small_mapping_changes page_borrow cached_root_return multiple_live_working_sets \
  independent_executors interrupted_restore address_space_switch retired_mm_owner \
  sparse_table_retirement pure_tlbi twelve_native_peers no_present_arm_leaf a_private_upper_fault
```

Mac 上使用签名且具备 Hypervisor 权限的测试程序。10 个 HVF 硬件用例及普通、诊断两版撤销测试通过。12 个 vCPU 完成 96 轮并发修改，验证 31 个通用寄存器和 32 个 SIMD 寄存器。另有 9 个通用 ARM64 页表单元测试通过。

## 产品接入

Mac `1dfe3690` 和 Linux `1718c5ee` 均引用 `dfc9566c`。Mac 产品和 Linux ARM64 产品使用各自原有的锁文件通过构建检查。Linux 运行了 14 个单元测试和 3 个命令行测试，4 个依赖额外桌面环境的测试按原配置忽略。在 Linux 产品上分别运行 `trames probe --iterations 1000 --transport smccc --json` 和对应的 `mmio` 命令，两个结果中的 Runtime 提交与引用一致，各完成 1,000 次往返，权限异常、恢复、未映射异常和定时中断均通过。这是测试构建的功能检查，不用它评估发布版延迟。未执行 Linux 桌面图形验收或重新发布安装包。

Runtime 格式和项目边界检查通过。严格 Clippy 覆盖 Runtime 的 ARM64、KVM、内存三个 crate 的全特性配置，以及 Linux ARM64 上的 KVM 和 Mac 上的 HVF。单独对默认特性的 ARM64 crate 连带检查依赖时，内存层未启用的有序读写辅助函数触发了已有的死代码告警。没有为此放宽 lint 或改动访存路径。
