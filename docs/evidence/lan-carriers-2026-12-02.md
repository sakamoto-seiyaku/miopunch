# MAIN ↔ r_proxy：底层 TCP、UDP 分层实测

测试对象是原生 Windows MAIN（`192.168.4.5`）与 Debian r_proxy（`192.168.4.14`）之间的 LAN IPv4。普通 TCP 端口转发只用于给已准入的完整 MioCube 通道施加载荷。「UDP 承载」指 QUIC 通过 IP/UDP 发送，不指产品的 UDP 端口转发。本调查使用 `00ab813b` 的 dev 配置；吞吐为接收端从首字节起 `[3,14)` 秒的应用有效速率，以十进制 Mb/s 计。

## 双向对照总表

同一格有两个数时，保留各场原值；诊断复测增加了低频进程或 socket 观测。横向比较方向，纵向看哪一层已经出现差异，**不要按行相减给模块分摊成本**。独立直测连接和已准入共享会话的握手、路径历史、流量组成不同。

| 接收窗口有效速率（Mb/s） | TCP：MAIN 发 | TCP：r_proxy 发 | UDP：MAIN 发 | UDP：r_proxy 发 |
| --- | ---: | ---: | ---: | ---: |
| 裸 socket 单流 | 948.78 | 931.76 | 799.99 | 799.86 / 799.36 |
| 只用产品 TCP 报文承载，绕开 QUIC | 418.30 / 500.92 | 910.64 | 不适用 | 不适用 |
| 可靠 QUIC 流，无成员业务通道 | 68.16 / 62.98 | 82.27 | 271.32 | 73.01 / 148.29 |
| 完整通道，锁路径且关闭信用时间线 | 42.48 | 36.76¹ | 116.13 | 53.12 / 77.93¹ |
| 完整通道，本轮无包过滤对照 | 78.90 | — | — | 16.08 |

¹ 反向的固定路径无信用时间线值复用[前轮](lan-member-goodput-2026-12-02.diagnosis.md)的实机记录；36.76 来自[同配置后续基线](../../.artifacts/runs/miocube-lan-credit-aecb1180bbde/summary.json)。无包过滤对照检查原流身份和实测路径计数，属于独立场次。

## 裸传输：两个方向都有高速路径

| 裸单流 | MAIN → r_proxy | r_proxy → MAIN |
| --- | ---: | ---: |
| TCP | 948.78 Mb/s | 931.76 Mb/s |
| UDP（发流目标 800 Mb/s） | 799.99 Mb/s | 799.86、799.36 Mb/s |

UDP 每报文 1370 B，设定发送 16 秒。正向全场无序号缺失；反向两场分别缺失 0.6522%、0.0557%，都没有重复序号。吞吐和丢包分别按稳态与全场计算。Linux 接收端使用 recvmmsg 批收，Windows 接收端用 Socket.ReceiveFrom；序号缺失无法区分网卡、链路、内核和应用收取不及时。这是两主机在指定负载下的表现，不是 UDP 极限。裸 UDP 期间 WSL 曾执行本地诊断构建，不能将两场丢包率的差异归因于网络。裸 TCP 四流分别为 935.05、945.59 Mb/s。[裸 TCP](../../.artifacts/runs/miocube-raw-tcp-febd3724d3aa/summary.json) · [本轮裸 UDP](../../.artifacts/runs/miocube-raw-udp-pair-1e7f0020ebe4/summary.json)

两端所选接口 MTU 都是 1500。MAIN 使用 Hyper-V 虚拟网卡，报告 2.5 Gbps、RSS 已启用（8 队列）；r_proxy 的 ens18 是多队列接口（4 收、4 发），未报告有效链路速率。虚拟接口的标称速率不等于这条端到端链路的实测速率。[Windows 接口](../../.artifacts/runs/lan-carriers-20261202-hosts/main.txt) · [Linux 接口](../../.artifacts/runs/lan-carriers-20261202-hosts/r_proxy.txt)

## 一次 UDP 尖峰可定位到去程

在先前 r_proxy → MAIN 的 UDP 时间线里，最慢一次写入停顿 182.37 ms。为分清方向，取这个 NEED/GRANT 循环前后各三个可完整配对的循环，用每台机器各自的单调时钟比较相邻同类帧的发送间隔和接收间隔，再对两种间隔做差。不估计两台机器的时钟偏移，也不把结果当作绝对单向延迟。

