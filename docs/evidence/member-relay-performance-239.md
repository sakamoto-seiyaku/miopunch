# MioCube 成员中继性能修正与验收

MIOPUNCH-239，以 `ed16caf6` 的 238 最终状态为起点。单流吞吐、交互、有效进展、
资源和真实文件要求继续使用 [237 冻结门槛](member-relay-performance-thresholds-237.json)，
不得用本票测得的失败值降低门槛。版本、设备和路径条件沿用
[237 基线](member-relay-performance-237.md)；[238 背压保证](member-relay-backpressure-238.md)
仍须保持。

## 调优前确认的并发容量口径

2026-12-01，主线程在本票首批诊断之后、性能调优结果之前确认以下解释。
237 的单流门槛不变。多流同时竞争实际共享外层时，以原方向参考为每流容量上限，
在共享外层参考内作 max-min 分配，再乘原 0.6。这个分配只用于验收，不是产品 QoS。
高 RTT 共享容量取低 RTT 共享参考与 237 健康高 RTT 裸 iroh 最低参考
`3.7222918659669944 MiB/s` 的较小值；不取已知异常的慢外层结果。

| 并发场景 | RTT | 共享参考 MiB/s | 各流最低 MiB/s | 合计最低 MiB/s |
| --- | --- | ---: | --- | ---: |
| A→B 与 A→D，共享 A→C | 低／高 | 1.3317230526599793 | 各 0.3995169157979938 | 0.7990338315959876 |
| A→D 与 E→D，共享 C→D | 低 | 4.36280403631046 | A→D 0.7654745361224468；E→D 1.8522078856638292 | 2.617682421786276 |
| A→D 与 E→D，共享 C→D | 高 | 3.7222918659669944 | A→D 0.7654745361224468；E→D 1.4679005834577497 | 2.2333751195801965 |

同源场景的两流方向参考上限为 BB `1.1868748905247473` 和 BN
`1.2757908935374114`；共享出口场景的方向参考上限为 BN
`1.2757908935374114` 和 NN 低 RTT `4.34563946332472`／高 RTT
`3.7222918659669944`。B 实际停读 10 秒时，健康 D 使用原单流 BN 门槛
`0.7654745361224468 MiB/s`；B 恢复后首个有效字节须在 5 秒内出现。

并发份额以两流均已产生有效字节、且真实重叠的共同稳态段比较，至少 10 秒。
同时报告每个完整文件的总耗时与速率。停读、恢复和另一流完成后的独占段分别报告；
不能用独占尾段抬高并发结果，也不能只算总量遮盖单流不足。
逐流原身份、完整独立读取、原请求期限、延迟、有效字节静默和资源要求保持。
人工停读和恢复首字节沿用原例外，此后继续原静默规则。

## 首批诊断与回调回归

最终 238 pins、原 Rust delay fixture、每 TCP leg 50 ms、原并发 Ping／终端。
15 秒有效进展窗口中，外层 A→C 为 786,432B，C→A 为 5,439,488B，
MID1 原生→原生为 589,824B。选中外层 RTT 约 208–220 ms、cwnd 约 7–40 KiB，
loss／PTO 为零；相关进程未满核。三例分别有 49／45／29 次成功 Ping、
13／0／7 次真实终端回显，无交互错误。BB 在文件开始前发生连接期限失败，
保留为前置红，不作吞吐值。该批是短诊断，没有完成文件独立读取，不能替代正式门槛。
原记录 `/tmp/miocube-239-initial-high-rtt-host/measurements.jsonl`。

公开 Controller 回调边界的独立 FIFO fixture 使用 200 ms RTT、4 MiB/s 容量。
新控制器的持续发送通过后 3 秒不少于容量 60% 的断言；先做 8 次稀疏控制后，
同一断言先红，仅交付 375,600／493,200B，门槛为 7,549,747B。
修正 `on_end_acks` 后，即使旧 app-limited bubble 在这次 ACK 被清除，仍独立响应
当前 `app_limited=true`，给后续稀疏数据包保留正确标记。没有调大窗口或修改控制器参数。
原两例随后通过：`/tmp/miocube-239-controller-sparse-green.log`。
这证明回调时序的容量恢复缺口，真实入口收益须另行验证。

## 已缓冲突发的调度

先用既有真实 carrier、当前准入和原 outer 流作对照：实时分批到达的 256×64B 帧通过。
再用已有 `forward_delay_ms` 暂扣首帧，确认原 outer 已实际收到整个 20,992B 批次，
解除延迟后，旧实现读到全部 256 帧却恰好丢弃 192 帧（256−64），可写目标未收到完整批次。
原红 `/tmp/miocube-239-ready-burst-buffered-red.log`，不是目标能力不足或已停止读取。
此前一次测试错误丢弃未使用 stream half、导致 FinishedEarly 的记录独立保留，
不把该 fixture 错误当作产品红。

四处同型 MID1 接收循环共同使用从现有 64 项队列派生的 32 帧工作批次：
原生提供端、显式原生 consumer、原生／Browser 共用 consumer、显式 Browser consumer。
批次开始下一次读之前让出一次 poll；早 continue 不能绕过计数，恢复后仍执行原逐帧权限检查。
队列容量、满目标局部丢包、背压与取消所有权不变，没有等待慢目标或重试旧数据报。
原 256 帧内容／顺序／无新增队满断言转绿；同一产物原慢目标／同源健康／共享出口回归
仍实际丢弃 2,859+667 帧，恢复 325 ms，旧 epoch 退出、晚写拒绝及四条 outer echo 都通过。
见 `/tmp/miocube-239-ready-burst-green.log`。

相同高 RTT NN 短窗口在该单因素修正前后约为 1.2083→1.6902 MiB/s，
末累计 inner loss 354→107，PTO 均为 0。26 次 Ping、7 次终端回显无错误。
原始记录 `/tmp/miocube-239-batch-high-rtt/measurements.jsonl`；这是诊断收益，
没有替代 64 MiB 完整文件门槛。

## 产品套件优先顺序决定

2026-12-01，主线程依据实际 CPU 栈批准单因素实验，并在下面的运行对照之后确认保留：
MioCube 原生和 Browser 产品端点使用现有 ring provider，将已有 TLS 1.3
ChaCha20-Poly1305 套件排到首位。保留其他已有套件，以及 QUIC Initial 必须的
AES-128-GCM；不增加算法、依赖或用户设置。原生和 Browser 的普通产品启动共同选择，
覆盖两种拨号角色；普通 iroh／Noq 默认 provider 不变。

前后只改变套件顺序，固定上述工作批次及原 profile，使用同一 64 MiB 负载的
15 秒进展诊断；Browser 两项都开启同样的 CPU 采样，数值不充当正式吞吐门槛：

| 入口 | AES 优先 MiB/s | ChaCha 优先 MiB/s |
| --- | ---: | ---: |
| Native→Native | 1.990361 | 2.018367 |
| Browser→Native | 0.507714 | 0.915489 |
| Browser→Browser | 0.427794 | 0.735532 |

Native C CPU 约 1.528→1.529 core、发送端 1.188→1.195、接收端 0.851→0.842。
Browser→Native 的 loaded SDK／host／终端 p95 为 57.9／411.8／527.3 ms，
Browser→Browser 为 51.3／269.7 ms，无交互错误。
实际 bulk 栈确认算法改变：BN 软件 AES 约 37.56%→未采到，ChaCha 8.27%、Poly1305 7.69%；
BB 发送端 AES 33.85%→0.05%，ChaCha 7.10%、Poly1305 6.63%。这些栈类别有重叠，不相加。
记录及 `.cpuprofile` 位于 `/tmp/miocube-239-batch-cipher-baseline/` 和
`/tmp/miocube-239-chacha-cipher-comparison/`。

