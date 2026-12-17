# 第 410 批 · 原 Session 上的 Firefox 渲染、交互和图片加载

2026-12-17。沿用第 409 批的通用内核 `61c4515e`。本批只改测试和验证记录，产品默认部署保持 Hosted。桌面环境从导入的专用卷启动，独立监视器直接装入内存镜像。两条入口都运行原生产 Session。没有关闭 Firefox 沙箱。

## 桌面交互

[桌面脚本](../../tests/abi/guest/session_product_firefox.py)复用[原交互负载](../../tests/abi/guest/arm_interactive.py)和发布测试的 Marionette 协议。四个 vCPU，Guest 授予 2048 MiB。使用 Debian 的 Firefox ESR 和 code-server 4.141.0 包内的 Node。Node 在虚拟环境的回环地址提供 HTTP，浏览器自动化经现有二进制 exec 管道连接，不开放宿主端口。关闭外网。试验覆盖 Node 和 Firefox，完整的 code-server 编辑器仍需单独验收。

- 就绪时间从发起 exec 到 Firefox 返回 WebDriver 会话，包含 Node 启动，不包含启动环境。键盘为输入 `guest42` 的一组操作，随后点击提交，核对可信输入序列。滚轮为十次命令往返的中位数，另检查十次可信事件和两张截图的像素。命令返回时间包含自动化开销，不能换算为屏幕显示延迟。
- 1280×888 可见页面连续滚动两轮，每轮 12 秒、3840 像素。首轮加载并解码 104 张图，第二轮复用。记录页面 requestAnimationFrame 回调频率和间隔，另检查终点及卡片纹理。headless 没有测量真实窗口呈现、Vulkan 合成或视频播放。
- [突发加载页](../../tests/abi/guest/arm_interactive.html)并发加载另外 112 张 640×360 PNG，计时从设置图片地址到所有 decode 完成。检查响应码、长度、尺寸和调色板像素。这个吞吐量包括本地 HTTP 和解码，无法代表公网下载速度。
- 复用旧配置做诊断时，浏览器报告 216 项资源，服务器实际收到 0 个图片请求，校验拒绝该样本。桌面交互测试现逐次创建独立的 Firefox 配置目录，退出后移除。每次通过均要求服务端收到完全匹配的 216 个请求、浏览器主动退出、主进程状态为 0。复测还检查原套接字传输和两个负例，损坏的 PNG 以及少一次解码均被拒绝。

| 部署 | 就绪 s | 键盘 ms | 滚轮 ms | 首轮 Hz / p95 ms / 最大 ms | 复用 Hz / p95 ms / 最大 ms | 112 张 ms | 张/s |
| --- | ---: | ---: | ---: | --- | --- | ---: | ---: |
| macOS HVF Guest 首次 | 5.264 | 30.5 | 38.3 | 59.24 / 24 / 37 | 60.02 / 25 / 34 | 1596 | 70.2 |
| macOS HVF Guest 同卷重启 | 5.478 | 26.0 | 32.9 | 58.90 / 24 / 52 | 59.61 / 24 / 72 | 1661 | 67.4 |
| Windows 一 · WHPX Guest | 10.209 | 75.1 | 62.8 | 55.41 / 31 / 69 | 59.98 / 20 / 42 | 3191 | 35.1 |
| Windows 一 · WHPX Hosted | 7.901 | 58.7 | 25.8 | 59.58 / 20 / 57 | 59.91 / 19 / 50 | 846 | 132.4 |
| Windows 二 · WHPX Hosted | 7.860 | 63.1 | 18.3 | 59.59 / 19 / 46 | 59.91 / 19 / 50 | 765 | 146.4 |
| Windows 二 · WHPX Guest | 10.337 | 64.2 | 37.7 | 55.51 / 30 / 87 | 60.00 / 20 / 37 | 3165 | 35.4 |

Mac 为 ARM64 Firefox 153.5.1esr，Windows Dev 为 amd64 Firefox 153.9.0esr。跨机器数据用于验证覆盖范围。Windows 两组使用相同的 Release 启动器和相同的 amd64 归档，每次导入新卷，第二组对调执行顺序。Guest 使用优化版内核和 /O2 监视器，监视器链接的 session_disk 辅助库为调试构建。Hosted 配置的 2 GiB 同时进入原 Session 的单进程和总量限制，Guest 的 2 GiB 为整台虚拟机的物理内存。下表从同一页面的 performance.now 与 Resource Timing 计算，零点为开始给 112 张图片设置地址。

