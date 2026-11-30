# MioCube 成员数据中继性能基线与验收门槛

MIOPUNCH-237 的规格补充，对应父规格 MIOPUNCH-236 的 Testing Decisions 1–6。
2026-11-30 至 2026-12-01 测量。验收线于性能实施前冻结。
本票保留产品的 1 MiB/s、4,096 PPS 检查，不实施吞吐修正。

- [MIOPUNCH-237](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/8b647138-66af-48f9-8d45-d36cfd1b90a1)
- [父规格 MIOPUNCH-236](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/1e547b62-e6d0-4b63-bd32-64fcd22adfb8)
- [ADR 0019](../adr/0019-miopunch-application-on-p2panda-and-iroh.md)、[ADR 0020](../adr/0020-shared-member-business-connection.md)、[ADR 0023](../adr/0023-default-member-data-relay.md)

## 版本与测量条件

产品基线为 `2399211c` 的默认成员数据中继，外加本票的计数接线和 BrowserNetwork
产品 Ping 发起入口。iroh/iroh-relay 为仓库 fork 1.2.0，Noq 为仓库 fork 1.3.0，
p2panda-net 0.7.1。原始上游 1.2.0 仅为设计来源，没有另建上游依赖图或声称测过上游。

本轮使用 rustc 1.98.1、仓库既定 dev/test profile、line-tables-only、关闭 incremental，
没有额外优化 flags。WASM 用既有 wasm-bindgen 0.2.129 生成，Chromium
153.0.8010.12 / Playwright 已有安装。数字与该 profile 和下述设备绑定，不能解释为
物理链路线速，或与其他交付 profile 的数字混用。

本地环境为 WSL2 Linux 6.6.114.1、Ryzen 5 5600、8 个可用逻辑 CPU。
低 RTT 是同机 loopback，不能称为物理 LAN。C 允许四个独立、自有 Iroh Relay，
A/B/D/E 各自仅允许其中一个；RTC、UDP/TCP 直连、LAN 发现和端口映射在该 fixture
禁用。所有私网身份和准入均真实，C 到端点的外层共享 QUIC 会话先实际建立。
服务能力先经 C 发布、再经 C 取回；不把独立 POLICY_ALPN 首拨当作共享业务的前置。
普通 iroh 文件对照在独立 fixture 显式关闭成员中继并共用一个 relay。

实际私网由 u22s（VMware Ubuntu 22.04、Xeon Silver 4116、16 CPU、ens33
172.16.3.11）与 u22sx（Hyper-V Ubuntu 22.04、Ryzen 7 8845H、16 CPU、eth0
192.168.250.10）构成，两端为 glibc 2.35/ext4。A、C 同在 u22s，B 在 u22sx，
共享 A/C 的 CPU、内存和接口出口。SSH 只部署/控制；业务通过真实 TCP 自定义载体
承载 QUIC。由可达的 B→A 先建立普通共享会话，再在原会话上双向传文件；A→B
冷 TCP 不可达是路由条件，不能计为数据吞吐慢。MID1 对照禁止 A↔B 的 TCP 地址，
仅经 C。部署副本来自同一 pin，最大 GLIBC 2.34；strip 只作用独立部署副本。

## 计量方法

正常文件入口为 NativeClient::send_file / BrowserNetwork::send_file，最终在接收端
普通文件或 OPFS 上独立读取。文件内容为 `byte[i] = (31*i + 17) % 251`，逐字节验证；
文件协议原有的内容校验照常执行，没有额外摘要或新收据协议。

`bytes / file_completed_ms` 是从正常发送发起到接收端报告 Complete 的有效吞吐，
包括准备、批准和保存的成本。另报告接收进展中首 512 KiB 至末 512 KiB 之间的
持续速率；快速参考使用 64 MiB，不能把短传峰值当持续能力。采样约 50 ms，
CPU/RSS 约 500 ms；Linux CPU ticks 换算采用该宿主的 100 Hz。

