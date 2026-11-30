# MioCube 成员中继背压与慢目标隔离

[MIOPUNCH-238](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/c1bc5326-fa37-470a-82db-e6c73274d5be)，比较基点 `ba6d5068`。
验收门槛继续使用 [237 的冻结规格](member-relay-performance-thresholds-237.json)
及其[基线说明](member-relay-performance-237.md)，没有降低吞吐、交互、进展或资源门槛。

## 实现

默认共享成员中继、显式原生 MID1、显式 Browser MID1 和原生提供端均移除
1 MiB/s、4,096 PPS 检查。报文仍限 2,048 字节；发送及目标队列仍为 64 项。
本机队列满时先 `Pending`，容量恢复后才复制、提交报文；原编码字节继续由
Noq 既有的每 binding pending batch 持有，没有增加载荷重试队列。

每个实际发送者按 remote／optional local 的真实 binding 持有自己的 Pending `PollSender`。
同一 via 的不同 binding 各自保留唤醒；Ready 后结束该项，不积累退役路径的空闲状态。
iroh 的可选 `CustomSender::independent_sender` 让首航克隆拥有独立轮询句柄；
默认返回 `None`，保留普通自定义 transport 的既有 Arc 克隆行为。
ResourceBound 包装继续转发该能力并保留当前资源策略。

提供端仍以每目标有界队列和 `try_send` 隔离慢出口，队满丢弃交由内层 QUIC 恢复。
共享 consumer 的接收队列改为总量 64 项，包含退役 link 代际；满时继续读载体并丢弃，
关闭时结束接收任务。它取代旧的无界总队列加每代 semaphore，避免反复登记积压旧代载荷。
发送新帧前复核 link 存活／epoch；成员、资源、一跳、身份及报文边界检查保留。

既有 bootstrap 队列中的 Pending 项现在绑定原 Noq sender 的
`CancellationToken::drop_guard`，在原发送者销毁时由 `cancelled_owned` 唤醒并退役。
这不把单个调用者取消等同于共享连接结束。

独立审查另确认保留 driver 的逐路径取消缺口：Noq 放弃已 Pending 的 encoded batch 时，
原发送者可在获准备路继续，因此只依赖整个 sender Drop 不足。
Noq 现在在同步安装网络限制及驱动内发现权限失效的两处实际丢弃点调用默认 noop 的
`UdpSender::cancel_pending(FourTuple)`。iroh 映射精确 custom remote／local，
ResourceBound 无条件转发清理；载体按该 binding 结束其容量等待，不撤掉仍合法 sibling 的唤醒。
回调在原连接锁内同步执行、不可重入 Connection；旧 sender 无需新增方法实现。
custom 聚合器的失效 sender、终态错误、早期 Pending 后另一个 Ready，以及包装层提前拒绝，
都用同一钩子闭合。BootstrapSend 仅记录其已 Pending 的 path 身份，当前路径列表撤掉该项时
结束相应等待；原 8 槽、单份载荷、整项 Drop 保持。未调整窗口、拥塞控制或增加重试队列／任务。

## 真实文件与隔离

2026-12-01，WSL2 Linux、Ryzen 5 5600、8 CPU；rustc 1.98.1，仓库既定 dev/test
profile，Chromium 153.0.8010.12，wasm-bindgen 0.2.129。矩阵沿用 237 的自有
loopback relay 拓扑：C 连接 A/B/D/E 的外层共享会话，端点只允许各自的 relay，
关闭 RTC、原生直连、LAN 和端口映射。这是 loopback，未宣称物理 LAN 线速。

以下八个正常入口文件均为 64 MiB，完整交付后在接收端磁盘或 OPFS 独立逐字节读取。
保留发送／接收身份、MID1 经 C、同侧原 inner/outer session 及实际文件会话断言。

| 入口 | MiB/s | 全场成功 Ping / 终端回显 |
| --- | ---: | ---: |
| 原生 D → E | 1.615180 | 143 / 33 |
| 原生 D → Browser B | 0.574681 | 409 / — |
| Browser B → 原生 D | 0.604297 | 167 / 68 |
| Browser A → B | 0.514731 | 267 / — |
| Browser B → A | 0.473438 | 330 / — |
| 同源 A → 健康 D，与慢 B 并发 | 0.523383 | 156 / 69 |
| 共享出口 E → D，与 A → D 并发 | 1.641691 | 84 / 25 |
| 共享出口 A → D，与 E → D 并发 | 0.428145 | 214 / 85 |

这八个文件的采集、交互和清理错误均为零。表中是全场交互数，持续负载范围由原记录
`started_during_transfer` 标识。原生完整文件已超过旧字节率上限，仍未达到冻结完整性能门槛。

