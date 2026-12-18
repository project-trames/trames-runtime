# 第 436 批 · WHPX 的 Zink 绘制与 Firefox 窗口

2026-12-18，接续 [Windows Guest 原生窗口](common-kernel-whpx-desktop-20261218.md)，Runtime 起点 `486b195b`，Windows Dev `e3bbb2d3`。四个 vCPU、4096 MiB、标准 Dev 环境、原装 Mesa 25.1.9。原有 Hosted 仍为默认部署。所有 Windows 数据来自真实 WinUI，滚轮由 WebDriver 在浏览器中生成。

## 调用边界

Guest 和 Hosted 使用同一个 Vulkan 后端。Guest 需要在进入宿主前采集命令输入。旧传输层漏掉 vkGetPhysicalDeviceProperties2 的主机图像复制属性头，宿主读不到六个 64 位字段，返回 -13。设备队列优先级和图形管线还有嵌套输入。只处理首个查询仍无法开始绘制。

本次把传输层的[输入采集](../../crates/trames-vulkan/src/transport/snapshot.rs)提取为可直接运行宿主测试的同一份代码。先截取父表，再从副本解析子记录。对象、能力判断和驱动执行仍归原后端。覆盖查询及队列、图像与视图、描述符、图形管线、渲染通道、动态渲染、传输与同步命令。旧版 ICD 只读启用的字段。批量命令仍按已重定位的录制包传递。

[Wayland EGL 探针](../../tests/abi/guest/wayland_egl.py)通过现有 Wayland 连接取得 EGLDisplay，选择支持窗口的 GLES 3 配置，创建无表面的上下文。探针清成红色，编译两个着色器，限定左半区域绘制绿色三角形，再读回整个 16 × 16 RGBA8 帧缓冲。它单独验证应用驱动路径。另用原窗口测试验证交换链和原生回执。

## 分阶段实测

1. 首次补齐输入后，产品镜像 `49827b421e08e42f16d8344b1a75cac885823d589c8020c7cc6de6934226123f` 在 Alpine 和 Debian 上均报告 EGL 1.5、Zink Vulkan 1.2、GeForce RTX 4070 SUPER、OpenGL ES 3.1。256 个像素逐一匹配。两个发行版的 Zink 都提示缺少 EXT_custom_border_color。
2. 同一版本的 Debian Firefox ESR 在 90.263 秒正常退出。窗口测试完成后新增 80 条 WinUI 成功回执，77 条标记为 GPU 提交。十次滚轮均匹配变色。页面收到输入的中位 / 最大延迟为 171.5 / 707.5 ms，变色场景提交为 611.0 / 1204.0 ms，WinUI 确认为 635.8 / 1228.3 ms。原 [Hosted 数据](common-kernel-window-20261218.md)使用自动 CPU 和内存配置，不能直接计算相同配额下的相对性能。
3. Alpine Firefox 导航后会话退出，监视器收到 0xbad7。原日志把工作线程未处理的异常归为初始栈错误。检查发现等待 GPU 上下文后恢复的调用在错误时直接离开工作线程，绕过普通用户故障处理。原日志没有保留出错调用，无法证明每次退出都只有这一项原因。
4. [公共工作线程](../../crates/trames-session/src/workers.rs)现在用同一条路径处理普通指令、即时和延迟 NativeCall 的缺页等待、被捕获信号和进程退出。宿主故障仍上报执行后端。回归用例让延迟 GPU 调用读取未映射的参数块，验证进程收到 SIGSEGV，PC、指令数和预算均保持不变。
5. 工作线程修复后，Alpine 的滚轮页在 58.595 秒给出报告，浏览器在 85.287 秒退出，Guest 保持可用。最后一帧早于第一次滚轮约 8.97 秒，未获得有效呈现延迟。内核日志中 Renderer 的最后一项 Vulkan 错误为 op 119 返回 -13。Debian 也报告过同一错误。Windows 的 ICD 走时间线信号量轮询，等待成功时公共后端需要读取 CPU 侧的映射字节，避免 GPU 覆盖尚未上传的写入。此路径原本只发送信号量和值。随后将信号和等待纳入映射同步，显式刷新和失效操作只读取请求与映射相符的范围。

## 最终验证

本轮 Windows 镜像为 `e392b8bf2e05a8f81286903eef5f733831367d1d79a6706ef9a4517eae194ac6`。通过 [上轮相同的 Dev 安装流程](common-kernel-whpx-desktop-20261218.md)启动。用环境内的 Python 运行 `tests/abi/guest/wayland_egl.py`，用 `tests/perf/firefox-scroll.py --wheel` 采集动作和页面结果，结合 WinUI 的帧记录运行 `tests/perf/whpx-scroll.py`。保存每轮首次失败，停止呈现时不使用页面回调替代帧数。