该决定有浏览器实际收益与原生成本对照支持；最终完整文件、权限、平台及性能要求仍须完成。

## 高 RTT 的实际 stream credit 等待

单次原 64 MiB 输入、原高 RTT 路由与并发交互的 15 秒诊断，限定现有 test feature
且显式环境开启，只在真实 `SendStream` 首次 Blocked 和下一次成功写入记录原稳定连接、
stream id、连接／stream credit、send window 与 unacked；没有载荷、全局观察器或任务。
原文件连接 `134749230232368` 的 stream 28 实际 143 次 Blocked、142 次恢复，
已闭合等待合计 14.223694 秒，最长 1.678913 秒。每次都是 stream `max_data == offset`；
连接 credit 从未耗尽，10 MB send window 从未耗尽，unacked 为 198,644–1,251,455B。
这些累计写入等待可与网络处理重叠，不直接等于网络空闲。

同批 D→C outer 12 次等待合计 0.490115 秒、C→E outer 8 次合计 0.155734 秒。
C 实际转发 24,969、未知路由 0、目标队满丢弃 13。存在少量目标丢帧，不能把它说成零，
但主要可见写入限制在 inner 文件 stream credit。原实现按 `stream_receive_window / 8`
发信用更新；不能用未发出的 DATA_BLOCKED 统计反推没有写入等待。
有效 15.017395 秒交付 29,753,344B，27 次 Ping、7 次终端回显均无错误。
原记录 `/tmp/miocube-239-native-high-rtt-flow-diagnostic/`，汇总 `flow-summary.json`。
诊断主动结束，未完成文件独立读取，不作正式通过。

2026-12-01，主线程批准一次产品配置实验：Native／Browser
`stream_receive_window = 2_500_000B`。已验证健康高 RTT 参考约 3.722 MiB/s
乘实测约 0.44 秒，BDP 约 1.72 MB；在原 1/8 信用更新及实测批次延迟上留有界余量。
保留 Browser IRC-only 的 `active_connection_id_limit(2)`、现有 CC、总 receive／send
窗口、队列及普通 iroh／Noq 默认值。该工程值仍须原完整高 RTT 门槛验证；不作窗口扫描。

## 原生资源许可的启动时准备

实际 Native C 的定性 GDB 栈（8 次采样、13 条活跃栈）中，6 条位于
`ResourceConfig::allows/resource_origin` 的 URL／IDNA 解析，且处于 Noq 调用链和锁内。
据此把配置不变的资源许可预处理移到端点启动：仍调用原 `allows` 应用 replacement、
disabled、用途等规则，只捕获已允许的类型化 origin／用途集合；每次查询仍检查凭据、
非空主机、scheme／port 和用途。没有全局可变缓存，原公开 `allows` 不变。
覆盖大小写／尾点／路径／端口／IPv6／凭据、配置替换／禁用、启动快照所有权及
MQTT／IRC 显式端口差异的 3 项测试通过。

相同产品套件和批次下、修改前完整 Native low 为 1.900888 MiB/s；修改后
64 MiB 完成 19.477947 秒、3.285767 MiB/s，独立读取和原身份通过，82 次 Ping、
18 次终端回显无错，loaded SDK／host／终端 p95 为 43.1／82.7／196.6 ms。
这是窗口修改前的单因素因果证据，最终低 RTT 门槛另用最终配置验收。
原记录 `/tmp/miocube-239-resource-native-low-rtt-gate/measurements.jsonl`；定性栈在
`/tmp/miocube-239-native-cpu-profile/`，不把这 8 次栈采样当作 CPU 占比测量。

## 放开信用后的出口调度与宿主排队

2.5 MB 单流窗口第一次完整 high NN 吞吐 2.320260 MiB/s 达标，终端 p95
2367.2 ms 超过原 2090.4 ms，不能判整体通过。原记录
`/tmp/miocube-239-window-native-high-rtt-gate/`。
同版本的一次实际计数诊断为 C 转发 31,278／目标 Full 丢弃 745，inner loss 852；
再沿已有 scalar write 边界同时观察时，C 转发 37,676／目标 Full 1,158，inner loss
1,376，但 C 出口与 D outer 没有一次 stream-credit 或 send-window 写入 Blocked。
这些记录定位了出口交接的实际压力，没有增加 consumer 计数或监控机制。
见 `/tmp/miocube-239-window-native-high-rtt-{drop,flow}-diagnostic/`。

Native `ReceiveBatch` 原来的直接 self-wake 可重占 Tokio 的 LIFO slot。
锁定 Tokio 1.53.1 的现成 `yield_now` 把唤醒交给 scheduler defer；Native 使用该
现有运行时操作，保留 32 帧批次、64 项队列、满目标丢弃和权限 epoch 检查。
WASM 使用锁定 js-sys 0.3.106 的 FIFO／下一轮微任务执行器，保留其原 self-wake。
原真实 buffered256 测试只切成 multi_thread／1 worker 的一次控制仍绿，未继续改
包数、时序或线程组合制造红。实际完整 high NN 是这个改动的回归入口：吞吐
2.425701 MiB/s、inner loss 796，终端 p95 2507.2 ms 仍红。因此不能只靠小测试绿
把实际终端延迟判作已修好。

随后沿完整宿主入口检查：Native SDK 的 terminal send 只入本地队列，read 的等待
最多 100 ms；安装宿主允许独立命令并发，而 CLI 普通 dispatch 额外等待整个 Ping。
同一个已编译产品 pin 的原高 RTT 负载，保留采样频率、命令、marker 和断言，仅加入
调用耗时 metadata：loaded send 等待 294–568 ms，pending read 多次为 488–653 ms，
与同时在途 Ping 结束相接。一次 2309.95 ms echo 中，read 超过其 100 ms SDK
等待上限的总量达 1306.68 ms，另有 send 301.88 ms。原记录
`/tmp/miocube-239-cli-terminal-timing-diagnostic/terminal-call-summary.json`。
这区分了 CLI 排队，未给 Terminal／BusinessChannel 增加流控或协议机制。

最小修正只把 `Command::Ping` 并入 CLI 已有 16 槽 observations JoinSet。
其他普通及修改命令、TerminalRead、响应 ID、部分行读取、host_busy、Stop／EOF
取消并 join 的语义保持。原 `check_client_cli_lifecycle.py` 入口完整通过：
有真实 peer 触发的观察、部分行、修改顺序、16 槽拒绝、Stop／EOF、admission timeout
后重开及身份／attempt 保持；9 个 owned 进程均 exit 0、无强杀。
见 `/tmp/miocube-239-cli-lifecycle/result.json`。

最终 Native high NN 完整 64 MiB 结果：

| 项目 | 实际 | 原冻结要求 |
| --- | ---: | ---: |
| 发起至 Complete | 26.074304 秒、2.454524 MiB/s | ≥ 2.233375 MiB/s |
| 连续有效接收观测 | 22.968988 秒 | ≥ 10 秒 |
| 最大有效进展间隔 | 629.74 ms | ≤ 2085.98 ms |
| loaded SDK Ping p95 | 740.44 ms | ≤ 1251.59 ms |
| loaded host Ping p95 | 755.30 ms | ≤ 2085.98 ms |
| loaded 终端真实 echo p95 | 1837.18 ms | ≤ 2085.98 ms |