同源慢 B 在实际接收 512 KiB 后暂停 10.488 秒。该窗口内 A → D 推进 131,072 字节，
D 最终完整交付；B 恢复后 786.6 ms 即有新进展，随后继续收到 48,627,712 字节。
慢 B 的原 600 秒文件 watchdog 最终超时，接收 49,152,000 / 67,108,864 字节，
**未完整交付、未独立读取**。该红例原样保留，不把整个矩阵报告为通过。
此场景健康 Ping 2,255 次全成功、清理零错误；C RSS 首／末／峰为
76,376 / 77,268 / 78,484 KiB，停读窗口约 0.121 CPU core。
健康目标同时承载 bulk，因此这里只报告 CPU，不套冻结规格中低频探测专用的 0.25 core 上限。

原始文件：`/tmp/miocube-238-low-rtt-files/measurements.jsonl`，
隔离摘要：`/tmp/miocube-238-same-source-isolation-summary.json`。
八文件 SDK Ping p95 约 104–152 ms；部分 Browser 发起总耗时／终端 p95 超过 1,000 ms，
同源健康文件的有效进展静默约 2,382 ms。
近似统计见 `/tmp/miocube-238-root-performance-gap-summary.json`；239 须沿冻结口径精确评估。
原 resources 的持续进展段按 CPU ticks / 100 Hz 复算：低 RTT Browser → 原生的发送
renderer 约 0.975 core，Browser → Browser 两端约 0.970 / 0.937 core；原生 → 原生
C / D / E 约 1.626 / 1.136 / 0.881 core。它们与 237 高 RTT 慢方向 renderer 约
0.149 core 的条件不同，239 需要分别定位低 RTT 处理成本／host 延迟与高 RTT 等待，
不能据一个样本确定全部慢方向的共同原因。原资源轨迹完整保留供复算。

64 MiB 批次使用去限速与发送背压实现；随后补齐跨代接收总界、原 sender 销毁后的
bootstrap 退出，以及保留 driver／BootstrapSend 中逐 binding 撤回后的等待释放。
该表保留为本票实施阶段的实际文件、cap 解除与隔离证据；不把它当作最终所有权修正版本的新性能基线。
窗口和拥塞控制未变，最终收尾另以原红例、普通契约及原生／WASM／Browser 定向入口验证；
239 须对交接的最终版本收敛全部冻结性能门槛。

## 所有权、边界及普通契约

- 发送队列满的原断言先红后绿：恢复后原字节仅提交一次；独立轮询者均被有效唤醒；
  关闭结束两者等待；128 次 Full 期间取消／销毁不残留任务 waker，也不忙唤醒。
- 接收跨代红例先证明第二代仍可积压另一批载荷，修正后 128 代共享一个总界；
  原外层控制、新代报文和关闭结果均保持。日志为
  `/tmp/miocube-238-incoming-bound-{red,green}.log`。
- 真实 QUIC Pending 首航判别明确区分 caller abort 与原 sender 销毁：原 owner 已销毁，
  旧实现克隆仍驻留；修正后容量仍 Full 时克隆退出。真实首航还验证包装层转发、资源
  阻断／恢复及同一原流。日志为 `/tmp/miocube-238-custom-owner-{red,green}.log`。
- 保留 driver 的逐 binding 取消另以行为红建立：原 native sender 还活且队列 Full 时，
  被取消 binding 的任务 waker 仍有引用；真实 Noq 同步限制／动态许可两条丢弃链都未结束容量等待；
  custom fallback 的前序 Pending 和仍有其他 Pending 时的失效 sender 也未被清理。
  同一修正后 native readiness 4/4、真实 Noq 与普通契约 8/8、custom/bootstrap 5/5 通过。
  Noq 的两例保留原发送者 Weak、同一原连接／业务流及健康 IP 路径，释放容量后只有合法 sibling
  提交实际 encoded QUIC，被放弃 binding 不占容量。native 同 via／不同 local 也保留 sibling 的有效唤醒。
  日志 `/tmp/miocube-238-retained-binding-{red,green}-*.log`，各自 results JSON。
- 真实 BootstrapSend 另先红：当前路径列表已过滤撤掉的首航地址，另一路及原 owner 仍 Pending，
  旧等待却不释放。补齐同一钩子后该例随 custom 5/5 通过；原容量保持不可用、另一条未被取消，
  原 sender 仍存活。红记录 `/tmp/miocube-238-bootstrap-withdrawal-red.log`，
  最终绿包含 `/tmp/miocube-238-retained-binding-green-custom-bootstrap.log`。
- 原版普通 IP、relay、legacy custom 消费者源码不变，实际流交换通过，见
  `/tmp/miocube-238-ordinary-consumer-green.log`。