| WHPX | 最后响应 ms | 首张完成解码 ms | 最后响应到全部解码完成 ms |
| --- | ---: | ---: | ---: |
| 一 · Guest | 431 | 517 | 2760 |
| 一 · Hosted | 496 | 274 | 350 |
| 二 · Guest | 422 | 313 | 2743 |
| 二 · Hosted | 411 | 185 | 354 |

两组的 Guest 都更慢。对照最后一个 responseEnd 和全部 image.decode() 完成时间，差距集中在收到数据后的阶段。这个区间可包含调度、缺页、图像处理、进程通信和主线程等待，无法分离单一原因。能复用图片时两者都接近 60 Hz。保留 Hosted 默认路径，后续在同一负载上检查任务运行与等待、内存压力和实际指令集。两次有效样本只用于定位方向。

## 静态页面与退出

Windows Dev 使用调试版桌面启动器、优化的监视器和内核，4 个 vCPU，1024 MiB。在同一常驻卷三次启动，分别在 6.261、5.183、5.203 秒读到完整 PNG，6.616、5.364、5.282 秒观察到主命令正常退出。沿用[上批](common-kernel-session-page-wake-20261217.md)的 960×540 页面、轮询读回和像素校验。

另在 x86-64 KVM 和 WHPX 运行逐字节相同的独立镜像，4 个 vCPU，2048 MiB。下表计时为监视器报告的 Session 时长，包含装载文件系统、查询版本、渲染和读回。两台机器硬件不同，Windows 当时还在编译。两个结果均正常退出。以上五张图片均为 46,762 字节，SHA-256 为 `9944a2ff05a39ca7a01c4b78adfa523f48c47b650313a73a010958bf0117aab1`，与上批 ARM64 结果一致。

| 后端 | Session s | 缺页 | 抢占 | 堆峰值 B |
| --- | ---: | ---: | ---: | ---: |
| x86-64 KVM | 24.845 | 321407 | 35306 | 1063623840 |
| WHPX | 8.739 | 310731 | 10843 | 1031783200 |

## 未解决的问题

HVF 1024 MiB 可以跑静态页面，但叠加 Node 和交互浏览器后，在创建会话期间发生 38,912 字节分配失败，整个 Guest 停止。另一份诊断镜像在导航时退出。2048 MiB 仅用于获取完整交互数据，未提高产品默认值。独立诊断跟踪显示，页面硬件存储、文件缓存、页和帧元数据都占用了大量内存。帧数组扩展也会请求 38,912 字节，尚无法凭尺寸确认失败调用栈。需要继续核对驻留和回收、碎片以及分配失败后的进程级处理。

日志中仍有沙箱对 madvise 参数 18 的报告、SWGL、配置路径和离线远程设置错误。主命令成功退出不能证明每个子进程和图形后端都正常。B 站实页、窗口输入到显示的延迟、GPU 路径以及内存压力下的稳定性仍待验收。

## 复现

在 Runtime 根目录，使用匹配目标架构的 Debian Firefox 目录树、字体配置目录、提供 dash、base64、cat、env 的工具目录和可信的 code-server 发行包。脚本读取 ELF 架构，拒绝工具或 Node 与 Firefox 不匹配的组合。省略 `--package` 可生成只含静态测试的卷。

```sh
qa=tests/abi/guest/session_product_firefox.py
python3 -B "$qa" fixture "$browser" "$fonts" "$tools" browser.tar.gz
python3 -B "$qa" image "$kernel" browser.tar.gz browser.ram --memory-mib 2048
"$monitor" browser.ram --capture 100 > browser.out
python3 -B "$qa" verify browser.out browser.png
python3 -B "$qa" fixture "$browser" "$fonts" "$tools" interactive.tar.gz --package "$package"
"$runner" env create "$name" --rootfs interactive.tar.gz
python3 -B "$qa" test "$runner" "$name" results --interactive --cpus 4 --memory-mib 2048
```

桌面脚本只用于已停止的专用测试环境，会负责启动和停止。Windows 对照使用同一归档分别导入两个新卷，提前配置 4 个 CPU、2 GiB、工作目录 /tmp、无外网、无宿主窗口。Hosted 使用 `--hosted` 替换 `--cpus 4 --memory-mib 2048`，由环境配置提供资源参数。Windows Hosted 使用专用的内部网络。测试前用 `trames network create NAME --internal` 创建，配置 `network.mode bridge network.bridge NAME`，不发布端口，停止后删除该网络。直接使用 `network.mode none` 时 Windows Hosted 使用 Off 策略，Node 在 127.0.0.1:8080 监听返回 EACCES，该次没有纳入计时。Guest 的 `--offline` 仍保留回环。交互输出目录包含 result.json、browser.log 和三张截图。
