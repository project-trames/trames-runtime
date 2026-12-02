# Unix bind 信号等待与验收修正（2026-12-02）

修复前，普通 Unix pathname bind 在内部资源等待时被标为可中断。caught signal 可以将已接受的绑定变成 `EINTR`。`NamespaceWork::interruptible_wait` 现在将普通 LocalBind 的内部等待保留到原事务完成；FUSE daemon 等待保留既有的中断路径。没有新增锁、线程、轮询或 syscall 重放。

同一份原始 musl 静态 C 程序用 4 个线程执行400次 bind，并向工作线程发送无 SA_RESTART 的 SIGUSR1。原生 Linux 为0次 EINTR；原冻结 KVM 在持久化存储下出现52次。修复后 SMCCC/MMIO × 1/4核 × 3轮，共4800次 bind，全部0次 EINTR。Apple 解释器1/4核各400次同样通过。测试源码位于 iPad 产品仓库 `tests/fixtures/unix-bind-signal.c`。

定点验证：Apple/Linux namespace 工作测试13项通过；FUSE socket bind 的原 OFD、inode、排他性、取消和挂载保留测试2项通过；Apple/Linux受影响包 all-targets/all-features clippy通过；iOS FFI release check通过。Linux串行复测逐项记录源码哈希，排除早先两个控制器共享快照造成的旧文件恢复干扰。

containerd 1.7.24原用例还暴露了 Shutdown响应前EOF。原生放大对照2000轮未复现；这不是将该EOF归为产品正确性的充分依据。另核对实际上游契约：[containerd 1.7.24 Shutdown客户端](https://github.com/containerd/containerd/blob/v1.7.24/runtime/v2/shim.go#L403)明确接受 `ttrpc.ErrClosed`，[其依赖ttrpc 1.2.5客户端](https://github.com/containerd/ttrpc/blob/v1.2.5/client.go#L463)将干净EOF映射为该错误。因此仅修正验收：允许Shutdown响应头之前的干净EOF，仍要求原始live PID最终被回收且状态为0；Connect EOF、截断头/体、错误stream、错误状态及非空响应仍失败。补充协议回归测试；完整原生＋KVM四配置各20轮通过。保留原严格断言失败记录，没有更改生产socket完成顺序。

其他本批修正：Vulkan lifecycle例程通过既有有界poll等待异步完成；JIT cpu-boundary将正常计时与独立启用统计的786432条内存指令计数校验分开；修正pinned test的clippy初始化方式。JIT Native单测164通过、4 ignored；Vulkan真实驱动生命周期全部通过。验收原生systemd-nspawn名称去掉随机尾部连字符。

原有81个Rust文件的rustfmt差异单独提交为`4335149a`；每个文件均验证为对原HEAD运行rustfmt所得的精确字节，未夹带功能变化。未重跑源码语义未变的完整CPU/网络/图形矩阵。

完整产品回执与剩余问题见 iPad 产品仓库 `docs/validation/qa-followup-20261202.md`。本批不代表完整发版矩阵全绿。