idle 选中路径 RTT 417.195 ms；独立读取、原 inner／四条 outer 身份及全部清理通过，
35 次 Ping、11 次终端 echo 无错误。相同 metadata 的 loaded send p95 2.34 ms、
read p95 107.14 ms，直接核对宿主排队的消除。inner 最终 loss 922 并非零；
达到既定行为门槛后不再为消除残余 loss 继续改参数。
原记录 `/tmp/miocube-239-concurrent-ping-native-high-rtt-gate/`，其中 `evaluation.json`
按原冻结数值及真实 loaded 样本评估；该临时计算没有更改原采集断言。

最终批次的受影响背压回归 2 项通过：buffered256 原内容／无新增 Full，真实慢目标仍
丢弃 2881+645 帧、健康同源／共享出口继续、恢复 329 ms、旧 epoch／晚写拒绝及 outer
业务断言均保留。原 10k 个 64B 帧／秒、10 秒输入、12 秒目的实际读取的 PPS 场景
收到 100,000／100,000 帧、6,400,000B，原内容／顺序／outer 断言通过。
见 `/tmp/miocube-239-deferred-yield-{backpressure,pps}.log`。


## 最终 Browser 高 RTT 与宿主调度实验

首个多方向批次遇到独立 delay fixture 在 180 秒停止全部四条代理腿，
导致后续 Ping 和方向前置失败。其源头是原测试 helper 的固定 lifetime，
不能当作产品丢失会话。helper 继续接受有限 lifetime（默认仍为 180 秒）；
采集器从原 case watchdog、方向数量、启动和清理预算计算本批 lifetime，
不延长原文件、Ping 或终端期限。修正后的三方向批次实际运行 261,721 ms，
代理在清理阶段正常 exit 0，原后置和各方向前置通过。
见 `/tmp/miocube-239-final-high-rtt-remaining/`。

该批所有 64 MiB 文件独立读取、原 inner／四条 outer 身份、有效进展及零交互错误通过。
修正前后的吞吐不能代替交互验收：

| 高 RTT 方向 | 完整 MiB/s | SDK Ping p95 ms | host Ping p95 ms | 终端 echo p95 ms | 当前结论 |
| --- | ---: | ---: | ---: | ---: | --- |
| Native→Browser | 0.919801 | 1062.58 | 1064.58 | 未测 | 原门槛通过 |
| Browser→Native | 1.149796 | 969.40 | 2395.09 | 3758.04 | host／终端超限 |
| Browser→Browser | 0.986400 | 943.30 | 2327.77 | 未测 | host 超限 |
| Browser→Browser 反向 | 0.939808 | 1378.30 | 1566.16 | 未测 | 原门槛通过 |

前一行来自 `/tmp/miocube-239-final-high-rtt-matrix/`，后三行来自上述 remaining 批次。
Browser→Native 的原 metadata 显示 Ping 本地队列 p95 1150.3 ms、
terminal send 1472.57 ms、read 690.73 ms；大量 on-wire Ping 约 450 ms，
Browser renderer 约 0.983 core。不能把 Browser read 中原有 IndexedDB／权限检查
绕开来缩短这个数字。

主线程批准一次已有 Noq driver 20-datagram `keep_going` 边界的单因素实验，
在下述实际收益确认后决定保留该修正。
WASM 在现有 driver 所有权内使用现有 runtime timer，让出浏览器 task turn；
保留批次、队列、窗口、控制器及 Native wake 行为，不新增任务或 public runtime API。
锁定 n0-future 的浏览器 timer 使用 `setTimeout`，drop 清除；timer 首次注册 waker，
下次 driver poll 先完成 timer，再继续处理连接。普通立即 Ready timer 保留原 self-wake。

同一原 Browser→Native high RTT 完整 64 MiB 入口实验结果：
63.436700 秒、1.008880 MiB/s，58.553729 秒有效进展、最大间隔 411.25 ms；
84 次 Ping、25 次真实终端 echo 均无错误，独立读取和原身份通过。
loaded SDK／host Ping p95 降到 729.40／868.16 ms，terminal send／read p95
降到 31.29／147.47 ms，Ping 队列降到 102.4 ms。
但是 loaded 22 条终端样本的 p95 仍为 2192.31 ms，超过由本批 idle RTT
419.684 ms 导出的原上限 2098.42 ms，故整体仍红，不能因显著改善而判通过。
原记录 `/tmp/miocube-239-driver-yield-bn-high-rtt-gate/`。


## 最终 Native 低 RTT 和 Ping 授权

最终固定产品配置的 64 MiB 完整 Native→Native 传输为 19.883086 秒、
3.218816 MiB/s，高于原 2.607384 MiB/s 门槛。有效接收观察 18.150154 秒，
最大有效进展间隔 65.81 ms；loaded SDK／host Ping 和真实终端 echo p95
分别 42.57／118.03／146.39 ms。84 次 Ping、19 次终端 echo 无错误，
独立读取、原双方 inner／四条 outer 身份及清理通过。
同批原授权入口确认无关网络拒绝、当前成员成功、移除成员拒绝。
原记录 `/tmp/miocube-239-final-native-low-rtt-gate/`。


## 有合法直接候选的负载下正向切换

独立 NativeClient 真实入口使用三个普通成员、原入网与服务授权，先在原 inner
连接验证 MID1 候选，再在测试限定路径 hold 中令两端实际选中 MID1。
启动时合法的直接 TCP listener 和权限保持；修复开始前不释放 hold。
128 MiB 正常批准文件已有至少 10 秒有效接收，真实终端 attachment 与 Ping 持续工作。
原 `repair_path_until` 首次 poll 为 Pending 后才释放 hold，调用总期限仍为原五秒。

首次入口在 MID1 选中前置失败，未执行负载修复；第二次前置与有效负载通过，
但 fixture 错把 repair 返回当作立刻选中，并持有 runtime Arc 导致 close 失败。
现有 repair 返回含已验证且双方 commit 的候选，实际 selection 异步继续。
合并修正只在同一个 `started + 5s` 剩余预算内等待实际 returned TCP route
选中并得到 `sent_at >= started` 的 ACK；候选流和 runtime Arc 在路径准备局部 scope
释放。失败状态输出保留原双方路径、filter stats 和返回 route，没有更改产品修复算法。

原入口复验通过，31.70 秒。repair 用时 163 ms，接收有效字节在调用中从
28,442,624 增到 28,835,840，随后在原总期限内确认返回 TCP 路径选中和新 ACK。
完整 134,217,728B 独立读取通过，双方文件 `connection`／`stream`、双方终端
`connection`／`stream`／`channel`、双方 inner 和四条 outer 身份保持。
文件 `attempts=1`、`resumed_bytes=0`，并发 Ping 和真实终端 echo、测试所有
runtime／自有 tmux workspace 清理均通过。
原记录 `/tmp/miocube-239-positive-protected-switch3.log`。


最终 Browser 低 RTT 正常方向同样采用固定产品配置、每项 64 MiB 完整文件：

| 方向 | 完整秒数 | MiB/s | SDK／host Ping p95 ms | 终端 echo p95 ms |
| --- | ---: | ---: | --- | ---: |
| Native→Browser | 59.968447 | 1.067228 | 36.54／40.00 | 未测 |
| Browser→Native | 54.504722 | 1.174210 | 39.40／301.81 | 330.78 |
| Browser→Browser | 71.781707 | 0.891592 | 44.20／174.49 | 未测 |
| Browser→Browser 反向 | 68.904426 | 0.928823 | 44.70／128.97 | 未测 |

四方向原吞吐、有效进展与静默、适用交互、独立读取及原 inner／四 outer 身份全部通过，
没有交互或清理错误。原记录 `/tmp/miocube-239-final-low-rtt-matrix/`。


## 首轮 Browser driver 修正的低 RTT 停读与竞争结果

