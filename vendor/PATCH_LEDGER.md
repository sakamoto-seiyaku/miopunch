# Vendored Patch Ledger (`vendor/`)

本台账登记 MioCube 工作区 `[patch.crates-io]` 下全部 11 个本地 `vendor/` 包的上游基线版本、旁路扩展模块、上游原文件内残留的薄钩子位置、守护的业务不变量及对应回归测试核销入口。任何后续上游版本升级均须逐项核销本台账并运行对应守护测试。

> **已摘帽移除的旧 fork**：`vendor/iroh-mdns-address-lookup`（`0.5.0`）已从 `vendor/` 与 `[patch.crates-io]` 物理删除，内化为工作区叶包 [`crates/miocube-mdns`](../crates/miocube-mdns/Cargo.toml)。

---

## 一、 总览矩阵

| `vendor/` 包 | 上游基线版本 | 旁路扩展模块（MioCube 自有文件） | 详细分包说明 |
| :--- | :--- | :--- | :--- |
| `iroh` | `1.6.0` | `src/endpoint_miocube.rs`、`src/connection_miocube.rs`、`src/endpoint/{restricted,member_fusion,nat_traversal}*`、`src/socket/miocube_ext.rs`、`src/socket/transports_miocube.rs`、`src/socket/remote_map/remote_state/miocube_ext.rs` | [PATCH_NOTES_ENDPOINT.md](iroh/PATCH_NOTES_ENDPOINT.md) · [PATCH_NOTES_SOCKET.md](iroh/src/socket/PATCH_NOTES_SOCKET.md) |
| `iroh-relay` | `1.6.0` (`Relay v3`) | `ObservationDialAddresses`、BBRv3 QAD 选项 | [PATCH_NOTES.md](iroh-relay/PATCH_NOTES.md) |
| `noq-proto` | `1.6.0` | `src/connection/miocube_ext.rs` (`MiocubeConnFields`)、`src/connection/client_hello.rs`、`src/connection/streams/credit.rs`、`src/connection/packet_witness.rs` | [PATCH_NOTES.md](noq-proto/PATCH_NOTES.md) |
| `noq` | `1.6.0` | `src/miocube_ext.rs` | [PATCH_NOTES.md](noq/PATCH_NOTES.md) |
| `netwatch` | `0.20.3` | `src/address_scope.rs`、`src/interfaces/linux/sane/snapshot.rs`、`src/udp/traversal.rs` | [PATCH_NOTES.md](netwatch/PATCH_NOTES.md) |
| `portmapper` | `0.20.3` | 无独立文件（原位 2 处薄生命周期钩子） | [PATCH_NOTES.md](portmapper/PATCH_NOTES.md) |
| `swarm-discovery` | `0.6.6` | `src/socket/ipv6_interfaces.rs` | [PATCH_NOTES.md](swarm-discovery/PATCH_NOTES.md) |
| `p2panda-auth` | `0.8.2` | `src/group/crdt/members.rs`（`Arc` HAMT 成员树） | [PATCH_NOTES.md](p2panda-auth/PATCH_NOTES.md) |
| `p2panda-net` | `0.8.2` | `src/iroh_endpoint/access.rs`、`src/mdns/` | [PATCH_NOTES.md](p2panda-net/PATCH_NOTES.md) |
| `p2panda-sync` | `0.8.2` | 无独立文件（`Cargo.toml` WASM `native-sqlite` 隔离 + 1 处零拷贝计数） | [PATCH_NOTES.md](p2panda-sync/PATCH_NOTES.md) |
| `js-sys` | `0.3.106` (冻结) | 16ms 浏览器帧预算微任务让出队列扩展（绑定 `wasm-bindgen 0.2.129` ABI） | [UPSTREAM.md](js-sys/UPSTREAM.md) |

---

## 二、 上游原文件薄钩子、不变量与守护单测核销表

### 1. `iroh` (`1.6.0`)
- **`src/endpoint.rs` / `src/endpoint/connection.rs`**：挂载 `RestrictedEndpoint`（禁 TLS 0-RTT、准入前拦截业务流暴露）、`AttemptContext`（每次拨号独立的 bootstrap 路由、绝对截止时钟与取消令牌）与 `close-on-drop` 准入守卫。
  - **守护测试**：`iroh --lib`、`tests/admission_it`（`restricted_endpoint`）、`tests/transport_it`（`path_maintenance`）。
- **`src/socket.rs` / `src/socket/network.rs` / `src/net_report.rs`**：转发 `ActorMessage` 与网络代数更新至 `socket/miocube_ext.rs`；`network::path_is_affected` 保证 `Addr::Relay` 即使在显式 `network_change()` 下也不误标为受影响；`net_report.rs` 过滤已禁用 IP 协议族并在轮次截止期后跳过排队探测。
  - **守护测试**：`iroh --lib`（`periodic_qad_respects_station_and_round_deadlines`、`qad_skips_disabled_family_but_keeps_dns_fallback_when_enabled`）、`tests/transport_it`（`address_observation`、`network_maintenance`）。
- **`src/socket/remote_map/remote_state.rs` / `connection_routing.rs`**：通过单一 `RemoteStateMessage::MioCube(MioCubeMessage)` 委托至 `remote_state/miocube_ext.rs`；连接路径降级为可疑时无条件重排未确认 STREAM 帧（含未显式绑路流）；`DataCandidatePath` 持有 `Weak<()>` 租约防止 `close_secondary_ip` 误删探测中候选路径。
  - **守护测试**：`tests/services_it`（`unsplit_forwarding_requeues_frames_when_an_old_path_stalls_after_switch`）、`tests/transport_it`（`path_maintenance`）。