每个方向分别保存发起端和接收端的前后产品 Ping 路径快照。MID1 必须选中 C 的
自定义地址、双方身份正确、同侧同对端的 inner 和 outer session ID 前后相同。
外层四种快照分别为源端、目标端、C 对源、C 对目标。跨端不比较本地 stable ID。

Noq `tx_datagrams` 是生成/提交量，载体允许丢弃后返回成功，因此它不是实际出口
PPS。实际交付采用接收侧 `rx_datagrams`/`rx_bytes` 差值；文件有效字节、inner
QUIC 和每条 outer QUIC 的字节率/PPS 单列，不能相加。outer QUIC 字节包括该层
协议开销，不是 TCP/IP 或文件净字节。FileTaskStatus.transport 是开流时快照，
不拿它冒充最终计数。资源按 C、端点及本轮 Chromium 各进程分别记录；RSS 不相加
冒充去重后的物理内存。

并发 Ping 保留 SDK `queue_ms` / `response_ms`；CLI/Playwright 总耗时另列。
原生 CLI 普通命令串行，总耗时可能包含本地排队，不能直接叫网络 RTT。
终端用实际 shell 的 `printf` 输出，避免把输入回显当结果。记录操作发起、结束和
文件实际完成时刻，以发起时的文件字节判断是否在持续负载中。
`file_verified`、采集完整、交互错误和 cleanup 错误独立报告，文件正确不等于整场通过。

## 已取得的低 RTT 结果

下表是接收完整文件的 MiB/s，普通对照为同版 fork 的正常文件入口。
除标注 64 MiB 的外层反向参考外，负载为 16 MiB。所有列入的文件均完成独立读取。

| 方向 | 普通 iroh 文件 | 源→C | C→目标 | 当前 MID1 |
| --- | ---: | ---: | ---: | ---: |
| 原生 D→E | 5.453 | 4.755 | 4.346（64 MiB） | 0.611 |
| 原生 D→浏览器 B | 1.180 | 4.755 | 1.250（64 MiB） | 0.457 |
| 浏览器 B→原生 D | 1.276 | 1.315 | 4.363（64 MiB） | 0.410 |
| 浏览器 A→B | 1.187 | 1.332 | 1.250（64 MiB） | 0.186 |
| 浏览器 B→A | 1.033 | 1.315 | 1.180（64 MiB） | 0.269 |

裸普通 iroh stream 的 16 MiB 内容验证参考，低 RTT 三次为
13.429、10.844、10.140 MiB/s；Rust 受控管线 50 ms/每 TCP leg、实测 RTT
208.6–210.2 ms 时为 3.722、4.981、4.788 MiB/s。它不执行产品文件协议，不能与
普通文件入口混成一列，也不能声称包含终端/Ping 并发。

MID1 原生→原生的 76 次 Ping、21 次终端回显均成功；原生→浏览器 128 次 Ping
成功；浏览器→原生补测 86 次 Ping、28 次终端回显成功；浏览器→浏览器及反向
分别 269 次及相应运行记录中的 Ping 全成功。原生→原生 loaded SDK Ping p95
615 ms，终端 p95 536 ms；浏览器→原生 SDK Ping p95 137 ms、端到端 p95
582 ms、终端 p95 824 ms。有效接收的最大静默约 1.3–2.2 秒，仍有配额耗尽后的
突发/空档，不能把“请求没有超时”当性能通过。

## 实际私网对照

负载 64 MiB，逐字节独立读取，方向不作对称假设：

| 路径 | 结果 MiB/s |
| --- | --- |
| 普通共享会话 A→B（三次） | 1.586 / 1.300 / 1.561 |
| 普通共享会话 B→A（三次） | 2.142 / 2.480 / 2.599 |
| 外层 A→C（同宿主） / C→A | 1.968 / 1.519 |
| 外层 B→C / C→B（真实接口） | 1.236 / 0.948 |
| 当前 MID1 A→C→B / B→C→A | 0.574 / 0.417 |

A/C 共用宿主，C 的接收和发送成本同时发生；不把两段速率相加。
这是实际虚拟接口与私网路由的证据，不是未经测量的物理网卡线速。

## 小包、慢读与控制

