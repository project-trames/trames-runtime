# amd64 标准 AVX 任务现场与 Linux ABI（2026-12-09）

WHPX Phase4B 的共享接口：保留原 512B FXSAVE，任务现场新增可选 256B YMM 上半部。
Some 表示 AVX profile；None 保持传统后端。标准用户 XSAVE 为 832B、XCR0=7，后端
原生压缩缓冲不进入共享状态。没有新协调线程或普通访存屏障。

信号帧使用 64B 对齐、832B 标准图像和尾部 magic，软件区标识总长度 836B。
既有 staged sigreturn 保留已完成 GPR/mask/altstack，输入在 backing-page wait 后
不重读；有效完整状态一次替换 FP/YMM。旧 FX 图像清空上半部；坏扩展 header/MXCSR
永久失败时清空 FP/YMM，pending 不清空。标准 XRSTOR 的 MXCSR 规则包含 SSE BV
为零的情况。NT_X86_XSTATE 读写包含完整 YMM；短 SET 返回 EFAULT、坏图像不提交，
传统 NT_PRFPREG SET 保持上半部。KVM 测试后端仍明确拒绝 Some，不冒充 AVX 支持。

## 验证

- Apple：execution 12 项、guest-amd64 kernel 全部 218 项通过；execution 与 kernel
  targeted strict clippy、产品 workspace check 通过。Kernel clippy 使用 native-code
  feature 并 --no-deps，避免未修改依赖的既有配置警告变成错误。
- Linux x86_64 真机：execution 12 项、kernel 218 passed/2 ignored；以当前 monitor
  汇编生成镜像，原 KVM syscall/iretq/GPR/supervisor PF/pending I/O 冒烟通过。
  J4105 无 AVX，Linux 的结果证明共享 wire/传统路径，不证明 YMM 指令执行。
- Windows：execution 12 项、kernel 218 项、WHPX 65 passed/1 ignored（普通与 profiler）
  及 strict clippy 通过。真实 AVX2/FMA/F16C、XSAVE/XRSTOR、全部 16 个 YMM 的
  信号/rt_sigreturn/fork、1/20 CPU 调度及 20 个独立 vCPU/owner-thread 迁移通过。
  1000 次同任务 syscall 的原生 FP/XSAVE API 读写计数均为零。
- Apple/Linux WHP cfg 隔离及 Linux GNU amd64 Session check 通过；Memory/页表逻辑未改变，复用前阶段已通过
  的三平台 Memory 和页表回归。未因此声称应用启动目标或 Geekbench 已完成。

首次 Windows 新测试误写 Permissions::R，改为既有 READ 后通过；首次 Linux KVM
启动漏传镜像参数，补全后通过。均未掩盖为功能成功。Apple 初次 debug2 构建磁盘
不足，仅清理三个已确认的 Cargo incremental 缓存后以 debug0 构建成功。

Windows 公开 WHP XSAVE API 的实际压缩图像适配与应用量化见产品对应记录。
