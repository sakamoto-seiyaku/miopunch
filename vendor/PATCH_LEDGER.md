# Vendored Patch Ledger (`vendor/`)

本台账登记 MioCube 工作区 `[patch.crates-io]` 下全部 11 个本地 `vendor/` 包的上游基线版本、旁路扩展模块、上游原文件内残留的薄钩子位置、守护的业务不变量及对应回归测试核销入口。任何后续上游版本升级均须逐项核销本台账并运行对应守护测试。

差异基线：`git diff --name-only vendor-upstream..HEAD -- vendor/`。下文列出各包的本地源码改动和对应验证入口；该命令同时覆盖清单、锁文件与发布元数据的差异。

> **已移除的旧 fork**：`vendor/iroh-mdns-address-lookup`（`0.5.0`）已从 `vendor/` 与 `[patch.crates-io]` 物理删除，内化为工作区叶包 [`crates/miocube-mdns`](../crates/miocube-mdns/Cargo.toml)。

---

## 一、 总览矩阵

| `vendor/` 包 | 上游基线版本 | 旁路扩展模块（MioCube 自有文件） | 详细分包说明 |
| :--- | :--- | :--- | :--- |
| `iroh` | `1.6.0` | `src/endpoint_miocube.rs`、`src/connection_miocube.rs`、`src/endpoint/{restricted,member_fusion}*、src/endpoint/{nat_plan,nat_execution,nat_selector}.rs`、`src/socket/miocube_ext.rs`、`src/socket/transports_miocube.rs`、`src/socket/remote_map/remote_state/miocube_ext.rs` | [PATCH_NOTES_ENDPOINT.md](iroh/PATCH_NOTES_ENDPOINT.md) · [PATCH_NOTES_SOCKET.md](iroh/src/socket/PATCH_NOTES_SOCKET.md) |
| `iroh-relay` | `1.6.0` (`Relay v3`) | `ObservationDialAddresses`、BBRv3 QAD 选项 | [PATCH_NOTES.md](iroh-relay/PATCH_NOTES.md) |
| `noq-proto` | `1.6.0` | `src/connection/miocube_ext.rs` (`MiocubeConnFields`)、`src/connection/client_hello.rs`、`src/connection/streams/credit.rs`、`src/packet_witness.rs` | [PATCH_NOTES.md](noq-proto/PATCH_NOTES.md) |
| `noq` | `1.6.0` | `src/miocube_ext.rs` | [PATCH_NOTES.md](noq/PATCH_NOTES.md) |
| `netwatch` | `0.20.3` | `src/address_scope.rs`、`src/interfaces/linux/sane/snapshot.rs`、`src/udp/traversal.rs` | [PATCH_NOTES.md](netwatch/PATCH_NOTES.md) |
| `portmapper` | `0.20.3` | 无独立文件（原位 2 处薄生命周期钩子） | [PATCH_NOTES.md](portmapper/PATCH_NOTES.md) |
| `swarm-discovery` | `0.6.6` | `src/socket/ipv6_interfaces.rs` | [PATCH_NOTES.md](swarm-discovery/PATCH_NOTES.md) |
| `p2panda-auth` | `0.8.2` | `src/group/crdt/members.rs`（`Arc` HAMT 成员树） | [PATCH_NOTES.md](p2panda-auth/PATCH_NOTES.md) |
| `p2panda-net` | `0.8.2` | `src/iroh_endpoint/access.rs`、`src/mdns/` | [PATCH_NOTES.md](p2panda-net/PATCH_NOTES.md) |
| `p2panda-sync` | `0.8.2` | 无独立文件（`Cargo.toml` WASM `native-sqlite` 隔离 + 1 处零拷贝计数） | [PATCH_NOTES.md](p2panda-sync/PATCH_NOTES.md) |
| `js-sys` | `0.3.106` (冻结) | `src/futures/browser_queue.rs` 微任务队列（10 ms 工作预算）（绑定 `wasm-bindgen 0.2.129` ABI） | [UPSTREAM.md](js-sys/UPSTREAM.md) |

---

## 二、 上游原文件薄钩子、不变量与守护单测核销表

### 1. `iroh` (`1.6.0`)
- **`src/endpoint.rs` / `src/endpoint/connection.rs`**：挂载 `RestrictedEndpoint`（禁 TLS 0-RTT、准入前拦截业务流暴露）、`AttemptContext`（每次拨号独立的 bootstrap 路由、绝对截止时钟与取消令牌）与 `close-on-drop` 准入守卫。
  - **守护测试**：`iroh --lib`、`tests/admission_it.rs`（`restricted_endpoint`）、`tests/transport_it.rs`（`path_maintenance`）。
- **`src/socket.rs` / `src/socket/network.rs` / `src/net_report.rs`**：转发 `ActorMessage` 与网络代数更新至 `socket/miocube_ext.rs`；`network::path_is_affected` 保证 `Addr::Relay` 即使在显式 `network_change()` 下也不误标为受影响；`net_report.rs` 过滤已禁用 IP 协议族并在轮次截止期后跳过排队探测。
  - **守护测试**：`iroh --lib`（`periodic_qad_respects_station_and_round_deadlines`、`qad_skips_disabled_family_but_keeps_dns_fallback_when_enabled`）、`tests/transport_it.rs`（`address_observation`、`network_maintenance`）。