相对六个参照，**r_proxy 编码 NEED 至 MAIN 解析该报文**多用了 **176.38–176.85 ms**；回程变化 **−4.57 至 +0.04 ms**。该 NEED 只观察到一次编码，确实以同一包号和加密报文标签在对端解析。这个异常不在 MAIN 决定授信或 r_proxy 收到 GRANT 之后；仅凭这组旧数据，还不能区分发送提交、内核/链路或 MAIN 已收包但尚未解析。它与多数停顿的累计耗时落在 GRANT 解析之后并不矛盾。[逐项时间差](../../.artifacts/runs/lan-carriers-20261202-hosts/late-grant.json) · [复算脚本](../../.artifacts/runs/lan-carriers-20261202-hosts/late-grant.py)

## 完整通道的 UDP：两方向的回程负载不同

新一批双端锁 IPv4 的测量中，MAIN → r_proxy 的稳态吞吐为 **116.13 Mb/s**（无信用时间线）和 **128.20 Mb/s**（带时间线）；r_proxy → MAIN 的时间线场为 **40.98 Mb/s**。同批反向无时间线场锁路后未收到有效 PONG，没有开始负载，不能记成零吞吐；既有两次反向无 profiler 的固定路径值为 **53.12、77.93 Mb/s**。

- r_proxy 发送时，2040 次稳态停顿合计 8.11 s，授信解析后占 **38.9%**；前一场该比例为 **55.9%**。MAIN 发送时为 901 次、3.90 s，授信后仅占 **7.8%**。这些是所测业务流的写入等待，不是整条底层连接空闲的时间。
- 同一批两方向的授信增量中位数分别是 **8,472 B（r_proxy 发）**和 **81,849 B（MAIN 发）**。节点基础池有余量，并不代表单通道还有同样多的可授额度。
- 以路径样本首末计数差计，r_proxy 发送这一场的去程/回程数据报为 **47,844 / 31,250**；MAIN 发送的两场为 **158,829 / 5,656**、**167,897 / 6,185**。去程报文平均都在 1.4 kB 左右，回程报文平均约 47–50 B。不能把每个回程数据报都当成一个 ACK，但底层处理的双向包量确实不同。
- 反向的 r_proxy 所选路径在采样期间没有新增 QUIC 丢失判定；正向的 MAIN 发送路径分别新增 62、227 次丢失判定。PTO 读数是当前退避计数，收到 ACK 可清零，不以首尾之差统计事件。三场 r_proxy 测试进程 UDP socket 的 drop 增量、Linux 主机 UDP 接收缓冲错误和 Windows 主机 UDP Receive Errors 增量均为零。这些计数不能排除链路、调度或本机其他层的延迟。

同一反向场里，第 1–5 秒的发送端采样窗口都是 **5,808 B**，相邻样本的 QUIC 发送字节折算 **19.5–23.1 Mb/s**；第 11–13 秒升至 **83.8–85.4 Mb/s**；第 15–16 秒两次采样的窗口都超过 **21 MB**，发送却只有 **13.2 Mb/s**。这是发送路径计数，不是应用接收吞吐，也不是窗口全程不变的证明。只用一个 cwnd 值或全场均值解释慢例，都会遗漏不同阶段。

[双向 UDP 报告及样本口径](../../.artifacts/runs/miocube-udp-timeline-2655c460d7b7/REPORT.md) · [每方向路径、socket 与 CPU 采样](../../.artifacts/runs/miocube-udp-timeline-2655c460d7b7/udp-path-comparison.json)

## 绕过业务通道后，可靠 QUIC 流仍有明显差距

这个对照直接在 iroh Endpoint 上开一条双向 QUIC 流；一端连续写 64 KiB 块，另一端校验内容和总字节数。两端只配置被测的一种 LAN IPv4 承载，不启用 relay。沿用 BBRv3、ChaCha20 优先及 2,500,000 B 的 QUIC 流接收窗口；TCP 使用真正的 MioCube TcpTransport。没有成员业务信用、业务配对、进度消息或恢复缓冲。它是传输配置相近的独立连接，不是在同一条已准入会话上关掉一个开关。

| 可靠 QUIC 单流 | MAIN → r_proxy | r_proxy → MAIN |
| --- | ---: | ---: |
| UDP 承载 | 271.32 Mb/s | 73.01 Mb/s |
| TCP 承载 | 68.16 Mb/s | 82.27 Mb/s |

