# 被调试子进程的退出交接与通知

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#8-开发顺序)

[通用退出逻辑](../../crates/trames-kernel/src/lifecycle/wait/exit.rs)由原观察记录保存首次退出状态和父进程的回收策略。调试者先收到独立等待事件，收养可以更新父进程策略，后到的退出不能覆盖原状态。确认时核对调试记录身份，避免旧确认移除后续观察者。命名空间结束只收取属于自然父进程的未回收僵尸。

[Hosted 适配](../../crates/trames-kernel/src/children.rs)在结构事务外执行回收、通知 pidfd 和唤醒父进程。普通退出把原回调和 pidfd 引用直接存入通知，批量清理有多个动作组时才建立列表。线程观察记录已持有原 pidfd，不再重复发送相同的退出状态。调试者收取进程的观察事件后，自然父进程仍保留自己的等待权。

## 分配与状态对照

[独立探针](../../tests/perf/child-wait.rs)用 rustc 链接 Hosted 测试构建的 trames-kernel 和 trames-memory。每组预热一次，再观测 1000 次全局分配器 alloc 调用。父进程表复用，子进程及其可选 pidfd 在计数区间外创建，仅测 Child::exited。没有安装外部监听者。

| 路径 | macOS ARM64 `01106c43` | macOS ARM64 本批 | Linux ARM64 本批 |
|---|---:|---:|---:|
| 无 pidfd | 0 | 0 | 0 |
| 已有 pidfd | 2000 | 0 | 0 |

另复测[等待结果写回](common-kernel-wait-output-20261213.md)。两端 WaitCall 均为 288 字节。新建父进程表时，macOS 每 1000 次检查分配 1000 次，Linux 为零。复用并预热父进程表后，四种组合在两端都为零。该实验不覆盖真实调试器往返、多订阅者唤醒和批量清理。

## 验证

- 退出状态在收养前后保持不变，只有原调试者可确认，清理先于对应的 pidfd 通知，批量按原顺序处理。Hosted 验证观察进程与线程的可读、最终挂断时机和锁外通知。
- macOS 与 Linux ARM64 各通过 861 项内核测试（无标准库两种配置各 99，Hosted 默认 340、guest-amd64 323）和 187 项解释器集成测试，两端通过项一致，筛选范围内无跳过项。
- 格式、定向 Clippy、裸机依赖边界、iOS arm64、Android arm64 解释器和 JIT 编译检查通过。未进行 Windows 或移动端真机验收。
