# MIOPUNCH-173 有界等待与恢复收尾

本票让业务通道的本地读写寿命跨承载流保留。恢复期间仍接收有限应用字节，节点按发送和接收两个方向分别管理共享额度。原通道完成 Ready 及双向进度交换后结束恢复轮，拨号、Ready 和进度交换失败继续受同一截止约束。节点既有连接所有者负责连接复用，暂时连接失败复用现有 ContactState 退避。[MIOPUNCH-173](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/4a5e7f8c-16b1-40a0-b704-4ddcc539e992) · [ADR 0021](../adr/0021-business-channel-continuity.md)

## 173 的通道测量与默认值依据

本次测量使用 `ResourceConfig.business_channel` 的 `ChannelPolicy`：恢复窗口 60,000 ms，单通道每方向 256 KiB，节点每方向的基础池 2 MiB。现行各类通道的上限见[通道规范](../specs/network/channel.md)。配置在原节点资源文件保存并由原生节点启动使用。接收窗口随进度交换，允许两端配置不同额度。

在两节点、两个真实应用 socket、自有回环 MQTT 联系和 TCP 数据路径的 debug 测量中，双向各 4 MiB 共 8 MiB 数据逐字节核对通过，耗时 3.5215 秒，合计约 2.38 MB/s。发送保留峰值每节点为 262,144 字节，接收保留峰值为 65,563 字节。整个测试进程的 RSS 从 60,788 KiB 增至 78,600 KiB，后者包含两节点、独立发送/接收数据数组共 16 MiB 和传输运行时。记录在 `/tmp/miopunch-173-rx-green/measure.log`。

256 KiB 在这次吞吐测量中允许每方向约 0.22 秒的数据并行；节点每方向 2 MiB 可容纳八份满额通道，也让单条满流留下其他通道可用的额度。发送和接收各有自己的池。后续单侧接收饱和验收发现，同承载上的 DATA 仍会挡住其后的反向 PROGRESS；2026-11-28 按下节改为发送前预留接收信用。当时测量的节点双向基础池合计 4 MiB。每条活跃流另有最多一条 64 KiB 解析记录、64 KiB 本地读暂存和有限的传送副本，普通 socket 与 QUIC 的既有缓存另计。

黑洞后解封到双通道原数据交付为 4.724 秒，16 原 socket 的重连验收整体 48.96 秒，包含旧 QUIC 默认约 30 秒的终止等待。60 秒恢复窗口在承载流因网络故障结束后开始，覆盖本次实际冷恢复时间并保留继续尝试的余量。健康静默时间与 30 秒旧承载终止等待均不消耗这份恢复窗口。高铁轨迹的真实终端表现由后继 174、175 验收，当前取值及原始测量可供该轮核对。

## 真实入口结果

