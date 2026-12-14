# 普通 Linux 静态程序与 Guest 输出

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 验证方法

Runtime `c8c9c887`。在 Runtime 根目录执行以下命令。

```sh
python3 tests/abi/guest/build.py --init
python3 tests/abi/guest/build.py --init --simd
cmp target/x86_64-unknown-none/release/guest-init target/guest-sse/release/guest-init
python3 tests/abi/guest/build.py --program target/x86_64-unknown-none/release/guest-init
```

两次生成的用户 ELF SHA-256 均为 `2243291051105248ae529d4a8e0d5860a7d37861ddb98fa3e10e9f86d70f284c`。用外部文件入口重打包的整数版 `program.ram` 与内置示例的镜像逐字节相同。按 [Guest 入口验证](common-kernel-guest-boot-20261214.md) 编译各自的启动器，将两版 `release/program.ram` 分别作为唯一参数传入。Linux amd64 上另以非特权用户直接执行 `guest-init`，保留正常的标准输出管道。每次限时 8 秒。

| 环境 | 输出字节（十六进制） | 进程退出码 | 终止事件 |
| --- | --- | --- | --- |
| Linux 原生 | 5472616d657320696e69740a | 37 | exit_group |
| KVM 整数版与 SSE2 版 | 同上 | 37 | 各一次 KVM_RUN，OUT 0x4d350025 |
| WHPX 整数版与 SSE2 版 | 同上 | 37 | 各一次 WHvRunVirtualProcessor，OUT 0x4d350025 |

程序只使用 Linux 系统调用。它检查 argc、进程与线程标识，复制并关闭原 stdout，验证关闭后写入返回 EBADF，从 0x10000 读取返回 EFAULT，再通过副本分别输出代码段和数据段内的字节。任一自检失败都返回 99。两个虚拟化后端还各通过六次原有调度探针、两次栈溢出负例和一次 SIMD 损坏负例。

## 限制

只接受 [固定窗口的可信静态 ELF](common-kernel-guest-elf-20261214.md)。单 vCPU、共享描述符表、64 个描述符上限。stdout 与 stderr 写入同一内核页，最多保存 4092 字节，写满后返回 ENOSPC。宿主只在终止时读取一次并输出十六进制。尚未接入产品终端、文件系统、动态链接器或发行版 init。
