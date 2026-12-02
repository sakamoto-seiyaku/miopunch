# 反向 LAN TCP：多数写入等待发生在收到授信之后

三次实机采集都显示：**约 60%–70% 的停顿发生在 r_proxy 已收到足够授信之后。** 拆得最细的一场里，最大的耗时在写任务已经被唤醒、却还没走到下一次写调用。本文的「写入恢复」指业务数据重新写入 QUIC 发送流。

## 同一路径重复两次，瓶颈落在发送侧

基线为 `00ab813b` 的 dev 构建。r_proxy Debian `192.168.4.14` → MAIN 原生 Windows `192.168.4.5`，双端将已验证的原成员连接锁在同一对 LAN IPv4 地址上。沿用 BBRv3、单条 256 KiB 业务通道、每节点每方向 2 MiB 基础池和 16 秒单流负载。每场核对相同的业务数据流及双端字节数。诊断事件在内存缓存，负载结束后才写盘；没有启用 CPU profiler。

| 场次 | 接收稳态吞吐 | 写入停顿 | 停顿总时间 | GRANT 解析后占用 |
| --- | ---: | ---: | ---: | ---: |
| TCP，关闭时间线 | 36.76 Mb/s | — | — | — |
| TCP 时间线 1 | 32.72 Mb/s | 253 | 4.93 s | 3.34 s（67.7%） |
| TCP 时间线 2 | 35.73 Mb/s | 271 | 4.92 s | 3.43 s（69.7%） |
| UDP 同方向对照 | 87.87 Mb/s | 458 | 4.00 s | 2.23 s（55.9%） |

吞吐取接收首字节后的 `[3,14)` 秒；停顿表取发送端首条数据流 GRANT 后 `[3,14)` 秒内开始的完整停顿。两次 TCP 单次停顿的中位数为 **15.40 / 14.90 ms**，p95 为 **39.84 / 35.35 ms**。其中 GRANT 解析至写入恢复的中位数为 **9.02 / 8.99 ms**，p95 为 **32.43 / 29.06 ms**。全部 524 次停顿都收到了覆盖当前停写偏移的 GRANT，且停写时普通 QUIC stream credit 仍至少剩 1.94 MB、发送窗口至少剩 9.74 MB。同方向 UDP 上，GRANT 解析后的中位数为 **4.37 ms**、p95 为 **11.18 ms**。这段等待并非 TCP 独有，但 TCP 上长得多。

[吞吐和字节核对](../../.artifacts/runs/miocube-lan-credit-aecb1180bbde/summary.json) · [逐段统计](../../.artifacts/runs/miocube-lan-credit-aecb1180bbde/credit-comparison.json)

## MAIN 第一次处理 NEED 时就给额度

两次 TCP 分别有 197 / 208 条停顿能按数据流、epoch、NEED 偏移和实际 GRANT 对齐；另外 56 / 63 条收到的是收端主动续发的额度，不把它们当成 NEED 请求往返。在可配对的 405 条里，MAIN 第一次处理时都已能给新额度，没有等到下一次缓冲腾空；没有竞争等待者。

| 可配对的 NEED ↔ GRANT 环节 | TCP 1 p50 / p95 | TCP 2 p50 / p95 |
| --- | ---: | ---: |
| r_proxy：发出 NEED → 解析到 GRANT | 5.79 / 10.21 ms | 5.19 / 8.46 ms |
| MAIN：解析 NEED → 编码发出 GRANT | 0.66 / 1.10 ms | 0.64 / 1.14 ms |
| 扣除两端本地队列、读取后的解包等开销后，TCP socket 与链路双向余量 | 0.86 / 2.73 ms | 0.71 / 2.39 ms |

同方向 UDP 的 MAIN 授信 p50 / p95 为 **1.37 / 2.79 ms**，反而比 TCP 的 MAIN 授信慢。

配对使用实际包号和加密报文的标签，仅保留元数据，不采业务明文或密钥。每段先在同一机器用单调时钟求时差，再相减；不比较两台机器的绝对时间。TCP 余量包含 socket 写入、内核、线路及收取整帧的调度，不能当作网线上 RTT。TCP 应用层队列及解包有开销，但不足以解释解析 GRANT 后的那段等待。

[第一场逐次停顿](../../.artifacts/runs/miocube-lan-credit-aecb1180bbde/03-tcp-credit/credit-stops.jsonl) · [第二场逐次停顿](../../.artifacts/runs/miocube-lan-credit-aecb1180bbde/04-tcp-credit/credit-stops.jsonl) · [临时观测点](../../.artifacts/runs/miocube-lan-credit-aecb1180bbde/credit-timeline.patch)

## 发送端已经发出唤醒，主要时间仍花在走到下一次写调用前

在同一对 LAN 地址再跑一场，MAIN 复用上一轮诊断产物，r_proxy 只加唤醒和重试观测点。稳态 **44.28 Mb/s**，双端字节数一致（99,352,576 B）。这次的 314 次稳态停顿合计 **4.47 s**；其中 **2.68 s（60.0%）** 在 GRANT 解析之后。三场 TCP 都把最多的停顿时间定位在发送端已经有额度之后。

| r_proxy 解析 GRANT 后 | 314 次合计 | p50 / p95 |
| --- | ---: | ---: |
| 解析 GRANT → NoQ 调用写任务的 waker | 0.635 s | 2.13 / 3.16 ms |
| 发出唤醒 → 写任务重试入口（取连接锁之前） | **1.975 s** | **2.80 / 18.15 ms** |
| 取连接锁的剩余等待及真正完成写入 | 0.075 s | 0.028 / 2.18 ms |

表中处理了 18 次重试先于显式唤醒进入、随后等锁的重叠。第一行里，NoQ 在转发应用事件前先跑发送批次，单是这段发送批次占 **0.553 s**。第二行里，**0.828 s** 落在写入重试所在的业务任务 poll 开始之前，**1.146 s** 落在该 poll 已开始、尚未走到写入口的区间；整段不能都归给 Tokio 的就绪队列。连接锁和实际写入本身只占最后一小段。

这与代码的工作顺序一致：[NoQ 驱动](../../vendor/noq/src/connection.rs#L304)处理报文、发送批次，再派发可写事件；MioCube 的[同一个业务任务](../../src/business_channel.rs#L1440)轮流 poll 上传、下载、进度上报和进度接收。下一轮优先跟踪这个任务的各分支 poll 时间和运行线程的调度，区分同一 poll 内其他工作与线程被抢占。现有证据只将最长尾部定位到写入口之前，尚未把它归到某一个分支，也不支持先调大接收窗口。

[唤醒分段统计](../../.artifacts/runs/miocube-lan-credit-wake-c0b73dc3a1b6/credit-comparison.json) · [逐次停顿](../../.artifacts/runs/miocube-lan-credit-wake-c0b73dc3a1b6/02-tcp-credit/credit-stops.jsonl) · [唤醒观测点](../../.artifacts/runs/miocube-lan-credit-wake-c0b73dc3a1b6/sender-wake.patch)
