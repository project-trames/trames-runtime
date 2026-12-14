# AArch64 Guest 的 Debian 动态程序、文件映射和进程创建

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 验证结果

Runtime 代码提交 `933f65a2`。在可信的启动归档中放入 Debian 13 arm64 的动态装载器、libc、libtinfo、dash、Bash 和五个 coreutils 程序。原版程序和库均未打补丁。脚本生成 usr 合并布局和符号链接，另放入一份独立的 ABI 探针和一个 4,097 字节的数据文件。

在 AArch64 Linux 上用同一套 Debian 装载器和库运行 13 组对照。外部命令也显式指定这套装载器，避免混用宿主发行版。HVF 与 Linux 虚拟机中的嵌套 KVM 各运行整数、SIMD、内核主动覆盖向量寄存器三版，每版 13 组，合计 **78 次 Guest 启动**。核对退出码、输出、内核异常报告、栈用量和未实现调用集合。

| 覆盖 | 结果 |
| --- | --- |
| true、false、echo、printf、cat | 返回值、参数、格式化和标准输入一致 |
| dash | 外部命令、管道、命令替换、重复启动、退出码传播与从标准输入执行脚本通过 |
| Bash | 能执行外部命令、管道并取得 false 的状态 1。原生跟踪观察到连接 `/var/run/nscd/socket`。Guest 在 `socket` 处返回 ENOSYS，Bash 继续执行。仅这组允许报告调用号 198，其余用例要求未实现调用集合为空 |
| 独立 PIE | 6 MiB 匿名映射跨多个叶表，覆盖固定替换、冲突、仅执行页、权限降级、文件描述符复用、文件末页补零、私有修改和丢弃后重取。子进程默认 SIGSEGV、SIGBUS 状态和自定义处理器收到的地址及错误码均与 Linux 一致。处理器修复映射后能重试原指令 |
| 进程状态 | 同一探针检查父子 TID、rseq 继承与注销、robust 普通和 pending 条目、vfork 让出 CPU 后的唤醒顺序、资源限制继承、访问检查、时间和跨页随机数。仅探针关闭装载器的自动 rseq 注册 |
| 连续执行 | 同一 dash 会话中连续执行 260 次 /bin/true，越过原有的 256 次 exec 熵样本上限。六次均得到 260，记录 8,103 次系统调用及 17,517 次 Guest 内解决的缺页 |

这组 Debian 用例的 EL1 栈最高记录为 20,008 字节，容量为 65,536 字节。每个用例只核验正确性。嵌套 KVM 的耗时包含外层虚拟化成本，数据不足以比较 SIMD 方案或判断桌面性能。

## 机制和边界

- 动态启动保留四个进程槽。每个进程有 64 MiB 用户映射区和单独的 120 KiB 用户栈。运行器为四个进程保留 256 MiB 匿名后备区，普通页表建立、缺页和权限变更在 EL1 完成。启动归档容量仍为 10 MiB。普通 fork 复制已驻留私有页，尚无进程间写时复制。
- PIE 与解释器装入前检查区间和权限。brk 从程序末端增长，普通 mmap 从高地址向下放置。不可变文件可以私有映射或只读共享映射，页记录引用启动归档中的原始范围。可写卷文件和匿名共享映射仍未接入这条路径。
- 复用通用 clone 参数解析、信号帧、rseq、robust 链表遍历及资源限制事务。vfork 子进程借用原页表，持有独立的文件描述符表，成功 exec 或退出时唤醒父进程。普通 fork 的子 TID 在子页表启用后写入。未接入优先级继承 futex。动态入口仍将单线程多进程与共享地址空间的线程组分开。
- 可修改的限制为 RLIMIT_NOFILE，上限 64，作用于 open、dup、fcntl 和 pipe 分配。其他资源按固定配置查询，不能执行的变更明确返回错误。fadvise64 校验描述符与建议值，常驻只读归档没有额外的预读或回收动作。
- getrandom 和后续 exec 的 AT_RANDOM 共用单 vCPU 的熵流。宿主通过 getentropy 填充 4 KiB 只读管理页。页耗尽时由同步设备写入请求补充。HVF 测试器校验设备地址、有效的 32 位写入，允许编译器选择源寄存器。
- 这批覆盖受控的 Debian 用户空间子集。尚未启动 systemd、code-server、Firefox，未验证 WHPX、产品存储根目录或动态进程快照。下一步需要处理本地套接字与事件等待，并扩展文件后备对象的生命周期。

## 回归与复现

原版 Alpine、进程和管道、交互终端与作业控制、v4 写入和重启读回、异步存储等待均通过。静态双核抢占、内存压力与回收、暂停、同后端和双向跨后端快照恢复通过，负例检测到预期的向量破坏。macOS 和 Linux 的 `cargo test --locked -p trames-kernel --lib futex` 各通过 22 项。amd64 整数及 SSE 两版完成构建和指令检查，本批未运行 amd64 虚拟机。

按 [ARM 入口验证](common-kernel-guest-arm-20261214.md) 重新构建测试运行器和镜像。解包下列 Debian trixie 的 binary-arm64 包至同一目录，`root` 指向包含 usr 的目录。脚本仅读取所需程序与库，归档和启动镜像使用临时目录。

| 包 | 版本 | SHA256 |
| --- | --- | --- |
| libc6 | 2.41-12+deb13u5 | `0966fc3da1a26cc57647c68b5736f791b6e7eb498173a7993f63b6c89b4ed4f5` |
| libtinfo6 | 6.5+20250216-2 | `2a747f7fff3c2347c357387a7133df997410f07ba1b1df1a1461a97bd7fbc2fc` |
| bash | 5.2.37-2+b10 | `9e2d2b3646b250f53be79b6128d9cff5e99cc5ff4a8c84e58efab59ad9bb0ddc` |
| dash | 0.5.12-12 | `ce4c8688a1a3ea510186ba95aba74d4c49863094e47e1effc0b602839e840c04` |
| coreutils | 9.7-3 | `99b2531e8d16e4f2d3f239ae3cb57913ec1f43764d2d6cd5c69154cbb1e57f3e` |

在 Runtime 根目录运行。macOS 使用 target/arm-hvf，Linux 使用 target/arm-kvm 并加 --native。

```sh
clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -O2 -ffreestanding \
  -fno-stack-protector -fpie -c tests/abi/guest/arm_debian.c -o target/debian.o
"$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf \
  -z max-page-size=4096 -pie --dynamic-linker /lib/ld-linux-aarch64.so.1 \
  target/debian.o -o target/debian-probe
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
if [ "$(uname)" = Darwin ]; then
    set -- target/arm-hvf
else
    set -- --native target/arm-kvm
fi
python3 -B tests/abi/guest/arm_debian.py "$@" "$root" target/debian-probe \
  "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
```