真实 QUIC 64B 消息负载提交 932,197 条、接收 138,047 条，但 Noq 合并后实际只收
6,642 个 QUIC 数据报、9,424,490 字节 / 10.05 秒。它说明消息次数不能当 PPS，
该运行受字节额度主导；不继续通过逐笔等待技巧伪造一消息一包。

另一个 opt-in 载体测试复用既有 member_relay 的真实成员、准入、外层 QUIC 和
MID1 注册/转发。有效源/目的 route、64B opaque payload（含严格递增序号），
10 秒源实际写 100,000 帧，目的独立读 40,856 帧，逐秒为：

`4096, 4096, 4081, 4096, 4096, 4081, 4096, 4069, 4096, 4049`

随后两秒为 drain、均 0。接收 payload 共 2,614,784B，远低于字节额度；这是旧
4,096 PPS 的运行反例。它明确 `end_to_end_quic:false`，不冒充端到端 QUIC/文件
吞吐。读帧后外层正常业务 echo 仍成功；测试不依赖“投递尝试”计数。

慢读对浏览器的真实运行时 CPU 节流为 4 倍，实际收到 512 KiB 后于 13.229 秒
暂停 JS/WASM 读取，24.105 秒恢复并撤销节流；最终 111.007 秒完整交付 16 MiB。
停读期间 D→C→E 的 52/52 产品 Ping 成功，端到端最大 61.7 ms。C RSS 整段
80,400 KiB，平均约 0.082 个 CPU core；全场 512 次另一目标 Ping 成功。
`slow_occurred/pause_occurred/resume_occurred` 均实证为 true，不能用完成太快而
未暂停的文件代替此场景。

保护控制在同一 MID1 原会话、实际首 512 KiB 进展后 2.201 秒开始，原调用 5 秒
于 7.202 秒返回 DeadlineExceeded；并发产品 Ping 23.7 ms 成功，文件在 22.781 秒
完整交付。该 fixture 没有合格新直连，因此这是有限失败控制与文件进展的负向
基线，不能称为成功换路。既有暖备用/撤回功能证据仍只证明原功能范围。
239 必须正向验证：有合法候选/暖备路、持续负载下在原期限内切换，原文件和
终端继续，inner/outer 原会话身份按各自所有权核对。

新 BrowserNetwork 产品 Ping 的非同网成员拒绝、当前成员成功、收到撤权后的
拒绝已运行验证；没有把旧 BrowserNode 的专用 ALPN Ping 当作产品共享会话 Ping。

## 高 RTT 的测量有效性

裸 iroh 的 Rust delay_relay 管线参考有效，见上文。本轮最初 JS 延迟代理未设置
TCP_NODELAY，与既有 Rust fixture 条件不一致；该整批从门槛标定排除，旧日志保留。
仅对齐两端 NoDelay 后的同一 16 MiB browser A→C 对照，在 300 秒采集 watchdog
时实际收到 16,580,608B，未完成独立文件验证。其 604 次 Ping、162 次终端回显仍
成功，路径 RTT p50 219.1/p95 247.2 ms，SDK Ping p95 347.1 ms，renderer 约
0.149 core。NoDelay 不是主要慢因。不能用这项未分类的约 0.05 MiB/s 现存异常
降低高 RTT 门槛，也不能把部分文件当完整平台验收。

保持原负载/产物/RTT，仅移除并发交互，首次接收后的 15 秒有效进展约
0.0582 MiB/s；改用已有 Rust delay_relay 后约 0.0623 MiB/s，与原 loaded
窗口的 0.0666 MiB/s 同量级。这两个短窗口没有完成文件验证，仅用于排除
并发交互或 JS 延迟代理是主要慢因，不能作为完整文件验收。

补齐现有 PathStats 后，Browser A→C 的同一完整 16 MiB 文件于 339.420 秒完成，
独立读取通过，有效吞吐 0.047139 MiB/s，643 次 Ping、174 次终端真实回显全部
成功，采集及 cleanup 均无错误。选中路径 cwnd 约 30 KiB、RTT 约 205–228 ms
的观测窗口中 loss/PTO/flow-control blocked 均为 0。后续原生 C→D 的同条件
普通文件方向也明显变慢，因此当前证据支持共享 QUIC/方向性能问题，不支持
归因于浏览器专有机制或宣称唯一根因。本票没有修改生产窗口、拥塞控制或速率检查。

