# 通用字节流、文件导入与共享文件计费

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

[横向迁移计划](../roadmap/hosted-kernel-nostd-20261216.md) · P0 / P1 · 基线 `cbee04aa` · 实现 `1aaa8514`

## 实际共用范围

| 原调用及删除内容 | 现在的唯一实现和两端接入 | 保留行为与边界 |
|---|---|---|
| 46 个文件的字节流引用，由[扫描器](../../tests/abi/kernel-std/README.md)按语法改写 | [共享 I/O](../../crates/trames-shared/src/io.rs)在 Hosted 重导出 std，在裸构建使用[流](../../crates/trames-shared/src/io/stream.rs)和[游标](../../crates/trames-shared/src/io/stream/cursor.rs) | 读写、定位、向量、定长与增长缓冲区、限读、部分完成和错误。仅覆盖内核所用接口 |
| VFS storage/io_write.rs 的写满循环 | 共享 write_record 同时供原 Hosted 存储和裸 Write 使用 | 中断重试、零进度、失败时的已写前缀。Hosted 继续按实际进度结算原 IoPermit |
| VFS import_work/stage.rs 的导入状态和推进逻辑 | [staging](../../crates/trames-kernel-files/src/staging.rs)由原 VFS 和 HostEdit 复用，原资源调用和 PageWait 留在适配层。裸探针注入可暂停后端 | 保留对象、偏移、读写进度、EOF 和同步状态。原 64 KiB 缓冲区改在堆上分配，跨等待无需保留调用栈 |
| shared/storage.rs 和 sparse.rs 的额度、稀疏区间与释放逻辑 | [allocation](../../crates/trames-shared/src/allocation.rs)保留原计费与退款，Hosted 注入原锁，裸探针在单线程下持有区间 | 保留锁顺序、中毒、部分完成和引用生命周期。宿主文件、映射和事务仍由原后端执行，未替换生产锁 |

11 个库、1,039 个源文件的显式 std 路径从 2,441 降为 2,360。原 93 处普通 I/O 引用中迁走 91 处，保留宿主管道和标准错误输出。另有 10 处流接口的 Hosted 重导出。Linux x86_64、guest-amd64 构建清单中，1,433 处位于内联测试，106 处位于测试文件，81 处在编译文件集外，普通库文件候选从 763 降为 740，其中同步 561 处。候选仍含文件内未激活的 cfg 分支。

## 同一批 ARM64 gVisor ELF 逐项对照

原生 Linux、基线 Hosted 解释器 1 和 4 CPU、本轮 Hosted 解释器 1 和 4 CPU 共五组。逐项核对名称与结果，每组 78 通过、1 跳过，失败、缺失和超时均为零。唯一跳过项均为 `MemfdTest.TmpfsFilesHaveSealSeal`。未在完整 Guest 内核运行这批 ELF。

| 套件 | 通过 | 跳过 | ELF SHA-256 |
|---|---:|---:|---|
| memfd | 20 | 1 | fe6007a96b807d8db56c025ac0547bc99c7d47317f73a4f920da6f5c08408db7 |
| readv | 32 | 0 | 5a3a71da45429c23c9e88fdf2658c15f37c72e1618edc9ea349c6db2a3aa40da |
| lseek | 15 | 0 | daea0889968941c42242d2bfde4408a81055eca455e7b2d05e941d9e6cc88b2d |
| truncate | 11 | 0 | c47d4b02a6daccbe5fa75ce1c69785d2b6abe986f26e352718d7527ef493b02d |

本次为定向对照。Hosted 使用同一临时驱动，直接加载 ELF，每套 90 秒，未筛选测试。最早的测试环境缺 /tmp，默认额度下 ReadvTestNoFixture.TruncatedAtMax 触发访存错误，驱动也缺少 host_managed 所需的宿主额度来源。随后 lseek、truncate 各有一项因缺 /etc/passwd 或 /dev/shm 失败。最终两个版本均在默认 VFS 创建 /tmp、导入包含 root 和 nobody 的 passwd、在 /dev/shm 挂载 tmpfs，进程与总内存测试额度各 4 GiB。产品默认值和路径处理未改。

## 回归、失败和限制

- macOS 和 Linux ARM64 的 shared 裸特性测试各通过 11 项，Hosted 的 shared 分别 49 / 50，ELF 16，execution 40，kernel-files 145，memory 415 / 418，kernel 484，session 44。定向检查 Linux 系统调用默认 ABI 各 452、guest-amd64 各 464、网络 111 / 112、VFS 各 944。两端检查 session 的 guest-amd64 构建。
- macOS 解释器 kernel-conformance 选集首次 357 通过、1 失败、3 忽略。`unix_full_backlog_connect_releases_one_slot_until_accept_frees_capacity` 在 process_socket_wait.rs 的 parallel_round 断言失败。第 290 批存档程序与本轮程序交替单跑各 60 次均通过。原选集重跑 358 通过、3 忽略。没有改断言，首次原因未明，保留并发风险。
- [裸链接探针](../../tests/abi/kernel-link/src/stream.rs)覆盖创建、读写前缀、同步等待、取消和释放。首次两架构均因一次性测试分配区剩余不足 64 KiB 中止。仅给测试分配区增加一个导入缓冲区并核对用量。修正并发构建时同名归档覆盖问题，按 Cargo 产物哈希取库，复核两份探针和一份环镜像摘要一致。AArch64 和 x86_64 分别检查 111,731 和 126,901 条指令，仅测试退出进入 Linux，在对应 Linux 主机执行均成功。
- Hosted HVF 与 KVM 映射撤销通过，KVM 硬件测试 8 项通过。Guest HVF、KVM 各通过 36 个事件检查和 33 个环检查。ARM 镜像布局通过。amd64 普通和 SSE 休眠镜像仅构建。Windows Dev 原生检查 7 个库及测试，Linux x86_64 检查 11 个库及测试，Windows、iOS、Android 交叉检查 shared、elf、memory。扫描器测试、执行边界、格式及定向 Clippy 通过。
- memory、net、vfs、linux、session 仍显式引入 std。生产 Guest 的外部资源、执行器、同步和完整接线仍待完成。本轮没有跑完整 gVisor、WHPX 桌面或 Firefox 性能对照，未更改默认部署或数据格式。回退以整个实现提交为单位，并同步五端引用。
