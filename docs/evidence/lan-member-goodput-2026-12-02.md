# MAIN ↔ r_proxy：区分 MioCube 的 TCP 与 UDP 吞吐瓶颈

[冻结清单](lan-member-goodput-2026-12-02.freeze.json) 固定了本页的七次实机运行、原始日志、失败断言、采样、构建凭据和两端部署包。后续复测写入新目录，不覆盖基线。下一批见[固定承载与反向 TCP 测试计划](lan-member-goodput-2026-12-02.test-plan.md)。

MAIN（原生 Windows）为 `192.168.4.5`，r_proxy（Debian Linux）为 `192.168.4.14`。双端 IPv4 路由都在 `192.168.4.0/24` 上直达。MioCube 使用主线 `00ab813b` 的联网逻辑、既定 dev profile 和默认选路。测试入口是普通 TCP 端口转发，源、目的均用内存，不含文件 I/O 或桌面串流编解码。

| 方向 | 裸 TCP 单流 | 裸 TCP 四流 | MioCube 单流 | MioCube 四流 |
| --- | ---: | ---: | ---: | ---: |
| MAIN → r_proxy | 948.8 Mb/s | 935.0 Mb/s | 160.9 Mb/s（UDP） | 121.2 Mb/s（UDP + TCP） |
| r_proxy → MAIN | 931.8 Mb/s | 945.6 Mb/s | 19.6 Mb/s（TCP） | 22.2 Mb/s（TCP） |

每场发流 16 秒，从接收端收到首字节起取第 3 至第 14 秒的 11 秒窗口。收发字节数全部吻合。MioCube 场次未观察到公网或中继承载负载。裸 TCP 测试由 MAIN 直接连接 r_proxy；两种数据方向分别用新连接。原始数据：[MioCube](../../.artifacts/runs/miocube-goodput-main-rproxy-426f00f7be5e/summary.json)、[裸 TCP](../../.artifacts/runs/miocube-raw-tcp-febd3724d3aa/summary.json)。

两个问题分开追踪：

1. **MioCube TCP：** r_proxy → MAIN 的单流是 19.6 Mb/s，裸 TCP 是 931.8 Mb/s，差约 48 倍。需要区分 TCP 承载本身和它上面的 QUIC／可靠业务通道。
2. **MioCube UDP：** MAIN → r_proxy 的单流是 160.9 Mb/s，同方向裸 TCP 是 948.8 Mb/s，差约 5.9 倍。裸 TCP 是同一局域网容量的参照；它不等于裸 UDP 基准。需要确认 UDP 的 CPU、包处理、拥塞与业务窗口各占多少。

默认选路的四场保留为复测基线。下面分开比较固定 IPv4 TCP 承载、以 LAN UDP 为主的承载，以及裸 UDP。

两端 mDNS 均为 Active。当前首拨的 [mDNS 发现入口](../specs/network/dial.md)只提交 UDP 地址候选，IPv4 和 IPv6 都可能出现；TCP 候选另行交换并验证。默认场次记录了 UDP 和 TCP 实际承载，但没有记录首个 UDP 地址的发现来源。

## TCP：五倍业务窗口没有恢复反向吞吐

两端临时关闭 UDP 直连，TCP 绑定实际 LAN IPv4。普通业务的每通道窗口从 256 KiB 改为 1.25 MiB，节点每方向基础池保持 2 MiB。仍用相同 16 秒单流和 11 秒接收统计窗口。

| IPv4 TCP 方向 | 256 KiB | 1.25 MiB |
| --- | ---: | ---: |
| MAIN → r_proxy | 96.4 Mb/s | 118.2 Mb/s |
| r_proxy → MAIN | 17.6 Mb/s | 18.3 Mb/s |

上述每场接收端采到的业务 STREAM 增量都在指定 LAN TCP 路径上，双端字节数一致。[窗口对照](../../.artifacts/runs/miocube-lan-transport-faae189b8340/summary.json)

反向默认窗口的稳态样本内，发送端 QUIC 在途量中位约 32 KB，拥塞窗约 7.83 MB，未见新增 loss 或 STREAM_DATA_BLOCKED。r_proxy 上外层 TCP 的 RTT 约 1 ms，采样多次看到 `app_limited`，一次的发送队列为 10,178 B，并无长期满队列证据。扩大窗口后的反向试验也无新增 loss，但这次 QUIC 在途约 23 KB、拥塞窗约 25 KB。两场的拥塞窗占用状态不同；这些快照不足以断定同一个限速原因，也不能以零丢包排除 pacing。单独开一场反向并采样时为 40.6 Mb/s；网络和版本相同，但打开流的历史不同，不能把这个增益归给采样或某一配置变更。[反向单场](../../.artifacts/runs/miocube-lan-transport-f3aa9e447cd5/summary.json)

