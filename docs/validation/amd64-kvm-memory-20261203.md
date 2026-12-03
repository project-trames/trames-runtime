# amd64 KVM 接入 canonical Memory 与真实 syscall

日期：2026-12-03。分支 `research/amd64-kvm`，前一提交 `dd25a714`。
本批在 PVE 上跑通了 **ELF → KVM 用户指令 → Runtime Linux/VFS → 同一份 Memory**。
仍为有界硬件接入 example，尚未泛化生产 `Cpu`/session 或完整 exec。

## 实际运行

`amd64-kvm-runtime` 使用 `trames_elf::load_for::<X86_64Abi>` 加载真实 amd64 ELF，
为它映射一页用户栈。在同一 worker/单 vCPU 上，父内存与 fork 后的子内存各执行：

1. 用户指令写 marker 到 canonical data page。
2. `openat` 创建虚拟文件，`write` 写入 `hello`，`lseek` 回到起点，`read` 读回。
3. `write` 经 Runtime console 输出读回数据，host 与 guest 都核对 `hello`。
4. 真实 `mprotect` 将 data page 从 RW 改为 R；后续 guest store 必须产生 #PF，
   error=7、RIP=0x11300、CR2=0x20308，整个只读页内容保持不变。

总计 **12 次真实 Runtime syscall**，直接使用原始 amd64 entry 与现有
`Linux::dispatch_entry`；没有固定返回值或 host Linux syscall 直通替代这些语义。
精确 syscall PC 来自固定 ELF fixture 中已知的六个 SYSCALL 地址，保留 resume PC。
这不声称实现了任意变长/带前缀指令的异常 PC 解码。

父内存先完成运行，再通过现有 `Memory::try_fork_for` 与 `Linux::clone_with_resources`
创建子资源。子内存写 marker `0x5678` 后，父 marker 仍为 `0x1234`；可写页的 GPA
确实不同。测试还销毁 worker/vCPU，再确认两份 canonical Memory 仍可读。
这验证内存 COW 和资源复用，**没有执行 clone syscall 或发布两个 session task**。

## 内存与所有权接入

- 导出使用现有硬件 `Registry`、`View::enable_hardware`、`export_hardware_page`，
  可写 PTE 先按 `Access::Write` 跨过原有 resident/COW 边界。
- 导出后的 `HardwareStorage` 直接注册为 KVM memory slot。首触达/首次导出可转换
  原 Heap 存储，此后 CPU store 与 Runtime 用户复制访问同一 backing，没有 slice copyback。
- 物理 GPA 必须同时匹配当前 VM arena 的实际 host pointer；其他 VM 的旧导出需要
  显式 import，不能仅凭相同数值 GPA 复用。
- 一个 VM/arena 的 host-borrow gate 对接 `HardwareStorage::begin/end_host_access`；
  host lease 可共享/递归，KVM_RUN 持独占执行 lease。Memory 原 region 同步责任保留。
  syscall 在执行 guest 的同一宿主线程完成，没有新服务线程或消息总线。
- 每次退出先完成 pending OUT，再读取 dirty bitmap、发布可写页 token、撤销本轮用户 PTE，
  丢弃 View 并 commit；Linux 才能修改原 Memory。下一次 IRETQ 前 reload CR3，
  使 COW/mprotect 后的映射生效。此 profile 没有 PCID/PGE。
- slot 保留 VM fd；注销 slot 后才释放 backing。worker 销毁先移除 private slot，
  canonical page 的物理 owner 可以继续存活。

权限来自原 Memory；没有给原生执行另加 guest 许可策略或竞态 errno。
ABI 选择仍为 `X86_64Abi` 的静态分派，没有新增运行时架构标签。

这是 64 KiB canonical arena、2 MiB private shim RAM、固定低地址 ELF 的单 worker
接入验证；用户页按现有区域预绑定，尚未实现通用 demand-paging/page-table allocator。
此处的单 VM lease 不是多 vCPU 生产借用实现；后续需要接入现有 page/alias 撤销与 kick。
完整初始栈/auxv、生产 exec/信号调度、阻塞 syscall、FP/xstate 切换和 Windows 均未验证。

## dirty log 的实机修正

第一轮在只读代码页发现 dirty bit，bitmap=5（代码页与真正写入的 data page）。
初版将其当成权限越界而停止，日志保留；不是跳过了失败项。

KVM 的 [SPTE 构建](https://github.com/torvalds/linux/blob/v6.14/arch/x86/kvm/mmu/spte.c)
可以在建立可写物理 SPTE 时标记 memslot dirty，因此 physical dirty 不能当作
guest 虚拟页写权限的判据。现仅为 Memory 当前可写绑定发布硬件写 token，同时：

- 每轮直接校验只读硬件 backing 的字节未变，覆盖不可变代码的导出缓存；也核对 canonical RX 页。
- mprotect 后校验整个 R data page 未变，并核对真实 CPU 的 #PF。
- 断言每个内存域确有可写 dirty bit 进入 Runtime 的 publication。

最终仍观察到一次只读保守 dirty，但所有内容/权限校验通过。
GET_DIRTY_LOG 的位图清除、pending I/O 完成按
[KVM API](https://docs.kernel.org/virt/kvm/api.html) 处理；新增 ioctl/dirty-log 结构另有
`x86_64-kvm.c` freestanding UAPI 编译 oracle。

## 验证与资源

- PVE amd64：更新后的传输回归、真实 ELF/Memory/VFS 接入、COW、mprotect、owner 存续均通过。
- 带传输回归的复现包验收：191ms，CPU 156ms，峰值 3 MiB，swap=0；
  随后加强只读物理页 oracle，仅补跑受影响的 integration：54ms，CPU 33ms，峰值 2.6 MiB，swap=0。
- 沿用所有者批准的一核 CPU quota、896 MiB MemoryMax、禁 swap、60s 总时限，nice=15；
  integration 自身另有 15s alarm。没有远端编译或安装软件。
- Linux amd64 两个 example 的严格 Clippy、Apple arm64 与 Linux arm64 examples 检查通过；
  Rustfmt、Python 编译与 shell 语法检查通过。
- 前批 279 项基础/ABI 测试的库实现未变，复用其通过结果，不重复跑整个矩阵。

主机最终状态与各阶段日志、产物 SHA256、源码摘要见
[验证记录](amd64-kvm-memory-20261203/)。本批保留独立研究分支，不修改产品 pins。

复现（仅本机编译，不自动连接远端）：

```sh
python3 tests/abi/build-amd64-probes.py \
  --out /tmp/trames-amd64-runtime --runtime \
  --uapi /path/to/ndk/sysroot/usr/include --llvm-ar /path/to/llvm-ar
```

上传生成的 bundle 后，按前批的限资源 transient service 运行 `run-tests.sh`。