反向 UDP 的 11 个稳态秒在 **31.81–156.66 Mb/s** 间，正向 UDP 为 **257.55–279.36 Mb/s**。反向 UDP 和反向 TCP 各有 9/22、13/22 个发送侧采样点达到拥塞窗口的 90%；反向 TCP 该采样段没有新增 QUIC 丢失判定。正向 UDP 的拥塞窗口中位约 216 MB，最高采样占用仅 7%，RTT 中位约 24.8 ms。窗口占用是采样瞬间的状态，不是限速时间占比。

这四场都没有 BusinessChannel。因此，底层可靠 QUIC 流已出现方向差异和波动。完整业务吞吐与这些独立连接之间，不应作逐层减法，更不能将二者的全部差距归给成员授信。[四场汇总、写入等待和路径样本](../../.artifacts/runs/miocube-quic-layer-summary-2026-12-02/summary.json)

在同一 QUIC 二进制上对波动最大的两格补采：反向 UDP 为 **148.29 Mb/s**（原场 73.01），r_proxy 发送进程 CPU 中位 **1.43 核**、MAIN 接收 **0.87 核**。正向 TCP 为 **62.98 Mb/s**（原场 68.16），MAIN 发送 **0.60 核**、r_proxy 接收 **2.44 核**，Linux socket Recv-Q 中位 **20,355 B**。这支持「两侧包处理负担不同」，但没有证明某条线程持续满核或某一个函数主导。两格有额外采样，不作为性能变化 A/B。[CPU、线程和 socket 对照](../../.artifacts/runs/miocube-quic-layer-cpu-88faab91e78e/report.md)

## 直接使用真实 TCP 承载，不运行 QUIC

测试调用产品 `TcpTransport` 的收发接口，收端持续读取，以 1370 B 记录核对顺序、内容和总字节数。临时构造器只用于把记录交给真实接口；没有另写一套 framing。两端保留长度头、有界队列、异步 socket writer、逐帧读取和 `TCP_NODELAY`。反向每秒一个保活记录满足承载的空闲读取要求，不计入单向数据吞吐。

- **r_proxy → MAIN：910.64 Mb/s**，与裸 TCP 的 931.76 Mb/s 接近。这个方向的每帧排队、长度头和系统调用在没有 QUIC 的场景里并未把带宽限在几十 Mb/s。
- **MAIN → r_proxy：418.30 Mb/s**，单秒速率约 192–527 Mb/s。这个方向的承载也能超过可靠 QUIC 流，但比裸 TCP 慢，且有明显波动。同一产物正向复测 **500.92 Mb/s**，Linux 接收端 socket 的 11 个内部样本 Recv-Q 中位 **53,506 B**、最大 **668,164 B**；两端进程平均约 1.45 核（MAIN）和 1.58 核（r_proxy）。这证明即便没有 QUIC，Linux 也会出现数据已到 socket、应用尚未取完的区间；现有数据不能把队列增长归给某一线程。[正向 CPU/socket 复测](../../.artifacts/runs/miocube-carrier-layer-cpu-cec26d942e44/README.md)

每条 UDP 式数据报在 TCP 承载上会经历组帧、队列及一次 write_all，接收 adapter 每次返回一个包。反向两场完整通道记录中，r_proxy 入队到 writer 开始的 p95 为 **2.85、2.31 ms**，write_all 的 p95 为 **0.051、0.047 ms**。不同包在队列内的等待可以重叠，不能求和当成整个流的墙钟耗时。[承载直测](../../.artifacts/runs/miocube-carrier-layer-8320ca177790/summary.json) · [反向全包排队统计](../../.artifacts/runs/lan-carriers-20261202-hosts/carrier-event-summary.json)

## 完整通道的正向 TCP：窗口均值包含一段启动停滞

双端锁 IPv4 TCP 的两场 MAIN → r_proxy 分别为 **42.48 Mb/s（plain）**、**40.44 Mb/s（credit）**。两场原连接及双端字节数核对通过。plain 首秒收到 18,485 B，此后 **7 个整秒为零**；第 9–15 秒的接收速率约 **85–97 Mb/s**。因此 42.48 是原统计窗口的有效结果，但不是场内持续平台。

