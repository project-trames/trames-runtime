# 第 435 批 · 通用内核 Vulkan 提交与离屏读回

2026-12-18，起点 `f60a6c47`。四核、512 MiB、Release。AArch64 HVF 和同一份 amd64 Guest 在 KVM、WHPX 上完成了原 ICD 指令入口到真实驱动的计算调度、缓冲区写入、栅栏等待、读回与销毁。设备目前由验收监控器显式授予。产品默认配置、窗口、整帧性能与 Firefox 尚未验收。

## 实际测量

[用户程序](../../tests/abi/guest/session_gpu.c)使用 ICD 的真实调用编码和参数格式。先编译空计算着色器，释放着色器对象，随后复用管线、命令池、命令缓冲区、内存和栅栏。每轮一条 tape 含绑定、dispatch、256 次独立填充、屏障和结束录制。8 轮共校验 2,048 个 32 位值。计算调度验证命令与管线寿命，数据来自填充命令。首次映射 128 KiB，修改最后一个字后解除映射，再映射核实尾部。后半程保持映射跨提交并逐轮读回。驱动提交返回后仍要等栅栏。

| 后端 | 样本 | GPU 通道调用 | 异步任务复查 | 上行字节 | 下行字节 | Session 耗时 |
|---|---:|---:|---:|---:|---:|---:|
| HVF，项目版 MoltenVK | 10 | 109 | 9 | 663,024 | 281,472 | 中位 15.875 ms |
| HVF，普通 MoltenVK 加载器 | 1 | 142 | 1 | 675,312 | 281,472 | 22.440 ms |
| KVM，Mesa lavapipe 软件设备 | 1 | 120 | 1 | 665,952 | 281,352 | 96.624 ms |
| WHPX，Windows Dev 系统 Vulkan | 1 | 109 | 1 | 662,832 | 281,552 | 520.279 ms |

各次均为 8 次 tape、8 次队列提交、0 次报告设备丢失，用户程序退出码 0。项目版 HVF 十次耗时 15.321 至 17.844 ms，通道计数一致。禁用授权后原探针以 SIGILL 退出，状态 132，无宿主 GPU 设备。两台远端的临时测试目录均已清理。KVM 临时解包 Mesa 25.0.7，未更改系统驱动。

计数覆盖完整进程，包括创建、控制、查询、拆分载荷、结果读取和销毁。每条 tape 260 个 Vulkan 操作只用一次录制通知。字节数统计双向记录及记录头，排除固定控制包、VM 内复制和显存内部流量。异步复查统计设备任务的 POLL，普通加载器的栅栏状态查询算控制调用。项目版支持事件栅栏，普通驱动沿用 ICD 的休眠退避。加入完成位图前，管线编译和 8 次栅栏共观察到 18 次 POLL，改后为 9 次。两版映射压力不同，仅比较复查次数。

Session 时长包含启动、初始化和销毁。Windows 为独立冷启动样本。各平台硬件和驱动不同，缺少同机 Hosted 配对，不据此推导每帧耗时、桌面帧率或性能达标。

## 实现与边界

- [通用入口](../../guest/common/cpu.rs)只在授予设备时识别 ABI，原 Session 继续检查完整指令序列。amd64 在更新异常寄存器前处理调用。宿主继续使用原 Context、对象图、录制、队列、编译与回收逻辑。仅暂存通道关闭原生指针、外部缓冲区和虚拟呈现能力。
- [板级适配](../../guest/common/gpu.rs)独占每个 vCPU 的主管态传输窗口。监控器固定地址与范围。每次交还窗口后才能写下一段，宿主在收齐输入后执行一次，结果分段读回。窗口最多 68 KiB，大请求可跨窗口，传输预算随 RAM 授予量变化。当前同一 vCPU 同时只有一个传输事务，多个任务可以异步在途。尚未实现多个独立请求共用一次通知的提交环。
- [通用传输层](../../crates/trames-vulkan/src/transport.rs)把用户地址视为记录的键，宿主只接触已授权的快照，按顺序返回写入记录。Guest 通过原用户内存接口写回。宿主先订阅再检查任务，回调仅置位并通知。Guest 在提交前采样代数，订阅后本地复查。共享同一通知位只会触发额外复查，任务仍由上下文和票据定位。没有额外轮询线程。监控器销毁前停用回调。
- 88 项 Vulkan 默认库测试通过，36 项默认忽略。另用项目版 MoltenVK 运行 8 项相关硬件回归，覆盖跨队列依赖、异步读回、取消、对象归属、上下文解锁、快照和图像寿命，全部通过。传输单测覆盖分段乱序、换主、重复读回、越界、关闭后旧票据和重叠写入。尚未注入真实驱动复位或 GPU 挂起。
- 输入快照目前覆盖探针所需计算和传输路径以及部分描述符、提交和录制调用。尚未覆盖完整图形管线与 WSI。同步点还会暂存该设备所有活动映射，下一步要按原后端的资源依赖缩小范围，并验证用户内存写回遇到缺页、取消和设备重置时的一次性完成。窗口验收还需图像租约、显示授权、同机 Hosted 配对和实际呈现时间戳。

## 复现

在 Runtime 根目录构建已有的四核 Session 内核和监控器。构建 Rust 静态库时，使用项目版 MoltenVK 需要先将 `TRAMES_MOLTENVK_STATIC_DIR` 指向含完成回调的本机构建目录。普通加载器可用 `TRAMES_VULKAN_LIBRARY` 和 `VK_DRIVER_FILES` 指定驱动。

```sh
cargo build --locked --release -p trames-vulkan --example session_gpu
cargo test --locked --release -p trames-vulkan --lib
cc -O2 -pthread -DSESSION_BOOT -DSESSION_GPU -Wl,-dead_strip \
  -framework Hypervisor -framework Metal -framework IOSurface -framework QuartzCore \
  -framework IOKit -framework AppKit -framework CoreGraphics -framework MetalPerformanceShaders \
  -framework Foundation -framework CoreFoundation -framework CoreVideo \
  tests/abi/guest/arm.c target/release/examples/libsession_gpu.a -lresolv -lc++ -o target/gpu-monitor
codesign --force --sign - --entitlements tests/abi/guest/hvf.plist target/gpu-monitor
python3 -B tests/abi/guest/session_gpu.py "$KERNEL" target/gpu.ram --monitor target/gpu-monitor
```

amd64 可先用同一脚本省略 `--monitor` 打包。Linux 链接 `kvm.c`、对应目标的 `libsession_gpu.a`、pthread、dl 和 m。Windows 用 MSVC /MD /W4 /WX 编译 `whpx.c`，链接 `session_gpu.lib`、WinHvPlatform 和原监控器系统依赖。两者均定义 `SESSION_GPU`，运行时显式设置 `TRAMES_SESSION_GPU=1` 并传入 `gpu.ram --capture 25`。同时检查 CAPTURE 和 GPU 统计，监控器自身退出码不能代替用户程序结果。