- macOS 上通过 Vulkan 单元测试 95 项，忽略 36 项。用 `tests/abi/check-task-conformance.py` 筛选 GPU、NativeCall 保护错误、已接收系统调用和故障，共 20 项通过，1 项手工测量忽略。
- 四核 HVF、KVM 的会话测试分别用时 65.746、130.471 ms，三帧 SHM 的合计校验值均为 26292105040896，随后 Vulkan 提交成功，设备丢失为零。该时间包含启动和退出。
- Windows Dev 的 Alpine 会话收到 5 条成功回执，独立 GLES 验证再次通过。
- Linux x86_64 Hosted 的 trames-session Release 交叉检查通过。首次未配置交叉 C 工具链，改用已有 Clang、Linux sysroot 和 llvm-ar 后完成。
- Alpine Firefox 在 27.055 秒建立自动化会话，42.913 秒完成导航，62.527 秒产生滚轮报告，72.513 秒正常退出。十次页面事件中位数 379.4 ms，最大 2624.2 ms。共 28 条呈现回执，最后一条早于第一次滚轮 16.323 秒。动作期间没有呈现回执，不能给出变色帧延迟。启动时 Mesa 打印 swapchain killed。Renderer 记录的 Vulkan 负返回值计数从前一轮 393 次降为 3 次，最后一个为 op 110 的 VK_ERROR_SURFACE_LOST_KHR。该值也可能出现在 ICD 首次探测原始 Wayland fd、随后通过共享文件中继的流程中。没有逐调用记录就无法判断哪次重试失败。
- 上述 Alpine 整个会话含独立窗口、GLES 与浏览器，监视器累计 54,690 次 GPU 退出、129 次提交、185 次录制、31 次轮询，上传 2,626,948,782 字节，下载 17,272,823 字节，无设备丢失。统计含传输分片和显示请求，不能直接折算为每个浏览器帧的成本。
- Debian Guest 同样通过窗口与 GLES 探针。首次 Firefox ESR 运行在创建 WebDriver 会话期间退出，未能写出 minidump。内核在启动后 46.894 秒记录主进程访问未映射的零地址，PC 为 `0x1a8c9d40`。渲染线程在 47.950 秒报告 op 90 的表面丢失。Guest 仍可执行命令。此处不能把随后出现的呈现错误直接当成浏览器崩溃原因。
- 在同一会话中，记录可执行模块映射后复测，第二个独立配置也在创建 WebDriver 会话时退出。两次 Firefox 主进程分别为 PID 66 和 264，均在 `0x1a8c9d40` 访问零地址。第二次的 `libxul.so` 可执行段从 `0x16274000` 开始，对应文件偏移 `0x0336a000`，因此故障位置为文件偏移 `0x079bfd40`。第二次渲染线程的 op 90 错误晚于主进程故障约 2.89 秒。首次注入诊断脚本有语法错误，浏览器未启动，该次不计入复测。中间版本的 Debian 十次变色结果不能代表最终版本。

下一次优先查明该版 libxul 的终止原因，并隔离时间线同步前后两版的差异。保留窗口与着色器测试作为独立的设备回归。没有把这次 Firefox 失败标为产品通过。

## 尚未通过的项目

- 先关联 Wayland 连接、surface 代次、交换链创建与销毁、present 结果和 WinUI 回执，跟踪 Alpine 的最后一帧。避免用探针里的非法 fd 对照或 ICD 的初次探测推断丢窗原因。
- [映射传输](../../crates/trames-vulkan/src/transport/guest.rs)对提交、信号和等待仍会复制设备的活动映射。原后端在 [coherent](../../crates/trames-vulkan/src/backend/coherent.rs) 中已经计算了实际资源区间。下一步按操作区分参数、上传、回读和门铃开销，让传输复用这些区间与原页授权机制。必须保留未提交的 CPU 修改、GPU 写入、取消、解除映射和地址复用语义。
- 本轮尚未覆盖所有可选 Vulkan 扩展。按图像实际布局提取 vkCopyMemoryToImageEXT 的用户像素、动态更新在途描述符引用的映射、查询池只读取有效结果跨度，仍需要对象级元数据。尚未做同资源的两部署重测、固定图片滚动和完整首页对比。不能据此宣称 Firefox 问题已解决或 Guest 达到 Hosted 水平。