| 场景 | 实际观察 | 日志 |
| --- | --- | --- |
| 离线有限写入与单次等待取消 | 旧 QUIC 超时、网络仍封锁时 4096 字节进入发送缓存；取消一次 100 ms 读等待后，解封仍完整交付并继续新序号。 | `/tmp/miopunch-173-green/offline.log` |
| 双向发送额度与共享重连 | 每方向首通道 65,536 字节，另一通道使用 16,384 字节余额后，节点达到 98,304 字节。满写等待可被调用方取消，恢复后 360,448 字节及后续序号正确，两通道共用一个新成员连接。 | `/tmp/miopunch-173-final/limits.log` |
| 双向接收额度 | 两方向分别达到 98,304 字节。DATA 可以先接管剩余容量内的前缀，应用恢复读取后交付完整原字节并继续新序号。 | `/tmp/miopunch-173-rx-green/receive.log` |
| 健康静默与单向活跃 | 使用 100 ms 恢复配置，健康静默 300 ms 后继续往返，持续单向交付 400 ms 后仍保留原连接。 | `/tmp/miopunch-173-expiry/quiet.log` |
| 固定恢复截止 | 新 QUIC 在约 4.886 秒建立，但 Ready 被暂停。原通道在同轮约 12.101 秒终止，获得新连接并未重新开始 12 秒恢复期。 | `/tmp/miopunch-173-final/deadline.log` |
| 已确认未读尾部 | 接管 100 字节，应用读取 60 字节，余下 40 字节留在通道接收缓冲。1.2 秒恢复期满后先收到完整 40 字节，再读 EOF，公开状态为 `business_channel_recovery_expired`，目标只接受一次。 | `/tmp/miopunch-173-final/expiry.log` |
| 断网时显式取消 | 本端立即结束，仍不可达的对端在原 1.2 秒恢复窗口内回收，两端原 socket 最终结束，无第二次目标接受。 | `/tmp/miopunch-173-cancel/cancel.log` |
| 目标移除与显式取消 | 断网恢复期间移除一个目标，该原对象结束。其他目标保留并恢复，随后显式取消关闭其两端原 socket，目标均无迟到 accept。 | `/tmp/miopunch-173-limits/remove.log` |
| 撤销访问 | 恢复期间撤销 TCP 服务访问，两端原对象结束，目标无二次 accept，仍获准的 ping 可继续。 | `/tmp/miopunch-173-boundaries/revoke.log` |
| 来宾实际到期 | 使用现有来宾转发角色，在 relay 断路期间跨过真实授权截止，目标结束且无新 accept；普通成员业务仍获准。 | `/tmp/miopunch-173-boundaries/guest.log` |
| ACK 丢失及半关闭 | 复用 171 的真实原 socket 场景，恢复后尾部、FIN 与最后响应正确。 | `/tmp/miopunch-173-cancel/ack-fin.log` |
| 16 通道 | 复用 170 原五秒业务断言，16 条原 socket 在不同 QUIC 上恢复，目标共接受 16 次。 | `/tmp/miopunch-173-final/recovery16.log` |

生命周期四项通过，结果在 `/tmp/miopunch-173-lifecycle/results.json`。普通无 hook Native 库检查通过，回执 `/tmp/miopunch-173-native-final-check/receipt.json`。WASM 共享配置及线格式检查通过，回执 `/tmp/miopunch-173-wasm/receipt.json`。独立双轴审查及限定复核无未关闭发现，记录在 `/tmp/miopunch-173-review.md`。

## 复现入口

```sh
rtk proxy python3 scripts/cargo_cache.py run --output /tmp/mio173-build -- \
  test --locked --offline -p miopunch-native-probe \
  --features member-signaling-test-hooks,nat-lab-test-hooks \
  --test native_service_streams --test forwarding_lifecycle --no-run --jobs 2
```

使用回执中的测试产物。网络故障用例在 `unshare -Urn --fork --pid --mount-proc --kill-child` 一次性命名空间启用 `lo`，并以 `--ignored --exact <test-name> --nocapture` 运行。`receive_node_quota_is_shared_and_released_by_application_delivery`、健康静默及测量三项为普通测试。准确场景名在 `tests/native_service_streams.rs`，本票顺序驱动在 `/tmp/miopunch-173-run-final.py`、`/tmp/miopunch-173-run-rx-final.py`。Cargo 继续使用原共享缓存及锁，既有 artifact store 容量限制沿用。

## 限制

普通 TCP socket 以 EOF 表达最终中断，详细到期原因由已有 `forwarding_status().listeners[*].counters.last_error` 读取。网络完全不可达时，本端显式取消立即停止本地对象；无法传递取消的对端保留对象仍受既定恢复期限约束。正常半关闭继续保留相反方向的读取。

普通完整文件批次运行一次，17 项通过、6 项失败、22 项按环境忽略，耗时 108.72 秒，日志 `/tmp/miopunch-173-rx-green/suite.log`。最后增加的隔离网络取消用例另行运行通过。六个失败是受限原流修复、反向修复、静默首选备份联系、交叉联系、取消修复和静默 relay 竞速；它们均已出现在 172 的八项失败名单中，本票未逐项重新定位根因。原日志、操作和断言保留。已通过的 173 额度、截止、收尾和相关原 socket 真实入口独立列在上表。

