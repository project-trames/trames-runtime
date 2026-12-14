# AArch64 Guest 多线程进程与 code-server 服务

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

代码 `15da83bd`。修复了[上批服务镜像](common-kernel-guest-arm-service-image-20261215.md)中多线程 Node 创建子进程返回 EAGAIN 的问题。HVF 与嵌套 KVM 均能用发行包自带的 Node v24.21.0 启动另一个 Node，取回版本并回收子进程。HVF 上的原版 code-server 4.141.0 已能从 Guest 内的 Unix socket 返回工作台资源。

## 进程、线程和等待

- [线程组](../../guest/aarch64/schedule/family/groups.rs)独立分配进程身份、地址空间和任务槽。动态单 vCPU 配置仍有四个地址空间，任务槽从 16 扩至 32，文件、终端、管道、poll 和 epoll 的等待位图同步扩展。静态 ARM 和 amd64 仍限制为 16 个任务。
- [进程记录](../../guest/aarch64/schedule/family.rs)保存父进程 TGID、创建者 TID 及不可复用的子进程身份。普通等待可跨线程，`__WNOTHREAD` 限于创建者。创建者退出时转移等待权。多个等待者被唤醒后在自己的地址空间重新选择事件，避免重复回收。vfork 单独保存借用来源和调用线程，子进程 exec 或退出时只释放该调用者。
- [信号路由](../../guest/aarch64/schedule/family/send.rs)对每个匹配的进程选择一个接收线程。组退出唤醒可中断的等待者，由各线程清理原有登记，在途存储操作等待完成。最后一个成员退出才发布进程状态、回收地址空间。原生 Linux 对照确认，组长先执行 `exit(37)`，最后的线程执行 `exit(42)`，父进程得到 42。显式组退出和致命信号优先。
- [调度器](../../guest/aarch64/schedule.rs)在恢复地址空间后开始计算新任务时间片。动态配置持续竞争时的普通基准时间片从 250 微秒改为 2 毫秒，首次竞争仍沿用短抢占。开发期间的嵌套 KVM 三进程诊断中，两个时间片配置各跑一次，地址空间切换计数分别为 67,971 和 9,232。两次都触发了应用握手超时，无法据此判断正常负载的性能收益。
- 仍要求执行 execve 的进程只剩一个线程。已覆盖多线程父进程 fork 后由子进程 exec。原进程仍有兄弟线程时直接 exec 仍返回 EAGAIN。动态多 vCPU 尚未接入这组单 CPU 状态。

## 服务实测

[客户端](../../tests/abi/guest/arm_code_client.js)作为 Guest PID 1 启动原版服务包装进程，包装进程再启动服务子进程。三个进程均使用发行版 Node。请求只走 Guest 内的 `/tmp/editor.sock`，未开放宿主端口。HVF 的整数版、SIMD 版及 SIMD 寄存器破坏测试版均有 2 次进程创建、2 次 exec，最终状态均为 `0x4d350000`。

| 请求 | 三次 HTTP 状态 | 每次响应字节 | 校验 |
| --- | --- | ---: | --- |
| /healthz | 200 | 38 | 状态和心跳字段 |
| / | 200 | 5,718 | 从返回的 HTML 提取脚本地址 |
| workbench.js | 200 | 20,168,531 | 与发行包文件逐字节一致 |
| /manifest.json | 200 | 858 | 应用名为 code-server |

运行器记录的三次整段执行时间分别为 518、531、561 毫秒，包含启动、四个请求和文件比对。每种构建仅一次，不能据此选择 SIMD 策略。客户端完成后终止测试实例。尚未验证浏览器渲染、WebSocket、工作区编辑、持久化、长时间运行或 Windows WHPX。

日志出现 `uv_interface_addresses` 错误 97 和 SQLite `SQLITE_IOERR_LOCK`，应用尝试回退存储。ENOSYS 位图包含 fcntl（25）和 libuv 探测的 io_uring_setup（425）。下一步按文件锁整体补足锁所有权、冲突、等待和释放语义，并单独验证网卡枚举。

**嵌套 KVM 的服务验收未通过。** 最终整数镜像直接运行原版服务，已完成一次进程创建和一次 exec，16.30 秒后返回 `0x4d350001`，输出 `error timed out`。发行包的 `out/node/wrapper.js` 为父子握手设置了 10 秒超时。加入 PID 1 客户端的最终运行触发 30 秒测试看门狗，诊断区无输出。两者的 ENOSYS 位图都只有 425。还需分开测量子进程加载、调度等待与 IPC 交接耗时，不能将问题直接归因于某个系统调用或虚拟化后端。

## 回归与复现

- [线程组探针](../../tests/abi/guest/arm_family.c)六组原生 Linux 对照覆盖高槽位管道唤醒、反复 fork 和组退出、组长先退出、等待权转移、竞争回收、pidfd 停止与继续、信号终止和工作线程 vfork。每端三种镜像合计 18 次。另有 21 次 Node 运行及 3 次 code-server 版本查询。
- 每端完成 1,923 次原有动态回归、30 次稀疏地址与调度回归，另测固定地址 ELF、归档上限、D-Bus、Alpine、管道和终端。systemd 每端三次服务验证、30 次主动关机和 30 次读回。单独常驻 PID 1 仍由默认五秒看门狗结束，ENOSYS 记录为 bpf（280）。
- 六种 ARM 镜像通过指令与布局检查。两端完成静态多核、抢占、向量破坏检测和每端八次快照恢复。共享队列另编译了 amd64 线程和 SIMD 多核并行镜像，未重跑 amd64 应用。

按[上批说明](common-kernel-guest-arm-service-image-20261215.md#回归与复现)生成服务文件清单。重建带 GUEST_STORE 的运行器、镜像以及 arm_sysctl.c 和 arm_family.c 探针。指定服务测试环境变量后仅普通可写卷的非交互运行器看门狗延长至 30 秒，应用超时不变。使用全新输出路径和空白测试卷。原生对照只在 ARM64 Linux 加 `--native`。

```sh
a=target/aarch64-unknown-none-softfloat/release
python3 -B tests/abi/guest/arm_family.py "$runner" "$root" target/family-probe "$a/arm.ram"
python3 -B tests/abi/guest/arm_code_service.py --client "$package" target/service-files "$root" "$a/arm.ram" target/client.ram
TRAMES_GUEST_SERVICE_TEST=1 TRAMES_GUEST_TIMEOUT_REPORT=1 "$runner" target/client.ram --store target/client-disk 8192
```

检查 RESULT 和十六进制 OUTPUT。运行器进程退出码为零只说明虚拟机返回了结果。
