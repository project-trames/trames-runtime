# 第 403 批 · 桌面环境的 Guest 前台命令

实现 `d09763d5`，接续[第 402 批](common-kernel-session-wake-open-20261217.md)。Windows Dev 和 macOS 的环境管理 CLI 现在可在同一份已注册的 Linux 环境上，按次选择 Guest 执行离线前台命令。原有默认启动和硬件 Hosted 均保留。本批没有切换默认值，也未发布桌面安装包。

## 从产品启动

在装有对应镜像和监控器的 Dev 构建上，选择已停止的 Alpine 或其他 Linux shell 环境。以下示例使用四个 CPU 和 512 MiB。

```sh
trames env run work --kernel guest --offline --cpus 4 --memory-mib 512 -- /bin/sh -c 'id && pwd'
trames env run work --kernel hosted -- /bin/sh -c 'id && pwd'
```

必须提供绝对可执行路径，参数直接传递。通过管道提供有限输入，读到 EOF 后启动，终端输入默认为空。进程退出、文件系统同步和各核回收后交付二进制 stdout、stderr 和退出码。输入和输出在内存中缓冲，适用于有限前台命令。没有分配交互 PTY 或启动后台终端服务。离线模式不授予外部网卡、宿主共享目录、图形或音频。systemd 和 Android 环境拒绝此入口。镜像或监控器缺失时报告错误，禁止自动改用另一种部署。

## 所有权与共享边界

| 环节 | 本批使用的实现 | 边界 |
|---|---|---|
| 环境选择 | Windows 的 product.rs 和 macOS 的 cli.rs、environments.rs | 使用已有目录、实例锁和配置解析，父进程持有实例锁至监控器退出 |
| 资源与身份 | [共享前台启动器](../../crates/trames-distro/src/resident.rs) | 由宿主显式指定部署，使用原用户解析和 CPU、内存授权。auto 内存需显式给出 MiB。可缩小授权，不能放大 |
| 启动输入 | [D3 记录](../../guest/common/launch.rs)、[私有盘窗口](../../tests/abi/guest/session_disk.h) | 仅重开已发布的卷。经匿名管道传入身份、线程上限、cwd、argv、环境和输入。检查模板为空、CPU 与内存匹配、实际长度及结束位置，随后挂接设备 |
| 内核 | [共用启动准备](../../crates/trames-distro/src/shell_boot.rs)、[原 Session](../../guest/common/session.rs) | 从 boot.rs 原地提取主机名和 /run、/dev/shm 准备逻辑。沿用原 VFS 的凭据和目录检查、装载器、调度器与退出同步 |
| 存储 | 原私有卷和独占设备 | 读取有效配置、解析用户后同步并关闭管理端 VFS，再由监控器取得存储租约。未改卷格式 |

镜像为可信本机构建资产，不从环境内选取。每个镜像仍链接特定 CPU 数并预建特定 RAM 范围的启动页表。不能在此版本动态更改拓扑或扩缩容。使用已有测试监控器的 Session 运行路径，后续还要把生产所需设备生命周期从测试工具中分离。本批没有增加第二套 Linux 实现，也没有删除旧实验板。

## 复现与结果

在 Runtime 根目录使用既有裸目标交叉构建工具链。每个架构独立生成空模板，目录中可放多个资源规格。

```sh
python3 tests/abi/guest/arm_session.py target/session-arm --product --cpus 4 --memory-mib 512
python3 tests/abi/guest/arm_session.py target/session-amd --product --amd64 --cpus 4 --memory-mib 512
```

将对应架构的输出目录绝对路径设置为构建环境变量 `TRAMES_SESSION_IMAGES`。macOS 的 build-mac.sh 调用 [HVF 打包脚本](../../scripts/build-session-hvf.sh)，Windows 的 build-gui.ps1 调用 [WHPX 打包脚本](../../scripts/build-session-whpx.ps1)。只在 Dev 打包时选择这些镜像。使用[产品回归脚本](../../tests/abi/guest/session_product.py)时传入 CLI 路径、专用测试环境名、`--cpus 4 --memory-mib 512`。该脚本在可写主目录中创建带随机名称的文件并在最后验证后删除。

- 两种裸目标构建与指令检查通过。Apple 和 Linux 各通过 18 项启动、配置及前台协议检查。macOS 路径调整后另复核 3 项前台检查。
- macOS ARM64 HVF 在产品 CLI 新建的 Alpine 3.22.6 测试卷验证 Guest 写入、Hosted 读写、Guest 读回。返回码 37、独立标准错误、包含空字节和伪控制行的 128 KiB 以上管道通过。配置的 threads-max 12345 生效，nobody 以 UID/GID 65534 进入 /tmp，无法读取 root 文件。拒绝超过授权、缺镜像和并发启动，原进程退出后可重启。
- 签名检查发现 RAM 模板放在 Contents/MacOS 会被视为未签名代码。模板移入 Contents/Resources/kernel，监控器单独签名。按修正布局构造的测试应用包通过严格递归签名检查和同盘切换脚本。
- Windows Dev amd64 WHPX 使用原 Dev 注册表和专属临时 Alpine 3.22.6 环境。最初打包验证源码漏带 vDSO 构建输入，补齐后构建成功。Guest 写入并返回 37，独立输出错误行，Hosted 从同卷核对内容并覆盖，Guest 重新读回通过。另验证 MSVC 严格编译、PowerShell 打包和镜像复制。临时环境及编译目录已清理，未替换已安装的程序。

本批验证覆盖 CLI 和各自的打包组件。完整 GUI 安装、交互窗口、父进程异常终止时的设备回收、在线网络、后台服务与升级回退仍需验证。Windows 未复跑 Mac 的全部身份和长管道测试。没有新增 gVisor 覆盖或性能结论。
