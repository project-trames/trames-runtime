# AArch64 Guest 内核布局与 code-server 服务镜像

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

代码 `67869cce`。接续[上一批](common-kernel-guest-arm-sparse-20261215.md)，解决 EL1 代码和常量空间不足、服务归档超出旧窗口、长路径无法解析三项问题。原包服务在原生 ARM64 Linux 通过 HTTP 检查，在两个 Guest 后端都停在创建子进程。**Guest 的服务和编辑器均未通过验收。**

## 内核与启动卷

[链接脚本](../../guest/aarch64/kernel.ld)与[镜像打包器](../../tests/abi/guest/arm.py)将低地址启动页、可写数据、只读常量、分配器、零段和主代码分开。引导页在原地址 0x10000 开启 MMU，随后跳到 260 MiB 处的 EL1 主代码并安装正式向量表。正式异常入口和 Rust 内核保持在同一个分支范围。EL0 程序、两个 64 KiB 内核栈及保护页位置保持不变。

| 区域 | 新位置和边界 |
| --- | --- |
| 主代码 | VA 260–262 MiB 对应 IPA 4–6 MiB。只映射有效页，EL1 只读可执行，EL0 无权限 |
| 可写数据和常量 | 分别从 0x20000 和 0x90000 开始。两者均不可执行，常量只读 |
| 启动模板 | 6 MiB。静态弹性池仍在 IPA 2–4 MiB，双核弹性模式单独映射代码 |
| 只读归档 | 704–896 MiB，最大 192 MiB。与中断控制器和文件页池分离 |

六种 AArch64 镜像最少剩余 1,225,792 字节主代码空间、327,520 字节常量空间。固定启动页含对齐填充，分配器独占原有区域。必须配套重建运行器和镜像。新运行器拒绝仍使用旧布局的动态镜像。双核快照的版本和校验范围已更新，旧快照不能直接恢复。

[根目录解析](../../guest/common/root.rs)支持 POSIX ustar 的 155 字节前缀和 100 字节文件名。先拼接再校验路径，保留父目录、重复项和路径分量检查。短名借用原始归档，长名由根目录持有，退出时释放。长路径回归先后发现了拼接内存未回收和查找缓冲区仍只有 100 字节两处问题，均已修正。

## 服务实测与下一步

[服务镜像工具](../../tests/abi/guest/arm_code_service.py)在 Linux 临时目录解开可信的 code-server 4.141.0 arm64 发行包，通过私有 Unix 套接字访问服务。原生 Linux 的 /healthz、首页、页面实际引用的 workbench.js 和 /manifest.json 均返回 200。读取的工作台脚本为 20,168,531 字节。验证只检查 HTTP 返回内容，没有执行浏览器内的编辑器逻辑。

本次记录了 663 个包内文件，配上 Debian 动态库和配置后得到 157,696,000 字节归档，包含 988 个归档条目，接近当前 1,024 节点限制。该清单只覆盖本次访问，不代表完整工作区所需文件。

两端运行相同的整数版镜像，均返回应用退出码 1 和 `spawn /usr/bin/code-server/lib/node EAGAIN`。均记录到 11 次任务创建，进程创建计数为 0。除 libuv 的 io_uring_setup 探测外没有新的 ENOSYS。单独让 Node 运行以下表达式，原生 Linux 输出 v24.21.0，HVF 和嵌套 KVM 都返回 EAGAIN。

```js
const child = require('node:child_process').spawnSync(process.execPath, ['--version'])
if (child.error) throw child.error
process.stdout.write(child.stdout)
```

[进程创建](../../guest/aarch64/schedule/family.rs)要求父进程没有其他线程，且直接使用任务槽号作为地址空间编号。[线程创建](../../guest/aarch64/schedule.rs)又在存在子进程时拒绝新线程。下一批需解开任务槽、进程身份和地址空间编号之间的绑定，统一处理 fork、vfork、exec、等待、信号和组退出，并复查 16 个任务槽的容量。不能仅移除 EAGAIN 检查。

## 回归与复现

- 六种镜像通过指令检查和[逐页布局检查](../../tests/abi/guest/arm_layout.py)。HVF 和嵌套 KVM 均验证了 EL0 对主代码及常量的读、写和执行保护。另测静态多核、抢占、弹性回收、向量破坏检测及每端八次双核快照恢复。损坏用户页和主代码的快照均被拒绝。
- 每端完成 1,923 次原有动态回归、30 次稀疏映射与调度、18 次 Node、3 次 code-server 版本查询。固定 ELF、长路径和非法前缀共 21 次，另测旧布局拒绝、192 MiB 归档上限和无效卷长度。嵌套 KVM 在并发回归中有一次重启后冷启动触发五秒看门狗，重跑相关组及单独运行 42 次电源用例均通过，尚不能确定超时原因。
- systemd 每端三次服务检查、30 次主动关机和 30 次读回通过。单独常驻 PID 1 仍由五秒看门狗结束，记录的 ENOSYS 只有 bpf（280）。

沿用[上批工具链](common-kernel-guest-arm-sparse-20261215.md#回归与复现)并重建所有镜像、运行器及 arm_fixed.c 探针。服务镜像需使用新输出文件。以下命令在 ARM64 Linux 运行，Apple 可直接复用生成的镜像。运行器的 RESULT 和十六进制 OUTPUT 用于判断应用结果，运行器自身的退出码只代表虚拟机执行是否结束。

```sh
a=target/aarch64-unknown-none-softfloat/release
python3 -B tests/abi/guest/arm_code_service.py --native "$package" target/service-files "$root" "$a/arm.ram" target/server.ram
"$runner" target/server.ram --store target/editor-disk 8192
```