两条 TCP leg 各延迟 50 ms，普通外层路径实测约 200–225 ms，MID1 内层空闲约
420–500 ms。以下均为 16 MiB 完整文件、独立读取、原 inner/outer 会话和身份断言
通过的基线；持续速率取首末 512 KiB 之间的有效接收窗口。

| 高 RTT 方向 | 完成秒数 | 文件 MiB/s | 持续 MiB/s | Ping SDK p95 ms | 终端回显 p95 ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| 外层 Native D→C | 14.049 | 1.1389 | 2.3038 | 245.5 | 780.8 |
| 外层 C→Native D | 77.926 | 0.2053 | 0.2260 | 319.7 | 1,014.6 |
| 外层 C→Browser A | 28.590 | 0.5596 | 0.8871 | 342.2 | — |
| MID1 Native→Native | 122.692 | 0.1304 | 0.1543 | 1,099.2 | 4,432.5 |
| MID1 Native→Browser | 53.876 | 0.2970 | 0.4391 | 975.4 | — |
| MID1 Browser→Native | 517.353 | 0.0309 | 0.0325 | 2,936.9 | 7,852.4 |
| MID1 Browser A→B | 416.802 | 0.0384 | 0.0386 | 1,014.8 | — |

该批次合计 1,201 次产品 Ping、172 次终端真实回显，错误为 0，采集和 cleanup
错误均为 0。终端只对实际提供 shell 的原生目标测量；浏览器目标不提供 shell。
四个 MID1 方向的最大有效接收静默依次为 3.445、3.410、6.038、3.206 秒；
Ping 完整发起 p95 依次为 1.165、0.986、2.948、1.051 秒。转发端 C 平均 CPU
依次为 0.230、0.581、0.098、0.164 core，采样 RSS 峰值依次为
84,228、84,204、85,004、86,064 KiB。文件正确、会话保持且请求没有超时，仍不能
判定吞吐、静默和交互门槛通过；这些实测低值不用于调低下述工程验收线。

同条件普通 iroh Browser A→B 文件对照在 16.207 秒完整交付 16 MiB，独立读取和
实际文件同会话/对端检查通过，吞吐 0.987214 MiB/s；23 次产品 Ping 零错误，
采集及 cleanup 零错误。该对照仍使用同版 fork 的正常文件入口，显式关闭成员
中继且共享一个 relay，不能称为 MID1 的两跳路径。它支持浏览器高 RTT 工程线的
可达性判断，不替换已经冻结的原数值。

## 已冻结门槛与后续票的判定

机器可读的完整原精度数值见
[member-relay-performance-thresholds-237.json](member-relay-performance-thresholds-237.json)。
60% 是明确的工程验收选择，不是“已证明只损失40%”的实测事实。
门槛冻结早于 238/239 性能实施，不得按后续失败结果倒调。

| 场景 | 低 RTT MiB/s 下限 | 受控高 RTT MiB/s 下限 |
| --- | ---: | ---: |
| Native→Native | 2.6074 | 2.2334 |
| Native→Browser | 0.7080 | 0.7080 |
| Browser→Native | 0.7655 | 0.7655 |
| Browser A→B | 0.7121 | 0.7121 |
| Browser B→A（若测） | 0.6195 | 0.6195 |

实际私网 A→B 下限 0.5688、B→A 下限 0.7414 MiB/s；比较使用 JSON 原精度，
表格只为阅读而四舍五入。私网普通对照取同向三次的 median，再与两腿同向参考取 min。

受控高 RTT Native 下限为 `0.6 × min(低 RTT 方向 R, 高 RTT 裸 iroh 三次最低值)`。
Browser 沿用实证低 RTT 方向能力的 60% 作为预先工程下限；高 RTT 裸载体三次最低
3.7223 MiB/s 高于这些 Browser 参考能力。在内层约 420 ms RTT 时，2.2334 MiB/s
的 BDP 约 0.98MB，Browser 各线不超过 0.34MB，未超过既有 1.25MB 单流窗或
10MB send window。这是可行性核对，不是实测健康 Browser 高 RTT 承载保证。
已定位的当前低速产品管线不能成为降低这些下限的理由。

