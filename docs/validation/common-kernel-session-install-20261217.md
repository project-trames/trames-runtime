# 首次安装的发布时机与中断恢复

[通用内核计划](../roadmap/hosted-kernel-nostd-20261216.md) · 第 396 批 · 2026-12-17 · 代码提交 `356918d9`

## 磁盘生命周期

[第 392 批的安装流程](common-kernel-session-disk-20261217.md)要求调用者在失败后丢弃临时目录。原 VFS 在打开新卷时就会写出首次检查点，此时根目录尚未导入。监控进程中断后，单看正式清单是否存在可能把未完成的磁盘交给下一次启动。

- [Native](../../crates/trames-vfs/src/storage/native_store.rs)在私有目录的独占锁内确认新盘为空，创建并同步 `manifest.install`。原 VFS 的首次检查点和后续清单替换都落在该名称下。对象、日志、配额和同步继续由原存储实现管理。
- [Session](../../guest/common/session.rs)在归档导入、初始化策略、可执行文件装载及所需终端准备完成后，再同步一次 VFS。设备同步清单和目录，将临时清单在同一目录内改名为 `manifest`，再次同步目录。收到成功回复后才进入用户态。普通重开和内存盘不发起发布。安装期间按卷排除并发发布，正常运行绕过安装锁。
- 发布前中断会保留临时清单。[Hosted 入口及磁盘设备](../../crates/trames-vfs/src/storage/provider/device/host.rs)均拒绝打开未完成的安装，也拒绝再次初始化覆盖。保留内容供诊断，确认私有卷可丢弃后由所有者显式调用 `Vfs::reset_disk` 或对应的外置锁版本清理。改名后若同步失败或确认丢失，启动方应检查正式磁盘并按重开流程恢复，禁止重放安装。
- [设备协议](../../crates/trames-vfs/src/storage/provider/device.rs)版本升至 `TRMSDSK2`，校验新建和重开授权。内核和监控器需配套升级。已有正式清单和 WAL 格式不变。旧版已经写出正式清单的半成品没有新标记，本次无法追溯识别。

## 验证

[首次安装用例](../../tests/abi/guest/session_install.py)使用 Alpine minirootfs、四个 vCPU 和 512 MiB RAM。[测试监控器](../../crates/trames-vfs/examples/session_disk.rs)在提交请求前或提交成功且尚未写回回复时退出整个进程。故障开关只存在于测试程序。每次重开均使用独立进程且不再提供归档。

| 场景 | 预期与实际结果 |
|---|---|
| 截断最后一条归档记录、导入后找不到可执行文件 | 两种启动均返回明确的装载错误，只有临时清单，重开和覆盖安装均被拒绝 |
| 发布前中断 | 监控器退出 81，磁盘保持未发布 |
| 发布后丢失确认 | 监控器退出 82，重开成功，未发现原用户程序创建的 /ran |
| 程序正常启动并返回 37 | 安装已生效，重开后 /ran 内容为 started |

HVF、ARM64 嵌套 KVM、amd64 KVM 和 WHPX 均通过上述五种场景。Windows Dev 用 PowerShell 执行等价断言。四端又通过[原磁盘用例](../../tests/abi/guest/session_disk.py)的首次写入、WAL 尾部截断恢复、两次冷启动和数据摘要检查。第一次 ARM 运行暴露测试误把 ARM 监控器退出码当成 amd64，已分别要求 ARM 返回 2、amd64 返回 1 且都有 CPU 0 的 0xbad6 诊断。

- macOS 和 Linux 的存储测试分别通过 107 和 108 项，各忽略两个生成 iOS 样本的用例。覆盖首个检查点之前中断、导入中途 ENOSPC、重置与活跃租约、授权不匹配、重复发布、已有清单保护和 Hosted 双向重开。双架构镜像均通过链接与指令检查。
- HVF 另通过未授权设备、缺失磁盘和无盘启动检查。复用[第 395 批](common-kernel-session-default-20261217.md)的四份 Debian 启动输入，换入本批内核，用实时终端运行两次默认目标启动、关机和两次冷盘检查。四次退出码均为 0，两次启动均无失败任务。
- 这些结果覆盖监控进程丢失，尚未验证物理断电、设备缓存失效或所有宿主文件系统对目录同步的支持。本批未改变 Hosted 的普通建盘流程，也未改动独立旧板的存储路径。桌面、Docker、全量 gVisor 和性能验收仍待完成。

在 Runtime 根目录使用同架构内核和配套监控器运行。跨机测试可先用 `--images` 替换 `--monitor` 保存镜像，再在目标机传入 `--images` 和 `--monitor`。

```sh
python3 -B tests/abi/guest/session_install.py --kernel "$kernel" --rootfs "$rootfs" --monitor "$monitor"
python3 -B tests/abi/guest/session_disk.py --kernel "$kernel" --rootfs "$rootfs" --monitor "$monitor"
cargo test --offline --locked -p trames-vfs --lib -- storage:: storage_tests::
```
