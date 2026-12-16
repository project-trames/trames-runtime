# 两种部署共用 ELF 映射计划

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

实现提交 `ab4d9bb2`。

## 实现范围

- 从 Hosted 装载器抽出 `trames_execution::elf::LoadPlan`。依据 [Linux ELF 装载路径](https://github.com/torvalds/linux/blob/master/fs/binfmt_elf.c)，后续 PT_LOAD 可以覆盖同一映像内的页。按程序头顺序计算保留下来的文件范围、部分页补零和整页 BSS，避免暂存被覆盖的页。正常有序且不重叠的段直接追加，不逐页建立规划表。
- Hosted 保留原始 Memory 映射及其缺页恢复进度。ARM 动态 Guest 删除独立的重叠和权限拒绝循环，归档文件按需缺页，可写文件继续按原身份和版本分段暂存。只写段保留原始报告权限，已暂存的只执行页也经过原页表权限转换。
- 用户程序按 ELF 权限装载。EL1 自身的映像检查和用于小型启动测试的固定窗口保持原策略。

## 验证

- macOS 与 Linux ARM64 各 23 项定向测试通过，含 1,024 次顺序页覆盖与逐页参考结果的对比、Hosted 文件中段替换、两侧保留、部分页补零、权限、读取恢复及取消。
- 同一批 ELF 在原生 Linux 通过 6 项，在 HVF 和嵌套 KVM 的 ARM 动态 Guest 各通过 12 项，包含覆盖后的数据、只执行、只写、不可访问、可写可执行段，以及 exec 替换、错误机器类型回滚和冷读取。在 HVF 额外检查 Alpine BusyBox 的有效标志 7 和无效标志 8。
- 两种裸目标的 trames-elf 检查、amd64 裸目标内核检查、执行边界审计通过。ARM 镜像检查 361,264 条指令，未见 hypercall。

## 未覆盖范围

映射计划已共用。ARM 动态 Guest 的 ELF 地址窗口、存储暂存与页表安装仍由原后端负责。尚未验证 Windows WHPX、多 vCPU 动态 Guest 与完整 gVisor。
