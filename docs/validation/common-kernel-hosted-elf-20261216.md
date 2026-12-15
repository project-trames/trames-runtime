# 稀疏 ELF 装载与 Guest 重复逻辑清理

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

## 代码范围

Runtime `b04227c4`。按[单内核迁移规则](../roadmap/hosted-kernel-nostd-20261216.md#按模块删除重复实现)核对原 Hosted 和实际 Guest 调用者。

| 共有逻辑 | 调用者和已删除的代码 |
| --- | --- |
| [Metadata](../../crates/trames-execution/src/elf/metadata.rs) 保存已读的 ELF 头、程序头表和解释器路径，支持范围重叠、短读报错和挂起后继续 | [Hosted 输入](../../crates/trames-elf/src/input.rs)与 [Guest Stage](../../guest/common/exec/stage.rs) 共用。删除 Guest 的解析重试循环，部署层继续管理尚未收齐的块与目标页 |
| [Header::plan](../../crates/trames-execution/src/elf.rs) 推导程序头地址 | 删除 [Guest Plan::phdr](../../guest/common/exec.rs) 和 Hosted 装载器内重复推导，统一生成 AT_PHDR |
| [原 Session 的可执行文件输入](../../crates/trames-session/src/executable_input.rs) | 初次启动、进程替换和解释器沿用 VFS 执行句柄，保留原文件身份和等待状态。五端改用文件入口，CLI 直接文件可定位读取，显式导入仍完整写入 VFS |

在支持的 64 位目标上，ELF 和 VFS 执行输入不再因文件超过 256 MiB 失败。程序头表按 65,536 字节校验，ELF64 每项 56 字节，最多 1,170 项。原装载器在当前 PT_LOAD 内用一个 64 KiB 预读窗口，跳过段间空洞和无关尾部。等待目标页时保留窗口。直接运行相对路径时保留绝对的可执行文件标识，避免多级父路径缺失导致 glibc 初始化失败。

## 对照与实测

[原生对照](../../tests/abi/linux-sparse-exec.c)在 AArch64 Linux 生成 memfd，通过 execveat 执行。普通、1,170 项程序头、32 GiB 稀疏尾、32 GiB 偏移代码段、32 GiB 以外程序头这五例均按预期退出 42。补测 1,171 项程序头，原生与新版直接运行和导入运行都返回 ENOEXEC。旧版在稀疏输入报 EFBIG。新版 CLI 在默认内存配置、1 和 4 个执行槽以及显式导入下均通过。

Mac 调试构建用一个执行槽运行最初五个有效用例，绝对路径峰值常驻 40,763,392 字节，多级相对路径 40,599,552 字节。另一个尾部扩展至 256 MiB 加一页的 CPU 样例输出 cpu-memory-ok，峰值 35,323,904 字节。数值来自单次进程测量，不能推算大段全部实际映射时的内存占用。

## 验证范围

- 11 库基础测试 macOS 3,577、Linux 3,626 通过，两边各忽略 9 项。追加两个元数据测试后两端各复测 execution 42 项、elf 17 项。解释器 639 通过、7 忽略。
- iPad FFI 32、Android 核心 10、macOS 28、Linux 产品 17 通过。macOS 忽略 26 项、Linux 产品忽略 4 项。Windows Dev 从公开提交构建匹配的静态 amd64 客户端，核对启动代码哈希并通过 trames-windows 全目标原生编译检查，随后清除临时目录。
- Hosted HVF 1 项、KVM 9 项硬件测试通过。Guest 在 HVF 与嵌套 KVM 分别运行 9 种场景的整数、SIMD、SIMD 寄存器覆盖变体，各 27 次通过，覆盖静态程序、PIE、重叠段、写入、失败回滚和冷读等。
- AArch64 与 x86_64 裸链接检查分别检查 122,382 和 138,223 条指令，两个程序分别在 Linux 和 WSL2 实跑通过。完整 Guest 镜像另做构建检查。扫描器 8 项通过，1,051 个源文件中可机械替换的 std 引用为零。普通库文件候选仍有 722 处，含 561 处同步引用。

## 未完成范围

PT_LOAD 覆盖的内容仍由原装载器逐页安装。超大有效映射的按需缺页、Guest 任务替换、文件对象和页表提交仍需继续迁移。没有重跑完整 gVisor、WHPX 硬件、移动设备或浏览器验收。
