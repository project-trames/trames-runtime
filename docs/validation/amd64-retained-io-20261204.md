# Session retained I/O 的用户地址边界

2026-12-04，独立 `research/amd64-kvm`，基于 `727b4f5d`。

原 Session 的初次 syscall dispatch 已使用所选 UserAbi；本轮补齐原 worker 的
retained I/O 重试、已挂起的 signal/child wait、信号中断输出、退出清理和后台请求
进度，以及原任务持有 Memory 后的文件、poll、timer/ioctl 等资源调用。

CPU run、硬件 export、页借用接口继续接收原 provider。只在用户复制时借用
`profile::user`；ARM 的工厂直接返回原 provider，amd64 为原生范围/指针规则。
冷资源函数接收 UserMemoryAccess，不能隐式降级到未限定的 Memory；只有真正的
结构操作显式使用 owner。普通文件 copy、等待和 page-wait 仍由原资源对象所有。
没有新增 ISA tag、全局锁、线程或调度服务。

`start_original_poll` 和 WaitInput 的 joined 绑定支持所选 owner 视图，避免在原任务
持有 mm 时丢失用户地址规则。已有 ARM io_uring 结构进度仍显式使用 owner；amd64
的完整 io_uring wire frontend 尚未开放，不据此声称已完成 amd64 io_uring。

受控缺页用例先成功读取 pselect 参数包的一半，在第二个 word 缺页时挂起，再改变
已读 word。恢复后必须保留原片段，并按原 ABI 读取后续带 tag 的 timeout：amd64
返回 EFAULT；ARM 保留原地址行为。用例分别走普通 worker resume 与 joined 原资源
绑定。它验证故障顺序、缓存片段和 ABI 规则，不能用只测首次 dispatch 代替。

验证：ARM Session conformance 569 通过、7 忽略；DirectSyscalls 定向 412 通过、
1 忽略；其中包含新的上述缺页测试。Apple ARM 上默认/amd64 两种 Session profile
严格 clippy 均通过，Linux ARM musl 检查通过。记录见
[验收输出与源摘要](amd64-retained-io-20261204/)。本轮代码未改的内存模型、CPU
执行器和图形验收复用原结果；真实 musl/pthread 的 KVM 验收继续由 Linux 研究分支
固定本提交并交叉构建，硬件结果另记，不能用以上数据测试代替。

真实 musl 程序随后在已有 Session 上跑通 pthread/TLS、管道 readv/writev 与 join，
但 fstat 返回 ENOSYS。原本已有 amd64 stat wire 编码器，问题在于 Session 对内部
WIRE 标记过早应用了共享资源的 unknown 判定。本轮后续修复让该类入口保留原始
身份交给原生 frontend，未知原生编号也由该 frontend 产生诊断和 ENOSYS；ARM
判定不变。filtered worker 的 admit 同时使用原始编号/参数，避免内部操作身份进入
seccomp。定向 ARM seccomp 58 项、最终 Linux ARM 检查、Apple 双 profile 严格
clippy 均通过。实际私有 Session factory 的独立优化消费者
与核对脚本位于 tests/abi/session-profile-codegen.rs 和 check-session-profile-codegen.py，
检查通过：ARM 的实际 user-copy 与直接 Memory 读取成为同一 alias，原生 context
存储为 0 字节；amd64 的 context 为 8 字节且保留原生地址范围，不含 ARM TBI。