- 方向参考 `R = min(同端点普通iroh文件、源→C、C→目标)`。使用相同环境、
  profile、工作负载的有效参考，产品或测量器已确认的瓶颈不能变成降目标的理由。
- 文件必须完整独立读取、原 inner/outer session 保持，并达到 `0.60 * R`。
  高 RTT 下限按上表预先冻结；当前病态普通 Browser 高 RTT 测量不替换它。
- 每个性能场景至少 64 MiB；连续有效进展观测至少 10 秒，快速完成则在原会话重复
  至累计 20 秒。分别报告总完成与持续速率，不能以启动/批准或尾部等待掩盖停顿。
- 持续文件期间，实际接收最大静默不超过 `max(2s, 5 * measured RTT)`。
  从首个有效文件字节到最后有效字节计静默，准备、批准、明确的人为停读另记。
  loaded Ping SDK 响应 p95 不超过 `max(250ms, 3 * idle RTT)`；完整发起耗时及
  终端真实回显 p95 不超过 `max(1s, 5 * idle RTT)`。错误数为 0。原 Ping 5 秒、
  原协议期限保持，15 秒终端回显采集 watchdog 不替换协议期限。
- 10 秒停止读取必须实际发生，恢复后 5 秒内再有有效进展；另一目标继续同门槛。
  仅在停止读取且其他通信为低频探测的段，C 额外 RSS 峰值不超过 32 MiB，
  末 5 秒本身首末 RSS 增长不超过 1 MiB，并保留完整轨迹；不能用前后窗口均值
  把初始有限缓冲填充误判持续增长。该段 CPU 不超过 0.25 core。健康目标同时有
  持续大流时只报告 CPU，并按实际缓冲界限/无忙等/无持续增长验证，不套这个 CPU
  上限。依据是实际稳定 RSS/0.082 core，以及当前
  10MB send window、1.25MB 单流 receive window、64×2048B 目标队列；不是新限速，
  也不由旧限速下的稳定 RSS 推断优化后所有场景仍相同。
- 保持原 10k 个 64B MID1 帧/秒的载体负载，目的实际读帧至少为源帧的 90%
  （约 9k PPS），route、内容、顺序和外层业务断言均保留。消息计数不能替代它。
- 无合法候选的控制失败不判为成功；合法候选/暖备路正向切换是 239 必需验收。
  原生、WASM、浏览器真实互通及所触及库的普通契约回归按最终改动执行。

本票没有复用 MIOPUNCH-206 的间歇慢中继采样用例，也没有取消其断言或更改其状态。
本票进展采样直接保留接收字节与时间，不以单次幸运重跑结案。

## 重跑入口与证据

构建与 pin 遵守 [共享构建缓存规则](../agents/build-cache.md)，不另建 target/store。
脚本使用既有 Playwright、SSH 和标准库。参数为固定客户端、固定 relay 工具、
wasm-bindgen Web 包、输出目录：

```sh
rtk proxy node scripts/check_member_relay_performance.mjs CLIENT_PIN RELAY_PIN BROWSER_PKG OUTPUT
rtk proxy env MIO_PERF_ROUTE=iroh node scripts/check_member_relay_performance.mjs CLIENT_PIN RELAY_PIN BROWSER_PKG OUTPUT
rtk proxy env MIO_PERF_DELAY_MS=50 node scripts/check_member_relay_performance.mjs CLIENT_PIN RELAY_PIN BROWSER_PKG OUTPUT
```

`MIO_PERF_CASES` 选择已列出的方向，`MIO_PERF_FILE_BYTES` 指定固定负载；例如
`outer-c-b`、`mid1-browser-native`、`slow-reader,ping-authorization`。
`MIO_PERF_DIAGNOSTIC=solo` 仅用于上述短归因窗口，不是性能验收模式。
私网通过 `scripts/check_member_relay_private_network.py --help` 的两个宿主/隔离目录/
实际地址参数，`--outer-only` 只补外层方向；不用 SSH 隧道承载业务。