原 16 通道五秒冷恢复在前几票存在时序失败与通过样本。本票同一原断言通过，仍保留旧拨号日志供真实终端回放对照；一次通过不能证明所有恢复延迟均小于五秒。


## 2026-11-28：接收窗口先预留节点额度

后续架构验收复现了单侧反向阻塞：consumer 的 96 KiB 接收额度由其他两条通道占满，第三条通道在等待接管 DATA 时，也停止解析同承载后续的 PROGRESS。即使 provider 应用始终读取，consumer 的 192 KiB 反向上传仍在原三秒断言内超时。发送、接收使用不同池不足以消除这条依赖。

这次对照使用的实现按实际发送需求预留接收信用。节点池同时计入已承诺未到达与已接管未交付的字节；应用交付、通道关闭及退休承载释放相应额度。窗口的绝对右边界对应真实预留，不让合法 DATA 在解析循环等待其他通道腾空额度。通道仍可在整个获准字节窗口内连续发送多条记录。这次验证使用零首窗口协商、有界 DEMAND 和旧窗口回退，Native 与 WASM 共用该实现。2026-12-01 的[通道配对决定](../adr/0021-business-channel-continuity.md)取代了这套协议；单向停读时反向传输不被阻塞的验收仍有效。

| 场景 | 结果与记录 |
| --- | --- |
| 单侧接收池饱和、反向应用持续读取 | 接收池保持 98,304 字节时，对端完整读取 196,608 字节反向数据。恢复消费后，原两条占额数据、第三条尾部及下一序号均精确交付。去掉临时诊断后，同一原断言通过。`/tmp/miopunch-flow15-final-quota.log` |
| 未到达信用关闭释放、多条记录在途 | 两条原生业务流分别预留 65,536 和 32,768 字节，实际接收均为零。关闭首流后，等待者获得完整 65,536 字节信用；在未逐条发送 ACK 的情况下收齐该窗口的至少两条 DATA，继续精确交付 TCP 目标，原通道也继续往返。`/tmp/miopunch-flow15-credit-close.log` |
| 普通双向吞吐 | 同机各 4 MiB，共 8 MiB，逐字节核对通过。原实现 2.7328 秒，新信用实现 2.7462 秒；一次本机对照约差 0.5%。两端接收预留峰值为 262,144 字节，完整窗口仍可在途。`/tmp/miopunch-flow15-credit-throughput-debug.log` |
| 真实旧版 Native 进程互通 | 实际 pre-credit `miopunch-client` 分别作为 consumer 和 provider，每方向 512 KiB、半关闭、最终响应和单次目标接受均通过。旧端首窗口为非零，当前端退回原记录行为。`/tmp/miopunch-flow15-final-legacy.log` |
| ACK 丢失、断流重接和 FIN | ACK-loss hook 只冻结接管／交付确认，授信仍可到达；原 4,096 字节前缀已由目标读取，发送端仍保留未确认前缀。重接后两方向 128 KiB 尾部、FIN、退休流操作及最后响应按原断言核对。`/tmp/miopunch-flow15-ack-loss-recovery.log`（44.32 秒）。 |

共享模块的最小信用回归通过，纯本地数据流在 0.01 秒内跨满接收预留池完成反向 192 KiB。最终生产协议的 WASM 构建通过（294 Fresh／2 rebuilt）；正式 v3 包随后复用为 296 Fresh／0 rebuilt，`exit=0`、`bindgenExit=0`、`sourceFrozenDuringBuild=true`，回执为 `.artifacts/runs/replica-incremental-final-20261128-v3/build.json`。

