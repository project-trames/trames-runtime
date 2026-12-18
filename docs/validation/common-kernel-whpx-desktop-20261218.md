# 第 436 批 · Windows Guest 原生窗口和共享池扩容

2026-12-18，Runtime 起点 `b2a76e29`，Windows 起点 `4ea402f3`。测试复用 Windows Dev 已有环境，WHPX 四个 vCPU、4096 MiB、Release、允许出站网络。未更改 Stable。

## 显示和等待

Windows 的 Hosted 和 Guest 使用同一份驱动资产选择、Wayland 合成器、场景发布、输入、WinUI 渲染和回执处理代码。原生窗口的标题和图标继续由客户端提供。窗口仅在允许显示的驻留服务中连接。命令行前台和无显示服务忽略继承的显示设备调试变量。显示和 Vulkan 分别授权。即使 Linux 程序直接尝试创建设备上下文，禁用 Vulkan 时宿主也会拒绝。

WHPX 监视器持有 GPU 和文件映射的原始句柄，直接向 WinUI 发布场景。会话所有者保留注册表锁、停止接口和终端执行通道。停止命令核验已登记的控制路径、对端 PID 和创建时间。WinUI 校验显示连接双方的身份后接收句柄。原监视器的设备循环在同一次等待中处理 CPU 完成、终端、NIC、协议栈计时器、DNS 和窗口事件。没有新增轮询线程，也没有让 Guest 任务依赖 WinUI 的锁。

WinUI 托盘原先只监听选中环境的目录与注册表顶层。启动另一个环境时，Debian 已能执行命令，但窗口测试在 25 秒超时，手动连接呈现进程后 5 帧全部确认。现在托盘还监听各环境提供的场景端点目录，只关心其中的 .gui 文件，并合并连续的文件事件。编辑配置时独立更新呈现进程，保留当前草稿。

[窗口程序](../../tests/abi/guest/session_wayland.h)先导出 3 页 memfd 并创建首个缓冲区。客户端等待合成器处理完毕，再将文件扩至 5 页，映射并关闭 fd，发出 wl_shm_pool.resize。第二个缓冲区跨越原文件末尾。两个缓冲区交替显示，最后在同一窗口提交 Vulkan 图像并等待前一个缓冲区释放。扩容前的 Windows 版本在第二次池同步返回 168。只使用固定大小的池时，同一版能正常呈现。

[Guest 适配](../../guest/common/display.rs)通过原有 LogicalSize 监听导出文件的大小。普通发送只核对变更代次，大小发生变化后才在相关连接的下一次写入前更新页表。宿主核对连接、授权编号、页数、对齐和 RAM 范围。旧授权保留至进行中的读取结束，缩小后按新长度检查读取范围。仍按文件大小固定页，稀疏文件按需授权与大池增量更新留待后续测量。

## 验证方法

用 `tests/abi/guest/arm_session.py OUTPUT --product --amd64 --cpus 4 --memory-mib 4096` 生成镜像。Windows 原生构建环境将 `TRAMES_SESSION_IMAGES` 指向镜像目录，运行 `scripts/build-gui.ps1 -Release -Install`。通过 Dev CLI 执行 `env start NAME --kernel guest --outbound --cpus 4 --memory-mib 4096`。本轮产品镜像 SHA-256 为 `1c2f905d334d5203364c628ada86348d8d133e35bc63cc41ad280288d7f13eb9`。

HVF 与 KVM 的离屏验收分别耗时 79.260 和 128.701 ms，覆盖整个 Session。三帧共 6,144 个像素累加值均为 26292105040896，随后一次 Vulkan 提交成功，无设备丢失。macOS 通过 15 项 Wayland、89 项 Vulkan（另有 36 项忽略）、5 项部署测试。Linux amd64 交叉检查通过。帧统计脚本通过 14 项测试。

## Firefox 与驱动发现

安装本轮 Dev 后，先启动 Alpine，停止后保留同一托盘，再启动 Debian。两次窗口程序均返回 0，各自收到 5 次 WinUI 成功确认，无需手动启动呈现器。

第一次 Windows 启动使用尚未同步池大小的版本。Alpine Firefox 在滚轮变色实验中报告 Wayland Broken pipe。修复池大小后，原生窗口程序退出码从 168 变为 0，WinUI 接收 5 次成功确认，最后一次来自 Vulkan。Firefox 完成了十次滚轮动作并正常退出。第一次失败缺少协议错误的细分记录，无法仅凭一次通过断定断管只有一个成因。

此时 Firefox 的 40 条窗口回执没有一条标注 GPU 场景提交。十次动作到 DOM 中位 556.1 ms，最大 7840.1 ms。只有 5 次有严格匹配的变色帧，这 5 次的确认延迟中位 402.2 ms，最大 1075.9 ms。固定图片测试随后丢失浏览器进程，Guest 仍可执行命令。没有将未完成的滚动记成帧率零或通过。

用相同环境连接 Wayland，加载产品的 libEGL.so.1。首次 eglInitialize 触发 Zink 查询队列族，ICD 在 vkGetPhysicalDeviceQueueFamilyProperties 返回 -13 后终止。Guest 在数组为空时只提供输出地址，原后端却读取了旧数量。现在队列族、表面格式、呈现模式与交换链图像的数量查询均复用公共后端逻辑。探针覆盖只查数量、取回数组和零容量时的 VK_INCOMPLETE，保留队列族查询的 void 语义。

重新测试 Zink 时，Alpine 和 Debian 均已通过队列族查询，但在 vkGetPhysicalDeviceProperties2 返回 -13。ICD 在扩展查询中传入带有数组容量与输出地址的头部，Guest 的 Vulkan 传输层没有为该操作发送头部。下一步按公共后端实际读入的参数核对整套嵌套数组和图形管线，再运行真实浏览器。直接提交 Vulkan 成功只能证明窗口和交换链链路可用。

统计按[同一套脚本](../../tests/perf/whpx-scroll.py)读取页面和原生窗口的时间戳。Guest 没有 Hosted vCPU 采样，传入 `--frames` 即可，暂停与 VM 退出指标留空。滚轮由 WebDriver 在浏览器内产生，未经过物理鼠标和 Win32 输入栈。WinUI 回执包括呈现请求提交，不包括显示器扫描。前次 [Hosted 基线](common-kernel-window-20261218.md)使用全部 CPU、自动内存，不能直接用本次四核数据算内核切换的净收益。