同一批每流 64 MiB 完整文件全部独立读取，原双方 inner／四 outer 身份保持，
所有采集、交互和清理错误为零；这只代表采集成功，不能替代下列冻结门槛判断。

低频探测的停读例实际暂停 10.927614 秒，恢复后 154.48 ms 观察到首个有效字节，
最大非停读进展间隔 751.91 ms。C 暂停期间平均 0.07422 core，末五秒 0.07308，
最大额外 RSS 438,272B，末五秒首尾增长为 0，原资源要求通过。
完整慢文件耗时 186.545753 秒、0.343079 MiB/s，827 次健康目标 Ping 无错误。
该速度如实报告，不冒充正常 Native→Browser 的单流门槛。

共享出口共同有效重叠段为 25.664063 秒，至少 10 秒要求通过：

| 流 | 共同段 MiB/s | 冻结最低 MiB/s | 完整文件秒数 | 完整 MiB/s |
| --- | ---: | ---: | ---: | ---: |
| A→D | 0.793912 | 0.765475 | 64.476062 | 0.992616 |
| E→D | 2.150380 | 1.852208 | 30.426011 | 2.103463 |
| 合计 | 2.944292 | 2.617682 | — | — |

共享出口的 loaded SDK／host／terminal p95：A→D 为 49.20／988.13／577.13 ms，
E→D 为 80.05／224.36／472.24 ms；各流最大进展间隔为 477.75／383.70 ms。
原互动和进展要求均通过。

同源恢复后共同段 48.688571 秒则明确失败，不能用合计或独占尾段遮盖 B：

| 流 | 共同段 MiB/s | 冻结最低 MiB/s | 完整文件秒数 | 完整 MiB/s |
| --- | ---: | ---: | ---: | ---: |
| A→B | 0.029524 | 0.399517 | 242.706135 | 0.263693 |
| A→D | 1.161720 | 0.399517 | 59.200512 | 1.081072 |
| 合计 | 1.191245 | 0.799034 | — | — |

B 实际暂停 10.696334 秒，恢复首个有效字节为 748.29 ms，虽在五秒内，随后最大
非暂停进展间隔达 2823.82 ms，超过原两秒要求。C 的额外 RSS 1,228,800B，
末五秒增长 −4096B；健康 bulk 同时运行，0.72424 core 的 CPU 上限例外适用。
A→B 的 963 次 Ping、A→D 的 148 次 Ping 和 47 次真实终端 echo 无错误，
不改变该份额与静默失败的结论。

当前 harness 在 B 已暂停后才启动健康文件，其既有准备占用部分暂停时间：
健康文件在实际数据观测 6.781668 秒内收到 7,667,712B，按整个 10.696334 秒
暂停计算是 0.683645 MiB/s。这不能证明十秒健康 bulk 的稳态容量，也不降低原门槛；
后续须先令两文件都有有效接收，再开始同一十秒暂停。
原记录与逐流共同段计算位于 `/tmp/miocube-239-final-low-rtt-matrix/`，
`concurrency-evaluation.json` 的共同段采用两流都已有有效字节、且均未 Complete 的
共同时间区间，首尾只取区间内样本，未把独占尾段计入份额。


## Browser 收发预算的同层修正

2026-12-01，主线程合并判断上述高 RTT 终端尾延迟与恢复后同源流的真实红例，
批准一次覆盖两个 Noq driver 的统一收发边界修正。
现有 `process_conn_events` 在 Browser 无 Tokio cooperative context 时会一直读到
mpsc Pending；Endpoint 的已有接收时间预算和 160 项事件预算耗尽后仍 self-wake。
此外，首轮 driver 修正把单个 protocol／pacing timer 到期也当作预算耗尽，
给其后续工作加上了额外的 host timer。不能把这三条边界分开不断添加调度补丁。

锁定的 noq-udp 1.3.0 在 WASM 的 `BATCH_SIZE=1`；Native 的 50µs adaptive
接收预算不适合作为 Browser 每包一个 host task turn 的节拍。
统一修正采用已有 `IO_LOOP_BOUND=160`，不引入新数值：Browser 接收最多 160 次
socket poll、连接事件最多 160 项（权限拒绝的 datagram 同样计入）；Native 保持
原 adaptive 时间预算及 mpsc drain。发送仍保留原 20-datagram 预算。

两个 driver 共同使用 crate-private、driver 所有的 timer helper，仅在实际接收、
事件或发送预算耗尽时通过已有 runtime timer 让出 host turn。待让出的 timer 在
下一次 driver poll、取连接／端点锁之前检查，drop 由原 driver 生命周期清理。
单个协议／pacing timeout 到期使用原 self-wake 推进。没有新增任务、队列、
waker registry、公共 Runtime API、窗口或控制器参数。

同一批只修正实际停读测试的准备时序：B 第一个有效接收字节后才开始健康 D 文件，
D 也出现实际接收进展后，且原 B 的 ≥5 秒／512 KiB 条件满足，才暂停 B。
这个一次 first-progress barrier 来自既有状态循环，保留原十秒停读、五秒恢复期限、
完整独立读取、身份以及至少十秒共同段要求。上述 0.029524 MiB/s 和 2823.82 ms
原红记录继续保留，不以这个 fixture 修正改变门槛或抹去产品失败。

限定生产 WASM 构建一次，292 Fresh／4 rebuilt，31.064597 秒，原 profile、
`--locked --offline`；收据 `/tmp/miocube-239-wasm-io-budget-build/receipt.json`。
现有 wasm-bindgen 0.2.129 在同一构建 lease 内读取产物并生成
`/tmp/miocube-239-io-budget-browser-pkg`，后续真实入口使用该包。


该统一候选的首个原 Browser→Native high RTT 入口仍红：完整 64 MiB
60.584355 秒、1.056378 MiB/s，有效接收 55.670017 秒、最大间隔 411.29 ms，
独立读取、原双方 inner／四 outer 身份和清理通过，48 次 Ping／19 次终端 echo 无错误。
idle RTT 为 419.749 ms，loaded SDK p95 837.70 ms 达标，但 host 2356.46 ms、
terminal echo 3914.26 ms 均超过原 2098.745 ms 上限。
原记录 `/tmp/miocube-239-io-budget-bn-high-rtt-gate/`。

同一既有调用 metadata 的比较显示本地排队没有被这个候选关闭：

| Browser→Native high RTT 修正状态 | Ping 队列 p95 ms | terminal send p95 ms | terminal read p95 ms |
| --- | ---: | ---: | ---: |
| driver 修正前 | 1150.30 | 1472.57 | 690.73 |
| 首轮 ConnectionDriver timer | 102.40 | 31.29 | 147.47 |
| 两 Driver／接收预算统一候选 | 1817.80 | 1687.33 | 1158.51 |

这些是原 metadata 的离线比较，没有新增采样或改动原断言。
`timing-comparison.json` 保留在上述统一候选的记录目录；该候选不能因完成文件或
新增了工作预算而被判作已达全部性能门槛。


统一候选的第二个原同源停读入口亦已完成，两份 64 MiB 文件独立读取、身份和清理通过，
B 的 977 次 Ping、健康 D 的 145 次 Ping／49 次终端 echo 无错误。
先有双方实际接收的前置成立，D 在整个 10.860679 秒暂停中交付 11,599,872B，
按整个暂停窗口计算 1.018583 MiB/s，达到原 0.765475 门槛。
恢复后的共同段 40.197316 秒中，B 为 0.024877 MiB/s、D 为 1.096155 MiB/s；
B 最大非暂停有效进展间隔 3706.24 ms，仍然超限。首个恢复字节为 1996.95 ms，
完整 B／D 文件为 254.493412／65.999256 秒，0.251480／0.969708 MiB/s。
原记录 `/tmp/miocube-239-io-budget-same-source-low-rtt-gate/`。