- **`src/socket/remote_map/remote_state.rs` / `src/socket/remote_map/remote_state/{connection_routing,path_state,path_watcher}.rs`**：通过单一 `RemoteStateMessage::MioCube(MioCubeMessage)` 委托至 `remote_state/miocube_ext.rs`；连接路径降级为可疑时无条件重排未确认 STREAM 帧（含未显式绑路流）；`DataCandidatePath` 持有 `Weak<()>` 租约防止 `close_secondary_ip` 误删探测中候选路径；`path_watcher.rs` 按 `PathId` 更新选路，保留本地套接字标识和 `SelectionCleared` 事件。
  - **守护测试**：`tests/services_it.rs`（`unsplit_forwarding_requeues_frames_when_an_old_path_stalls_after_switch`）、`tests/transport_it.rs`（`path_maintenance`）。
- **`src/socket/transports/relay.rs` / `relay/actor.rs`（保留 `RelaySendRoute` 说明）**：经核验上游 `iroh 1.6.0` 的单中继满队列隔离在出站队列满时直接丢弃报文，不满足 MioCube 多中继并行 QUIC 多路径下「单路满队列返回 `Poll::Pending` 施加按路背压且不阻塞健康中继，并在路由取消时精确释放预留槽位与监听中继不可用状态」的不变量；本地保留 `RelaySendRoute` 钩子，底层沿用上游 `Relay v3`。
  - **守护测试**：`iroh --lib`（`relay_pending_cancelled_actor_reservation_keeps_the_other_route`、`relay_pending_preserves_first_transmit_and_cancelled_queue_slot`）、`tests/signaling_it.rs`（`member_relay`、`a_refused_relay_candidate_can_recover_on_the_original_session`）。

- **`src/endpoint/{nat_plan,nat_execution,nat_selector}.rs`**：分别维护映射观测证据和有界计划、拨号轮次执行、行为评分与选择；`src/tls/misc.rs` 为令牌密钥选择 32 字节密钥长度的 TLS 1.3 套件。
  - **守护测试**：`iroh --lib`（`endpoint::nat_execution::tests`、`endpoint::nat_selector::tests`）、`tests/transport_it.rs`（`address_observation`）。

### 2. `iroh-relay` (`1.6.0`)
- **上游已有**：`vendor-upstream` 的 `src/client.rs` 已按 `Relay Protocol v3` 对挑战签名绑定中继 URL。该行为随上游协议保留，不计为本地策略。
- **本地补丁**：`src/quic.rs`、`src/server.rs` 和 `src/main.rs` 为 QAD 提供默认 BBRv3 的拥塞控制配置，保留 `sender_context` 和 Initial SNI 分片设置；`src/client.rs`、`src/relay_map.rs` 提供 `ObservationDialAddresses`，可分别覆盖 IPv4/IPv6 探测目标而保持 URL 身份。`src/client/tls.rs`、`src/server/testing.rs`、`src/test_utils.rs` 使用可控的本机测试地址；`Cargo.toml` 不再声明未使用的 C ABI 动态库目标，避免超过 Windows PE 导出序号上限。
  - **守护测试**：`verify.py l1`（`iroh-relay --lib`，含 `quic::tests` 及 `client::tls::tests`）；`verify.py l2`（`tests/transport_it.rs` 的 `address_observation`）。

### 3. `noq-proto` (`1.6.0`) & `noq` (`1.6.0`)
- **`noq-proto/src/connection/mod.rs`**：仅保留 `miocube: MiocubeConnFields` 结构体字段及发送/ACK/路径生命周期钩子；合入上游 draining 状态的丢包处理修正；将 `1.6.0` `StreamAffinity` 桥接至 `PendingStreamsQueue` + `BusinessRoute`；保留 `MemberCredit (0x3d7fa0)` 预留池、2049 窗口 `Dedup`、同路 `PATH_ACK`、BBRv3 与未授权备份路径 `can_send_path_control` PING/ACK 解耦。
  - **守护测试**：`noq-proto --lib`（`src/tests/multipath.rs`、`src/connection/client_hello.rs`、`src/tests/mod.rs` 的 `draining_connection_ignores_*`）。
- **`noq/src/connection.rs` & `noq/src/endpoint.rs`**：委托扩展 API 至 `noq/src/miocube_ext.rs`；`PathIo` 按绑定缓存阻塞批次并在重发前复核路径与业务数据权限；`endpoint.rs` 在 GRO 切分与无状态响应中透传 `LocalSocketId`。
  - **守护测试**：`noq --lib`（`src/tests.rs` 的 `stream_affinity_wakes_connection_driver`、`stream_affinity_pins_stream_to_path`）。

