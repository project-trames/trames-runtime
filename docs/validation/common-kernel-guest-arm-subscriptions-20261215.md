# AArch64 Guest 默认目标、系统总线激活与持续订阅

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

代码 `2e90bad7`。接续[在线服务管理](common-kernel-guest-arm-manager-20261215.md)，沿用单 vCPU、Debian 13 systemd 257.13、现有三种镜像和私有临时盘。本批只改验收程序，没有改变内核或新增系统调用。

## 常驻订阅

[启动脚本](../../tests/abi/guest/arm_systemd.py)在两个新模式中去掉显式的 `--unit`，由 PID 1 查找测试用 default.target。通过 Requires 和 After 启动 trames.service、常驻 observer.service 和 client.service。监听器调用 Subscribe 成功后才发 READY=1，客户端执行上批的在线管理流程，并改为启动依赖 fail.service 的 blocked.service。要求前者 failed、后者 dependency，且后者的 ExecStart 没有写入意外记录。客户端成功退出后通过 OnSuccess 触发 finish.service。监听器读到该作业结果后同步 Unsubscribe，退出成功才由 PID 1 关机。

- `--observe` 用[独立进程](../../tests/abi/guest/arm_observer.c)链接 Debian 自带的 libsystemd，直连 /run/systemd/private。
- `--system-bus` 先由 PID 1 监听 /run/dbus/system_bus_socket，dbus-send 查询 ListNames 触发 dbus.socket 的 Incoming traffic，再由 PID 1 拉起 dbus-daemon 并交出监听描述符。用 sd_bus_open_system 和发送方匹配规则订阅，检查管理器日志中订阅和取消订阅的总线唯一名称相同。控制命令仍由短连接 systemctl 发出。

两种模式都在新启动的 Guest 中从原盘分别读回动作和事件。逐字节核对八行动作记录，核对 12 个 JobRemoved 的顺序、唯一 ID、对象路径和结果，另检查 Reloading 的开始和结束。解析 PropertiesChanged 的变体字典，折叠相邻重复值后检查 demo.service 的 11 个 ActiveState 阶段及其与作业完成的先后关系。控制台模式再与 PID 1 的作业编号和结果交叉核对。重启的两段操作只产生一个最终 JobRemoved。

## 结果

Apple HVF 和 Linux 嵌套 KVM 各运行软浮点、SIMD 和主动破坏 SIMD 寄存器的对照镜像，每种模式各跑无终端和控制台两次。共 36 次主动关机并读回动作，24 次订阅验收共收到 288 个作业结果。所有启动均只记录 ENOSYS 167、220、280。

| 模式 | HVF 通过 | KVM 通过 | HVF 控制台重置数 | KVM 控制台重置数 |
| --- | ---: | ---: | ---: | ---: |
| 原有管理客户端 | 6/6 | 6/6 | 0 | 21 |
| 私有连接订阅 | 6/6 | 6/6 | 3 | 15 |
| 系统总线订阅 | 6/6 | 6/6 | 0 | 12 |

18 份控制台日志中，51 条单元变更信号的连接重置都出现在最近一次私有连接状态变为 CLOSING 之后。脚本只在这个窗口接受该警告，并保留计数。日志没有给每次状态转换标注唯一连接 ID，不能逐条认定是哪一个客户端。常驻观察者所检查的事件完整，仍不能排除其他负载、其他属性或背压下丢消息。未修改断连行为。

## 复现

在产品仓库根目录使用上批的 Debian 文件树和运行器，按下列命令生成监听器和执行 HVF。嵌套 KVM 在 Lima 的 Runtime 目录运行相同 Python 命令，替换运行器为 /mnt/trames-output/common241/store-kvm。

```sh
(cd runtime && clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -O2 -ffreestanding -fno-stack-protector -fpie -c tests/abi/guest/arm_observer.c -o target/observer242.o && "$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf -z max-page-size=4096 -pie --dynamic-linker /lib/ld-linux-aarch64.so.1 target/observer242.o ../target/common212/root/usr/lib/aarch64-linux-gnu/libsystemd.so.0 ../target/common212/root/usr/lib/aarch64-linux-gnu/libc.so.6 -o target/observer242-probe)
cd runtime
for mode in observe system-bus; do
    python3 -B tests/abi/guest/arm_systemd.py --"$mode" target/observer242-probe \
        target/store241-hvf ../target/common212/root target/aarch64-unknown-none-softfloat/release/arm.ram target/aarch64-unknown-none/release/arm.ram target/aarch64-unknown-none/release/clobber/arm.ram
done
```

原管理流程将选项和监听器路径一起换成 `--manager`。本次使用精简的测试单元、允许 Guest root 通信的隔离总线和立即关机动作。尚未验证完整 Debian 默认单元树、发行版总线权限策略、长期驻留、正常有序关机、多 vCPU 或 Windows WHPX。
