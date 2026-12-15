# AArch64 Guest 共享文件页授权与 Firefox 交互

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

Runtime `8d7a05b5`。接续[动态任务与本地渲染](common-kernel-guest-arm-dynamic-tasks-20261215.md)。同一台 AArch64 Guest 内启动原版 Debian Firefox ESR 153.5.1 和 code-server 发行包的 Node。Apple HVF 和本机 Lima Linux 嵌套 KVM 的六组键鼠、图片与滚动测试全部通过。另测同机 code-server 工作台，编辑保存及冷启动读回通过，终端启动失败。M6 仍在进行中。

## 共享文件页

[运行器](../../tests/abi/guest/arm.c)复制启动镜像后写入文件页授权的基址和长度。只读启动清零这两个字段。可写启动按私有页授权的八分之一预留，当前默认 1,504 MiB，实际按触页分配。可用 `TRAMES_GUEST_FILE_MIB` 覆盖。授权以 2 MiB 对齐，2 GiB 以内从 2 GiB 开始，更大授权放在只读归档之后首个 GiB 边界。运行器和 EL1 分别检查范围，不能跨越 36 位物理地址上界。内核和启动器需配套更新。

- [文件页池](../../guest/aarch64/memory/address/backing.rs)根据实际字节数计算可用页。哈希表和描述符位于授权头部，数据页从尾部反向分配。空槽、链表和持有者改用 32 位索引。共享别名和 fork 继续持有同一页，最后一个引用释放后才能复用。稀疏页表以真实授权识别文件页。
- [内部 shmem](../../guest/common/mounts.rs)按实例内存预算计费。取消 Guest 复用 Hosted 的 128 MiB 配额。普通 tmpfs 挂载参数、Hosted 预算和独立的可写磁盘容量不变。物理页和内核堆仍会限制分配。文件映射在发布前预留页，尚未实现任意大稀疏文件只按触页付费。
- Linux 运行器为连续文件页区间增加 MADV_HUGEPAGE 提示。宿主策略保持 `madvise`，提示失败仍用普通页。没有引入宿主锁或新的服务线程。

## 图片加载和滚动

[交互测试](../../tests/abi/guest/arm_interactive.py)仅向启动方开放本机回环上的临时端口，连接 Guest Firefox 的 Marionette。浏览器通过 Guest 内部回环访问 [Node 服务](../../tests/abi/guest/arm_interactive.js)。每组独立启动并使用新的 128 MiB 可写卷，未关闭沙箱。先点击输入框、输入 guest42、点击提交，逐次核对可信输入事件。发送 10 次滚轮命令并核对事件、下一次 rAF 及第 1、10 次后的红蓝页面截图。

复用[固定滚动页](../../tests/perf/firefox-scroll.py)，1280 × 888 CSS 像素、DPR 1，每轮 12 秒，320 CSS 像素/秒。首次路线触发 104 张图，第二轮重走同一路线，服务器未收到重复请求。检查滚动位置、可见性、请求编号、解码和第 80 号图的纹理，六组该图的截图完全一致。

[批量加载页](../../tests/abi/guest/arm_interactive.html)使用另一组独立 URL 和调色板，同时提交 112 张 640 × 360 索引 PNG。压缩体积共 310,576 字节。浏览器自行调度网络并发度。从设置 src 前计时至全部 decode 完成。另记最后一次 responseEnd。计时结束后逐张检查尺寸和 Canvas 像素。服务端请求清单和浏览器记录分别比对，重复编号代替缺图会失败。

旧版滚动后批量请求均收到 112 个 HTTP 200，HVF 仅解码 12 张，KVM 仅 13 张。HVF 改为先批量加载，112 张成功，随后滚动只能解码 32 张。新内核单独把文件页授权调回 128 MiB，仍收到 112 个 HTTP 200，仅成功解码 9 张。使用默认授权时六组均通过。这证明文件页不足足以触发该故障，尚未单独测量旧 memfd 配额的贡献。

下表每行一个新实例。A 为整数内核，B 为 SIMD 内核，B 覆盖为主动覆盖向量状态的正确性对照。斜线前后分别是首次和重复滚动。滚轮列是 10 次 WebDriver 命令往返的中位数，输入列是一次提交七个按键的命令往返，均在宿主计时。

| 后端 | 镜像 | rAF Hz | p95 间隔 ms | 最长间隔 ms | 最后响应 ms | 全部解码 ms | 张/秒 | 滚轮 ms | 输入 ms |
| --- | --- | --- | --- | --- | ---: | ---: | ---: | ---: | ---: |
| HVF | A | 59.98 / 60.05 | 22 / 22 | 25 / 25 | 107 | 112 | 1000 | 2.1 | 8.3 |
| HVF | B | 59.97 / 60.06 | 21 / 22 | 25 / 26 | 108 | 113 | 991 | 2.1 | 7.6 |
| HVF | B 覆盖 | 59.99 / 60.06 | 22 / 23 | 26 / 26 | 89 | 110 | 1018 | 2.1 | 8.0 |
| KVM | A | 60.00 / 60.07 | 22 / 21 | 27 / 25 | 116 | 257 | 436 | 5.7 | 27.6 |
| KVM | B | 59.82 / 60.08 | 23 / 22 | 42 / 26 | 251 | 283 | 396 | 4.9 | 27.6 |
| KVM | B 覆盖 | 59.67 / 60.03 | 22 / 22 | 48 / 26 | 321 | 341 | 328 | 9.2 | 28.9 |

