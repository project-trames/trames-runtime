# AArch64 Guest 与 Hosted 文件缓存提示

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

实现提交 `f2e2dd51`，承接[Guest 内存屏障与工作台内存占用](common-kernel-guest-arm-membarrier-20261215.md)。

## 对照基线与实现

`trames-kernel-files::advice` 统一处理 Hosted 与 AArch64 动态 Guest 的文件缓存提示。调用方用同一份打开文件描述取得权限和文件类型。只访问描述符元数据，不解引用用户地址，不触发宿主文件预读，不移动共享偏移，不丢弃脏数据。两端继续使用各自已有的缓存策略。本批没有新增后台预读器，也没有测出应用从预读中获得的加速。

- 以 ARM64 Linux 7.0.0-44-generic 为对照。[readahead](https://raw.githubusercontent.com/torvalds/linux/v7.0/mm/readahead.c) 要求可读的普通文件或块设备。坏描述符、O_PATH 和只写端返回 EBADF，其他不支持的类型返回 EINVAL。count 按 WILLNEED 的有符号长度检查。
- [fadvise64](https://raw.githubusercontent.com/torvalds/linux/v7.0/mm/fadvise.c) 保留全部六种提示。advice 取低 32 位。管道两端均优先返回 ESPIPE。目录、套接字、字符设备和匿名事件对象接受合法提示。负长度返回 EINVAL，范围允许越过 EOF。Linux 7.0 对照机接受负偏移，[较新的上游实现](https://raw.githubusercontent.com/torvalds/linux/master/mm/fadvise.c) 已增加负偏移检查，版本差异保留在这里。
- Firefox 版本、帮助与同机工作台验收均移除对 213 号 ENOSYS 的豁免。

## 回归

- 同一份 `tests/abi/guest/arm_advice.c` 经 `arm_advice.py --native` 验证范围、设备、文件权限、管道、描述符共享与替换。原生 Linux 五组，HVF 和嵌套 KVM 各三种镜像共三十组通过。启动卷只读，访问模式用例通过可写 memfd 重开，单独保留归档读用例。
- Apple、Linux 各通过通用文件层 1 项和 Hosted 3 项。iPad 工程 `cargo test --locked --offline -p trames-core --test kernel-conformance file_advice` 通过，涵盖不同 CPU 与执行槽数量、过滤器、偏移和描述符替换，无新增服务请求。ARM 六种镜像构建及布局检查通过。两端各三版 Debian、Firefox 153.5.1esr 版本和帮助通过。
- 同机工作台的浏览器总期限 76 秒，工作台等待 25 秒。首轮嵌套 KVM 在工作台等待超时，复测 18.271 秒打开工作台，随后键盘事件超时。采样时 Linux 没有空闲的 2 MiB 连续块。仅释放 Python 归档不足以让每次启动都达标。
- `arm_workstation.py` 在 Linux 上先同步本次创建的临时镜像，浏览器建立会话后对该文件的归档区发出 DONTNEED。此时执行器已关闭文件并持有私有快照。冷启动仍从原文件读回。没有变更系统缓存策略、绑核、放宽限时或切换到诊断路径。Apple 本机 Python 没有此接口，沿用原路径。

## 同机 Firefox 与 code-server

会话创建后开始累计，单位秒。HVF 使用原缓存路径，嵌套 KVM 使用临时文件提示，各配置一轮。表内时间不包含组装归档和启动前同步。

| 宿主 | 镜像 | 工作台 | 保存 | 终端 | 监听 | shell 退出 |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| HVF | softfloat | 3.913 | 6.589 | 8.545 | 8.874 | 9.202 |
| HVF | SIMD | 4.825 | 8.224 | 10.17 | 10.358 | 10.696 |
| HVF | clobber | 3.753 | 6.141 | 8.424 | 9.146 | 9.507 |
| 嵌套 KVM | softfloat | 6.87 | 15.79 | 26.583 | 27.291 | 27.604 |
| 嵌套 KVM | SIMD | 6.947 | 15.812 | 41.617 | 42.405 | 42.729 |
| 嵌套 KVM | clobber | 7.324 | 14.345 | 27.865 | 28.899 | 29.233 |

六组均完成退出与冷启动，核对编辑、终端输出、两个数据库和 95 个扩展。各有一次套接字清理警告，转发均已排空。仍观察到 ENOSYS 60、165、167、425，分别涉及 quotactl、getrusage、部分 prctl 选项和 io_uring_setup。没有将临时镜像回收带来的变化归为系统调用加速。嵌套环境的大页、调度和缓存状态仍会变化，不能据此推断 WHPX 或可见窗口帧率。