- 五个真实已准入节点的 carrier 隔离：停止目标读并以 8 MiB 填满目标队列，同一 ingress
  继续向健康目标发送，另一来源共享该健康出口；各 100 帧内容、来源和顺序正确，
  慢队列期间仍实际丢弃。原目标流恢复、再次队满后的旧 epoch 退出、晚写拒绝，
  四条原外层业务 echo 均通过。见 `/tmp/miocube-238-isolation-carrier.log`。

首次实际 PPS 功能计数为源 100,000、目标独立读 99,985 个 64B MID1 帧，保留路由、
内容、严格递增序号和外层 echo。它与编译有短暂重叠，只用于解除旧 PPS 天花板的功能证据，
不用于定量性能比较。最终安静批次无编译或其他测量并发：源 100,000，目标实际读取 100,000，
10 秒各秒接收为 10,000 / 10,000 / 10,000 / 10,000 / 10,000 / 10,000 /
9,984 / 10,016 / 10,000 / 10,000，全部内容、路由、严格递增序号及外层 echo 均通过。
见 `/tmp/miocube-238-carrier-rate-final.log`；它是实际 opaque carrier 计数，不冒充内层业务 QUIC 性能。

最终生产 CLI／WASM 的正常 Browser → 原生 1 MiB 文件完整交付、独立读取，
同原 inner/outer 连接、文件来源身份均正确；7 次 Ping、3 次终端 echo，采集／交互／清理错误全为 0。
同批验证外网络拒绝、当前成员 Ping 成功、撤权成员拒绝。记录为
`/tmp/miocube-238-final-functional/measurements.jsonl`，31.78 秒，功能检查不重新计算性能基线。

显式 Browser MID1 备路及释放 network 两入口使用既有 `member-data-test-hooks`：
限定 WASM 图 295 Fresh / 1 rebuilt，测试包 `/tmp/miocube-238-browser-fixture-pkg`，
生产 WASM 不变。首次均在撤回之前的无 direct mechanism 控制处停止：原 harness 要求
错误字符串包含 DataPathUnavailable，当前未修改的 coordinator 明确返回
`no permitted direct mechanism`；unreachable、原 stableId 和原 caller 期限均符合。
仅将该 fixture 文案断言改为严格等于实际分类诊断，未改产品分类、预算或后续行为断言。
首次红记录 `/tmp/miocube-238-browser-explicit-results.json` 保留。
复用同一产物，修正后原 backup / drop 入口分别 8.51 / 7.84 秒通过：
原双方 stream 修复前后继续，撤回后合法 relay 备路维持原流；释放 network 或无备路时
原连接结束且晚写失败。保留所有原 stableId、期限、双向字节、outer 未关闭及终态断言。
最终摘要 `/tmp/miocube-238-browser-explicit-final-results.json`；原始 Browser 日志权限 0600。

逐 binding 取消修正后的最终产物再沿上述原入口定向验收：Browser 合法备路撤回 9.52 秒、
释放 network 7.89 秒均通过，原所有身份、期限、原 stream 及晚写断言保留。
生产 1 MiB Browser → 原生完整交付、独立读取，6 Ping／3 终端 echo，采集／交互／清理错误全为 0；
外网络拒绝、当前成员成功、撤权成员拒绝全通过，整批 30.73 秒。
分别见 `/tmp/miocube-238-retained-binding-browser-results.json` 与
`/tmp/miocube-238-retained-binding-final-functional/measurements.jsonl`，原日志仍为 0600。

## 构建、回归与后续验收

共享 target、既定 profile、`--locked --offline`。实施阶段收尾构建为 native
524 Fresh / 10 rebuilt、工具 523 / 6、生产 WASM 294 / 2，原收据保留于
`/tmp/miocube-238-final-{native,tools,wasm}-build/receipt.json`。

逐 binding 取消修正后的最终构建为 native 生命周期目标 524 Fresh / 8 rebuilt、
生产 CLI／Browser 宿主工具 521 / 8、生产 WASM 292 / 4、既有 Browser 测试 feature 图 295 / 1。
收据依次位于 `/tmp/miocube-238-retained-binding-{green,tools,wasm,browser-fixture}-build/receipt.json`。
最终固定产物在 `.artifacts/runs/member-relay-backpressure-238/pinned/`，
使用 `*-cancel-final`，另有 `miopunch_browser_probe-cancel-mid1-fixture.wasm`；
生产 Web 包为 `/tmp/miocube-238-retained-binding-browser-pkg`，测试 feature 包为
`/tmp/miocube-238-retained-binding-browser-fixture-pkg`。
旧测试 pin 已在确认无实际消费者、host exe/fd/maps 引用且仅有 pin／store 两链接后被替换，
本次释放 1,332,604,928 字节，记录 `/tmp/miocube-238-p2-superseded-test-retirement.json`。

