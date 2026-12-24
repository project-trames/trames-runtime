# 固定配额大页、Guest 对象堆与 ARM64 SME

2026-12-25 在 Apple M6、12 核、24 GiB、macOS 27.0.1 上使用独立 Debian 13 副本验证。改动前 Runtime 为 cd8e4aad。未升级稳定版。

## 改动边界

- Hosted HVF、KVM 和 WHPX 通过同一个 `RootRead::export_fault_block` 入口选择计费方式。自动内存保留原有按宿主驻留量核算的原生范围。固定额度和 Guest 走 `export_charged_block`。仅在 2 MiB 边界的首个 4 KiB 页被写入、同一存储中前 16 页已驻留、整块为未占用的私有匿名 RW、没有 cgroup 内存控制和 userfault 接管时尝试。稀疏访问不满足条件时走普通缺页。
- 整块一次向进程和总预算申请 2 MiB，再把额度分给正常的 512 个普通页所有者。失败时退还未转交的额度和已经创建的页。发布时再次检查是否有其他页抢先到达。保护变化、移除、fork 和 COW 沿用已有页生命周期。成功后即便实际只碰了首个子页，预算也按整块扣除。局部解除映射会释放对应的逻辑额度，底层物理分配仍可被其他子页或未退休的硬件映射持有。
- Guest 只把连续、对齐、清零后的直接映射 RAM 装成 ARM64 L2 块或 AMD64 PS 叶项。第一帧保留整块的物理所有者。局部失效撤掉整个块，经过 TLB 失效和旧使用者退出后释放旧叶的持有权，其余地址可以按原页重新建立映射。普通任务访存无需宿主参与。
- `vendor/bomalloc/REVISION` 对应 project-trames/bomalloc 的 91812ef，保留两份上游许可证和源文件。清单展开工作区字段并省略测试和基准依赖。链接 `trames-host` 的 Hosted 桌面进程选择 BoGlobalAllocator。Guest 只链接无标准库的 core，由现有内存池提供段，每 vCPU 一份 Local，停放前归还本地缓存，回收压力下收集空段。页对齐分配保留原有页框路径。手机和平板的 Hosted 入口未切换进程堆。
- ARM64 Guest 逐 vCPU 检查 ID 寄存器与实际流式向量长度，取共同特性。仅启用 64 字节 SVL 配置。首次触发 SME 或 TPIDR2 访问时分配任务状态，保存活跃的流式 Z/P、ZA、SME2 ZT0、SVCR 和 TPIDR2，沿用既有 Linux 信号和进程语义。普通 SVE 和 FA64 不在这次开放范围。指令检查约束新增的保存与恢复序列。

## 正确性

| 检查 | 结果 |
|---|---|
| Mac trames-memory 库 | 647 通过，6 忽略。新增用例覆盖孤立写、失败退款、总量不足、部分释放、再用及 fork 隔离 |
| ARM 能力解码 | 4 通过 |
| Linux ARM64 虚拟机 | 新增配额测试通过，trames-host 与 trames-kvm 编译通过 |
| ARM64 / AMD64 产品内核 | 两种镜像链接和指令检查通过。AMD64 未实机启动 |
| WHPX | Mac 上的 x86_64-pc-windows-msvc 库交叉检查通过，未做 Windows 实机验收 |
| HVF 双 vCPU 内存池探针 | 两个 CPU 交叉分配、调整大小、释放并收集空段后回到初始用量，arm 和 threads 测试负载均按预期退出 37 |
| HVF Guest gVisor 内存专项 | 336 项中 335 通过。ShmTest.ShmStat 要求原生 Linux，跳过 1 项 |
| 大页生命周期 | 同一份 charged_block.c 的 Linux ARM64 ELF 在原生 Linux VM、Hosted 固定和 Guest 通过。包含部分 mprotect、打洞重映射、子进程改写和父进程逐页校验 |
| SME 上下文 | HVF Guest 和 Hosted 固定分别并发执行 16 份 arm_sme.S，通过流式向量、谓词、信号处理与返回、fork、128 次让出 CPU、矩阵和 TPIDR2 校验 |

重现时在 Linux ARM64 上用 `cc -O2 -Wall -Wextra -Werror tests/abi/guest/charged_block.c -o charged`。在支持 SME2 且 SVL 为 64 字节的平台上用 `clang -nostdlib -static tests/abi/guest/arm_sme.S -o bank`。两个测试均以退出码 0 表示通过。分配器探针使用 `tests/abi/guest/arm.py` 的 `--cpus 2 --boot-probe arena`。

## 同机微基准

