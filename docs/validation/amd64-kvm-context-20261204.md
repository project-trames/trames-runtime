# amd64 KVM 用户状态：x87、SSE2、TLS 与 syscall 安全点

日期：2026-12-04。分支 `research/amd64-kvm`，前一提交 `cb8442f7`。
本批在真 amd64 KVM 上验证完整基线用户状态，并接回 canonical Memory/Linux 的
有界集成 example；**生产 backend/session 尚未完成**。没有 amd64 解释器或跨 ISA 执行。

## 硬件运行

新增 `amd64-kvm-context`：一个 vCPU 交替换入两个 `X86_64UserState`，各运行四轮，
共 8 次真实 ring-3 SYSCALL。任务具有不同的 GPR、栈、DF、FS/GS base、x87 控制字、
MXCSR 与 FP 内容，逐轮检查：

- x87 `FLD1/FADDP` 的累加结果与 x87 tag、控制字、data pointer。
- SSE2 `PADDQ` 的两条 64 位 lane；全部 16 个 XMM 寄存器保存恢复。
- guest `STMXCSR/FNSTCW` 把实际控制寄存器写入各自 TLS，host 独立核对。
- guest 从 FS/GS 读取不同 TLS 数据，base/selector 在换入换出后保持一致。
- GPR、用户 RSP、RCX/R11 与 resume PC/flags；返回值确实由 guest continuation
  比较，再增加任务自己的 RBX 计数。不是仅对 ioctl buffer 作数据往返。
- pending OUT 完成前拒绝 checkpoint/restore；初始 shim 不能冒充用户退出。
  无效 MXCSR、未实现的 GDT/LDT TLS selector 在修改 vCPU 前拒绝。

前批 `amd64-kvm-runtime` 现在也通过完整用户 checkpoint 捕获原始 syscall entry、
写入返回值并恢复用户状态。最终 bundle 验证了 **12 次真实 Runtime syscall**、
文件 I/O、stdout、fork Memory COW、mprotect 撤权、dirty publication 和 owner 存续。

## MXCSR 的实机发现

最初按 legacy `KVM_GET_FPU/KVM_SET_FPU` 转换。完整状态比较立即发现 MXCSR 丢失，
该失败日志保留。上游 [Linux v6.14 的这两个实现](https://github.com/torvalds/linux/blob/v6.14/arch/x86/kvm/x86.c#L11418-L11460)
确实都省略了 MXCSR；不能因 UAPI struct 有字段就认为保存恢复完整。

最终改用 XSAVE transport，仍只向 Runtime 输出基线的 512-byte FXSAVE64 用户状态：

- 检查 host FXSAVE 的 MXCSR mask 支持当前 DAZ profile。
- 按 VM 的 `KVM_CAP_XSAVE2` 返回长度分配 host buffer，存在该能力时使用 GET_XSAVE2；
  旧接口回退长度为 4096。SET_XSAVE 也使用完整报告长度，不能凭 ioctl 编码大小分配。
  依据 [KVM XSAVE API](https://docs.kernel.org/virt/kvm/api.html#kvm-set-xsave)。
- 恢复时只置 x87/SSE 的 XSTATE_BV，标准布局，其余组件和保留区清零。
  捕获时拒绝额外组件，清理 guest 保留/软件字节；ioctl buffer 不进入用户信号帧。
- guest 仍不广告 XSAVE、AVX 或其他扩展，CR4.OSXSAVE 保持关闭。
  这个宿主传输接口的选择不代表扩大 guest 指令或信号 ABI。

PVE 实际报告 host buffer 为 4096 字节；更大动态 xstate 的宿主未实测。

## 验证与边界

- 最终 PVE bundle 三个程序全部通过，SHA256 检查通过。
  约 193ms、CPU 163ms、峰值 3.1 MiB、测试 swap=0。
  一核 quota、896 MiB MemoryMax、60s 上限，串行运行，无远端编译或安装。
- 宿主最终 running，memory PSI averages=0，约 1208 MiB available；既有服务保持运行。
- Linux amd64 两个 execution examples 和 Runtime integration 严格 Clippy 通过。
  Apple ARM、Linux ARM 对应 examples 编译检查通过；这些平台只编译拒绝运行的入口。
  UAPI C oracle、Rustfmt、Python 编译与 diff 检查通过。
- 本批没有更改生产库实现；复用前批 CPU 契约、ARM session 与 ABI 测试，不重跑完整矩阵。

状态复制只允许可信初始/已完成 SYSCALL 安全点；尚未保存任意异常或中途被打断的 shim。
当前仅支持固定 CS/SS、零 FS/GS selector、低地址 fixture，以及原有单 worker 内存门禁。
尚无真实 scheduler task 发布、clone/exec/信号切换、死循环抢占或多 worker 迁移验收。
后续需接入生产 x86 backend 和 session；不能把这轮 2-context fixture 当作两进程产品。

复现仍使用 `tests/abi/build-amd64-probes.py --runtime`，在开发主机编译后上传 bundle，
在有界服务中运行 `run-tests.sh`。[日志、产物与源码摘要](amd64-kvm-context-20261204/)
包含首次失败和最终通过记录。
