# 持锁 vCPU 暂停和恢复

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 要验证的问题

[跨核 futex](common-kernel-guest-futex-20261214.md) 使用每桶短锁。持锁者即使关闭 Guest 中断也可能被宿主暂停。此次验证另一颗核能否结束有限自旋，放开本地抢占限制，等待持锁者继续执行，然后恢复相同的系统调用。

## 方法

`75d68cad` 新增 `--pause`，只适用于 `--smp --handoff`。专用镜像在指定核第一次获得桶锁、尚未修改桶时执行一次 OUT 到端口 0xf5。运行器检查端口、方向、长度和 CPU 标记后，将对应的宿主执行线程暂停 30 毫秒。KVM 在再次进入时完成该指令。WHPX 校验指令长度为 2 后将 RIP 推进两字节。两者都不修改锁、等待队列、时间戳或调度结果。

对端尝试拿锁，在 16 次有限重试后退出抢占保护，向持锁者发送请求。持锁者在释放短锁后才能处理中断。等待方用 Guest 时钟记录最长一次等待确认的时长，以及这次等待中执行 STI、HLT、CLI 的次数。测试要求至少观察到 10 毫秒等待和一次 HLT，排除持锁核已恢复、对端才开始竞争的情况。

每次启动跑 8 批各 64 轮双向交接。沿用同一 Linux ELF、掩码、超时取消、TID 复用、TLS 和向量现场断言。暂停核必须进入运行器两次，对端一次。两颗核都要返回正确的最终 OUT。

## 实测

每个后端与用户状态组合运行整数和 SSE2 两版内核，每版分别暂停两颗核各三次。表内为每组 6 次最长等待的中位数，单位为毫秒。

| 后端及用户状态 | 暂停启动核，对端等待 | 暂停第二颗核，启动核等待 |
|---|---:|---:|
| KVM SSE2 | 30.28 | 30.30 |
| WHPX SSE2 | 30.42 | 30.37 |
| WHPX AVX | 30.39 | 30.35 |
| WSL2 KVM AVX | 30.21 | 30.30 |

48 次均通过，共完成 24,576 轮交接。最长等待样本范围为 29.63–31.15 毫秒，每个样本都记录到一次 HLT。等待时间取决于另一颗核何时恢复。本次未测宿主执行线程的 CPU 占用，也不能由 HLT 次数推出虚拟化平台内部退出次数。

普通镜像另跑 40 次，完成 103,424 轮，两个 vCPU 每次各进入运行器一次。WHPX 整轮中位数为 20.48–22.29 微秒。分方向单次唤醒的 p50 为 9.65–11.12 微秒，p99 为 14.20–31.42 微秒。AVX 用户态配整数内核时尾部波动较大，尚无依据据此选择内核向量策略。

四种普通构建与上批的可执行段逐字节一致。每个镜像仅只读段有 26 字节变化，均在 futex.rs 和 smp.rs 的源码位置记录中。仅替换这些记录的行号后，四个镜像的 SHA-256 均与变更前一致。反汇编确认普通镜像没有 0xf5 暂停指令。

## 复现

在 Runtime 根目录执行。Windows 和 AVX 配置沿用[双核交接](common-kernel-guest-futex-20261214.md#复现)的编译选项，镜像再进入 pause 子目录。

```sh
python3 -B tests/abi/guest/build.py --smp --handoff --pause
python3 -B tests/abi/guest/build.py --smp --handoff --pause --simd
a=target/x86_64-unknown-none/release/smp/pause
b=target/guest-sse/release/smp/pause
cc -pthread -std=gnu11 -Wall -Wextra -Werror -O2 tests/abi/guest/kvm.c -o target/kvm
python3 -B tests/abi/guest/handoff.py --native "$a/guest-handoff" target/kvm "$a/handoff.ram" "$b/handoff.ram"
```

paused 行依次为持锁 CPU、对端最长等待的纳秒数、此次 HLT 次数。此次只注入单个持锁者暂停，尚未覆盖多个争用者的公平性、任意指令暂停、整机快照恢复或跨 VM 迁移。
