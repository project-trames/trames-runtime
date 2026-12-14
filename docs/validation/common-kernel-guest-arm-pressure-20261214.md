# AArch64 物理区间复用和宿主主动回收

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 保留空段的收益和代价

Runtime `f213ef50`。沿用[双核弹性内存](common-kernel-guest-arm-extent-20261214.md)测试程序，固定首个 256 KiB 区间，其余七段由宿主授权。启动时可指定空闲后允许保留的动态段数。此目标不阻止仍在使用的页面增长，默认值为零。分配仍优先从低编号段取页，回收从高编号段开始。普通释放仅复查此次编辑触及的段，宿主压低目标时才考虑所有已授权段。保留的帧再次交给用户前仍须清零。

两端分别用 A 版整数内核运行同一份双核镜像。每次 32 轮，75 次系统调用、33,343 次缺页。六对独立启动交替交换测试顺序，表中为运行器计时，单位为毫秒，括号内为最小值与最大值。

| 运行环境 | 立即归还中位数 | 允许保留七段中位数 |
| --- | ---: | ---: |
| Apple HVF | 19.752（17.944–21.714） | 10.229（9.761–13.417） |
| Linux 嵌套 KVM | 827.366（807.942–919.383） | 29.458（28.409–34.870） |

立即归还每次运行有 256 次扩容和 256 次归还。保留组第一轮填满七段后，剩余 31 轮没有物理内存请求。按每千次缺页计，两组的扩容与归还请求总数分别约 15.36 和 0.21。保留组在工作结束时仍持有 1.75 MiB 动态区间，随测试虚拟机销毁。两组峰值相同。时间含启动、实际增删映射、预填非零数据、清零、用户访问与退出，未计入结束后销毁虚拟机的开销。该对照说明了此负载中反复跨边界增删物理区间的成本，无法外推 Firefox、WHPX 或裸机 KVM 的加速比。

## 主动回收

宿主用单个对齐的 64 位字发送序号、微秒预算和目标段数，通过虚拟 GICv3 的 SPI 32 通知指定核。HVF 使用 `hv_gic_set_spi`，KVM 使用 `KVM_IRQ_LINE`。Guest 在中断应答结束后检查请求，在地址空间锁内关闭可归还段，解锁后撤销内核别名、广播失效、请求宿主撤销二阶段映射。宿主确认前，该段继续计入尚未归还的物理量。

回收期限从 Guest 接收命令时开始，使用虚拟计数器。每核的时间片和回收期限分别保存，硬件定时器按最近的截止值编程。时间片切换或进入 WFI 仍保留回收截止值。正常报告与超时记录分开，均包含序号、未确认归还的段掩码、尚未收回的动态段掩码及其中被占用的页数。后续释放更新当前值，保留此前错过期限的记录。失效序号、重复序号和超出上限的目标不能修改策略或延长期限。

### 验证结果

两端的整数版、SIMD 保存版和保存后清空向量版均通过以下场景，每组只申请七段并在结束前全部归还。

- 两核执行用户程序时先预热 32 轮，再只保留第 1、7 段各一页。宿主依次要求保留三段、两段和零段。最后一次给出 5 ms 期限，Guest 在没有新系统调用或用户缺页的情况下报告仍占用两页共 8 KiB，影响两个 256 KiB 区间。用户随后核对两页内容并释放，动态区间数降到零。
- 只在启动核运行用户任务时，把通知发给 WFI 休眠中的第二核。该核完成五次归还，启动核在用户释放最后两页后完成余下两次。
- 延迟第二个命令的宿主确认 10 ms，预算为 5 ms。超时记录显示第 2 段在等待宿主确认，第 1、7 段仍有用户引用。确认后第 2 段才从当前记录中清除。阻塞于宿主期间的超时在核恢复执行后报告。
- 16 个线程抢占运行时发出相同命令。在最后 5 ms 预算内，目标核在 HVF 上完成 20 次抢占，在嵌套 KVM 上完成 18 次抢占。两核均完成令牌交接和寄存器检查。

24 组回收测试中，宿主从提交最后一条有效命令至观测到超时用时 5.046–7.393 ms，其中包括投递与测试端采样延迟。测试驱动使用专用用户字控制阶段，等待记录时定时检查。Guest 通过中断接收通知，无需轮询。

## 复现

按[双核构建步骤](common-kernel-guest-arm-smp-20261214.md#复现与剩余工作)重建六个镜像及两端运行器，使用 `arm_check.py --pressure --elastic --preempt --smp --hold --pause --samples 8`，其余参数沿用原步骤。两端均通过共享物理池的占用与并发取页单测，以及既有抢占、权限、弹性内存、持锁暂停和寄存器恢复回归。

复测表中耗时时，在 Runtime 根目录使用如下命令。Linux 将运行器路径换为对应的 arm-kvm。两组分别取 RESULT 行末尾纳秒数的中位数。

```sh
python3 - target/arm-hvf <<'PY'
from pathlib import Path
import statistics, struct, subprocess, sys, tempfile
ram = bytearray(Path('target/aarch64-unknown-none-softfloat/release/threads.ram').read_bytes())
struct.pack_into('<III', ram, ram.index(b'M5thread') + 8, 32, 0, 9)
samples = {'--elastic': [], '--retain': []}
with tempfile.TemporaryDirectory() as tmp:
    path = Path(tmp) / 'trial.ram'
    path.write_bytes(ram)
    for i in range(6):
        for flag in list(samples)[::1 if i % 2 == 0 else -1]:
            out = subprocess.check_output([sys.argv[1], path, flag], text=True, timeout=8)
            result = next(r.split() for r in out.splitlines() if r.startswith('RESULT '))
            assert result[1:4] == ['0x4d350025', '75', '33343']
            samples[flag].append(int(result[-1]))
for flag, series in samples.items():
    print(flag, statistics.median(series), series)
PY
```

本次没有改变产品默认内存策略。当前测试上限仍为两颗 vCPU，物理授予和归还使用同步设备请求。尚未实现带有在途设备操作的整机保存恢复，也未覆盖产品应用。