rAF 反映页面回调频率。无头模式日志出现 SWGL 默认帧缓冲映射警告、备份目录错误和关闭期间的 Nimbus 警告。没有测量合成提交、实际呈现、端到端输入延迟或真实网站。图片压缩率高，回环无公网延迟。不能外推到哔哩哔哩、Windows WHPX 或据此确定 SIMD 选型。

## Linux 大映射对照

嵌套 KVM 最初执行 [272 MiB 共享映射](../../tests/abi/guest/arm_memfd.c)触发五秒看门狗，延长后仍超过外层十秒。未加提示时另一次交互测试首轮 rAF 仅 2.05 Hz，12 秒时只解码 100 张，稍后补齐 104 张，批量耗时 4,355 ms。这次与其他任务重叠，严格验收判为失败。

停止其他回归后使用同一整数镜像、2,050 MiB 文件页授权、同一探针、30 秒看门狗，交替运行两个 Linux 启动器。按运行顺序为无提示 13,652.6 ms、有提示 213.0 ms、有提示 153.0 ms、无提示 14,251.6 ms。均报告 36 次调用和 69,766 次缺页，退出正常。默认授权下最终三种 KVM 镜像都在原五秒看门狗内完成，分别为 162.3、159.4、157.5 ms。这里评估的是虚拟机内大映射访问，未测量系统实际分配的大页数。

## 同机工作台

[工作台用例](../../tests/abi/guest/arm_workstation.py)在 HVF 的 SIMD 镜像把 Firefox、code-server 4.141.0 及 dash 放在同一个 Guest，使用独立随机密码和私有工作区。启动至 WebDriver 会话就绪 2.002 秒。从开始访问工作台计，1.055 秒出现登录框，4.126 秒出现工作台，5.687 秒确认编辑，6.821 秒确认保存。终端等待 25 秒超时。重启同一磁盘后读回 seeddraft、两份 SQLite 完整性、会话标记和 95 项扩展缓存。脚本随后重新抛出终端超时，整项未通过。

独立诊断镜像在 [groups::vacant](../../guest/aarch64/schedule/family/groups.rs) 找不到空闲进程区时计数。复现时拒绝 4 次，最后 16 个区都有存活成员。另有 shell 环境解析退出 2、外部扩展域名解析失败。需将进程身份、地址空间、ASID 与固定物理区解耦，再验证终端故障是否消失。宿主 Firefox 访问 Guest code-server 的对照通过了管理连接和扩展宿主重连、原 shell 恢复、文件监视和冷启动读回，仍有两条套接字清理警告。

## 回归与复现

- 两端各三种镜像。memfd 覆盖 272 MiB 逐页写、跨 65,535 页的别名、fork、截断与重新增长。额外用 2 MiB 授权验证三轮 MAP_FIXED 失败回滚和复用，2,050 MiB 验证高区尾表，四种非法授权均在创建磁盘前拒绝。原生 ARM64 Linux 对照 10 项。旧的缓存回滚用例依赖 128 MiB 额度，现只在该用例显式指定。两端高低地址缓存矩阵共 852 项。
- 两端各 53 组回归、24 次管理器启动、27 个静态 ELF、66 个线程组场景。另验六种 ARM 布局、双 vCPU 暂停抢占和向量破坏负例。两端合计 120 次 Debian 目标启动、60 份控制台、612 项负向检查，沿用原有预期失败清单。原版 Firefox 六次 Canvas 截图与上一批摘要一致。两端回环中继与 code-server 服务持久化通过。
- 在 Runtime 根目录按[可写卷](common-kernel-guest-arm-store-20261214.md#复现)重编启动器。使用[Firefox 输入](common-kernel-guest-arm-dynamic-tasks-20261215.md#复现)、[工作台输入](common-kernel-guest-arm-browser-20261215.md#验证和边界)及三种动态镜像路径。仅在原生 ARM64 Linux 为 arm_memfd.py 加 --native。最后一条为当前失败的同机验收。

```sh
clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -O2 -ffreestanding -fno-stack-protector -fpie -c tests/abi/guest/arm_memfd.c -o target/memfd262.o && "$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf -z max-page-size=4096 -pie --dynamic-linker /lib/ld-linux-aarch64.so.1 target/memfd262.o "$root"/usr/lib/aarch64-linux-gnu/libc.so.6 -o target/memfd262-probe
python3 -B tests/abi/guest/arm_memfd.py --grants "$runner" "$root" target/memfd262-probe "$@"
python3 -B tests/abi/guest/arm_interactive.py "$runner" "$firefox" "$fonts" "$package" target/interaction "$@"
python3 -B tests/abi/guest/arm_workstation.py "$package" "$manifest" "$node_root" "$root" "$runner" "$init" "$firefox" "$fonts" "$b/arm.ram"
```
