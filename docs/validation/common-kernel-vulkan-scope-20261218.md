# 第 436 批 · 按 Vulkan 资源依赖暂存映射

2026-12-18。接续 [Vulkan 写回重放修复](common-kernel-vulkan-reply-20261218.md)。Runtime 基线为 `eefdc640`，Windows Dev 基线为 `0d8a3fb2`。本批 Windows Guest 镜像 SHA-256 为 `b5ff9c24eeca67da28e6ff716515ec82f4010817a32c741a3bc10cfed67780f6`。

## 工作量从哪里来

原来的 [Guest 通道](../../crates/trames-vulkan/src/transport/guest.rs)在 QueueSubmit 和栅栏查询等操作前逐个复制设备的活跃映射。即便没有命令缓冲区，提交仍可能包含数 MiB。监视器收到数据后才按 [一致性范围](../../crates/trames-vulkan/src/backend/coherent.rs) 找出需要同步的部分。前面的整份快照分配、读取和窗口分段已经发生。

[监视器](../../crates/trames-vulkan/src/transport/host.rs)在 OPEN 上通告可选的 PLAN 查询。原监视器仍使用原有完整快照。显式映射、取消映射、刷新和失效继续按调用中指定的分配和区间执行。隐式同步按以下流程处理。

1. Guest 首先固定命令及嵌套输入，再用相同的设备上下文做[范围查询](../../crates/trames-vulkan/src/backend/staging.rs)。[原后端](../../crates/trames-vulkan/src/backend.rs)的资源捕获同时用于查询和真实提交，包含当前描述符、次级录制、设备地址和绑定区间。还覆盖在途描述符更新、时间线、事件、同步和异步等待、主机图像复制。查询不会提交队列、消费完成、修改同步基线或登记工作。
2. 查询只返回分配编号、区域索引、偏移和长度。[Guest 验证](../../crates/trames-vulkan/src/transport/snapshot.rs)每段仍属于当前设备的有效映射。图像输入行从原始区域记录解析地址，跳过行间填充。与参数重叠时，以先前捕获的命令为准。
3. 正式调用仍执行完整校验。页面等待期间不保留图形后端借用，轮询时按当时未完成的生产者和未读回区间重新查询。下载仍带当前 CPU 数据以保护未提交的写入。查询不可用时由原处理路径判定结果。已接收的设备命令继续沿用原结果写回机制。

范围查询增加一次请求，命令记录可能传输两次。仍需搬运资源绑定覆盖的 CPU 区间，包括区间内未变化的字节。跨命令合并、驻留资源的增量同步、直通映射和交互延迟仍需分别评估。

## 正确性

[计算探针](../../tests/abi/guest/session_gpu.c)将不相关的映射整页设为 PROT_NONE。在分配足够大的情况下，另将当前分配末尾一页设为 PROT_NONE，恢复后核对哨兵值。覆盖旧提交格式、批量提交、读回、映射重建与释放。仍要求 8 轮、2,048 个值全部正确。沿用 [窗口探针](../../tests/abi/guest/session_wayland.h) 在 fork 后首次写入取图结果。

- macOS 上 Vulkan 库测试 99 项通过，36 项默认跳过。使用模拟器附带的 MoltenVK 动态库显式选择 8 项 Hosted 硬件测试，3 项通过，另 5 项在创建缓冲区时报告缺少主机外部内存支持。使用项目构建的 macOS MoltenVK 静态库，原 8 项以及同步、图像复制和异步读回共 11 项通过。另加[硬件范围测试](../../crates/trames-vulkan/src/backend/overhead_tests.rs)，验证四种提交格式、重复查询不消费读回、预算不足、重录后移除原依赖，测试通过。
- 四核 HVF + Metal 和 Linux amd64 KVM + Lavapipe 均通过计算与窗口测试。两端各有 8 次实际计算提交、8 份录制，均无设备丢失，窗口校验值均为 26292105040896。两端使用相同的通道和图形依赖代码。
- WHPX 使用 Windows Dev、RTX 4070 SUPER、4 个 vCPU、4096 MiB、原有 Alpine 和 Debian 环境，逐个启动。两套系统均通过计算、窗口和 GLES 256 像素读回。

## 交付边界

[第 440 批评审](common-kernel-review-440-20261218.md)保留了同机滚轮原始分段、故障和首页诊断。Debian 的候选会话上传从约 4.01 GB 降到 0.694 GB，页面回调到场景仍需约 419 ms。工作量不同，不能由两次会话推断性能收益。两发行版在首页还遇到过驱动入口 SIGILL，故本轮将范围优化和[第 441 批入口恢复与回归](common-kernel-entry-441-20261218.md)一起验证交付。Hosted 仍为默认。异步批量提交、资源驻留与共享内存策略按[实施计划](../roadmap/common-kernel-guest-devices-20261218.md)后续批次执行。
