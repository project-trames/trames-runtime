# 原 Session 在 ARM64 EL1 执行静态 ELF

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

代码提交 `e7f76271`，第 381 批。

## 首次真实特权执行

[共用启动代码](../../guest/common/session.rs)在常驻执行器中建立原 `trames_session::Runtime`。它从内存中的静态 ELF 创建原 Linux 进程、VFS 和 Memory，由 Session 处理调度、系统调用、信号和退出。监控器准备 RAM、启动时钟和随机页，检查最终 MMIO。镜像未链接旧 Guest 的系统调用分派、进程表或文件系统。

[ARM64 执行后端](../../guest/aarch64/session/cpu.rs)通过 `eret` 进入 EL0，异常返回原调用者。内核栈有双侧保护页。内核按 softfloat 构建，与旧入口共用通用寄存器和 SIMD 汇编。用户程序验证通用寄存器、栈、NZCV、TLS、Q0 到 Q31、FPCR 和 FPSR。每次异常仍完整交接向量状态。

- 启动页切换到仅限 EL1 的高地址映射。EL0 使用独立页表，按原 Memory 的权限、配额、存储和写发布协议首次映射。用户返回后立即切到空根。短锁只用于移入、移出表所有权。相同地址空间与发布版本复用页表，映射或写时复制版本改变时退役原表，复用用户 ASID 前失效旧翻译。
- 两端首次进入原并行访存路径时均在 `parallel/access.rs` 触发高位断言。原缓存把帧指针最高位当判别位。现在所有并行缓存行直接保存完整帧指针，显式帧由固定分块持有，匿名帧继续由访问作用域和缓存行持有。协调端只给页号和槽索引分类。Hosted JIT 的用户地址窗口与投影边界未变。

## 验证结果

同一份 Release 镜像在本机 Apple HVF 与 Linux ARM64 嵌套 KVM 上各执行八次。逐次启动新 VM，检查终止 MMIO、退出状态、缺页次数及输出。反汇编检查覆盖 3,487,930 条指令，未发现宿主系统调用或超调用。

| 用户程序 | HVF | KVM |
| --- | --- | --- |
| 正常路径，含 4096 次 getpid、匿名映射、权限收回、EFAULT、madvise、动态代码发布和卸载 | 退出 37，12 字节，18 次缺页 | 退出 37，12 字节，18 次缺页 |
| PROT_NONE、解除映射后读取、不可执行页跳转、只读页写入 | 全部退出 139 | 全部退出 139 |
| 读内核正文、写内核启动页、跳到内核正文 | 全部退出 139 | 全部退出 139 |

在开发镜像中，每次返回 Session 都销毁页表会让正常路径产生 4120 次缺页。改为由原地址空间持有后两端均为 18 次。该数字是程序全程的 EL0 访存和取指异常次数。未测桌面吞吐或 WHPX 延迟。

- Hosted 内存库启用 native-code 后，macOS 480 项、Linux ARM64 492 项通过，各有 6 项默认忽略。Linux 原生 JIT 的三项直通映射测试以及单独运行的 512 MiB 映射回收测试均通过。Android ARM64 原生 JIT 与 x86_64 裸目标内存库编译检查通过。
- 原 ARM64 入口使用共享汇编重新构建后在 HVF 通过静态程序检查。

## 复现

在 Runtime 根目录执行 `python3 -B tests/abi/guest/arm_session.py target/session`。在对应宿主上用 `cc -pthread -O2 -Wall -Wextra -Werror -DSESSION_BOOT tests/abi/guest/arm.c -o session-monitor` 构建监控器。macOS 另加 `-framework Hypervisor` 并用 `codesign -s - --entitlements tests/abi/guest/hvf.plist -f session-monitor` 签名。

```sh
set -e
./session-monitor target/session/session.ram
for test in none unmapped nx ro kernel-read kernel-write kernel-exec; do
    ./session-monitor target/session/session.ram "$test"
done
```

## 边界

当前使用可信的单 vCPU 测试启动器、128 MiB 内存、一次性随机页和静态程序。外部共享文件映射、设备、定时抢占、休眠唤醒、多核 TLB 和 amd64 特权入口尚未接入此路径。尚未替换产品启动器。旧入口的动态程序、设备和多核验证仍依赖旧实现，保留这些调用方直到原 Session 接管。Hosted 解释器、JIT 和虚拟化部署保持原入口。
