# 第 441 批 · 并发取指、非法指令和设备结果写回

2026-12-18。接续[第 440 批评审](common-kernel-review-440-20261218.md)。Runtime 文档基线 `ada628d4`，上次代码基线 `eefdc640`。本批合入[按 Vulkan 依赖暂存映射](common-kernel-vulkan-scope-20261218.md)和入口修正。默认内核仍为 Hosted。

## 故障与修正

原始 WHPX 现场中，Alpine 的 firefox:gl0 和 Debian 的 Renderer 都在 libtrames_vulkan_icd.so 的 UD2/TR 入口报告 #UD，文件偏移分别为 0x2a5cc 与 0x2a6bc。硬件进入内核后，软件还要从可执行页读出标记并确认整个调用桩。并发读取可令取指暂时返回 Pending。旧代码丢弃错误，按字节不符处理。受控实验复现了这一机制。原现场没有逐次记录失败的取指，无法倒推出每次异常的确切原因。

- [执行层](../../crates/trames-engine/src/native.rs)统一识别 amd64 调用槽。Hosted KVM 和 WHPX 共用一个异常状态处理函数，Guest 在导入硬件异常前使用相同的字节判断。等待保留原 PC、逻辑异常状态和原页等待对象，由已有任务队列唤醒，醒来再校验。
- [注册表](../../crates/trames-accel/src/native.rs)同时覆盖两种 ABI 的完整指令、页身份、跨页和缓存校验。读不到标记尾部的永久错误仍是原来的非法指令。完整前缀不符时，[Session](../../crates/trames-session/src/profile.rs)在 amd64 使用原有的 Linux #UD 分类和信号帧，保留 RIP，设置 trap 6、错误码 0 和 ILL_ILLOPN。AArch64 继续使用原有异常语义。
- 入口等待发生在设备操作之前。设备已接受请求后，沿用[结果写回](../../crates/trames-vulkan/src/transport/reply.rs)的进度记录。复用本轮 Vulkan 既有通过结果，覆盖提交不重放、分片只接受一次、逐条写回恢复、取消和永久错误。新窗口测试继续在 fork 后写回取图结果，核对三帧颜色和一次提交。
- 执行线程的异常日志增加 `disposition=queued` 或 `disposition=fatal`。前者只说明信号已交给队列或跟踪器，后者表示内核已请求退出。另行记录 Firefox 主进程退出码。单看内容进程的高地址 #UD 无法确定原因或判断主进程是否崩溃。

## 受控复现

四个 vCPU、512 MiB。固定一次查询加三条调用线程各 1,500 次，交替使用程序正文和跨页 RX 调用桩。另一个线程通过管道反复读取三个可执行页。[增强探针](../../tests/abi/guest/session_gpu_entry.c)还核对三个页均参与过、每次查询都写回布尔值，amd64 另验错误标记、错误前缀、标记尾页未映射三类 SIGILL 的信号帧并实际返回。可用 [session_gpu.py](../../tests/abi/guest/session_gpu.py) 的 `--entry --monitor` 模式复测。

| 运行环境 | 用例 | 结果 |
|---|---|---|
| 原生 Linux amd64 | 跨页 UD2 默认处置、两次信号返回 | -4、0 |
| KVM amd64 | 同一组 [UD2 测试](../../tests/abi/guest/amd64_session.S) | 132、0。监视器的 132 为 128 + SIGILL |
| KVM 旧镜像 | 原探针 | 132、132、0。设备通道分别退出 1562、775、4503 次 |
| KVM 中间候选 | 当时配套的探针 | 0。探针哈希不同，单独记录 |
| KVM 本批 | 从旧镜像提取的相同 ELF | 3/3 通过 |
| KVM 本批 | 增强探针，与关闭 GPU 授权的对照 | 5/5 通过。关闭授权时 132 |
| KVM + Lavapipe | 计算和窗口 | 8 份录制、8 次计算提交。窗口校验值 26292105040896，提交 1 次。均无设备丢失 |
| HVF AArch64 + Metal | 增强探针、计算和窗口 | 3/3 通过。8 次计算提交，窗口 1 次提交，校验值 26292105040896，均无设备丢失 |

KVM 本批八次和 HVF 三次并发运行每次得到 108024 字节回复，与 4501 条各 24 字节的记录一致。每次 GPU 通道退出 4503 次，包含控制请求。退出数仅用于此次核对。设备命令的效果还要用实际提交和回复状态检验。macOS 上的入口、等待和寄存器测试 7 项通过，Linux amd64 Hosted KVM 和 Session Release 交叉检查通过。

### 镜像身份

| 内容 | SHA-256 |
|---|---|
| 旧镜像 | `99159e0cc4bfaeba090856688df725b334b681d1f49303caab1e754e587bb7fa` |
| 中间候选 | `a14d0494847aba85209aca79f92c0c11e55c4b680acdb7e8baf7e2e39da488e5` |
| 相同 ELF | `633bc963c701af15ac98847e019a16ba4d1ccfd2f21f064387782696d90ef8e2` |
| 新内核与相同 ELF | `87ab31f366f2ee1597099e528dcdd46a875d185ea529fadda3d4a6b701d62727` |
| 新内核与增强探针 | `9b163f0e2e6da81aa8dc2408e46e15dca5465112c408711fc77ff64b5562786a` |
| Windows Dev 4 GiB | `cd8c70f30d8fe3cea9e0b22d528b7c8cf3af56589311aee842b8ddcef4f60e51` |
| amd64 内核 ELF | `77c079bbf9cedb67b18d3be612d09ff1757695c9f35ac19150b32fdce13350cc` |
| AArch64 内核 ELF | `1dfb8a6352a90d94c38436e50fbeab37bcff6940cd75e4ba7f713bdb2276d9d1` |
