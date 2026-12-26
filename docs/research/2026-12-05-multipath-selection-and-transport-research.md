# 多路径选路、抗满载乒乓与公网 UDP/TCP 自适应调研笔记

日期：2026-12-05  
背景：在 `MAIN ↔ LAPTOP` 真实 Windows 环境下，大文件传输与链路测速触发了 `path 3 ↔ 9 ↔ 4` 每 0.2~2 秒高频互切并伴随 `lostPackets: 755` 与吞吐塌陷。本文依据一手仓库源码、Issue/PR 与 IETF 规范，梳理成熟 P2P/Mesh 项目与多路径协议的解决方案，并与 MioCube 现有实现对照。

---

## 一、核心痛点与行业一手案例对照

### 1. 满载 RTT 乒乓（Loaded-RTT Flapping）：与 EasyTier `#2675` 同源
- **反例（EasyTier）**：[`EasyTier/EasyTier#2675`](https://github.com/EasyTier/EasyTier/issues/2675)（关联 `#2677`、`#2768`，源码 `easytier/src/peers/peer.rs` `Peer::select_conn`）。每 5 秒重选最小 `latency_us` 连接；高码率流量令直连 UDP 队列膨胀后，空闲 TCP 路径探测延迟低于满载 UDP，触发每 5 秒互切与 200ms–2000ms 延迟毛刺。
- **协议根因**：
  - `draft-ietf-ccwg-bbr`（§2、§4、§5）：实时 `sRTT = min_rtt + queuing_delay`。满载路径的 `sRTT` 必然高于空闲备路的空载探测 RTT，二者不可直接比较；基线延迟只能比 **`min_rtt` vs `min_rtt`**。
  - RFC 9000 §9.4 / RFC 9002：若以单路径迁移方式切主路，会重置拥塞控制与 RTT 估计器；即便多路径保留独立 CC，按瞬时 `sRTT` 反复切路也会打断 BBR/慢启动爬坡与队列稳态。
- **生产避坑方案**：
  - **Tailscale**（`tailscale/tailscale`, `wgengine/magicsock/endpoint.go`：`bestAddr`、`trustBestAddrUntil`、`noteRecvActivity`）：稳态下只保活当前 `bestAddr`，不持续全量探测所有备选地址参与竞选，根除“空闲备路抢占满载主路”。
  - **ZeroTier**（`zerotier/ZeroTierOne`, `node/Bond.cpp`；[Multipath Docs](https://docs.zerotier.com/multipath/)）：`active-backup` 完全不按 RTT 差值切路；`balance-aware` 按流绑定，仅突破复合劣化阈值（`lat_max` / `pdv_max` / 丢包率）时才迁移受影响流。
  - **Multipath QUIC（RFC 10069，原 `draft-ietf-quic-multipath`）& `picoquic` / `cloudflare/quiche`**：严格分离控制面路径状态（`PATH_STATUS_AVAILABLE` / `PATH_STATUS_BACKUP` / `PATH_ABANDON`）与数据面调度；`quiche/src/path.rs` 每路径独立暴露 `min_rtt` 与 `delivery_rate`。

### 2. 为何“全局固定冷却期”行不通：Tailscale `#22337` 教训与正确解法
- **反例（Tailscale）**：[`tailscale/tailscale#22337`](https://github.com/tailscale/tailscale/issues/22337)、[`#19407`](https://github.com/tailscale/tailscale/issues/19407)（`wgengine/magicsock/endpoint.go`）。`trustUDPAddrDuration ≈ 6.5s` 的固定信任窗口导致对端 Wi-Fi 切蜂窝后，即使新地址已回 `disco.Pong`，发送端仍向已死旧地址黑洞发包长达 6.5 秒。
- **行业共识：把「故障切换（Failover）」与「择优/回切（Optimization）」彻底解耦**：
  - **Hard Failover = 0 冷却、立即切**：
    - `libwebrtc`（`p2p/base/basic_ice_controller.cc`：`SortAndSwitchConnection` / `ShouldSwitchConnection`）：不可写或断收等状态跃迁立即切路，不受 `receiving_switching_delay` 限制。
    - Linux MPTCP（`net/mptcp/protocol.c`：`mptcp_subflow_get_send`、`stale_loss_cnt`）：持续丢包/无进展子流立刻标 `stale` 避让，无全局冷却锁。
  - **Soft Optimization / 劣化路径回切 = 非对称延迟 + 指数退避 + 网络变更即清零**：
    - ZeroTier（`node/Bond.cpp`）：拆开快速判死的 `failoverInterval`/`downDelay` 与保守恢复的 `upDelay`。
    - Chromium（`net/http/broken_alternative_services.cc`：`MarkAlternativeServiceBroken`）：仅对被证实劣化的备选协议施加按路径/目的地的指数退避（$2^{n-1}$），**且 `OnDefaultNetworkChanged()` 一旦检测到网络切换立即清空退避表**。

### 3. 公网 ISP UDP QoS 限速：保持零配置且不硬压 TCP 档位
- **难点**：ISP 对大流量 UDP 限速时，小包握手与空载 RTT 极低，所以 Happy Eyeballs（`RFC 8305` / `draft-ietf-happy-happyeyeballs-v3` / `rust-libp2p` `dial_ranker.rs`）只能解决 UDP 全阻断，无法识别“握手快、跑大流量被限速”。
- **两条成熟路线**：
  1. **Syncthing 路线**（`syncthing/syncthing`）：默认 `TcpLan(10) > QuicLan(20) > TcpWan(30) > QuicWan(40) > Relay(50)`，有直连 TCP 时无缝升级替换，规避公网 UDP QoS（但 MioCube 的 TCP 承载是 QUIC-over-TCP 而非裸 TCP，盲目让 QUIC-over-TCP 在局域网压过直连 UDP 会有 TCP-over-TCP 额外开销，故不适合静态一刀切）。
  2. **Chromium / XLINK 运行期劣化降级路线**（`broken_alternative_services.cc`；Alibaba XLINK, ACM SIGCOMM 2021）：保持直连 UDP 与直连 TCP 同属主档；运行期用 **真实丢包/PTO + `delivery_rate`（非瞬时 `sRTT`）** 识别 UDP 限速/劣化 → 一旦确认当前路径在有载下持续严重劣化（如真实丢包率高、连续 PTO 或 `delivery_rate` 塌陷），**立即无冷却切到同档健康直连备路**，并对原劣化路径记 per-path 指数退避（网络切换时清零），防止 1 秒后又被空载低 RTT 吸回被限速的 UDP。

### 4. 同网卡多地址（共享瓶颈）vs 真双网卡与业务分流
- **RFC 8382（SBD）现状**：需 10.5–17.5 秒 OWD 统计收敛且对时钟漂移敏感，Linux MPTCP、Chromium、picoquic、XLINK 均未默认开启全量 SBD。
- **生产轻量实践**：
  - **ZeroTier**（`node/Bond.cpp`、`#1734`/`#1764`）：通过 `localInterface` 区分物理接口；坚持 per-flow 绑定，严禁跨异构路径按包拆单流。
  - **同物理 NIC（如同一网卡上的 IPv4 + IPv6）**：共享同一物理出口队列，拆分到多条地址无法翻倍带宽、也不能隔离队列延迟；应保持单条最优直连，在单路径内依靠 **QUIC stream 优先级 + pacing**（以及 MioCube 已有的低延迟 `DATAGRAM`）隔离键鼠/控制与大文件。
  - **不同物理 NIC（如有线 + Wi-Fi）**：才具备独立带宽与独立队列，适合通过 `stream_paths` 做 per-stream 粘性分流（或用短窗并发净增益验证 `rate_A + rate_B > (1 + ε) * max(rate_A, rate_B)`）。

---

## 二、与 MioCube 现有代码的精准对照

检视位置：
- src/path_selection.rs（历史路径 `../../src/path_selection.rs`）
- [vendor/iroh/src/socket/biased_rtt_path_selector.rs](../../vendor/iroh/src/socket/biased_rtt_path_selector.rs)
- [vendor/iroh/src/socket/remote_map/remote_state/connection_routing.rs](../../vendor/iroh/src/socket/remote_map/remote_state/connection_routing.rs)
- [vendor/iroh/src/socket/remote_map/remote_state.rs](../../vendor/iroh/src/socket/remote_map/remote_state.rs)（`update_path_health`）

| 机制 | MioCube 现状 | 实测问题根因 | 改进方向 |
|---|---|---|---|
| **主路比较指标** | `BiasedRttPathSelector::select_with_tcp` 用实时 `stats.rtt` + `RTT_SWITCHING_MIN = 5ms` 每 1 秒重评。 | 满载路径 `sRTT` 涨 15~40ms，立刻被空闲备路抢占，触发 0.2~2s 乒乓（同 EasyTier `#2675`）。 | 废除有载 `sRTT + 5ms` 切主路；空闲比 `min_rtt`（显著差值 + 稳定期），有载仅因故障或持续真劣化切换。 |
| **故障切换 vs 防抖** | `update_path_health` 已有 `suspect_paths` + `requeue_unacknowledged_stream_frames` 快速故障回落。 | 若简单叠加全局固定冷却会引入 Tailscale `#22337` 式黑洞。 | **0 冷却保留 `suspect` / 断链 / 严重劣化立即切换**；仅对劣化路径的“回切”与健康路径间“主动择优”施加 per-path 指数退避（网络事件即清零）。 |
| **公网 UDP 限速应对** | 直连 UDP 与直连 TCP 同属 Primary 档，但缺少运行期丢包/PTO/`delivery_rate` 劣化降级。 | 被限速 UDP 空载 RTT 低，起量后高丢包/限速无法稳定切走，或在 UDP/TCP 间反复横跳。 | 保持两档（直连 UDP/TCP 同档 > 中继）；有载期发现当前直连持续高真实丢包/连续 PTO/吞吐塌陷时，立刻降级该路径（带指数退避）并切至健康同档直连（如 TCP 承载）。 |
| **按流分流与同网卡判定** | `biased_rtt_path_selector.rs:204` 用 `rtt < best + 5ms` 填 `stream_paths`；`DirectSplit::update` 未校验本地物理接口。 | ① 正在传文件的路径一涨 RTT 就被踢出 `stream_paths`；② 同网卡 IPv4/IPv6 被误当成双物理直连互抢。 | `stream_paths` 按同档健康 + `min_rtt` 接近收录（不被满载 `sRTT` 踢出）；`DirectSplit` 优先按不同本地接口/物理绑定分流，同网卡多地址默认单路稳跑。 |
