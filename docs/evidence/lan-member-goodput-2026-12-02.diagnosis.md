# 反向 IPv4 TCP：主要时间耗在等待成员信用

在原实机对上复测：r_proxy Debian `192.168.4.14` → MAIN 原生 Windows `192.168.4.5`。以 `00ab813b` 为基线，两端使用同一个临时 dev 诊断候选，仅增加路径限制和观测点；BBRv3、256 KiB 业务窗口、普通 TCP 转发和 16 秒单流保持原值。每场从停机后的已准入测试状态副本开新会话。接收端用首字节后的 `[3,14)` 秒计算稳态 goodput；正反使用不同路径的默认选路结果不作为本轮对照。

## 双端锁路径，TCP 和 UDP 用同一方向比较

两条测试配置都不使用 mDNS 发现或 NAT-PMP；开流提供精确的 IPv4 地址。锁路操作先核对两端已验证的原成员路径，然后各自仅允许预期的远端 LAN IPv4 元组。锁路后仍在原连接上双向 PONG；转发期间核对同一原连接和业务流 ID、唯一承载地址、两端字节数。没有把维护流的汇总计数当作业务 witness。

| 首组 | 通道 | 稳态吞吐 | 接收端确认 |
| --- | --- | ---: | ---: |
| 无 profiler | TCP | 39.76 Mb/s | 90,439,680 B |
| 无 profiler | UDP | 53.12 Mb/s | 121,307,136 B |
| 调用栈及等待采样 | TCP | 29.58 Mb/s | 71,237,632 B |

[首组摘要和实机记录](../../.artifacts/runs/miocube-lan-transport-strict-e28a8298ecbc/summary.json) · [诊断接线](../../.artifacts/runs/miocube-lan-transport-strict-e28a8298ecbc/diagnostic-source.patch) · [构建凭据](../../.artifacts/runs/miocube-lan-transport-strict-e28a8298ecbc/build.json)

采样场低于无 profiler 场，不能把它的吞吐直接当产品基线。首组后半场因 r_proxy 的本轮 RAM 目录消失而没有开始；远端没有重启。首组已完成的三场均通过路径和字节断言。 分短批补采仍使用相同编译产物、配置和负载：TCP **36.80 Mb/s**（85,393,408 B），UDP **77.93 Mb/s**（169,082,880 B）；两场都在原连接上通过双端锁路及字节核对。TCP 两次相差约 7.4%（以首场为分母），UDP 相差约 46.7%，标记为吞吐不稳定，不把两次取平均后当固定性能。两次补采重新准入了临时身份；各批内部的配置场使用同一份已准入副本。[补采 TCP](../../.artifacts/runs/miocube-lan-transport-strict-b5a1622e7ea6/summary.json) · [补采 UDP](../../.artifacts/runs/miocube-lan-transport-strict-b647db63f85c/summary.json)

保持一个专用 SSH 会话期间完成两场独立短见证：TCP 数据流的 15,900 个 STREAM 发送帧和 UDP 的 29,504 个发送帧，各自只走被锁定的一个路径。匹配的是发送端原连接与目标业务 data stream；偏移连续覆盖接收端确认的 22,478,848 B 和 41,680,896 B。短见证不计入上表吞吐。[逐流见证和补采](../../.artifacts/runs/miocube-lan-transport-strict-b5a1622e7ea6/summary.json) · [本轮部署包及传输凭据](../../.artifacts/runs/miocube-lan-transport-strict-b5a1622e7ea6/deployment-pins.json)

## 匹配实际流后，普通 QUIC 窗口没有耗尽

发送端这条转发数据流的 `SendStream` 完成 **388 次阻塞→恢复**，累计 **8.84 秒**，中位 **18.43 ms**、p95 **50.81 ms**、最长 **152.99 ms**。每次首次阻塞时普通 QUIC stream credit 仍至少有 **1,940,529 B**、发送窗口至少剩 **9,746,328 B**，连接 credit 也未耗尽。稳态选中路径中位约 **3.67 ms**，cwnd 约 **29.5 MB**、在途 **15.7 kB**，没有新增 QUIC loss。间隔采样的 PTO 退避计数不能排除两次采样之间触发过探测。发送端外层 TCP 的 10 个稳态队列样本中，9 次 Send-Q 为 0，另外一次为 10,178 B。

这些条件与实际的[成员数据流写入分支](../../vendor/noq-proto/src/connection/streams/mod.rs#L461)相符：该流已受[成员额外信用](../../src/channel_stream.rs#L328)限制，耗尽这层信用时要等 GRANT 唤醒，普通 QUIC credit 和 ACK 都不能解锁该次写入。后续的[授信与唤醒时间线](lan-member-goodput-2026-12-02.tcp-credit.md)拆开了这段等待：最耗时的是 r_proxy 已收到额度并发出唤醒后，业务任务尚未走到 QUIC 写入重试。

本场同一发送流实际接受 71,237,632 B，准备给 QUIC 的拷贝量 79,617,551 B（**1.12 B/B**）。同步拷贝累计 **1.56 秒**，完整写入调用累计 **12.32 秒**；8.84 秒是其中已分类的阻塞时间，不能再加到完整写入时间上。拷贝确实有成本，但目前不是已定位的最大等待。[逐流计数与等待](../../.artifacts/runs/miocube-lan-transport-strict-e28a8298ecbc/04-tcp-stack/flow-mechanism.json)

## 火焰图用于看 CPU，等待的结论来自流日志

r_proxy 的 perf 内核授权仍未开放给当前登录账户。本轮以同用户 `ptrace` 和 DWARF 采了 158 个指令落点，其中 **77 个展开到多层栈**。图宽是展开样本数，不是墙钟，也没有足够样本下“某函数占了多少 CPU”的结论。两端同窗线程 CPU 约为 r_proxy **1.74 核**、MAIN **0.77 核**。[调用栈火焰图](../../.artifacts/runs/miocube-lan-transport-strict-e28a8298ecbc/04-tcp-stack/cpu-stacks.svg) · [折叠栈](../../.artifacts/runs/miocube-lan-transport-strict-e28a8298ecbc/04-tcp-stack/cpu-stacks.folded)