ACK-loss 定向构建回执为 `/tmp/miopunch-flow15-ack-loss-build/receipt.json`（466 Fresh／3 rebuilt）。故障注入保持原来的接管／交付确认丢失，新增窗口授信仍可发送；测试先核对目标实际收到前缀，再核对发送端仍保留 4,096 字节未确认数据，然后沿原断流、重接、尾部及半关闭断言完成验收。正式新 Native CLI 的来源和冻结回执为 `.artifacts/runs/terminal-recovery-credit-native-20261128/build.json`，供同版浏览器终端验收使用。

## 终端额外额度与短写复制复核（2026-11-29）

用户确认全部终端共用每节点每方向额外 4 KiB，转发继续拥有完整的默认 2 MiB 基础池，终端还能借用基础池。每通道上限继续为 256 KiB。发送待确认字节、接收预留及已接管字节按创建业务通道时的本端类别计量。空闲终端不会分配或占用这份额外额度。[增补决定](../adr/0021-business-channel-continuity.md)

原策略的独立基线用自有 relay、八条真实 TCP 转发和真实 tmux 终端，将发送池填满至 2,097,152 字节。短命令在 300 毫秒观察期间未产生目标文件，释放转发后 67 毫秒执行，八条转发数据逐字节一致。日志为 `/tmp/miocube-default-quota-relay.log`。

新增额度的正例沿用默认基础池和每通道上限。八条转发在两个方向同时持有完整 2 MiB 发送及接收预留，暂缓其进度回执和应用交付。停顿期间，终端在对端写出 `quota-effect` 的精确内容并读到命令回显，实测 373 毫秒。两个节点的转发占用仍各为 2 MiB，合计峰值受基础池加 4 KiB 约束。随后释放全部转发，八条流两个方向的 256 KiB 载荷均逐字节一致。该项通过耗时 5.31 秒。[真实入口](../../tests/native_service_streams.rs) · [日志](/tmp/miocube-terminal-reserve.log)

业务通道交付现在在一次同步写入 poll 中借用接收 deque，并在该 poll 返回前提交写入前缀。256 KiB 缓冲、每次仅接受 31 字节的对照中，原整缓冲快照累计复制 1,108,509,732 字节，直接借用为零。独立未优化循环分别为 6.407 秒和 9.294 毫秒，该耗时只描述复制循环。实际异步回归另覆盖两段 deque、交替 Pending、取消后重入、精确交付和额度归零，共 16,914 次 poll，通过耗时约 30 毫秒。[交付实现及回归](../../src/business_channel.rs)

新增额度构建收据位于 `/tmp/miocube-terminal-reserve-build/receipt.json`，466 Fresh、4 rebuilt。最终原生集成构件收据为 `/tmp/miocube-terminal-reserve-final-build/receipt.json`（466 Fresh、4 rebuilt）。六项业务通道单元回归通过，覆盖终端额外池共用、基础池借用、转发上限、接收预留重接回收、旧窗口双向交付及取消后短写重入。

同轮复核还定位到原生 TCP 载体会延迟发送小帧。在接收池持续占用 96 KiB 的原用例中，发送端和接收端记录的某次反向 QUIC STREAM 偏移连续相符，到 3 秒时仅有 48,555 字节抵达。随后在同一构件上按关、开、开、关的顺序对照 `TCP_NODELAY`，保留原流、192 KiB 反向读回和原 3 秒期限。关闭的两轮均超时，打开的两轮分别在 241 ms 和 323 ms 内交付。测试使用本机 TCP 载体，这组时间只描述该夹具。[对照首轮](/tmp/miocube-tcp-scheduling-1.log) · [打开选项的两轮之一](/tmp/miocube-tcp-scheduling-2.log)

原生 TCP 载体现在启用 `TCP_NODELAY`，在原排队分配中放入两字节长度头和数据报，并以一次写入提交整帧。最终构件在接收池仍满时读回全部 196,608 字节，解除限制后也按序读回原方向的数据。八条转发满载的终端回显在同一构件上用时 384 ms。[载体实现](../../src/tcp_transport.rs) · [反向流验收](/tmp/miocube-review-final-reverse.log) · [终端验收](/tmp/miocube-review-final-terminal.log)
