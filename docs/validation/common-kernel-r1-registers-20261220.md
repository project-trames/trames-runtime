# R1 第四批 · 寄存器随原任务移动

2026-12-20 · [执行计划](../roadmap/common-kernel-native-execution-20261220.md)目标 4。Runtime 父提交 `4ead737b`。本记录、实现和原始计时同提交。五端 `feat/kernelv2` 进入本批时为 iPad `96ed2c49`、Mac `dcdb0ea`、Android `4ec3251`、Windows `37a9648`、Linux `fa5ae85`，均引用该父提交。

## 一个可写现场

Linux 可观察行为是每个线程保有自己的用户现场，真正的 fork/clone 按 ABI 派生子现场，exec 成功后更换程序，失败仍能回到原程序。信号和调试可在相应边界访问该线程的完整现场。内核内部对象地址只用来检验移动和重新构造，Linux ABI 不规定该地址。

* [Registers](../../crates/trames-session/src/registers.rs) 持有本任务唯一的寄存器分配。创建时分配一次，派发、工作、需要原对象的结构操作、归还和退休都移动所有权。借出期间没有默认 CPU 可以读写。已收回的一方必须为空，重复移交立即报错。真实 fork、换映像、信号帧和调试副本保留。外部公开的 Runtime.cpu 仍在进入 Session 时整体移入一次，保留公开 API。
* [派发](../../crates/trames-session/src/process_dispatch.rs)、[原对象借用](../../crates/trames-session/src/process_lifecycle.rs)、[结果提交](../../crates/trames-session/src/process_return.rs)与[退休](../../crates/trames-session/src/process_lifecycle_retirement.rs)不再每次 `mem::take` 构造占位执行器。[入口检查](../../scripts/check-session-completion.py)约束这一点。syscall 入口只在实际所有者上借用寄存器。清理独占预留也由持有者执行。冻结区内重新准入读取正在执行的 CPU 的共享访存能力，同线程暂停只保存该能力值。
* 独立启动沿用原任务资源创建与映像装载。它可以在根任务运行时发生，不能通过复制根寄存器取得配置。Session 记录启动配置，新映像就绪前没有可执行现场。原有程序 exec 的继承规则不变。测试专用的晚到退出先检查原身份，避免写入已被 exec 替换的主体。
* [启动](../../crates/trames-session/src/process.rs)在任务已交出寄存器后可能失败。首个或后续执行槽激活失败均走原关闭路径，等待已启动的执行槽，交回原对象后再报错。没有把未完成的用户调用交给宿主执行。

## 反例与复核

1. 改前地址跟踪用例第一次派发就观察到对象移动。改后一个任务连续八次派发、执行、返回，检查原地址、更新值和兄弟寄存器隔离。首次集中回归出现 5 个失败，暴露了取走父现场后独立启动仍复制父 CPU，以及测试用例在身份更换后仍提交晚到现场。修复后新增父任务忙时子程序启动、解释器 TLB 配置继承和不同执行者内存能力验证。
2. 另行占用已准备好的首个执行槽，修正前激活失败直接返回，未走统一回收。修正后原对象地址、x19、零指令和关闭状态全部符合预期。项目根目录 `cargo test --locked --offline -p trames-core --test kernel-conformance` 最终 664 通过，7 项按既有配置跳过。覆盖取消、信号、启动失败、退出、资源与映射等待。没有改动跳过清单。
3. Apple Hosted Session 与 JIT、Linux x86_64 KVM 与 Session release、双架构无标准库镜像、执行边界和 Session 脚本通过。公共源码检查 1,224 个文件，0 处 std 引用。工具链、Cargo.lock、Alpine 与已签名 HVF 监视器沿用[前批](common-kernel-r1-io-20261220.md)。本批未改动常规硬件 SIMD 保存策略，未重跑全量 gVisor。

## 双架构四核

`tests/abi/guest/arm_session.py DIR --product --cpus 4 --memory-mib 4096` 生成可重用正式内核，x86_64 另加 `--amd64`。按 ELF 的 SHA-256 区分，不将产品打包容量当成用例实际授予的内存。测试脚本重新打包相同 ELF，寄存器用例授予 128 MiB。

| 版本 | AArch64 | x86_64 |
|---|---|---|
| 加入首次激活回收前 | `28353a7e2e927a841883db4118825d3c9370a2bbf55999e027b5c0e6ea527240` | `1dd8fac40701cec1ca8ab92fc9744ed0946286778d5b13ee8c64885915a8c703` |
| 同期寄存器探针 | `0ebdf75f07a76efb504a5315bd689a232284d2d4e0c992a38ad96a6f61323ee1` | `8606218ba08fc8ae0fb7e126b5d68438ae5c8c986962e027020be4917628ed7a` |
| 最终正式内核 | `d45a282cf9ee9ceb5d9e2830f6efb53d6549a17cfdefe88c2c7f88d55308d444` | `12db185289af637f778eaddf90be06a95a082a8fd4e684e64c12f182f1d862b4` |

[旧寄存器验证](common-kernel-session-registers-20261218.md)之后的 `e4b68bbb` 已允许无竞争任务停用周期时钟。旧脚本对 bank 和 clean 仍要求抢占。第一次 HVF 在 bank 停止，KVM、WHPX 对这两项均报告失败。原始捕获返回值、输出和寄存器自检正确。HVF 对父镜像和本批镜像复核，两项的周期抢占都是 0。保留正式镜像真实轮换时每核都执行且都被抢占的要求。专用探针另加两个强制开定时器的完整对照，与损坏用例共用同一程序和抢占条件。仅检查退出值不足以验证这两项，零抢占仍判失败。

