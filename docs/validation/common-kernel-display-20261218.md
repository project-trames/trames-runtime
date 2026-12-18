# 第 436 批 · Hosted 与 Guest 共用显示桥

2026-12-18，起点 `e3c94b59`。本轮覆盖 Linux 应用到显示设备端口的双向传输。产品仍默认使用 Hosted。[WHPX 窗口基线](common-kernel-window-20261218.md)保持不变，尚无可对比的 Guest Firefox 帧率。

## 代码边界

原 [VFS 显示桥](../../crates/trames-vfs/src/ipc/native.rs)现可在两种部署中运行。两端共用显示目录、Wayland 和 XWM 监听、连接身份、文件权限检查、SCM_RIGHTS、部分读写、剪贴板管道和关闭处理。Linux fd 解析时保留原对象，设备无法通过复用后的整数 fd 取得另一个对象。

- [Hosted 适配](../../crates/trames-vfs/src/ipc/native/hosted.rs)负责宿主描述符、导出租约、管道和原有事件源。继续调用已有 Wayland 服务。
- [Guest 适配](../../crates/trames-vfs/src/ipc/native/resident.rs)接收显式授予的显示设备。共享文件、图像和管道写端以类型化引用在内核内交接。只有首次成功发出的字节带权利，阻塞时保留待发对象。设备须在接受数据时接管引用。图像不能冒充普通可读文件。跨 VM 的设备还须将这些引用转换为受控资源。
- 注册表以连接持有的通道为键，键只在本内核内使用。每条连接独立取得收发状态，释放短锁后才调用设备。注册完成前没有可运行的收发状态，首轮关闭也能撤销注册。订阅后复查就绪状态，归还收发状态后复查合并的唤醒。没有新增后台线程或周期性轮询。

## 验证

四核、512 MiB、Release。[Linux 测试程序](../../tests/abi/guest/session_display.c)经普通系统调用同时建立 129 条连接并逐条检验。随后四进程各执行 16 轮立即关闭和 16 轮双向传输。每轮发送 1,033 字节、一个 memfd 和一个管道写端。发送后追加写入原文件，关闭并复用 fd。接收方验证数据、权利数量、导入文件内容及只读权限、替换文件独立性、99 字节管道内容和 EOF。

[测试设备](../../tests/abi/guest/session_display.rs)只在 `--display-probe` 镜像中启用。单槽每次最多接收 31 字节，未消费时返回 EAGAIN。此处故意制造背压，不改变 Linux socket、fd 或生产设备容量。

| 后端 | 通过次数 | Session 总耗时 |
|---|---:|---:|
| HVF AArch64 | 10/10 | 中位 38.499 ms，范围 37.783–38.725 ms |
| KVM amd64 | 1/1 | 120.029 ms |
| WHPX amd64 | 1/1 | 51.113 ms |

KVM 与 WHPX 使用同一份内存镜像，SHA-256 为 `a2026a44c7512501adce3a5c99624ed41ae229147969eaedc4f477caa86c6ca6`。每次四核均有执行和抢占记录。两台远端测试目录已清理。硬件与虚拟化层不同，不直接比较耗时。

Linux 和 Windows 的 amd64 Hosted VFS 交叉检查通过。macOS 原有显示桥测试 12 项通过，包含与真实 Wayland 服务的标准协议往返、双向背压、原生管道、连接数和 fd 复用。上述 Guest 测试只计应用与内核内设备的完整运行时间，不能推算窗口延迟或跨 VM 开销。

在 Runtime 根目录执行以下命令。amd64 构建加 `--amd64`，运行时使用匹配硬件的 Session 监视器。

```sh
cargo test --release --locked --offline -p trames-vfs --lib ipc::native::
python3 tests/abi/guest/arm_session.py target/display --cpus 4 --memory-mib 512 --display-probe
"$MONITOR" target/display/session.ram --capture 25
```

通过条件为 `CAPTURE 0 0 0`，另核对四核的执行及抢占计数。生产镜像不挂接该测试设备。

## 尚未验收

需要将实际监视器的显示授权、连接和就绪中断接入同一端口，验证 SHM 后续写入、设备图像及剪贴板跨边界寿命，再接入原有合成器、Vulkan 表面和呈现回报。用相同 WHPX 环境重测两套发行版的 Firefox 首次和重复滚动，保留页面回调、解码、合成与呈现各阶段。第 436 批仍在进行。
