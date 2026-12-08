# 有界的文件缓存 miss 回收搜索 · 2026-12-08

Windows amd64 / WHPX 的 Firefox 启动 CPU 采样定位到共享 VFS 的二次方开销。
`Cache::page` 超过 256 页软目标后，每次新页请求都从文件开头 `extract_if`，
遇到已被 mmap 钉住的前缀就重复遍历。`MappedData::batch` 为大文件建立映射时，
会在已有大量 pin 的情况下继续请求后续页。

修复前一次 48.906 s 的 WebGL 页面启动区间中，Trames resident 有 59,109 个 CPU
样本；`Cache::evictable` 与该 `extract_if` 调用链的首个 Trames 帧共 14,095 个，
约 23.85%。这是 CPU 样本占比，不是墙钟时间占比。优化构建中部分符号折叠，
判断依据同时包含 Cache::page、MappedData::page/batch 与 apply_mmap 的调用链。
原始系统 ETL 留在 Windows 的 ignored target 中；分享的诊断仅筛选该 resident PID。

## 改动

- 在原 inode 缓存写锁下维护滚动 offset 游标；普通 miss 最多检查 32 个候选，
  到末尾后回绕，不再反复扫描完整的已映射前缀。
- 保留原来的 clean、metadata owner、mapped resident owner、dirty 与字节 pin 检查，
  继续通过 `Page::recycled` 释放旧物理身份和重新绑定计费。
- 写锁取得后再次检查请求页，避免并发 miss 已被满足时仍回收无关缓存。
- cgroup 的实际压力回收仍完整搜索，保留层级计费、dirty 和外部 pin 责任。

256 页原本就是软目标，受外部映射/字节 pin 保护的缓存可以超过它；达到普通搜索
预算时也可以先创建下一页。硬内存预算不依赖此软目标，实际分配仍走原有准入与
完整压力回收。没有增加线程、全局锁或普通访存屏障；游标使用 relaxed load/store。

## 验证

源码 SHA256：`267bd8a4e4880fb3da3789cede25dcdee71cc84af5c9a55fd2b0aa9aa50b49d1`。

| 检查 | 结果 |
| --- | --- |
| Apple AArch64，file_cache::tests | 7 / 7 |
| Windows amd64，file_cache::tests | 7 / 7 |
| Apple AArch64，mapped:: 回归 | 54 / 54 |
| Windows amd64，mapped:: 回归 | 54 / 54 |
| Linux amd64 musl，VFS tests cargo check | 通过；跨编译检查，没有执行 guest |
| Windows WHPX，配套产品修复 | 34 通过，1 项计时诊断按原标记 ignored |
| Windows Release / WinUI dev 构建 | 通过；WinUI 0 警告、0 错误 |

新回归以 4,096 个受映射 owner 保护的条目验证每次 miss 的工作界限；再将唯一
可回收物理页放到普通搜索窗口以外，在一页 cgroup 限额下分配新页，确认完整压力
回收仍能释放旧页、保持原有计费且不产生假 OOM。另测游标溢出回绕与最终复用。
现有回归覆盖页身份、跨组计费、dirty / 外部字节 pin、truncate、COW 与共享别名。

Apple 定向测试使用 `CARGO_PROFILE_TEST_DEBUG=0 CARGO_PROFILE_TEST_INCREMENTAL=false`，
避免大型测试二进制的调试产物填满本机磁盘。首次检查在测试执行前因空间不足失败，
清理可重建的 VFS 增量/失败编译产物后重试通过。Linux 使用已有 musl 头文件 sysroot
和 clang 显式 target；最初缺省交叉 C 编译器路径无效，修正环境后检查通过。
定向 clippy 使用 `--no-deps -- -D warnings -A clippy::unnecessary_cast`；豁免的是既有
`dxg_allocations.rs:59` 的同型转换，未修改 CUDA/DXG 代码。整个 crate 原有格式差异
没有一并改动。

## Windows 应用观察

沿用既有 dev / alpine-native，20 vCPU、Vulkan auto；Stable 未更新，不创建额外
安装或 registry。普通 Firefox 未使用 Marionette 或强制图形 prefs。原 WebGL2
测试页面仍校验 12 帧、像素 `[255,127,0,255]`、GL error=0、无 context loss；
原生采集元数据显示 NVIDIA RTX 4070 SUPER，随后正常关闭且 CLI 自然退出 0。

| 单次观察 | 修复前 | 修复后 |
| --- | ---: | ---: |
| 本轮首启，PASS 标题 | 44.407 s | 22.835 s |
| 本轮首启，首个窗口 | 27.366 s | 14.563 s |
| 随后保留 profile 的启动，PASS 标题 | 30.852 s | 29.602 s |

这些是相同测试流程的单次观察，不是多轮中位数或完全冷磁盘对照。第二次启动收益
很小，3 s 目标尚未达到；不把缓存修复描述为完整解决 Firefox 启动性能问题。