| 后端 | 正式版 rotate 抢占数 | 探针完整 bank / clean 抢占数 | 探针 timer 抢占数 | syscall / timer / wake 损坏退出码 |
|---|---:|---:|---:|---|
| HVF | 356 | 68 / 26 | 27 | 98 / 98 / 98 |
| KVM | 4130 | 213 / 162 | 159 | 98 / 98 / 98 |
| WHPX | 620 | 35 / 24 | 25 | 98 / 98 / 98 |

每端正式内核运行 [session_registers.py](../../tests/abi/guest/session_registers.py) 的 bank、threads、rotate、lifecycle、clean，另有 [session_mappings.py](../../tests/abi/guest/session_mappings.py) 的普通、`--executable`、`--proc-retire`。HVF 还运行 [session_lifecycle.py](../../tests/abi/guest/session_lifecycle.py) 的 50 个 Alpine 用例。合计 74 次最终正式启动。早期专用探针每端 10 次，除 5 个常规用例外另加表中 5 个对照。探针结果仅支持未变的硬件寄存器路径。正式启动和探针分开，未把监视器终结次数换算成 VM exit 总数。KVM、WHPX 使用仓库测试监视器、限时捕获与脚本离线校验，已清理远端临时目录。

## 交接成本

Apple M6、12 个逻辑 CPU、24 GiB、macOS 27.0.1、低电量模式关闭。HVF 监视器 SHA-256 `6d65d79ddea7903013f00ff217c9a32de3757908249592198549e410fe2caba4`。父版 AArch64 `5785f68709fce012a74176fba664331d8ff8d5d3fdea5f916f3313c5724fadbc`。无探针，未固定亲和性。threads 输入 `c0f0f5635df8069f2bd4f020f0b69cd915d24cc891ba00134e0bac1e0d92a5f8`，rotate 输入 `e90a66aa41112e8e91aeb171c9af54283a3cf7d9711fd64ec7e86f5be1ef31e7`。复用[同一脚本](../../tests/abi/guest/session_pairs.py)生成固定输入并逐对交替先后，原 rights 与 pipeline 路径各加一对验证，均通过。计时仅含下表两种负载，840 次启动无失败。[逐对原始值](common-kernel-r1-registers-hvf-20261220.csv)按 self、pairs、recheck 保留三组。

完整 Session 耗时，单位毫秒，分位数按升序取向上取整的位次。Δ 为每对后版减前版，父版自比的两列为同一 ELF。

| 负载 | 对数 | 中位数前 / 后 | p95 前 / 后 | p99 前 / 后 | 最大前 / 后 | Δ 中位数 | Δ p95 |
|---|---:|---:|---:|---:|---:|---:|---:|
| threads 自比 | 30 | 10.4265 / 10.358 | 10.594 / 10.81 | 11.353 / 10.811 | 11.353 / 10.811 | -0.0405 | +0.2850 |
| threads 启动修正前 | 60 | 10.498 / 10.526 | 10.927 / 10.793 | 11.221 / 13.011 | 11.221 / 13.011 | +0.0095 | +0.4090 |
| threads 最终 | 120 | 10.455 / 10.449 | 10.773 / 10.668 | 11.089 / 10.786 | 11.135 / 11.051 | -0.0375 | +0.3420 |
| rotate 自比 | 30 | 22.094 / 23.137 | 27.175 / 29.199 | 28.151 / 41.782 | 28.151 / 41.782 | +0.5015 | +11.0690 |
| rotate 启动修正前 | 60 | 22.1145 / 22.397 | 28.514 / 26.704 | 30.773 / 27.806 | 30.773 / 27.806 | +0.8875 | +6.9410 |
| rotate 最终 | 120 | 23.2365 / 22.2825 | 28.295 / 28.07 | 30.857 / 28.982 | 31.149 / 31.643 | -0.5505 | +5.9290 |

最终版较慢的样本分别为 53/120、51/120。按前版先发、后版先发分组，threads 的 Δ 中位数为 +0.0345 和 −0.1180，rotate 为 −0.1980 和 −1.3815。早期正差没有稳定复现，轮换最大值仍有上浮。未隔离调度噪声，未取得每次交接分解或 K/U/idle 核时，不作应用加速判断。R4 结合队列、迁核和唤醒时间线回收该缺口，R5 另测陷入保存量，R7 仍需原生同机与完整兼容性验证。

```sh
# 在 Runtime 下执行，OLD 与 NEW 指向上表相应的 ELF
python3 -B tests/abi/guest/session_pairs.py --before "$OLD" --after "$NEW" \
  --monitor "$MONITOR" --case threads --case rotate --pairs 120 --csv result.csv
python3 -B tests/abi/guest/session_registers.py --kernel "$NEW" --monitor "$MONITOR"
python3 -B tests/abi/guest/session_registers.py --probe --monitor "$MONITOR"
# x86_64 以 --amd64 --images DIR 生成，逐项运行本机监视器 NAME.ram --capture 20
# 将标准输出保存为 NAME.out，使用 --amd64 --verify DIR 复核。探针两端均加 --probe
```

下一项仍在 R1。CPU 在常规 Session 分发时还接收 View，硬件和软件共用的软件翻译、映射暂停及预算需逐项拆开。现有每次真实 fork 的派生、外部 Runtime 的首次移入及硬件 ABI 保存不列入已删除项。