最终构建结束后，三组各起 3 个独立进程并交错顺序。每进程 4 次，丢弃首轮，先取进程内中位数，再跨进程取中位数。单位为毫秒。64 MiB 私有匿名映射使用 2 MiB 对齐起始地址，每 4 KiB 写一个字节，两轮后卸载。全周期按每次原始时间相加再统计。另一个负载先写 1 MiB，再串行执行 128 次 fork、子进程写 16 个分散页和父进程等待，最后验证父进程数据。

| 模式 | 首次写 | 再写 | 卸载 | 映射到卸载 | 128 次 fork |
|---|---:|---:|---:|---:|---:|
| Hosted 自动 | 4.071 | 1.306 | 0.380 | 5.740 | 24.047 |
| Hosted 固定 24 GiB | 5.812 | 1.356 | 1.558 | 8.728 | 24.397 |
| Guest 固定 24 GiB | 3.895 | 0.093 | 1.834 | 5.897 | 29.539 |

上轮同机记录中 Hosted 固定 24 GiB、Guest、Hosted 自动的首次写分别为 25.787、13.74、4.229 ms。上轮首次写使用单进程，映射起址也可能不同。这次同时更换了堆、块映射和指令集，不能为各自拆分贡献。Guest 的首次写收益没有延伸到卸载和 fork，固定额度下仍有普通页元数据成本。这里没有长时碎片和峰值物理驻留结论。

## Geekbench 6.7.1

两组本轮测试均为同一 Mac、12 核、配置 24 GiB、同一 Debian 13 的 Linux AArch64 Preview 程序及工作负载。按 Guest、Hosted 顺序各跑一次，交流供电。原生和上轮成绩直接复用。原生使用 macOS 二进制，跨系统差异包含用户态库和工作负载实现。

| 组别 | 单核 | 多核 | 单核相对原生 | 多核相对原生 |
|---|---:|---:|---:|---:|
| [原生 macOS](https://browser.geekbench.com/v6/cpu/19635185) | 4,400 | 20,266 | 100.0% | 100.0% |
| [上轮 Hosted 自动](https://browser.geekbench.com/v6/cpu/19635215) | 4,282 | 18,630 | 97.3% | 91.9% |
| [上轮 Guest](https://browser.geekbench.com/v6/cpu/19635225) | 3,991 | 15,414 | 90.7% | 76.1% |
| [上轮 Hosted 固定](https://browser.geekbench.com/v6/cpu/19635257) | 4,062 | 15,722 | 92.3% | 77.6% |
| [本轮 Guest](https://browser.geekbench.com/v6/cpu/19635369) | 4,333 | 16,795 | 98.5% | 82.9% |
| [本轮 Hosted 固定](https://browser.geekbench.com/v6/cpu/19635377) | 4,086 | 16,555 | 92.9% | 81.7% |

| 分项 | 上轮 Guest | 本轮 Guest | 上轮 Hosted 固定 | 本轮 Hosted 固定 |
|---|---:|---:|---:|---:|
| 单核 HTML5 Browser | 4598 | 4566 | 4576 | 4187 |
| 单核 Photo Library | 3526 | 3881 | 3858 | 3822 |
| 单核 Clang | 5143 | 5127 | 5069 | 4647 |
| 单核 Object Detection | 3288 | 6804 | 6550 | 6317 |
| 单核 Background Blur | 3573 | 4434 | 4412 | 4338 |
| 单核 Photo Filter | 4155 | 4990 | 3087 | 3942 |
| 多核 HTML5 Browser | 23698 | 24067 | 23467 | 20547 |
| 多核 Photo Library | 20082 | 19804 | 20161 | 20769 |
| 多核 Clang | 32943 | 32248 | 35324 | 31061 |
| 多核 Object Detection | 11996 | 14205 | 15454 | 15319 |
| 多核 Background Blur | 14349 | 17014 | 19738 | 16912 |
| 多核 Photo Filter | 8783 | 12669 | 5597 | 13225 |

本轮 Guest 单核和多核相对上轮分别提高 8.6% 和 9.0%，固定 Hosted 分别提高 0.6% 和 5.3%。Guest 单核目标检测为原来的 2.07 倍，Geekbench 在 Guest 中识别到了 sme-i8i32、sme-f32f32 与 sme2。固定 Hosted 多核滤镜明显恢复，Clang、HTML5 Browser 和背景虚化多核仍有回落。两轮之间同时改变了内核与堆，不能从总分推断 bomalloc 的单独贡献。

两次运行各采样 119 次，未观察到低功耗模式和温度告警。没有固定物理核心或隔离桌面负载。此次 Guest 多核比固定 Hosted 高 1.4%，仍低于上轮自动 Hosted，单次差距不能证明稳定领先。下一步应在同一份新版映射代码上隔离堆选择，对照多核图像、编译和进程创建，分别记录实际运行时间、调度等待和内存回收。
