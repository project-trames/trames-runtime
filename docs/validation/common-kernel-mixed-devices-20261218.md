# 持久卷、显示和网络同时启用时的 Guest 退出审查

2026-12-18 · Runtime 基线 `cdd3ddc8` · [192 次启动的分阶段计数和镜像 SHA-256](common-kernel-mixed-devices-20261218.csv) · [路线图](../roadmap/common-kernel-guest-devices-20261218.md)

## 结论

在这组负载中，单核与四核的边界一致。内部线程交接、定时等待、信号、进程间传递描述符、生成随机字节和撤销映射都没有产生可归因于这些操作的监视器请求。这个判断限于本次负载和返回监视器的事件。没有统计虚拟化后端内部消化的硬件拦截，也没有证明所有生产路径都已清空。

三端各用 1 和 4 个 vCPU，分别跑 8 个探针的安装、直接重启、首次前台启动、再次前台启动。168 次内部任务测试中，152 次在运行阶段没有任何磁盘请求，其余 16 次均为 ARM 超时程序读取一个冷代码页。24 次真实文件操作作为正对照。所有非终止返回均能对上磁盘操作数。GPU 请求、显示帧和外部输出均为零，返回路径探针的校验结果由内存捕获。

| 再次前台启动 | 启动 | 任务运行 | 收尾 |
|---|---:|---:|---:|
| 随机数与 fork、Unix 描述符传递、系统调用与信号，各自 | 7 | 0 | 0 |
| 线程交接、解除映射，各自 | 10 | 0 | 0 |
| futex 超时 1 或 32 轮，KVM 与 WHPX | 10 | 0 | 0 |
| futex 超时 1 或 32 轮，HVF | 10 | 1 | 0 |
| 文件改名与检查点 | 7 | 14 | 1 |

### ARM 多出的一次读取

[ARM 线程探针](../../tests/abi/guest/arm_threads.S)的可执行段长 4528 字节，超时竞争的两个入口位于 0x1810b8 和 0x181138，均在第二个代码页。另用测试监视器记录请求参数，启动读取偏移 0 和 8192，运行期间对唯一程序对象 4 发起一次 READ_ONCE，偏移 4096、长度 4096。一次等待和 32 次等待的操作、字节与阶段计数完全相同。x86_64 程序布局不同，两端都没有这次冷读取。该请求需要实际文件内容。

### 两种启动路径

直接重启 TRAMESD1 时，[显示服务](../../crates/trames-vfs/src/ipc/display.rs)在持久目录替换上次遗留的两个失效套接字。实测清单包含 `/run/user/0/trames-xwm` 和 `/run/user/0/wayland-0`，打开日志并追加四次，收尾时发布清单、重置日志、关闭文件。比相同程序稳定的前台启动多 8 次返回，均在任务运行区间外。

TRAMESD3 使用[共用的前台挂载逻辑](../../crates/trames-distro/src/shell_boot.rs)，让运行期套接字留在 tmpfs。最小卷第一次建立挂载点仍会更新目录，后一次启动不再写盘。没有强行覆盖直接启动的自定义目录，也没有修改套接字替换或持久化规则。直接入口的运行目录策略仍待处理。

## 检验方式

- 仅在已有 `session_write_probe` 构建中按 vCPU 统计实际磁盘提交。在 [Session 运行边界](../../guest/common/session.rs)前后取总数，并在最后一次同步和析构结束后取最终值。没有为采样增加宿主通知。启动含加载程序、设备挂载和初始化，运行覆盖整个 `session.run`，收尾含同步及关闭。
- [验证器](../../tests/abi/guest/session_internal.py)分别核对 Guest 的三个阶段之和、监视器独立记录的各类磁盘请求、各核返回总和扣除每核一次终止。初版预期安装后收尾为零，实测存在必要的句柄关闭和目录写入。最终按阶段检查，单独对稳定前台启动逐个校验操作码。额外篡改三端样本的阶段、记录存在性、调用数、操作码、GPU 与显示计数，18 例均拒绝。
- HVF 和 WHPX 使用本机回环以太网流，检查收发帧数。KVM 使用隔离网络命名空间里的 vhost-net 与 TAP，检查对端无输出，不能据此排除内核内处理的空通知。终端连接保持到退出。返回路径探针需要捕获标准输出，单独不接终端。显示使用离屏呈现器，不涉及真实窗口吞吐。
- [组合监视器](../../tests/abi/guest/session_devices.rs)只将已有文件、网络与 GPU 测试适配器链接到同一个 Rust 运行时，没有增加产品驱动或第二套内核。Apple 与 Linux 编译了工作区示例。Mac 上交叉构建 Windows 的完整示例时，压缩库缺少 MSVC 头文件。改用临时 Cargo 清单编译同一入口及其直接依赖和工作区补丁，随后在 Windows Dev 链接并运行 WHPX。Windows 完整工作区示例构建仍缺验证。远端临时目录已清理。

复现时用 `arm_session.build(..., write_probe=True)` 生成相应 CPU 数的内核。构建 `cargo build --locked --release -p trames-session --example session_devices` 并链接相应监视器。共同定义 SESSION_GPU、SESSION_CONSOLE、SESSION_DISK 与 SESSION_DISK_STATS。HVF 增加 SESSION_BOOT 与 SESSION_STREAM，WHPX 增加 SESSION_STREAM，KVM 增加 SESSION_VHOST，运行时加 `--vhost`。

```sh
python3 tests/abi/guest/session_internal.py "$KERNEL" --monitor "$MONITOR" --persistent
```

本次没有覆盖外部事件持续到达时混合运行的应用，也未扩大为 Firefox 测速。硬件后端内部拦截与这些并发路径仍需要单独证据。