本轮固定产物位于 `.artifacts/runs/member-relay-performance-baseline/pinned/`：
`miopunch-client`、`miopunch-client-path-stats`、`browser-probe-native`、
`miopunch_browser_probe-ping-gate.wasm`、`miopunch_browser_probe-path-stats.wasm`、
`member_relay_performance-frozen`、`member_relay-carrier-rate`。WASM 包为
`/tmp/miocube-237-browser-pkg-gate`，显式 `--out-name miopunch_browser_probe`。
最后的高 RTT 完整批次及普通对照使用 `-path-stats` 客户端/WASM，Web 包为
`/tmp/miocube-237-browser-pkg-path-stats`；只增加现有统计输出，没有产品参数变化。
独立审查后的最终 Browser Ping 期限修复产物为
`miopunch_browser_probe-ping-deadline-final.wasm`，Web 包为
`/tmp/miocube-237-browser-pkg-ping-deadline-final`。
测试源码为 `tests/member_relay_performance.rs` 和
`tests/support/member_relay_rate_baseline.rs`，后者由现有 member_relay 集成测试加载。

原始证据保留在本次工作区的以下日志/JSONL，不将临时路径当作另一台机器上已存在的证据：

| 范围 | 证据 |
| --- | --- |
| 普通裸 iroh 三次低/高 RTT | `/tmp/miocube-237-native-first-reference.log` |
| MID1 低 RTT 与 native 外层 | `/tmp/miocube-237-low-rtt-matrix/measurements.jsonl` |
| 修正后 browser→native | `/tmp/miocube-237-browser-native-corrected/measurements.jsonl` |
| 普通 iroh 文件与 browser 外层 | `/tmp/miocube-237-iroh-references/measurements.jsonl` |
| 普通 browser 反向 | `/tmp/miocube-237-iroh-browser-reverse/measurements.jsonl` |
| 64 MiB 反向外层 | `/tmp/miocube-237-outer-directions-long/measurements.jsonl` |
| 实际私网普通/MID1 | `/tmp/miocube-237-private-network-warm/measurements.jsonl` |
| 实际私网四个外层方向 | `/tmp/miocube-237-private-outer/measurements.jsonl` |
| 慢读/停读/恢复、授权 | `/tmp/miocube-237-slow-reader/measurements.jsonl` |
| 文件与保护控制、真实 QUIC 小消息 | `/tmp/miocube-237-native-load-frozen.log` |
| 实际 MID1 出口帧/PPS | `/tmp/miocube-237-carrier-rate.log` |
| 不等价 JS 管线停止记录 | `/tmp/miocube-237-high-rtt-stop.json` |
| NoDelay 最小红例 | `/tmp/miocube-237-high-rtt-nodelay-check/measurements.jsonl` |
| 去交互短窗口 / Rust 延迟管线短窗口 | `/tmp/miocube-237-high-rtt-solo-diagnostic/measurements.jsonl`、`/tmp/miocube-237-high-rtt-rust-diagnostic/measurements.jsonl` |
| 完整 Browser→C 与 PathStats | `/tmp/miocube-237-high-rtt-path-stats/measurements.jsonl` |
| 完整高 RTT 外层与四类 MID1 方向 | `/tmp/miocube-237-high-rtt-final-batch/measurements.jsonl` |
| 普通 iroh Browser→Browser 高 RTT 文件 | `/tmp/miocube-237-high-rtt-iroh-reference/measurements.jsonl` |

## 本票检查结果与既有回归限制

原生和 WASM 现行构建均成功，原生最终统计构建为 526 Fresh / 3 rebuilt，WASM
为 295 Fresh / 1 rebuilt。脚本语法、门槛 JSON 及 `git diff --check` 通过。
新增实际文件同接收端会话/发送端身份断言，已用上述 27 个既有完整文件和最后一个
普通高 RTT 对照离线核对通过，没有为仅增加断言重跑性能矩阵。