实施阶段的适用回归采用 `/tmp/miocube-238-applicable-regressions.json` 中的固定集合；
最终取消修正另由上述 17 项定向绿和最终 Browser 原入口覆盖受影响行为。
按 237 的既有失败证据，过滤未触及的两个 member_contacts writer 期限、STUN caller
期限及 blackholed active-IP 前置用例；成员中继过滤原第三 native-relay 转路失败。
不把这些过滤项称为已经修复。适用 native-lib 为 148 通过、1 失败、10 忽略、4 过滤；
成员中继为 17 通过、3 失败、2 忽略、1 过滤；默认成员中继为 2 通过、0 失败、1 忽略，
包括普通 iroh 合法备路保留原流的撤回场景。原始失败保留，不能称为全库通过。

三个新增成员路径选择失败在不改产品、原预算及断言的条件下，仅增加失败快照后各隔离一次。
断开 B 后保留原流及合法备路、成员数据路径胜过人为减慢的原生 relay 两例均通过；
原生 relay 胜过所谓较慢成员路径仍在原 8 秒预算内失败。最后一例两端、两条路径都有新 ACK，
原流仍推进且连接未关闭：A 选择成员路径，RTT 2,694 µs，原生 relay 为 11,329 µs；
B 选择原生 relay，RTT 2,303 µs，成员路径为 9,561 µs。
该 fixture 没有实际减慢成员路径，因此 A 端“原生至少快 5 ms”的前置不成立。
快照明确区分 public Path API 可见的 listed-open/selected 与未公开的 Noq path status。
日志 `/tmp/miocube-238-selection-classification-{1,2,3}.log`，汇总同名前缀 JSON。

因此在既有 `member-signaling-test-hooks` 的 ForwardFaults 中加入默认 0 的逐帧延迟，
只供该用例在建立 inner 连接前启用 20 ms。延迟直接位于真实读取之后、当前权限检查之前，
受原 operation 的 select 取消；没有新队列、task、生产配置或选择算法改动。
该用例明确要求现有 test feature。随后只构建成员目标一次（527 Fresh / 3 rebuilt），
原用例 12.39 秒通过，原 8 秒操作预算及 5 ms 优势断言均保留：
两侧原生 winner RTT 为 2.329590 / 2.478014 ms，成员 backup 为 40.524586 / 158.136908 ms；
保留原 stream 2、原连接 ID、双方新 ACK 及另 4 次业务往返。
见 `/tmp/miocube-238-selection-fixture-green.log` 与
`/tmp/miocube-238-selection-fixture-result.json`。

新 native-lib 红例 `precode_delivery_crosses_the_record_page_limit_without_truncating_history`
隔离复验仍在 contact=4 后 cursor/phase 未推进而失败。随后直接复用 237 的旧不可变
`native-lib-regression`，同一原精确用例、原期限、隔离条件运行一次，173.50 秒同样失败。
两个版本的 contact=0–4 完全一致：1,408/0 → 2,560/0 → 3,456/0 → 4,098/2 → 4,098/2；
最后为 TimedOut / PathUnavailable。旧、新固定产物均复现；不是 238 特有，具体源代码／测试／环境原因未确定。
未改准入代码或弱化断言。
原始证据 `/tmp/miocube-238-precode-isolated-classification.{log,json}`，旧版对照
`/tmp/miocube-238-precode-237-comparison.{log,json}`。
Browser 宿主 cfg(test) 的既有原生模块导入配置错误及 CLI 默认第二次双方重开 Ping 超时继续保留，
不重开无关修复。

独立 Standards 审查无有依据问题；Spec 首轮发现 1 项保留 driver 的逐路径取消 P2，
本票统一修正后，原 Spec 审查者聚焦复核新增接口及全部受影响调用方，确认解决、无剩余问题。
复核未重开 Standards 或全套矩阵；报告 `/tmp/miocube-238-code-review.md`。

239 接手完整慢文件、全部冻结吞吐／交互／进展门槛及有合法候选的持续负载正向换路；
不以重新拨号冒充原会话／业务流延续。当前功能恢复、权限、取消、队列总界与目标隔离
结果不能被完整性能门槛尚未达标替代，也不宣称它们已证明完整性能达标。

现有 `check_member_relay.py` 的 fork-format 命令仍因大范围既有 rustfmt 差异失败，
包括本票完全未修改的 `vendor/iroh/src/socket.rs`；未整文件格式化或为纯空白重建。
JavaScript／Python 语法检查及 `git diff --check` 通过。

原始记录均为本工作区的本机路径，不表示其他机器存在同名证据。
237 的冻结对照和仍需比较的产物保留；仅按明确闲置名单回收旧测试及被最终产物替代的
238 pin，保留日志／收据，未扩大存储上限或改动用户 demo。