- **`src/socket/transports/relay.rs` / `relay/actor.rs`（保留 `RelaySendRoute` 说明）**：经核验上游 `iroh 1.6.0` 的单中继满队列隔离在出站队列满时直接丢弃报文，不满足 MioCube 多中继并行 QUIC 多路径下「单路满队列返回 `Poll::Pending` 施加按路背压且不阻塞健康中继，并在路由取消时精确释放预留槽位与监听中继不可用状态」的不变量，故保留 `RelaySendRoute` 钩子并升级底层协议至 `Relay v3`。
  - **守护测试**：`iroh --lib`（中继满队列背压隔离与取消释放单测）、`tests/signaling_it`（`member_relay`、`a_refused_relay_candidate_can_recover_on_the_original_session`）。

### 2. `iroh-relay` (`1.6.0`)
- **`src/client/` & `src/quic.rs`**：启用 `Relay Protocol v3` URL 绑定挑战签名；QAD 默认采用 BBRv3 并透传 `sender_context` 与 Initial SNI 分片；支持 `ObservationDialAddresses` 按 IPv4/IPv6 独立覆盖探测目标；移除未使用的 C ABI 动态库目标以规避 Windows PE 导出序号上限。
  - **守护测试**：`iroh-relay --lib`、`tests/transport_it`（`address_observation`）。

### 3. `noq-proto` (`1.6.0`) & `noq` (`1.6.0`)
- **`noq-proto/src/connection/mod.rs`**：仅保留 `miocube: MiocubeConnFields` 结构体字段及发送/ACK/路径生命周期钩子；合入上游 `GHSA-58v7-prvq-5462` draining 丢包安全修复；将 `1.6.0` `StreamAffinity` 桥接至 `PendingStreamsQueue` + `BusinessRoute`；保留 `MemberCredit (0x3d7fa0)` 预留池、2049 窗口 `Dedup`、同路 `PATH_ACK`、BBRv3 与未授权备份路径 `can_send_path_control` PING/ACK 解耦。
  - **守护测试**：`noq-proto --lib`（含 `tests/multipath.rs`、`client_hello.rs`、`draining_connection_ignores_*`）。
- **`noq/src/connection.rs` & `noq/src/endpoint.rs`**：委托扩展 API 至 `noq/src/miocube_ext.rs`；`PathIo` 按绑定缓存阻塞批次并在重发前复核路径与业务数据权限；`endpoint.rs` 在 GRO 切分与无状态响应中透传 `LocalSocketId`。
  - **守护测试**：`noq --lib`、`iroh` `stream-affinity` 用例。

### 4. `netwatch` (`0.20.3`)、`portmapper` (`0.20.3`)、`swarm-discovery` (`0.6.6`)
- **`netwatch/src/{interfaces.rs,interfaces/netdev_impl.rs,netmon.rs,udp.rs}`**：接入 `address_scope.rs`（`PrivateLan → Public → Overlay` 优先级与虚拟网桥/隧道识别）、Linux 单次 netlink 快照与 `UdpSocket::poll_send_datagram` 按包 TTL/源地址控制。
  - **守护测试**：`netwatch --lib`（3 组 `address_scope` 策略单测与 IPv6 可通告性单测）。
- **`portmapper/src/{lib.rs,nat_pmp.rs}`**：保留 `Client::deactivate_and_wait` 与 RFC 6886 §3.4 按协议非零内网端口精确释放 NAT-PMP 映射。
  - **守护测试**：`portmapper --lib`。
- **`swarm-discovery/src/{lib.rs,socket.rs}`**：采纳上游 `0.6.6` `TTL=120` DNS-SD 与无默认路由容错；保留网卡热增删（跳过 `127.0.0.1` 避免多播回环干扰）、按对端去重响应抑制与 `ipv6_interfaces.rs` `ENOBUFS` 优先级驱逐 / `receive_scope`。
  - **守护测试**：`swarm-discovery --lib`、`miocube-mdns --lib`。

### 5. `p2panda-auth` (`0.8.2`)、`p2panda-net` (`0.8.2`)、`p2panda-sync` (`0.8.2`)、`js-sys` (`0.3.106`)
- **`p2panda-auth/src/group/crdt/`**：接入 `members.rs` `Arc` 共享 HAMT 成员快照树、`process_checked` / `prepare_checked` 因果前态策略校验与重复操作 ID 拒绝，兼容 `0.8.2` `heads_for_groups()`。
  - **守护测试**：`p2panda-auth --lib`、`miocube-core --lib`（`management_auth`）、`tests/management_it`。
- **`p2panda-net/src/{iroh_endpoint,addrs,discovery}/`**：采纳 `0.8.2` Session 重写（含 `#1612` 防泄漏修复），保留 `EndpointAccess::{Ordinary, Restricted}` / `spawn_restricted`、显式 `connect_resolving` 与 `src/mdns/`（桥接 `miocube-mdns`）。
  - **守护测试**：`p2panda-net --lib`、`tests/management_it`、`tests/signaling_it`。
- **`p2panda-sync/Cargo.toml` & `src/protocols/topic_log_sync/`**：默认关闭 `p2panda-store/sqlite`，仅在 `native-sqlite` 特性下启用，确保 `miocube-core` 与 `browser-probe` (`wasm32-unknown-unknown`) 零 SQLite 依赖；保留日志同步发送字节零拷贝统计。
  - **守护测试**：`p2panda-sync --lib`、`cargo_cache.py quick --wasm`。
- **`js-sys` (`0.3.106`)**：原位冻结以严格匹配离线固定的 `wasm-bindgen 0.2.129` ABI 与 16ms 浏览器帧预算微任务队列扩展。
  - **守护测试**：`node --test browser-probe/test/*.test.mjs`、`verify.py l3`（Headless Chromium）。