正常回归检查保留以下实际失败，没有声称全库通过：

- Browser 包的宿主 `--lib` 测试编译有 99 个既有错误：共享测试源引用不存在于
  Browser crate 的 `admission_gate`、`resources` 等原生模块，及未启用的
  `p2panda_core::test_utils`。对应导入和 Cargo 配置相对基线没有本票改动。
  该失败不替代或否定适用的 WASM 构建、真实浏览器文件和授权运行结果。
- 原生完整库测试 123 通过、26 失败、10 忽略，编译 528 Fresh / 0 rebuilt。
  主要失败为原准入/路径场景期限、短时限检查，以及 IPv6 用例实际选中 IPv4。
  这些 fixture 继承资源默认值；当前工作区另有未纳入本票的 LAN/NAT-PMP 默认
  改动，性能 fixture 则显式关闭它们。不把这次并发回归失败归为已证明的单一原因。
- 既有成员中继回归 14 通过、1 失败、2 忽略；失败为
  `reaches_a_third_native_relay_after_member_relay_bootstrap` 在转向第三个
  原生 relay 的原观察期限内超时。原低层路由 fixture 没有本票行为改动。
- 既有 CLI Host 普通入口已通过创建、准入、双向 Ping 和首次重开，随后双方第二次
  重开后的 Ping 等待超时。默认 `command=None` 分支的行为未改；新增显式 command
  分支已经真实私网完整运行覆盖。

原始检查记录为 `/tmp/miocube-237-final-lib-tests/`、
`/tmp/miocube-237-final-native-lib-tests/`、
`/tmp/miocube-237-final-member-relay-regression.log` 和
`/tmp/miocube-237-final-cli-host/`。上述失败与通过的 opt-in 原生文件/控制、小消息、
实际 MID1 PPS、浏览器授权及完整性能文件结果分别报告；没有删断言、放宽期限或
以单次通过覆盖首次失败。

随后只对原失败集合做一次不并发的分类复核，使用原产物、操作、断言和期限，
没有产品或 fixture 修改：原生 26 个失败中 22 个通过、4 个仍失败。持续失败为
两个 `member_contacts` 文件锁期限用例（约 849/830 ms，仍违反原断言）、STUN
caller deadline，以及 `first_contact_relay_survives_a_blackholed_active_ip`。
最后一项子 fixture 在 `connection_coordinator_active_tests.rs:3072` 发现原本应保持
Active 的 blackholed IP 已变为 Inactive，并非准入前置再次超时。完整库的首次
失败保留，不能据串行部分通过宣称全部已解决或归为单一并发原因。

第三 relay 用例单独执行也仍超时；本票实施前的
`/tmp/miocube-shared-member-relay-legacy-baseline.log:290` 已有同一 :571 失败。
CLI 二次重开失败及 Browser 宿主测试配置限制也保留。串行分类证据为
`/tmp/miocube-237-serial-active-representative.log`、
`/tmp/miocube-237-serial-other-failures.log`、
`/tmp/miocube-237-serial-active-failures.log` 和
`/tmp/miocube-237-serial-third-relay.log`。本票没有修补这些未触及实现的继承问题。

独立 Spec 审查指出 Browser Ping 原五秒交换计时在开流后才开始。本票已修正为：
成员获取仍使用原 caller budget，开流、写 service tag 和 Ping/Pong 共用单个五秒
期限，并保留原获取错误分类、授权复核及普通服务取消语义。最终 WASM 构建为
295 Fresh / 1 rebuilt；最小真实 1 MiB Browser→Native 文件独立读取、实际文件
会话/身份、7 次 Ping、3 次终端回显均通过，非同网成员拒绝、当前成员成功及收到
撤权后的拒绝全部通过，采集/交互/cleanup 错误为 0。证据为
`/tmp/miocube-237-ping-deadline-final-regression/measurements.jsonl`，构建收据为
`/tmp/miocube-237-wasm-ping-deadline-final-build/receipt.json`。这是功能回归，不冒充
64 MiB 性能验收；之前完整性能样本及冻结门槛继续复用。