这里仍有一项具体的宿主测试条件须作对照确认，不能直接把 B 的全部失败归为产品问题：
现有 harness 在暂停前启用 `Debugger`，恢复时仅 `Debugger.resume` 和 CPU rate 1，
直到完整传输的 finally 才 detach；恢复后调试域仍开启。
[V8 编译流水线](https://v8.dev/docs/wasm-compilation-pipeline)和
[Chrome 的 WASM 调试说明](https://developer.chrome.com/blog/wasm-debugging-2020/)
明确说明调试会退回较慢的 WASM 基线执行；[V8 架构说明](https://chromium.googlesource.com/v8/v8/+/main/docs/wasm/architecture.md)
还描述退出 debugging 后清除调试代码、恢复动态分层。
原资源记录中 B 在恢复后的独占尾段约用 1.011 core，却只交付 0.358 MiB/s，
与正常 Browser 接收约 1 MiB/s 不同。由源码、执行域生命周期和这些计数推断，
残留调试域可能改变恢复后的接收容量；这仍须只恢复宿主正常模式的对照验证。
原红数据、原门槛和真实十秒停读均保留，尚未把这个推断当作已证实产品根因。


随后只修正 fixture 的恢复状态、复用同一统一候选 WASM 包，不重编：先注册并取得
实际 `Debugger.resumed` 事件时刻，随后立即禁用 Debugger 并恢复 CPU rate 1；
首字节五秒计时从该真实恢复事件开始，禁用调试和恢复正常模式所用的
2019.62 ms 没有藏到新的起点之前。真实暂停为 10.014223 秒，首个恢复有效字节
为 2162.97 ms，原门槛通过。

该同包单因素对照确认了调试状态对独占尾段的实际影响：B 的独占段吞吐从
0.344309 提升到 0.972031 MiB/s，B renderer 仍约 0.9673／0.9912 core。
完整 B 文件由 254.493412 秒缩短至 134.185848 秒；健康 D 为 64.543512 秒。
两份 64 MiB 文件独立读取、双方 inner／四 outer 身份及清理通过，B 的 418 次
Ping、D 的 148 次 Ping 和 49 次终端 echo 无错误。

这没有消除同源竞争的原失败：恢复后共同段 48.411254 秒中 B 只有
0.027111 MiB/s、D 为 1.105115 MiB/s，B 的最大非暂停进展间隔为 3042.67 ms。
若把恢复至首个有效字节的例外段单独列出，两流随后的共同稳态段仍有
46.248286 秒，B／D 为 0.027028／1.110852 MiB/s，结论相同。
健康 D 在整个实际十秒暂停中交付 10,158,080B，0.967374 MiB/s 达标，
C 额外 RSS 1,540,096B，末五秒增长 491,520B，仍有界。
原记录 `/tmp/miocube-239-debug-restored-same-source-low-rtt-gate/`，
其中 `debug-tier-control-comparison.json` 同时保留两个执行域状态的对照。

正常高 RTT Browser→Native 没有启用 Debugger，其 host／终端红例独立保留。
后续宿主内存／交换异常清理带来了实质环境变化；旧红不删除，先在正常宿主状态
复用当前产物复核原两入口，再选择是否需要进一步产品修改。
## 配对 FileChannel 后的高 RTT 原生对照

本批从保留安全额度结算的 `3716e516` 出发，复用前述 239 成员中继改动。
入口固定为 D→C→E 的实际 MID1，四条中继各经启用 TCP_NODELAY 的 JavaScript
延时代理，单腿 50 ms；C 以 B 的中继为初始路径。每次通过产品入口发 64 MiB，同时采样产品
Ping 和实际终端回显；完整读取独立校验，发起至接收完成计时。最低
**2.233375 MiB/s**，即最多约 **28.656 秒**。

| 单因素对照的新增变化 | 独立读回完成（秒） | MiB/s |
| --- | ---: | ---: |
| 满热窗口按实际交付的 64 KiB 记录补信用 | 36.851 | 1.736726 |
| 冷窗口按应用已交付的前缀推进增长 | 31.053 | 2.060998 |
| 已准入节点查找复用类型化键 | 33.466 | 1.912397 |
| 新的已授权 File 传输复用其 64 KiB 首授额度 | 31.492 | 2.032234 |
| C 将单个 MID1 报文头和已拥有的 payload 一次交给 Noq | 30.734 | 2.082414 |

五次均只有完整文件速率未达标。最后一次 67,108,864B 独立校验一致，同一任务
回执 31.152 秒；负载中的 SDK Ping／宿主 Ping／终端回显 p95 分别为
573／648／590 ms，最大采样进展间隔 428 ms，原 inner 和四条 outer、
权限与额度上限均保持。这个结果仍比原速率门槛慢 2.077 秒。

首次诊断实际观测 File 发送端反复用尽半窗口，普通 QUIC stream credit 仍有余量。
按已交付记录回补后，等待中位数由 356 ms 降至 17.94 ms。冷增长另有竞态：
预先排队的 NEED 可以掩盖已交付的记录，使 File 多轮停在 64 KiB。真实 Noq 同一
断言在旧逻辑未发出下一笔额度，新逻辑通过；首 MiB 从 7.826 s 缩至 5.938 s。
补授不改变 File 每方向 1.25 MiB、节点基础池 2 MiB，也不改变 TCP、终端或
已承诺额度的退役边界。

同一字节偏移的诊断表明，数据到达 E 的 QUIC 帧后，进入连续接管前缀的中位数
为 0.63 ms，接管到交付本地管道为 0.38 ms；实际额度返回 D 的中位数 209 ms，
D 接受额度到继续写入 2.28 ms。热流已使用原有 1.25 MiB 授予，不能从发送端
等待直接推断接收方落盘慢。开传时则实际观测到 Offer 和 Ready 各有约 0.4 秒
的首授往返。新授权、未恢复的 File 传输从原额度池发首授后，这两处等待消失，
首次保存从 4.242 s 提前到 3.520 s。接收池满或存在其他等待者时不抢额度；
恢复仍以该次实际传输尝试为准，不发新的首授。

复用已准入的类型化中继键后，Native D／E 每 MiB 处理 CPU 时间由
0.4324／0.4221 降至 0.3674／0.3765 秒，但该次完整吞吐下降。历史 Chromium
剖面中重复解码占采样时间约 20.9%，不能把这个比例套用到 Native。C 的实际出口
队列曾拒绝 87 个帧；相同采样未见 C 的 Noq 写入 Pending，E 默认接收队列没有
拒绝。单帧散写对照中，D 发出与 E 收到的 inner 数据报差由 114 降至 36，
对应 QUIC loss 114→37，四条 outer 的 QUIC loss 增量均为零；没有证实 C 的
CPU 成本降低。真实已缓冲突发和暂停目标回归通过：健康路径各收 100 项，停止
目标仍有有界丢弃，恢复约 329 ms，退役后晚写不通过。

Native 提供端、Native/WASM 默认 consumer 和显式 Browser consumer 现在使用同一
单报文写入，并保留原 18 字节报头、长度边界、每帧权限和撤权生命周期。
默认 Native 实际帧内容及新旧绑定回归、原报头四项测试均通过。表中最后一次只改了
C 的写入，没有用它替代完整共用候选的现场验收。

原始样本、完整门槛结果和同偏移诊断见
`/tmp/miocube-goal-240-main/resume-239/` 中
`native-file-refill-64m`、`native-file-growth-64m`、`native-shared-hot-64m`、
`native-first-file-64m`、`native-provider-egress-64m` 和 `native-edge-probe-15s`。

### 共用写帧后的高 RTT Native→Native

同一套 JavaScript 延时代理与原 D→C→E 路径上，当前共用写帧候选的
完整 64 MiB 独立读回为 **31.657 秒、2.021683 MiB/s**，只剩速率未过：
最低 2.233375 MiB/s（最多 28.656 秒），相差 3.001 秒。原任务收到匹配回执
于 31.928 秒；选定路径 idle RTT 403.943 ms。负载中的 SDK Ping／宿主 Ping／
终端回显 p95 为 **563.28／588.82／478.06 ms**，最大真实有效进展间隔
624.82 ms。共 47 次 Ping 与 22 次真实终端回显无错，原内层和四条外层连接、
实际路径、接收额度与清理均通过。依据为
`/tmp/miocube-goal-240-main/resume-239/shared-frame-default/native-native-64m/summary.json`；
同目录保留原始采样与独立磁盘观察。

### 高 RTT Browser→Native：原宿主延迟红例转绿

使用同一共用写帧候选的 Native 与 WASM 产物，复跑此前宿主延迟超标的入口：
Linux/WSL2、Chromium 153.0.8010.12、原 Rust 延时代理单腿 50 ms，B→C→D
实际 MID1，原 64 MiB 输入与 300 秒观察期限。该路径用于对照原 Browser 红例，
不替代上面 JavaScript 延时代理的 Native 吞吐门槛。

64 MiB 独立读回在 36.344 秒完成，**1.760952 MiB/s**（最低 0.765475）。
选定路径 idle RTT 422.313 ms；负载中的 SDK Ping／宿主 Ping／终端回显 p95
为 **826.10／1081.37／851.43 ms**，低于 1266.94／2111.57／2111.57 ms。
全部 43 次 Ping 与 23 次实际终端回显无错，最慢 Ping 1220.51 ms。
有效进展观测 31.15 秒，最大间隔 411.52 ms；原内层双端及四条外层连接不变。

同测法下此前宿主 Ping／终端回显 p95 为 3148／4002 ms。本次另观测到一次
已在负载中的浏览器任务等待 13.70 ms，这不是延迟分布，也不能单独归因于写帧。
原始数据、冻结门槛逐项结果和资源样本见
`/tmp/miocube-goal-240-main/resume-239/shared-frame-default/browser-native-high-rtt/`
下的 `measurements.jsonl`、`evaluation.json`、`supplement.json`；
两图构建收据在同级 `native/` 与 `wasm/`。

### 低 RTT 同源停读：尚无门槛结果

同一 Native/WASM 候选以原 JavaScript 代理、0 ms 注入和 Chromium
153.0.8010.12 启动，实际 A↔B 和四条外层探测均通过。两次运行中，浏览器
在 B 的接收进展仍是 0B 时提前退出；健康 D 尚未开始，预定的真实十秒停读也
尚未发生。因而没有首个恢复字节、共同段份额或静默门槛结果，不能据此比较
先前的同源竞争。原运行与补充日志分别保留在
`/tmp/miocube-goal-240-main/resume-239/shared-frame-default/` 下的
`same-source-low-rtt/` 与 `same-source-low-rtt-capture/`。

### 原私网双方向：文件通过，SDK Ping 尾延迟未过

A、C 位于 u22s（172.16.3.11），B 位于 u22sx（192.168.250.10）。共用写帧
候选使用原私网 TCP 外层与 MID1 内层；SSH 只负责控制。沿用三次普通直连的
冻结参考，当前只重验 A→C→B 与 B→C→A 的各 64 MiB 文件。

| 方向 | 完成秒数 | 吞吐 MiB/s（下限） | SDK Ping p95（上限） | 宿主 Ping p95 | 最大有效进展间隔 |
| --- | ---: | ---: | ---: | ---: | ---: |
| A→B | 93.972 | 0.681057（0.568810） | **268.310 ms（250 ms）** | 297.90 ms | 1.010 s |
| B→A | 65.993 | 0.969802（0.741353） | **335.551 ms（250 ms）** | 343.92 ms | 1.515 s |

两方向均完整独立读回，原内层和两条外层连接保持；宿主 p95、原 5 秒 Ping
期限、有效进展观测、静默与清理均过线。负载中的 SDK p95 在两方向均未通过；
B→A 的原 264.547 ms 红例仍未关闭，当前 A→B 也超出 250 ms。只计从首个有效
字节到首次达到 64 MiB 之间开始并完成的 Ping；按该口径从旧原始数据复现了两
方向 SDK p95 和样本数。当前样本为 A→B 228 次、B→A 180 次。

原始样本、资源样本、门槛评分和部署清理记录见
`/tmp/miocube-goal-240-main/resume-239/shared-frame-default/private-native/`。

### C 中继资格检查：热路径确有成本，未把等待算作 CPU

使用原 JavaScript 代理、单腿 50 ms 与原双端应用交互，做一次仅观察成本的
15.056 秒有效负载（34,537,472B）。只在 C 开启采样，保持原资格检查、队列及
帧收发顺序，每 31 次检查取样一次，另测相邻时钟空开销。探针代码未留在产品
候选中；本次按计划取消文件，不作完整文件验收。

| 检查位置 | 实际次数 | 时间样本 | 准入及存活平均墙钟 | 防多跳路径检查平均墙钟 |
| --- | ---: | ---: | ---: | ---: |
| 入站源 | 34,234 | 1,105 | 34.15 µs | 12.73 µs |
| 入站目标 | 34,234 | 1,105 | 79.31 µs | 8.26 µs |
| 出站目标 | 34,145 | 1,102 | 30.67 µs | 7.99 µs |

C 实际目标队满 89 次，与入站目标和出站次数之差一致。按样本均值估算整个
诊断过程（含夹具准备与收尾）的检查时间，准入及存活约 4.93 s，路径约 0.99 s。
计时包含锁等待，任务之间可重叠，不能据此计算 CPU 占比。用同一个诊断程序和
完全合成的输入单测实际 `fingerprint` 函数，本机五批中位 4.298 µs/次；这不能
解释整个入站目标检查，亦不能直接外推到无 SHA-NI 的私网 C。

原始样本和时钟校正在
`/tmp/miocube-goal-240-main/resume-239/shared-frame-default/c-cost/`。

同一合成函数在实际私网 C 宿主 u22s（未检测到 SHA-NI）五批中位为
18.265 µs/次，本机为 4.298 µs/次。两宿主的处理器也不同，4.25 倍是这两个实测
条件的差距，不能全部归因于 SHA-NI。这个对照不启动产品节点，不复跑私网负载。

先移除重复的阻塞关闭查询作为单因素：`AdmissionGate` 仍以相同 Noq 稳定连接标识
与已认证对端核对成员资格，并通过同一原连接的弱句柄检查实时存活；Noq 在设置
关闭原因前发布终止状态。原防多跳与撤权检查顺序不变。六项真实回环回归通过，
覆盖物理断开或成员撤权后原流改备路、过期登记不复活、业务不能回退至 MIM1、
已缓冲突发及慢目标隔离；
慢目标仍实际丢 2,850+676 个帧，两健康来源各收到 100 个，恢复约 325 ms。
同一原 Native 高 RTT 入口的完整 64 MiB 检查只剩吞吐未过：**33.141 秒、
1.931145 MiB/s**，低于 2.233375 MiB/s。原回执 33.439 秒，SDK／宿主 Ping／
终端回显 p95 为 626.71／697.78／674.03 ms，最大真实间隔 560.24 ms；原内外
会话、路径、独立读回、额度与清理均通过。首个保存进展在 3.540 秒，近于前一候选
的 3.521 秒；中段 2.3421 对 2.4133 MiB/s，D→E inner loss 259 对 161，
四条 outer loss 均为零。该单因素的现场没有速度收益；单次对照不能确定观察到的
降幅由这行变化引起。原记录：
`/tmp/miocube-goal-240-main/resume-239/shared-frame-default/native-live-gate/field/`。

### C 目标队满发生在发送检查内

保持单行活性去重的正式代码，另在 C 用原 JavaScript 50 ms/腿入口做一次短时
观测：15.031 秒有效负载交付 35,651,584B，保留原交互，按计划取消。
只记录同一目标的实际队满时刻、所属发送 poll、入队或出队时刻、检查及写入状态，
没有更改正式候选的队列或调度。

实际 **46 次 Full 全发生在同一目标、同一次已开始且尚未返回的发送 poll、
同一次尚未结束的准入及路径检查内**。首个排队拒绝距检查开始 1.162 ms，最后一个
距它 2.379 ms；它们是同一检查期间的连续拒绝，不是 46 次独立慢检查。
这些队满快照均未记录该队列此前有 Noq 写入 Pending。最后一个队满后的下一
次 poll 始于约 19.067 ms 后，但前一次 poll 可能已恢复并处理队列；
这个差值不算检查耗时。观测区分了这一场的检查等待与「发送尚未被 poll」，
尚不能把等待拆到 admission 锁、凭证检查或 one-hop 路径读取。

原始精确事件、分组和有界采样结果见
`/tmp/miocube-goal-240-main/resume-239/shared-frame-default/c-full-timing/field/`；
本次不作完整文件验收。

下一次短场只在同一探针中区分「等待取得策略锁」「锁内资格判断」「后续
one-hop 路径读取」。15.040 秒内交付 34,865,152B，实际 18 次 Full 都出现在同一目标
的两段发送 poll 之间：一段 14 次，未获得可靠的首次入队时间；另一段 4 次，
有同一队列已入队 10.700–11.544 ms 且目标尚未开始下一次 poll 的证据。
三个检查子段与 Noq 写入 Pending 在这些快照中均未出现。

两场分别观察到「已进入资格和路径检查」与「有数据但尚未 poll」。都是真实边界，
但第二场没有复现第一场的慢检查，未定位其具体子段，也不支持把所有队满归为同一
锁或线程原因。分组与原始样本见
`/tmp/miocube-goal-240-main/resume-239/shared-frame-default/c-full-breakdown/field/`；
当前不再用同型号探针重复这条路径。

### 外层锁竞争不能阻塞独立转发

在同一真实中继开通三个已准入的外层连接 D、E、F。F→E 先收发热身并核对
内容。独立操作系统线程临时持有 D 的实际 Noq 连接状态；看到 E→D 进入逐帧路径
检查后，开始一秒的独立观察。旧实现中 F→E 直到释放 D 状态才送达，随后
F→E、E→D 均在原连接上逐字节读回。观察计时在持锁线程上，不依赖会被同步
调用阻塞的 Tokio 定时器。

修正使路由表只在取得目标和确认原登记仍有效时加锁。外层准入／路径检查在锁外
执行；入队前再次确认是同一登记、同一许可世代且未到期。每个提供端登记分别调度
接收和写出，仍由同一登记监督任务在停止、撤权或外层失效时撤销路由，并取消、
等待两个方向结束。目标队列容量及队满丢弃规则不变。原反例转绿：F→E 在 D
仍持锁时按原顺序读回，释放后 E→D 亦原样继续。

同一候选的已缓冲突发、慢目标与两个健康来源、撤权改备路、到期及 MIM1
隔离通过。慢目标仍实际丢 2,850+676 帧，健康两路各收 100 帧，慢路 325 ms
恢复，旧许可世代和外层业务断言保持。物理断开用例已在原流和原允许备路读回，
双方有新 ACK；首次读取后立即取样时，客户端尚未发布该 IP 为选中。复验只
在原五秒内一并等待逐字节读回和确切备路的选择发布，原会话、原流、撤下的
成员路径及确切 IP 断言均通过。当前结果不充当吞吐门槛。

原反例、修复后七项运行及物理断开复验见
`/tmp/miocube-goal-240-main/resume-239/shared-frame-default/` 下的
`provider-isolation-red-wall/`、`provider-isolation-green/` 和
`provider-isolation-disconnect/`。

同一两层修复重新固定 Native 产物，仅跑一场原 JavaScript／TCP_NODELAY
单腿 50 ms、C 的外层初始选择仍为 B 的 relay 入口，完整传输 64 MiB。**31.309 秒、2.044145 MiB/s**，
仍低于 2.233375 MiB/s；保存回执 31.561 秒。与上一候选同入口的 1.931145 MiB/s
相比约快 5.85%，但一次对照不能把差异归因于隔离修复。

本场 SDK Ping／宿主 Ping／终端回显 p95 为 702.34／735.01／571.63 ms，
最大真实进展间隔 512.93 ms，原门槛通过；46 次 Ping、22 次真回显无错。独立读回、
原内外层会话与路径、原额度、清理均通过。中段观测为 2.5057 MiB/s（上一候选
2.3421），首个保存进展在 3.473 秒（上一候选 3.540 秒）。中继和两端的中段
单位数据 CPU 时间本场均较高，未能单独衡量中继调度的成本。数据与评分见
`/tmp/miocube-goal-240-main/resume-239/shared-frame-default/native-provider-isolation/field/`。

### 匹配实际空载 RTT：普通 iroh 更快，负载下的 RTT 分开

同一 Native 产物、同一原始文件和收发操作，只将外层承载改为普通 iroh relay，
禁用 MID1 和直连，并把普通路径两条 TCP 腿的注入延迟各设 100 ms，对照 MID1
四腿各 50 ms。双方最终文件和独立磁盘读回、原会话内的 Ping 和终端回显、
实际 1,310,720 B 文件额度都核对通过。这个对照不重算冻结参考。

| 指标 | MID1 | 普通 iroh |
| --- | ---: | ---: |
| 发送／接收空载 QUIC RTT | 405.420／405.140 ms | 404.499／405.716 ms |
| 负载中的发送 QUIC RTT p95 | 490.205 ms | 406.288 ms |
| 首个保存进展 | 3.473 s | 3.410 s |
| 64 MiB 完成时间 | 31.309 s | 26.722 s |
| 全程／中段吞吐 | 2.0441／2.5057 MiB/s | 2.3951／2.8619 MiB/s |
| 正向发送路径最终 QUIC 丢包 | 48 | 0 |

空载 RTT 相近，普通 iroh 的全程吞吐快 17.17%；首个保存进展相近，差异主要
发生在传输过程。两路都用到相同的文件额度，因而同一文件通道并不把这次传输
上限固定在约 2.04 MiB/s；接下来优先看承载路径负载下的反馈，并不能把差异归到
C 的某个单一锁或队列。两种承载在高负载时的排队形态并不相同。原始记录和
对照计算在前述 `native-provider-isolation/matched-iroh/`。

### 浏览器性能夹具采用每节点独立的临时持久 profile

同版本 Chromium 的匿名 context 在公开 API 下复现了：把实际 OPFS 文件句柄
写入 IndexedDB 后，在读回句柄时浏览器退出。仅改为新的临时持久 profile，
相同 API 操作可以读回原句柄。该最小对照不算文件、停读或吞吐验收。
决定让 A、B 各用单独的临时持久 profile；采样分别纳入两个浏览器的进程，在同
一资源快照中按 PID 去重，两边结束后删除夹具目录。浏览器版本、延迟、64 MiB
文件、真停页和冻结数值门槛保持。原始公开 API 对照在前述
`shared-frame-default/browser-handle-{ephemeral,persistent}.log`。

使用该夹具运行原 JavaScript 0 ms 同源停读，两台浏览器均为 Chromium
153.0.8010.12，各自独立的 profile 和 7 个进程均纳入资源样本。实际两流共享同一条
A→C 外层，两份 64 MiB 分别完整保存并独立读回，B 用时 77.529 s、D 用时
55.126 s；原内层、两个文件的接收路径和各方向四条外层会话／路径未变。

| 原检查 | 实测 | 门槛 |
| --- | ---: | ---: |
| 真实整页暂停／恢复后首个进展 | 10.019 s／575.84 ms | 暂停 10 s／恢复 ≤5 s |
| 停页期间健康 D | 1.852672 MiB/s | ≥0.765475 MiB/s |
| 恢复后的共同推进 B／D | 0.769652／1.130122 MiB/s | 各 ≥0.399517 MiB/s |
| 恢复后的共同推进合计 | 1.899775 MiB/s | ≥0.799034 MiB/s |
| 共同推进时长 | 38.491 s | ≥10 s |
| 最大正常进展间隔 B／D | 526.51／225.54 ms | 各 ≤2,000 ms |

恢复首字节沿原时钟，包括解除调试和恢复 CPU rate 的 230.93 ms；只从首个恢复
字节开始算，共同区间仍有 37.916 s，B／D 分别为 0.779693／1.115967 MiB/s。
B／D 的 SDK Ping p95 为 67.10／69.10 ms，宿主 Ping p95 为 281.76／316.57 ms，
D 的真实终端回显 p95 为 469.14 ms；全部 226+144 次 Ping、46 次真实回显无错。
中继 C 额外 RSS 峰值 1,060,864B、停页末五秒增长 20,480B；健康 bulk 同时在跑，
CPU 上限例外适用，实测停页平均 1.461 core。两边浏览器及本轮临时目录全部清理。

这关闭了该同源停读配置的原验收缺口。与旧失败相比，同时变动过产品候选和
浏览器 profile；此场不把恢复后的份额提升归因于其中任一个因素。原采样、
原门槛计算和身份核对保存在
`/tmp/miocube-goal-240-main/resume-239/shared-frame-default/native-provider-isolation/browser-same-source-persistent/field/`。

### 一跳检查不再读取无关外层的 Noq 路径状态

在已修正的三个真实外层 D／E／F 用例中，原实现可以让 F→E 在 D 的实际 Noq
状态持锁时按原样到达，但 E→D 仍等到该锁释放才成功进入 D 的有界队列。独立
时钟和实际 `try_send(OK)` 区分了「已入队」与「D 的写入可继续」。

Iroh 的一跳调用现在先在路径观察快照内按 Custom transport ID 收集匹配路径。
没有匹配就不查询 Noq；有匹配则在释放快照锁后核对真实开放状态。原
`PathList` 接口、准入、每帧防多跳和任何窗口参数保持。原生提供者和 Native／
Browser 的 MID1 检查使用同一个谓词。

相同反例转绿：D 的原 Noq 锁未释放时 E→D 真实入队，F→E 仍按原样到达，
释放后才向 D 写出原内容。另一个真实连接中，匹配的开放 MID1 仍被明确拒绝为
嵌套外层；无关 ID 返回 false。打开原会话的直接备路后本地关闭 MID1，在路径
观察者处理变动前即返回 false，原连接仍能在备路 echo。定点红绿和一跳断言在
前述 `shared-frame-default/path-filter-{red,green}/`；此处不是文件吞吐验收。

同一实现固定 Native 与 Browser 构建。Native 跑一场原 JavaScript／TCP_NODELAY
单腿 50 ms、原外层初始选择，64 MiB **31.815 s、2.011603 MiB/s**，只剩吞吐未
达到 2.233375 MiB/s。独立读回、原额度、原内外层身份／路径、32.090 s 原回执
与清理通过，48 次 Ping、22 次真回显无错。SDK Ping／宿主 Ping／终端 p95 为
532.46／600.07／602.32 ms，最大实际进展间隔 576.33 ms，均过线。

对照前一候选的 2.044145 MiB/s，本场发送端负载 RTT p95 从 490.21 降至
475.87 ms，正／反向内层最终丢包从 48／0 变为 262／28，四条外层共计 1 次。
各测量进程的中段单位数据 CPU 时间本场均较低。单场结果未显示吞吐收益，且
不能把负载 RTT、丢包或 CPU 的变化单独归因于新路径检查。原始记录和冻结评分
见前述 `shared-frame-default/custom-path-stage/native/field/`。

### 当前中继的实际 Full 与内层丢包簇对齐

保持同一正式 Native 候选的 D/E 和原 JavaScript 50 ms/腿入口，只让 C 的诊断
产物在真实 DATA `try_send(Full)` 时累加计数并记录有界时间戳；成功帧未增加
计数或观察锁。15.021838 s 的有效流交付 33,357,824B，随后按计划取消；
27 次 Ping、13 次终端真回显均成功。两个端点使用原文件连接和路径，清理通过。

C 的 39 次实际 Full 全落在距窗口开始 12.381875–12.383326 s 的同一
1.451 ms 簇，窗口外与未留时间戳均为零。同期 D→E 的 Noq 丢包检测累计增加
50、E→D 增加 0；原 Ping 的发送端路径快照在 +12.672 s 完成时为 8，下一次
+13.338 s 为 47。两次计数同增 39，支持本场主要丢包簇来自 C 的满队列；
还不能按报文一一归属，也不能据这一场解释先前完整文件的 262／28。

D→E 的窗口 Tx/Rx 是 26,668／26,029 个数据报，发送端窗口末有 1,288,971B
在途，不以 Tx−Rx 推算丢包。接收端尚无 Full 计数，不能从此判明其余检测的
来源。本次不作完整文件验收。维护的原始报告和对齐数据见前述
`shared-frame-default/custom-path-stage/relay-counts/field/`。

### 满目标的单次协作机会（暂停检查点）

用两个已准入的真实外层、原 64 项目标队列及原发送任务复现：夹具把目标首轮
poll 推迟到实际第 65 次入队返回 Full，再立即让真实任务可运行；没有扣住
目标传输信用。旧实现前 64 个按原序交付，第 65 个丢失，实际 drop 为 1；
双方原外层仍可 echo。

在 C 的 MID1 转发中，首次 Full 只保留返回的原数据报。释放锁、让出一个
Tokio 协作轮次后，重新检查原来源、原目标记录、当前许可及停止状态，再对同一
目标立即重试一次。仍满就由原内层 QUIC 负责恢复；不等待目标可写、不设重试
循环、不增加队列或信用。MIM1 的信令行为不变。

同一真实用例 65 个数据报全部逐字节、按原序通过，未新增丢弃。共七项定点真实
回归通过，包括原三外层、已缓冲 256 帧和一跳关闭语义。在原慢目标负载中实际
仍丢 2,836+690 帧；两路健康来源各收到 100 个、同一慢目标恢复 324 ms、旧许可
世代被退役，原外层业务保持。原失败和通过日志位于
`/tmp/miocube-goal-240-main/resume-239/shared-frame-default/full-turn-{red-real,green}/`。

暂停时此候选仅通过上述定点功能验收，尚未生成该候选的正式 Native pin，
也未跑原 64 MiB 高 RTT 吞吐门槛。上一正式候选仍为 2.011603 MiB/s，低于
2.233375 MiB/s；不能将新候选的定点通过算作性能达标。
