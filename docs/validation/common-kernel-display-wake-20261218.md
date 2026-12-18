# 显示连接读空后的通知

2026-12-18 · Runtime 基线 `ab9ee533` · [逐次结果与四核内核摘要](common-kernel-display-wake-20261218.csv)

## 结论

已交付的数据在 Guest 内消费。连接刚建立或上一批数据已取完时，只要对端已登记通知，Guest 就能在本地返回 `EAGAIN`，直到收到就绪变化。这个原则适用于单核和多核，沿用同一个 VFS、AF_UNIX 和宿主合成器。没有添加驱动、轮询线程或新的内核分支。

原接口每次成功读取后都会把读端设为就绪。即使没有后续数据，也得再次进入宿主读取，拿到 `EAGAIN` 才能登记等待。首次建立连接时也要空读一次。

- [共享接口](../../crates/trames-shared/src/display_wire.rs)在 CONNECT、PIPE、RECEIVE 的空闲参数中携带可选请求和确认。两端都识别此约定才启用。旧端仍能按原有方式工作。
- [宿主合成器](../../crates/trames-wayland/src/device.rs)在打开读端或成功接收非空数据后，以一次零超时就绪检查判断还有无数据、挂断或错误。仅在读端为空且原有电平触发监听登记成功时确认。检查与登记之间到来的数据仍能触发通知。登记失败时保留已完成的读取和原有重试路径。
- [Guest 接口](../../guest/common/display.rs)记录请求前的通知序号。新端口的 ID 由宿主分配，创建前先保存所有读通知槽的序号。另一核在应答前收到通知时，序号变化仍可见。已有端口每次只取自己的槽。普通错误不再一律记作等待。
- 宿主仅通过 MAP 获得共享文件与表面的关联。Guest 在 MAP 前登记授权，在失败或宿主归还后删除。表面查询若在现有授权快照中找不到文件，可本地返回与原路径相同的 `EAGAIN`。找到文件仍要由合成器认证。测试程序特意用一个无关的 memfd 尝试创建表面，验证失败结果及输出句柄。

## 验证口径

[真实 Wayland 窗口用例](../../tests/abi/guest/session_wayland.h)使用标准协议、共享内存双缓冲、扩容、跨页内容、帧回调和缓冲区释放。Vulkan 用例还要在同一表面提交并展示 GPU 结果。每次核对三帧、首末像素、校验和 `26292105040896`、提交数和设备丢失计数。

表中总数为各 vCPU 运行返回次数之和扣除每核一次终止。逐次与原图形监视器报告的 `GPU exits` 核对。分类计数来自测试副本在 `session_gpu_submit` 返回时记录的 DISPLAY 操作号、返回值和第 16 个参数，未增加 Guest 请求。只统计进入用户态监视器的返回，不能推断虚拟化平台内部的所有硬件拦截。

| HVF 同机对照 | 非终止返回 | 跨界读取 | 其中空读 | 无关表面查询 |
|---|---:|---:|---:|---:|
| 共享内存，原版 | 40 | 21 | 11 | 0 |
| 共享内存，修正后 | 29 | 10 | 0 | 0 |
| Vulkan，原版 | 83 | 23 | 12 | 1 |
| Vulkan，修正后 | 70 | 11 | 0 | 0 |

HVF 每项重复三次，使用同一份用户程序。单独更新 Guest 或宿主的两种共享内存组合也分别通过三次，均保留 40 次返回。首次 Vulkan 基线没有指定本机 Vulkan 库，实例创建失败，未计入表中。配置已有 MoltenVK 后重测，前后使用相同配置。

| AMD64 修正后 | 非终止返回 | 跨界读取 | 其中空读 |
|---|---:|---:|---:|
| WHPX 共享内存 | 29–30 | 10–11 | 0 |
| WHPX Vulkan | 70–71 | 11–12 | 0 |
| KVM 共享内存 | 30 | 11 | 0 |

AMD64 每项重复三次。WHPX 相差的一次读取都拿到了数据。未测 AMD64 原版或本批 KVM Vulkan。Windows Dev 与 Linux 测试均使用独立临时目录并已清除。跨平台结果证明了这些用例的返回构成，不用于对比各平台速度。

复现时使用带写入诊断的四核 Session 和启用 `SESSION_GPU` 的监视器。HVF 另启用 `SESSION_BOOT` 并配置本机可用的 Vulkan 实现。下列命令校验画面与设备提交结果。若需逐次分类，在测试副本的 `gpu_submit` 内部、调用 `session_gpu_submit` 后，按当前 `Packet` 布局读取 DISPLAY 应答的 `operation`、`value` 和 `args[15]`。操作号 4 的返回值为 −11 时记一次空读，操作号 8 的返回值为 −11 时记一次未命中表面查询。

```sh
cargo test --release --locked -p trames-wayland --lib device::tests::
python3 tests/abi/guest/session_gpu.py "$KERNEL" "$TMP/window.ram" --monitor "$MONITOR" --wayland shm
python3 tests/abi/guest/session_gpu.py "$KERNEL" "$TMP/window.ram" --monitor "$MONITOR" --wayland vulkan
```

## 边界与后续

[独立测试](../../crates/trames-wayland/src/device.rs)覆盖旧接口、打开即订阅、部分读取、连续八轮重新登记以及最后写端关闭。旧宿主或登记失败时仍可能需要空读。显示端口和 GPU 上下文共享完成通知位，多个对象落在同一位时可能发生额外复查。[GPU 上下文](../../crates/trames-vulkan/src/transport/host.rs)按编号对 64 取模，零号位同时用于[共享页归还](../../guest/common/gpu.rs)。应继续核对混合负载中的通知来源，不能将单窗口的零空读外推为全局清零。