### 4. `netwatch` (`0.20.3`)、`portmapper` (`0.20.3`)、`swarm-discovery` (`0.6.6`)
- **`netwatch/src/{lib.rs,address_scope.rs,ip.rs,interfaces.rs}`**：接入地址分类（`PrivateLan → Public → Overlay` 优先级、虚拟网桥和隧道识别）。`netwatch/src/interfaces/{linux.rs,linux/sane/snapshot.rs,netdev_impl.rs,wasm_browser.rs}` 统一接口快照入口；`netwatch/src/{netmon.rs,netmon/actor.rs,netmon/linux.rs}` 按快照更新接口状态；`netwatch/src/{udp.rs,udp/traversal.rs}` 保留 `UdpSocket::poll_send_datagram` 的逐包 TTL 和源地址控制。
  - **守护测试**：`verify.py l1`（`netwatch --lib` 的 `address_scope::tests` 与 `interfaces::netdev_impl` 的 `test_is_advertisable_v6`）。
- **`portmapper/src/{lib.rs,nat_pmp.rs}`**：保留 `Client::deactivate_and_wait` 与 RFC 6886 §3.4 按协议非零内网端口精确释放 NAT-PMP 映射。
  - **守护测试**：`portmapper --lib`。
- **`swarm-discovery/src/{lib.rs,guardian.rs,receiver.rs,sender.rs,socket.rs,socket/ipv6_interfaces.rs,updater.rs}`**：沿用上游 `0.6.6` 的 `TTL=120` DNS-SD 与无默认路由容错；本地保留网卡热增删、跳过 `127.0.0.1`、按对端去重响应、IPv6 成员组 `ENOBUFS` 优先级驱逐和 `receive_scope`。
  - **守护测试**：`verify.py l1`（`swarm-discovery --lib` 的 `socket::ipv6_interfaces::tests`、`sender::tests`，以及 `miocube-mdns --lib`）；独立集成测试入口为 `vendor/swarm-discovery/tests/discovery.rs`。

### 5. `p2panda-auth` (`0.8.2`)、`p2panda-net` (`0.8.2`)、`p2panda-sync` (`0.8.2`)、`js-sys` (`0.3.106`)
- **`p2panda-auth/src/{graph.rs,group/mod.rs,group/resolver.rs,group/crdt/mod.rs,group/crdt/members.rs,group/crdt/state.rs,traits/resolver.rs,validation.rs,test_utils/mod.rs}`**：共享 `Arc` HAMT 成员快照，`process_checked` / `prepare_checked` 校验因果前态并拒绝重复操作 ID，兼容 `0.8.2` `heads_for_groups()`。
  - **守护测试**：`verify.py l1`（`p2panda-auth --lib` 的 `group::crdt`、`group::resolver`，及 `miocube-core --lib` 的 `management_auth_tests`）；`verify.py l2`（`tests/management_it.rs`）。
- **`p2panda-net/src/iroh_endpoint/{access.rs,actors/connection.rs,actors/endpoint.rs,api.rs,builder.rs,hooks.rs,mod.rs,tests.rs}`**：保留 `EndpointAccess::{Ordinary, Restricted}`、`spawn_restricted`、显式 `connect_resolving`。`p2panda-net/src/discovery/{backoff.rs,mod.rs}` 调整发现重试；`p2panda-net/src/gossip/{config.rs,actors/joiner.rs,actors/manager.rs,actors/receiver.rs,actors/sender.rs,actors/session.rs}` 衔接上游 Session；`p2panda-net/src/{lib.rs,test_utils.rs,mdns/actor.rs,mdns/api.rs,mdns/builder.rs,mdns/config.rs,mdns/mod.rs,mdns/supervisor.rs,mdns/tests.rs}` 迁移 mDNS 模块并桥接 `miocube-mdns`（`mdns/actor.rs` 保持 `MdnsDiscoveryMode::Passive` 直接返回、不启动底层服务的契约）。
  - **守护测试**：`verify.py l1`（`p2panda-net --lib` 的 `discovery::backoff`、`iroh_endpoint`、`mdns`）；`verify.py l2`（`tests/management_it.rs` 含 `p2panda_high_level_active_publishes_while_its_passive_branch_is_inactive`、`tests/signaling_it.rs`）。
- **`p2panda-sync/Cargo.toml` 和 `p2panda-sync/src/protocols/log_sync.rs`**：仅 `native-sqlite` 启用 `p2panda-store/sqlite`，保持浏览器 WASM 图不依赖 SQLite；通过借用操作正文统计发送字节，无需复制。
  - **守护测试**：`verify.py l1`（`p2panda-sync --lib`）；`cargo_cache.py` 的 `browser-wasm` 门禁。
- **`js-sys/src/futures/{mod.rs,browser_queue.rs}`**：冻结 `0.3.106` 以匹配固定的 `wasm-bindgen 0.2.129` ABI。稀疏工作仍用微任务；连续就绪工作累计至 10 ms 工作预算后，通过 `MessageChannel` 让出至下一宿主任务。
  - **守护入口**：`browser-probe/examples/browser_executor.rs` 提供队列调度专用 WASM 探针；旧的 `scripts/check_browser_executor.mjs` 已移除。`verify.py l3 --only browser` 用 Headless Chromium 验证浏览器集成，不单独断言 10 ms 调度预算。
