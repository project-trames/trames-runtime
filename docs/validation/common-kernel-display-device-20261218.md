# 第 436 批 · Guest 窗口接入宿主 Wayland 与 Vulkan

2026-12-18，起点 `dca5e72e`。同一个 Guest XDG 窗口已在 HVF、KVM 和 WHPX 上先后向原宿主合成器提交共享内存帧与 Vulkan 图像。验收监视器离屏消费合成器场景，确认图像就绪并回报呈现。尚未接入桌面产品的原生窗口、输入和物理显示，不能据此推算 Firefox 的帧率或与 [Hosted 窗口基线](common-kernel-window-20261218.md)的差距。

## 端到端验证

四核配置、512 MiB、Release。单进程客户端在一个执行槽上运行。时间包括创建连接、三次帧回调、Vulkan 初始化、提交、切换与销毁。不同开发机及驱动不做横向速度排名。

| 环境 | 通过次数 | 整个 Session 耗时 | 设备通道调用 |
|---|---:|---:|---:|
| HVF，AArch64，MoltenVK | 10/10 | 中位 50.573 ms，范围 50.385–62.459 ms | 每次 72 |
| KVM，amd64，Mesa 25.0.7 lavapipe | 1/1 | 129.103 ms | 74 |
| WHPX，amd64，Windows Dev 系统 Vulkan | 1/1 | 333.623 ms | 72 |

KVM 和 WHPX 使用同一个 RAM 镜像，SHA-256 为 `f741b30147cd9277ddf6f8a0bf8d73b40cda1c75e2556d67c660a4f7a23a2ef4`。KVM 临时解包软件驱动。两端都在临时目录执行并清理，未替换产品安装。`GPU exits` 包含显示命令和图形命令，未统计所有 VM 退出。

[Linux 程序](../../tests/abi/guest/session_wayland.h)通过 AF_UNIX 连接显示服务，读取注册表并创建 XDG 顶层窗口。它确认配置，交付 memfd，关闭 fd，等待池和缓冲区创建完成后才通过 MAP_SHARED 写入像素。两个 64×32 缓冲区从偏移 4092 开始，跨页交替使用三次。核对每次帧回调、缓冲区复用前的释放事件和三个场景共 6,144 个像素的累加值 `26292105040896`。首尾首像素分别为 `ff112233`、`ff112235`。

随后用同一 Linux 套接字向原有 Vulkan 实现申请 Wayland 表面。普通 memfd 尝试创建表面返回 `VK_ERROR_SURFACE_LOST_KHR`。真实连接完成队列与表面能力查询、双缓冲交换链建立、获取图像、布局转换、清屏、信号量交接和呈现。客户端等待最后一个 SHM 缓冲区的释放事件，再销毁资源。各次均为一次批量录制、一次队列提交、一次 GPU 场景发布、零设备丢失且 `CAPTURE 0 0 0`。GPU 图像验证到生产者完成和合成器场景接管，未读回 GPU 颜色。

HVF 另测了纯 SHM、从根文件系统加载客户端、关闭显示授权及原第 435 批计算程序。前两项都取得相同的三帧校验和。只授予图形命令设备时，连接测试在检查 connect 的源码行退出，状态 143，设备调用为零。计算程序仍完成八次录制、八次提交和读回。相关 Hosted 测试通过 31 项，包括合成器与设备 15 项、Vulkan 传输 4 项、VFS 显示桥 12 项。

## 实现和寿命

- [Guest 适配](../../guest/common/display.rs)接在[原 VFS 显示桥](common-kernel-display-20261218.md)之后。启动时在实际运行目录及登录身份下创建端点。图形命令和显示设备共用每核传输窗口，显示能力单独授予。命令中的整数 fd 不能作为宿主连接权限。Guest 先核对原显示会话和 VFS 授权，宿主再核对活跃的非 XWM 连接。
- [宿主设备](../../crates/trames-wayland/src/device.rs)让原 Wayland 线程同时等待客户端端点。每个方向遇阻后订阅一次，完成位可以合并，Guest 用变化计数处理注册时的竞态。连接、文件和管道按对象分配，等待位数量不限制连接数。
- Guest 保留带记账的页映射，发送 RAM 偏移表。监视器检查页对齐和范围，在合成器取得缓冲区时只复制本次帧的范围，合并连续页的读取。原文件随导出租约交给合成器，最后一份引用释放后通知 Guest 归还页。关机先撤销中断和内存读取权限，再释放虚拟机映射。Vulkan 场景直接使用已有图像寿命与完成机制。

## 复现

从 Runtime 目录按[第 435 批](common-kernel-session-gpu-20261218.md)构建普通 Session 内核和启用 `SESSION_GPU` 的匹配监视器。无需 `--display-probe`。使用能运行原生驱动的开发机。

```sh
python3 tests/abi/guest/session_gpu.py "$KERNEL" /tmp/shm.ram --wayland shm --monitor "$MONITOR"
python3 tests/abi/guest/session_gpu.py "$KERNEL" /tmp/wsi.ram --wayland vulkan --monitor "$MONITOR"
```

异机运行时，打包省略 `--monitor`。在目标机设置 `TRAMES_SESSION_GPU=1`、`TRAMES_SESSION_DISPLAY=1`、`TRAMES_SESSION_DISPLAY_VERIFY=1`，执行监视器并传入镜像和 `--capture 25`。同时检查退出码、场景计数、校验和和 GPU 计数。

## 剩余工作

当前 SHM 在导出时固定当时的页范围，每次取得新帧都创建宿主快照。增大的池尚不能向宿主补充新页，大型稀疏池的按需映射和快照成本也要处理。独立设备图像 fd 导入及真实跨机剪贴板还未验收，普通 Vulkan 交换链不经过该图像 fd 接口。下一步在桌面启动器接入这个服务，用真实窗口的呈现回报替换验收监视器的离屏回报，补足大池和资源交接，复测两套发行版上的 Firefox。第 436 批仍在进行，保留 Hosted 默认。
