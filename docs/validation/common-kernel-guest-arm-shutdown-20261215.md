# AArch64 Guest 定时信号等待与 Debian 关机事务

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

代码 `39879a11`。接续[系统总线与持续订阅](common-kernel-guest-arm-subscriptions-20261215.md)。本批在单 vCPU 动态 AArch64 Guest 中接入 rt_sigtimedwait，并验证 Debian 13 的服务停止、同步子进程等待和关机出口。文件系统卸载仍有错误。

## 信号等待

首次使用发行版 systemd-shutdown 时，PID 1 两次报告同步失败，未实现调用包含 137。Guest 已有 sync 系统调用，但缺少等待同步子进程时使用的 rt_sigtimedwait。接入后，原场景两次同步均未再报告失败，未实现调用中不再出现 137。

[信号处理](../../guest/aarch64/process/signals.rs)将 rt_sigsuspend 和 rt_sigtimedwait 接到同一个通用内核 WaitOperation。校验内核信号集长度和时间参数，剔除不可屏蔽信号，先选取已排队信号，再检查超时。复制 siginfo 失败时不撤销已经发生的出队。暂停只保存已经接收的等待条件、用户地址及绝对截止时间，阻塞时归还执行槽。唤醒后回到原任务的地址空间，重新检查同一条件，不重新读取用户输入或延长超时。

[线程组路由](../../guest/aarch64/schedule/family/groups.rs)把同步等待指定信号的线程列为可选接收者。普通投递掩码不变。[中断路径](../../guest/aarch64/schedule/family/send.rs)撤销等待者的定时器。无匹配信号时，超时返回 EAGAIN，其他可递送信号打断等待时返回 EINTR。仍沿用 Guest 原有的每任务收件箱和实时信号队列上限，没有新增宿主同步或轮询线程。未引入 Linux 完整的进程级共享待决队列。

## 关机事务

[验收脚本](../../tests/abi/guest/arm_systemd.py)的 `--shutdown` 保留上批的 socket 激活、依赖失败、持续订阅和在线重载。改由观察者退出触发 poweroff，载入 Debian 的 poweroff.target、systemd-poweroff.service、shutdown.target、umount.target、final.target 和 systemd-shutdown。检查 trames.service 的 ExecStop 先完成，随后 dbus-daemon 发送 STOPPING=1、成功退出、关闭监听 socket。PID 1 到达关机目标后两次同步，向剩余进程发送 TERM 和 KILL，最终由 Guest PID 1 发出关机请求，记录 POWER 1 1。独立重启读回九行动作记录和完整的订阅事件。

本次各次控制台关机依然两次报告无法读取 /proc/self/mountinfo。到达 umount.target 不能证明所有文件系统已经卸载。还可见关闭转储和设置进程参数区的诊断。关机用例记录 ENOSYS 167、220、230、280。当前结果仅覆盖隔离的临时盘和自定义服务集，未验证掉电持久性、完整 Debian 默认启动树、多 vCPU 或 WHPX。

## 验证

- [信号和定时器](../../tests/abi/guest/arm_watch.c) 39 项、[线程组](../../tests/abi/guest/arm_family.c) 8 项，原生 Linux 47 项通过。Apple HVF 和嵌套 KVM 各三种镜像合计 282 项通过。新增 9 项覆盖错误地址和长度、超时、标准信号合并与实时 FIFO、SIGCHLD、无限等待、SA_RESTART 下的中断、已待决的 sigsuspend、glibc 包装及非主线程接收进程信号。
- 两端各三种镜像、无终端与控制台两种启动方式，12 次有序关机及读回通过。上批三种模式另外 36 次通过。六种内核构建检查和布局检查通过。两端均通过包含进程、文件等待、PTY、Unix socket、Node 和 code-server 版本查询在内的 17 组相关回归，线程组结果与上项有重合。
- 在产品仓库根目录复用上批文件树、监听器和运行器，可按下列命令复现。Linux 在 Lima 中将运行器换成 /mnt/trames-output/common241/store-kvm，两个探针的 Python 命令加 `--native` 执行原生参照。关机测试只在 Guest 中运行。

```sh
(cd runtime && clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -O2 -ffreestanding -fno-stack-protector -fpie -c tests/abi/guest/arm_watch.c -o target/watch243.o && "$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf -z max-page-size=4096 -pie --dynamic-linker /lib/ld-linux-aarch64.so.1 target/watch243.o ../target/common193/root/usr/lib/aarch64-linux-gnu/libc.so.6 -o target/watch243-probe)
(cd runtime && clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -O2 -ffreestanding -fno-stack-protector -fpie -c tests/abi/guest/arm_family.c -o target/family243.o && "$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf -z max-page-size=4096 -pie --dynamic-linker /lib/ld-linux-aarch64.so.1 target/family243.o ../target/common193/root/usr/lib/aarch64-linux-gnu/libc.so.6 -o target/family243-probe)
cd runtime
python3 -B tests/abi/guest/arm_watch.py target/store241-hvf ../target/common193/root target/watch243-probe target/aarch64-unknown-none-softfloat/release/arm.ram target/aarch64-unknown-none/release/arm.ram target/aarch64-unknown-none/release/clobber/arm.ram
python3 -B tests/abi/guest/arm_family.py target/store241-hvf ../target/common193/root target/family243-probe target/aarch64-unknown-none-softfloat/release/arm.ram target/aarch64-unknown-none/release/arm.ram target/aarch64-unknown-none/release/clobber/arm.ram
python3 -B tests/abi/guest/arm_systemd.py --shutdown target/observer242-probe target/store241-hvf ../target/common212/root target/aarch64-unknown-none-softfloat/release/arm.ram target/aarch64-unknown-none/release/arm.ram target/aarch64-unknown-none/release/clobber/arm.ram
```