credit 场中，r_proxy 已给出到偏移 280,656 的额度；最高偏移计量达到 256 KiB，连续接管位置却在 18,512 停了 **7.745 秒**。这段没有对应的 SendStream 阻塞记录，不能计成业务写入等待，也不能凭最高偏移说所有字节都已经连续到达。另有一条 NEED 首次在非锁定路径编码，未见进入 TCP 发送队列，约 745 ms 后在锁定路径重编码才到达。测试的[路径限制](../../vendor/iroh/src/endpoint/restricted.rs#L1216)是包过滤故障注入：收发成功的业务都走 LAN，不等于其他路径从未被调度。不能把这段空窗直接解释成 LAN TCP 固有开销。

对可配对的 264 次普通写停顿，GRANT 到达后占 **25.4%**；前面反向 TCP 的三场是 **60%–70%**。Linux 测试 socket 记录到 52 B 重传，发生在 Linux 向 MAIN 发送的一侧，不是 Windows 大流量发送侧的重传量。[正向 TCP 分段及原始证据](../../.artifacts/runs/miocube-tcp-carrier-audit-93dc7c4ef274/REPORT.md) · [反向 TCP 分段](lan-member-goodput-2026-12-02.tcp-credit.md)

去掉故障注入而保留同样的准入流程、IPv4 提示和预热，在新身份的一次对照里，正向 TCP 为 **78.90 Mb/s**，反向 UDP 为 **16.08 Mb/s**。两场首秒分别收到 **9.93 MB、9.31 MB**，后续负载秒均非零，未重现长启动空窗。两端的历史 initial_data_path 标签仍是 Relay，但从预热到首个流样本、再到末样本，relay 的 STREAM 计数都没有增长；增量在预期 LAN 路径。由此既不能用 Relay 标签证明业务走过中继，也不能把有过滤场中的启动停滞当作无过滤性能。无过滤 UDP 虽没有启动空窗，后半段仍慢，说明两种现象要分开。[无故障注入对照与逐路径计数](../../.artifacts/runs/miocube-unmasked-control-c8a05786960f/unmasked-control.json)

## 新 UDP 长尾：时间落在 adapter 返回与对端收包返回之间

反向增加 socket 元数据观测后，1,101 个已在两端匹配的信用帧都有接收侧 socket 时间点。新一场的 NEED 包 24688 相对附近六个不同偏移的参照，在 **r_proxy 发送 adapter 返回成功 → MAIN 的 socket 读取返回此报文**之间多用 **143.98–144.51 ms**。该包从编码到本端 adapter 返回只用 0.592 ms；从 MAIN 的 socket 读取返回到 QUIC 解析只用 0.347 ms。相同偏移在 94.56 ms 后用新包号再次编码，MAIN 解析两份请求却只相隔 1.51 ms。

这把新事件定位到了两侧用户态观测点之间，仍包含内核收发、链路、虚拟网卡及收包任务获得执行的等待。普通 UDP adapter 报成功不保证当时已上网线。探测包可转移信用帧元数据，原包缺少信用帧 ACK/loss 记录不能用来证明它从未被确认或判失。这个新的 144 ms 异常不能替旧的 182 ms 停顿补出当时不存在的 socket 时间戳。

本场按 r_proxy 路径样本计，12,483 个回程报文里观测到 6,850 个 PATH_ACK 帧、600 个成员信用帧、6,292 个 STREAM 帧；同一报文可含多帧。回程工作不能按“一报文等于一个纯 ACK”估算。[逐包身份和观测点](../../.artifacts/runs/miocube-lan-udp-socket-f78f50529749/02-udp-credit/udp-new-long-tail.json) · [反馈帧计数](../../.artifacts/runs/miocube-lan-udp-socket-f78f50529749/02-udp-credit/udp-feedback.json)

## 留给统一设计评估的问题

1. 裸 LAN、产品 TCP 承载、可靠 QUIC 流之间的差距已经分别出现。需要区分端点读包/组帧、QUIC 发送节奏和窗口限制；接收队列峰值或单个 cwnd 样本都不能直接指定修复位置。
2. 普通业务写停顿中，收到 GRANT 之后的等待确实存在，但占比随方向和场次变化；另外还有完全不出现在写阻塞区间内的长空窗。后续评价必须同时保留逐秒有效字节和逐流时间线。
3. 新 UDP 去程异常已缩到两侧 socket 观测点之间。缺少同一报文在发送内核、线路和接收内核的时间戳，不能再细分到其中哪一段。无包过滤对照也不是原连接的重放，尚不能把启动空窗归给唯一原因。
