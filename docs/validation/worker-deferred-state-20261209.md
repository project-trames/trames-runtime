# Explicit worker register materialization · 2026-12-09

WHPX Phase 1D Step 2 增加一个明确的 worker 批次契约，避免让原有公开执行方法
悄悄返回陈旧 FP/TLS。共享 Runtime 只接边界，不增加调度/资源服务线程。

## 契约

`Cpu::run_scheduled_deferred` 默认转发既有 scheduled entry；只有主动实现它的
后端可在同一 bounded assignment 的普通 GPR-only syscall 中保留 live FP/TLS。
`materialize_execution_state` 默认 no-op。既有 run/run_parallel/run_scheduled/
run_quiesced 的完整状态保证保留，不把 FP lease 放进可迁移 CPU 的宿主指针或句柄。

Runtime 在以下实际读取/替换边界同步：ptrace update、trace stop、signal delivery/
frame resume、sigreturn、arch_prctl，以及每次 assignment 结束（含 catch_unwind）。
trace 的同步留在真正调用的 snapshot 闭包中，因此远程 attach 的竞态不会绕过
完整状态检查，普通未跟踪 syscall 也无需多读 FP。不能从闭包返回底层 Host error
时同步失败触发既有 catch_unwind/fatal 路径，仍在原 worker 尝试最终补齐和清理。
park/wait、迁移、clone/fork、NativeCall、真实异常和调试均不携带陈旧状态离开 worker。

WHPX 用一次分配的 engine identity 拒绝错 worker，普通 CPU 的 whole-state getter/
clone/TLS setter 在未物化 lease 时 fail-fast。实际 Runtime 调用已接同步钩子。
若检测到宿主替换 FP bank 或 FS/GS 值，先读取硬件，再保留被替换字段；FP bank
是完整值，部分 FP 编辑必须先物化。没有通过任务指针相等推断 FP 未变化，也没有
每条指令/普通访存的原子计数或新锁。

## 验证

- Apple：trames-session 默认/guest-amd64 cargo check；产品 workspace cargo check。
  worker conformance **79 passed / 2 ignored / 500 filtered**，包括 signal copy wait、
  rseq、job control、I/O parking、线程退出。AArch64 backend 使用默认 no-op hooks。
- Linux 原生 `root@pve.lan`：同一共享源码编译的 GNU amd64 worker conformance
  **79 passed / 2 ignored / 500 filtered**，glibc 2.41；并通过 guest-amd64 session
  cfg check。执行的是原有 AArch64 interpreter conformance，不冒充 KVM amd64
  guest 或 WHPX 的 Linux 运行验收。
- Windows 真机：WHPX release **51 passed / 1 ignored**，profiler 开/关均通过，
  strict clippy 通过。真实 ELF 的 1/20-core case 检查 signal frame 中刚写入的
  XMM0/XMM15/x87/MXCSR，handler clobber 后 rt_sigreturn 恢复，并验证 fork 继承。
  另测错 worker、未物化 clone、宿主 FP/TLS 替换、0 budget、取消、真实异常与跨 vCPU。
- 1000 次显式 deferred syscall：get=0、set=1000、写寄存器=1000，普通约4.100ms；
  原公开完整状态方法仍 get=1000（32k 寄存器）、set=1000，约10.787ms。两种方法
  的状态契约不同，不把后者的完整快照保证删掉来换取计数。

Linux 首次 musl check 因本机缺少 x86_64-linux-musl-gcc（OpenSSL 等 C dependency）
失败，未修改产品依赖绕开。改用已有 GNU sysroot/compiler/linker，上传单个测试
ELF 到既有验证目录运行，不安装节点工具链，不创建 Windows 第三套部署。
代码未涉及 Memory 生产实现，复用前阶段三平台 Memory 测试，不重复全套 CPU/
网络/图形验收。首次 Windows 编译只修复新测试 trait import 和固定 nightly 的
Atomic API 名称；未发生真实状态断言失败。

## Windows 性能范围

现有 dev、cpus=all（20），Firefox WebGL2/RTX/正常关闭通过。完整计时口径下：
checkpoint 1288.674ms + restore 652.131ms = **1940.805ms**；restore 已包含
live 恢复 98025 次/43.669ms，GPR-only capture 165148 次/16.377ms 另列。
get=172303/1355.405ms；完整状态中 materialize=67133 次、其余 handoff=48769 次。
等待/离核仍必须物化，因此未达到计划 get<50k 或95%单寄存器的全部数值目标。
内部 PF 继续写 RIP+CR2，保留 logical-fault 语义；不为计数删除必要同步。

普通热启动18.302s；先前同功能实现的18.067s与前阶段18.317s相差约一次250ms
窗口/title轮询，不能据此认定稳定墙钟加速。完整 profiler PAGE PASS25.315s、
跨度51.167s；本轮 unmap9.021s（跨worker累计）仍占大头，后续按计划进入GPA
回收/映射与缺页优化。累计API时间嵌套，不求和作墙钟；profiler模式也不当普通性能。

[跨平台日志、精确共享源码 SHA-256 和复现脚本](worker-deferred-state-20261209/evidence.zip)。
Windows 完整数据与安装凭据由配对产品的 windows-whpx-deferred-fp-20261209 记录承接。