保持反向首个业务单流、LAN IPv4 TCP、256 KiB 业务窗口和同样的采样方式，两组临时节点仅切换内层 QUIC 的控制器：BBRv3 为 **41.4 Mb/s**，CUBIC 为 **48.8 Mb/s**（约 +18%）。两组均无新增 QUIC loss，拥塞窗远大于在途数据；这一个 A/B 没有消除与裸 TCP 931.8 Mb/s 的差距，不据此换默认控制器。[控制器对照](../../.artifacts/runs/miocube-lan-transport-a587ec9f577f/summary.json)

## UDP：补齐裸 UDP 基准

MAIN 原生 Windows 向 r_proxy 的 LAN IPv4 以 800 Mb/s 为上限发 1370 B UDP 数据报 16 秒。接收端按序号独立计数：实收 **789.1 Mb/s**、全场丢包 **0.73%**。这是达到的负载，不是 UDP 极限。[裸 UDP 记录](../../.artifacts/runs/miocube-raw-udp-59619d0c497c/result.json)

MioCube 暂停 TCP 直连后，MAIN → r_proxy 默认窗口的 IPv4 LAN UDP 场次为 **155.5 Mb/s**，与原默认选路场次的 160.9 Mb/s 接近。放大窗口时实际选到 IPv6 链路本地 UDP，为 **177.1 Mb/s**；另外一场默认窗口 IPv6 链路本地 UDP 为 **142.9 Mb/s**。三场收发字节数吻合，分别有 8、8、25 个非 LAN STREAM 帧；LAN UDP 占采样增量的 99.98% 以上。原采集器的纯路径断言因此未通过，保留这三场为诊断值，不能把跨地址族差异当窗口放大的因果收益。[IPv4 默认窗口](../../.artifacts/runs/miocube-lan-transport-faae189b8340/udp-256k/main-to-r_proxy-p1/reconciled-diagnostic.json) · [IPv6 大窗口](../../.artifacts/runs/miocube-lan-transport-faae189b8340/udp-1280k/main-to-r_proxy-p1/reconciled-diagnostic.json) · [IPv6 默认窗口](../../.artifacts/runs/miocube-lan-transport-f3aa9e447cd5/udp-256k/main-to-r_proxy-p1/reconciled-diagnostic.json)

## CPU：运行中命中逐字节拷贝，尚未确定主因

r_proxy 系统盘普通用户可用空间为 0、安装需要 sudo。已校验 Debian 软件包并在 RAM 目录解包 `perf 5.10.223` 及依赖，实际执行 `perf version` 成功；内核以 `perf_event_paranoid=3` 拒绝此账户执行 `task-clock:u`，没有系统安装或 perf 火焰图。

替代采样只看本轮拥有的 r_proxy 测试进程：反向 TCP 得到 389 个落点，正向 UDP 337 个。默认窗口下没有观测到单个线程满核；r_proxy 的 TCP 反向约 1.7–1.9 核，UDP 正向约 1.6 核。TCP 样本命中 [BusinessChannel 的发送缓冲](../../src/business_channel.rs#L1502) 的 `VecDeque<u8>` 逐字节迭代与复制；UDP 样本落在系统调用、QUIC 包处理、ChaCha20-Poly1305 解密及内存操作，未显示单一主导函数。这些是运行中指令落点，不是调用栈占比。[TCP 采样](../../.artifacts/runs/miocube-lan-transport-f3aa9e447cd5/tcp-256k/r_proxy-to-main-p1/r_proxy-leaves-profile.jsonl) · [UDP 采样](../../.artifacts/runs/miocube-lan-transport-f3aa9e447cd5/udp-256k/main-to-r_proxy-p1/r_proxy-leaves-profile.jsonl)

将同一段跨回绕的 64 KiB 队列区间复制到预分配缓冲的独立小测中，现有逐字节写法在未优化时约 80 MiB/s，开启优化后约 2,753 MiB/s；按环形队列的两段切片批量复制，未优化也超过 50 GiB/s，逐字节核对相同。小测数据常驻缓存，只证明该复制写法在 dev 构建的开销差别；没有证明它单独导致反向 TCP 慢几十倍。[复制小测与原始输出](../../.artifacts/runs/miocube-lan-transport-f3aa9e447cd5/copy-cost.txt)

[最新诊断](lan-member-goodput-2026-12-02.diagnosis.md)记录了双端硬锁的复测结果和反向 TCP 的成员信用等待。后续[底层 TCP、UDP 分层实测](lan-carriers-2026-12-02.md)补齐同一主机对的裸传输、真实 TCP 承载、可靠 QUIC 流及路径限制对照。PTO 退避计数会在收到 ACK 后清零，间隔采样不能证明没有发生 PTO。
