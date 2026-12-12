# Vendored Patch Ledger (`vendor/`)

本台账登记 MioCube 工作区 `[patch.crates-io]` 下全部 11 个本地 `vendor/` 包的上游基线版本、旁路扩展模块、上游原文件内残留的薄钩子位置、守护的业务不变量及对应回归测试核销入口。任何后续上游版本升级均须逐项核销本台账并运行对应守护测试。

差异基线：`git diff --name-only vendor-upstream..HEAD -- vendor/`（本台账已按 `055ab0b6..b5aac07a` 实测刷新）。下文列出各包的本地源码改动、当前薄钩子收敛状态和对应验证入口；该命令同时覆盖清单、锁文件与发布元数据的差异。

> **已移除的旧 fork**：`vendor/iroh-mdns-address-lookup`（`0.5.0`）已从 `vendor/` 与 `[patch.crates-io]` 物理删除，内化为工作区叶包 [`crates/miocube-mdns`](../crates/miocube-mdns/Cargo.toml)。

---

## 一、 总览矩阵

| `vendor/` 包 | 上游基线版本 | 旁路扩展模块（MioCube 自有文件） | 详细分包说明 |
| :--- | :--- | :--- | :--- |
| `iroh` | `1.6.0` | `src/endpoint_miocube.rs`、`src/connection_miocube.rs`、`src/endpoint/{restricted,member_fusion}*`、`src/endpoint/{nat_plan,nat_execution,nat_selector}.rs`、`src/net_report_qad.rs`、`src/socket/{binding_scope,miocube_ext,network,stun,transports_miocube}.rs`、`src/socket/transports/ip/pool.rs`、`src/socket/remote_map/remote_state/{connection_routing,member_udp,miocube_ext}.rs` | [UPSTREAM.md](iroh/UPSTREAM.md) · [PATCH_NOTES_ENDPOINT.md](iroh/PATCH_NOTES_ENDPOINT.md) · [PATCH_NOTES_SOCKET.md](iroh/src/socket/PATCH_NOTES_SOCKET.md) |
| `iroh-relay` | `1.6.0` (`Relay v3`) | 无独立源码文件（13 个原文件 `+290 / -65`：BBRv3 QAD、`ObservationDialAddresses`、服务端注册屏障等） | [PATCH_NOTES.md](iroh-relay/PATCH_NOTES.md) |
| `noq-proto` | `1.6.0` | `src/connection/miocube_ext.rs` (`MiocubeConnFields`)、`src/connection/client_hello.rs`、`src/connection/streams/credit.rs`、`src/packet_witness.rs` | [PATCH_NOTES.md](noq-proto/PATCH_NOTES.md) |
| `noq` | `1.6.0` | `src/miocube_ext.rs` | [PATCH_NOTES.md](noq/PATCH_NOTES.md) |
| `netwatch` | `0.20.3` | `src/address_scope.rs`、`src/interfaces/linux/sane/snapshot.rs`、`src/udp/traversal.rs` | [PATCH_NOTES.md](netwatch/PATCH_NOTES.md) |
| `portmapper` | `0.20.3` | 无独立文件（3 个原文件共 `+244 / -23`：`lib.rs` / `current_mapping.rs` / `nat_pmp.rs`） | [PATCH_NOTES.md](portmapper/PATCH_NOTES.md) |
| `swarm-discovery` | `0.6.6` | `src/socket/ipv6_interfaces.rs` | [PATCH_NOTES.md](swarm-discovery/PATCH_NOTES.md) |
| `p2panda-auth` | `0.8.2` | `src/group/crdt/members.rs`（`Arc` HAMT 成员树） | [PATCH_NOTES.md](p2panda-auth/PATCH_NOTES.md) |
| `p2panda-net` | `0.8.2` | `src/iroh_endpoint/access.rs`、`src/mdns/` | [PATCH_NOTES.md](p2panda-net/PATCH_NOTES.md) |
| `p2panda-sync` | `0.8.2` | 无独立文件（`Cargo.toml` WASM `native-sqlite` 隔离 + 3 个协议文件 `src/protocols/{mod,log_sync,topic_log_sync}.rs` 共 `+399 / -232` 协议驱动补丁） | [PATCH_NOTES.md](p2panda-sync/PATCH_NOTES.md) |
| `js-sys` | `0.3.106` (冻结) | `src/futures/browser_queue.rs` 微任务队列（`10 ms` 工作预算，绑定 `wasm-bindgen 0.2.129` ABI），另含 `src/lib.rs` Promise/TypedArray 补丁与 `Cargo.toml` 库测试启用 | [UPSTREAM.md](js-sys/UPSTREAM.md) |

---

## 二、 上游原文件薄钩子、不变量与守护单测核销表

### 1. `iroh` (`1.6.0`)

> **薄钩子体量基线**：以 `vendor-upstream`（`055ab0b6`）为基线，`b5aac07a` 实测共修改 **29 个上游原文件**（27 个 `.rs` 源码文件 + `Cargo.toml` + `Cargo.toml.orig`），合计 **`+4,594 / -2,023`** 行；即使整体扣除 `src/socket/transports/relay.rs` 与 `src/socket/transports/relay/actor.rs`，其余 27 个文件仍有 **`+3,660 / -1,789`** 行，**尚未达到**蓝图分册 02 设定的 `< 1,100` 行薄钩子目标（该版本的周期 QAD 调度尚在原文件中，R8-W6 拆分见下文；路由注册、路径状态等仍待收敛）。以下完整登记全部 29 个修改的上游原文件：

- **清单与打包（2 个原文件）**：
  - `Cargo.toml`（`+2 / -4`）、`Cargo.toml.orig`（`+2 / -3`）：两份清单均将 `[lib] crate-type` 收敛为 `["lib"]`（避免 Windows 调试构建超出 PE 导出序号上限）并增加 `miocube-test-hooks` 特性（转发至 `netwatch` / `noq`）；`Cargo.toml.orig` 并非未修改的上游原件。
- **Crate 根导出、Portmapper 与 TLS（4 个原文件）**：
  - `src/lib.rs`（`+22 / -0`）：重导出 `netwatch::AddressScope`、`pub mod address_scope` 统一三层地址作用域与测试验证钩子。
  - `src/portmapper.rs`（`+22 / -2`）：增加 `PortmapperConfig::NatPmp` 仅 UDP NAT-PMP 模式、`Client: Clone` 及受限关闭等待 `Client::deactivate_and_wait`。
  - `src/tls.rs`（`+28 / -2`）、`src/tls/misc.rs`（`+1 / -1`）：提供 `make_{client,server}_config_with_early_data`（受限端点禁用 0-RTT/early-data）、服务端优先 ChaCha20 套件协商，以及 `RustlsTokenKey` 显式筛选 32 字节 AEAD 密钥长度的 TLS 1.3 套件。
- **Endpoint、Connection、Hooks、QUIC 与路由注册（5 个原文件）**：
  - **R19-03**：原生与浏览器共享端点在 [`member_fusion/session.rs`](iroh/src/endpoint/member_fusion/session.rs) 按成员合并尚未交付的选择，仅弱引用最新连接。128 是清理失效项的阈值，不限制存活成员数；独立端点仍按有界队列背压。回归：`member_fusion::session::tests::shared_accept`、`scripts/verify.py` 的浏览器双向 Ping。
  - **R11-W3**：[`member_fusion/session.rs`](iroh/src/endpoint/member_fusion/session.rs) 统一管理共享首拨、加入与取消、候选计数、完成清槽和唤醒。入站候选未决时，原生端立即返回 `PermissionDenied`，浏览器等待入站结果或调用期限。回归：`member_fusion::session::tests`、`transport_it::member_building`、`signaling_it::member_standby`。
  - **R8-W2**：[`src/endpoint/restricted.rs`](iroh/src/endpoint/restricted.rs) 在准入前记录 `ControlConnection::initial_carrier`，不拿后续选路替代初始联系载体。`ControlHandle::qualify_permitted_data_path` 在端点内选择获准路径并绑定地址确认；仅原连接存活且已观察的路径消失时报告退役。成员准入复核原资格后才能在同一截止时间内重选并取得新 ACK。地址改变、许可拒绝和连接关闭不触发重选；控制专用分支不交付业务句柄。
  - `src/endpoint.rs`（`+115 / -24`）、`src/endpoint/connection.rs`（`+96 / -40`）：挂载 `RestrictedEndpoint`（禁 TLS 0-RTT、准入前拦截业务流暴露）、`AttemptContext`（每次拨号独立的 bootstrap 路由、绝对截止时钟与取消令牌）与 `close-on-drop` 准入守卫，并委托扩展方法至 `src/endpoint_miocube.rs` / `src/connection_miocube.rs`。
  - `src/endpoint/hooks.rs`（`+16 / -2`）：新增默认方法 `EndpointHooks::before_connect_with_context`，经 `DynEndpointHooks` / `EndpointHooksList` 向钩子透传每次连接尝试上下文。
  - `src/endpoint/quic.rs`（`+31 / -1`）：增加 `with_active_connection_id_limit`、`with_congestion_control`（默认接管 `iroh_relay::quic::CongestionControl` BBRv3）及对应 builder 配置入口。
  - `src/protocol.rs`（`+209 / -9`）：新增 `RestrictedRouter` / `RestrictedRouterBuilder` 与 `ControlProtocolHandler`，将 `ProtocolMap` 拆分为 `business` 与 `control` 两张 `BTreeMap` 并支持 `restricted_timeout` 与准入后业务分派。
  - **守护测试**：`iroh --lib`、`tests/admission_it.rs`（`restricted_endpoint`）、`tests/transport_it.rs`（`path_maintenance`）。
- **地址发现与 PKARR 策略接入（3 个原文件）**：
  - `src/address_lookup.rs`（`+102 / -5`）：新增 `AddressLookupResource`（`Local`/`Facility`/`Invalid`）与 `has_constrained_resource_access()`；`AddressLookupServices::with_resource_policy_and_metrics` 对未声明受限访问能力的外部设施 fail-closed（含浏览器 Fetch 拒绝）。
  - `src/address_lookup/dns.rs`（`+12 / -0`）：为 `DnsAddressLookupBuilder` 声明 `AddressLookupResource::Facility("dns://...")` 与受限访问能力。
  - `src/address_lookup/pkarr.rs`（`+164 / -35`）：公开 `PkarrRelayClient::builder`，支持注入显式 `RelayResourcePolicy`、原生端关闭 HTTP 重定向（`reqwest::redirect::Policy::none()`）、请求前执行 `check_resource_permission`（浏览器端带显式策略时直接拒绝 Fetch），并在 publisher/resolver 上声明受限访问。
  - **守护测试**：`iroh --lib`（`address_lookup::pkarr` / 资源策略单测）、`tests/management_it.rs`（`public_resources`）。
- **Net Report 与 QAD 观测调度（3 个原文件、1 个私有模块）**：
  - **R8-W6**：`src/net_report.rs` 的 `Client::spawn_qad_probes` 通过私有 `qad_round::run` 委托给 [`src/net_report_qad.rs`](iroh/src/net_report_qad.rs)。仅原生端挂载；复用存活连接，按接口和端点传输筛选地址族。两族各自去重、各并发最多 5 站，按批次分配单站时间，共用 8 秒轮次期限。到期不再启动排队站点，取消时丢弃在途探测。
  - 升级时保留 `src/net_report.rs` 的解析与拨号入口：按需 QAD 的 `observe_mapping_sample` 和 `src/socket/stun.rs` 共用同一份 `ObservationDestinations`，不沿用周期轮次的预算或截止时间。`src/net_report/defaults.rs` 定义 `QAD_PROBE_TIMEOUT`；`src/net_report/reportgen.rs` 记录实际 `destination`，按族优先使用 `dial_addresses`，缺省回退 DNS。
  - 相对 `vendor-upstream`，`src/net_report.rs` 在 `b5aac07a` 为 `+478 / -167`，R8-W6 拆分后为 `+236 / -227`；`src/net_report/defaults.rs`（`+6 / -4`）与 `src/net_report/reportgen.rs`（`+27 / -9`）不变。
  - **守护测试**：`iroh --lib` 的 `net_report::qad_round::tests`（`station_budget_tracks_waves_up_to_the_destination_limit`、`periodic_qad_respects_station_and_round_deadlines`、`qad_skips_disabled_family_but_keeps_dns_fallback_when_enabled`），`tests/transport_it.rs`（`address_observation`、`network_maintenance`）。
- **Socket、指标、选路器与 RemoteMap / RemoteState（7 个原文件）**：
  - **R15-05**：`src/socket/network.rs` 统一合并 RemoteMap 与延后通知 QUIC 的网络变更，按实际绑定、目的路由或地址族判定失效。`member_fusion/direct.rs` 保留无关的在途验证，中继按自身可用性处理；显式 NAT 刷新仍使旧映射失效。回归：`transport_it::network_maintenance`、`transport_it::udp_observation`。
  - **R9-W7**：`remote_state/connection_routing.rs` 的 `qualified_round` 仅投影本连接合格绑定，`PathDecision` 凭原轮次借用回填主路和分流路径。路径资格、套接字和激活复核仍归 iroh。`Path::sample_stats` 分别输出扣伪拥塞的选路计数与串流使用的原始计数。回归：`observation_tests`、`miocube-core::path_selection`、`transport_it::path_maintenance`。
  - `src/socket.rs`（`+550 / -485`）、`src/socket/metrics.rs`（`+4 / -0`）、`src/socket/biased_rtt_path_selector.rs`（`+58 / -17`）：转发 `ActorMessage` 与网络代数更新至 `socket/miocube_ext.rs` 与旁路模块 `socket/network.rs`（`Addr::Relay` 不因 `network_change()` 误标受影响）；新增 `send_gso_batches`/`send_gso_datagrams` 指标；`BiasedRttPathSelector` 增加 `select_with_tier` / `select_with_tcp` 及 member-fusion 直连 `stream_paths` 选路。
  - `src/socket/remote_map.rs`（`+258 / -27`）：挂载原生 `udp_socket_pool` 与 `custom_route_senders` 自定义传输授权检查（`permits_custom_bootstrap`、`permits_custom_connection`、`custom_network_path_is_current`、`notify_custom_path_abandoned`），导出 `ConnectionPathSelector` 与 `MioCubeMessage`。
  - `src/socket/remote_map/remote_state.rs`（`+598 / -595`）、`src/socket/remote_map/remote_state/path_state.rs`（`+1 / -0`）、`src/socket/remote_map/remote_state/path_watcher.rs`（`+142 / -28`）：通过单一 `RemoteStateMessage::MioCube(MioCubeMessage)` 委托至 `remote_state/miocube_ext.rs` 与旁路模块 `connection_routing.rs` / `member_udp.rs`；连接路径降级为可疑时无条件重排未确认 STREAM 帧（含未显式绑路流）；`DataCandidatePath` 持有 `Weak<()>` 租约防止 `close_secondary_ip` 误删探测中候选路径；`path_watcher.rs` 按 `PathId` 更新选路并保留本地套接字标识与 `SelectionCleared` 事件。
  - **守护测试**：`tests/services_it.rs`（`unsplit_forwarding_requeues_frames_when_an_old_path_stalls_after_switch`）、`tests/transport_it.rs`（`path_maintenance`、`tcp_direct`）。
- **Transports：聚合调度、Custom、IP 与 Relay（5 个原文件）**：
  - `src/socket/transports.rs`（`+383 / -313`）：衔接 `src/socket/transports_miocube.rs`，维护动态 GSO、本地套接字标识与多传输分派。
  - `src/socket/transports/custom.rs`（`+203 / -0`）：新增 `CustomEndpointShutdown` 及 `CustomSender` 生命周期、网络变更和建连钩子。R12-09：`path_qualification` 按原连接与地址返回 `CustomPathQualification`（不限制、禁止、仅验证、共享可用、独占可用）。Noq 的包准入与业务数据调度分别实时复核，建连和物理收发独立判断。回归：`tests/rtc_it/rtc_path_qualification.rs`。
  - `src/socket/transports/ip.rs`（`+130 / -16`）：接入 `SocketPool`、`poll_send_observing`（QAD 确认提交与 GSO 计数）、`max_transmit_segments_for` 与 `local_addr_for`。
  - `src/socket/transports/relay.rs`（`+305 / -92`）、`src/socket/transports/relay/actor.rs`（`+629 / -142`）（保留 `RelaySendRoute` 说明）：经核验上游 `iroh 1.6.0` 的单中继满队列隔离在出站队列满时直接丢弃报文，不满足 MioCube 多中继并行 QUIC 多路径下「单路满队列返回 `Poll::Pending` 施加按路背压且不阻塞健康中继，并在路由取消时精确释放预留槽位与监听中继不可用状态」的不变量；本地保留 `RelaySendRoute` 钩子，底层沿用上游 `Relay v3`。
  - **守护测试**：`iroh --lib`（`relay_pending_cancelled_actor_reservation_keeps_the_other_route`、`relay_pending_preserves_first_transmit_and_cancelled_queue_slot`、`endpoint::nat_execution::tests`、`endpoint::nat_selector::tests`）、`tests/signaling_it.rs`（`member_relay`、`a_refused_relay_candidate_can_recover_on_the_original_session`）。

### 2. `iroh-relay` (`1.6.0`)
- **上游已有**：`vendor-upstream` 的 `src/client.rs` 已按 `Relay Protocol v3` 对挑战签名绑定中继 URL。该行为随上游协议保留，不计为本地策略。
- **本地补丁**：
  - `src/quic.rs`、`src/server.rs` 和 `src/main.rs` 为 QAD 提供默认 BBRv3 的拥塞控制配置，保留 `sender_context` 和 Initial SNI 分片设置；
  - `src/client.rs`、`src/relay_map.rs` 提供 `ObservationDialAddresses`，可分别覆盖 IPv4/IPv6 探测目标而保持 URL 身份；
  - `src/server/client.rs`（`+33 / -20`）与 `src/server/clients.rs`（`+21 / -1`）增加服务端**注册屏障**：`Client::new` 返回 `(Client, oneshot::Sender<()>)`，使客户端读写 actor 挂起直至 `Clients::register` 完成条目登记后再启动 I/O 循环，防止连接建立后立即 EOF 抢跑注销、遗留僵死活跃会话；
  - `src/client/tls.rs`、`src/server/testing.rs`、`src/test_utils.rs` 使用可控的本机测试地址；`Cargo.toml` / `Cargo.toml.orig` 不再声明未使用的 C ABI 动态库目标，避免超过 Windows PE 导出序号上限。
  - **守护测试**：`verify.py l1`（`iroh-relay --lib`，含 `quic::tests`、`client::tls::tests` 及 `server::clients::tests::immediate_eof_removes_the_registered_client`）；`verify.py l2`（`tests/transport_it.rs` 的 `address_observation`）。

- **Relay / proxy 首跳**：`client::set_dial_ip_filter` 注入 netwatch 当前排除谓词；Happy Eyeballs 在解析、出队和 TCP connect 前复核候选。被拒地址不占拨号延迟，无新增依赖。

### 3. `noq-proto` (`1.6.0`) & `noq` (`1.6.0`)
> **当前薄钩子体量现状（待后续拆分）**：`b5aac07a` 实测 `noq-proto/src/connection/mod.rs` 为 `+1,073 / -400`、`noq/src/connection.rs` 为 `+241 / -153`，仍分别高于蓝图分册 02 的 `~220` / `~65` 行目标（包含发送、路径与运行时集成逻辑，待后续与 `iroh` 一并评估继续外提）。

- **`noq-proto/src/connection/mod.rs`**：承载 `miocube: MiocubeConnFields` 结构体字段及发送/ACK/路径生命周期钩子；合入上游 draining 状态的丢包处理修正；将 `1.6.0` `StreamAffinity` 桥接至 `PendingStreamsQueue` + `BusinessRoute`；保留 `MemberCredit (0x3d7fa0)` 预留池、2049 窗口 `Dedup`、同路 `PATH_ACK`、BBRv3 与未授权备份路径 `can_send_path_control` PING/ACK 解耦。
  - **守护测试**：`noq-proto --lib`（`src/tests/multipath.rs`、`src/connection/client_hello.rs`、`src/tests/mod.rs` 的 `draining_connection_ignores_*`）。
- **`noq/src/connection.rs` & `noq/src/endpoint.rs`**：委托扩展 API 至 `noq/src/miocube_ext.rs`；`PathIo` 按绑定缓存阻塞批次并在重发前复核路径与业务数据权限；`endpoint.rs` 在 GRO 切分与无状态响应中透传 `LocalSocketId`。
  - **R9-W7**：`noq/src/miocube_ext.rs` 按连接分配进程内观测代次，防止策略记忆随 `stable_id` 地址复用而串代。仅供观测，不参与发包许可或 ACK 调度。回归：`observation_generation_follows_the_connection_not_the_handle`、`pending_binding_rechecks_permission_before_retry`。
  - **守护测试**：`noq --lib`（`src/tests.rs` 的 `stream_affinity_wakes_connection_driver`、`stream_affinity_pins_stream_to_path`）。

- **可撤回的 VN DATAGRAM**：noq-proto 独立维护 High 与带 tag 的 Normal FIFO；Normal 最多占发送预算的一半，两队都有积压时最多连发 8 个 High。noq 和 iroh 透出 `send_normal_datagram_wait` 与 `purge_datagrams_by_tag`；撤回只影响本连接尚未组包的同 tag Normal 帧，同时释放容量并通知等待方。

### 4. `netwatch` (`0.20.3`)、`portmapper` (`0.20.3`)、`swarm-discovery` (`0.6.6`)
- **`netwatch/src/{lib.rs,address_scope.rs,ip.rs,interfaces.rs}`**：`interfaces.rs` 为 `+115 / -13`（已达 `< 350` 行薄钩子目标），地址分类引擎已抽至旁路模块 `src/address_scope.rs`（`PrivateLan → Public → Overlay` 优先级、虚拟网桥和隧道识别）。`netwatch/src/interfaces/{linux.rs,linux/sane/snapshot.rs,netdev_impl.rs,wasm_browser.rs}` 统一接口快照入口；`netwatch/src/{netmon.rs,netmon/actor.rs,netmon/linux.rs}` 按快照更新接口状态；`netwatch/src/{udp.rs,udp/traversal.rs}` 保留 `UdpSocket::poll_send_datagram` 的逐包 TTL 和源地址控制。
  - **守护测试**：`verify.py l1`（`netwatch --lib` 的 `address_scope::tests` 与 `interfaces::netdev_impl` 的 `test_is_advertisable_v6`）。
- **实际 UDP 出口**：netwatch 在提交前复核目的、源及系统路由所选接口（Linux RTM_GETROUTE / Windows GetBestRoute2）；iroh 主 socket、池化探测、显式源 STUN/重传和 QAD 共用排除策略。Pending 恢复后重新判定，单路径拒绝不关闭共享 endpoint。

- **`portmapper/src/{lib.rs,current_mapping.rs,nat_pmp.rs}`**（合计 `+244 / -23`）：
  - `src/lib.rs`（`+81 / -5`）：保留 `Client::deactivate_and_wait` 受限同步释放等待；
  - `src/current_mapping.rs`（`+38 / -3`）：修复 `CurrentMapping::poll` 中 `waker.will_wake` 反转条件（`!waker.will_wake(cx.waker())`），确保映射变更始终唤醒最新轮询者；
  - `src/nat_pmp.rs`（`+125 / -15`）：除 RFC 6886 §3.4 按协议与非零内网端口精确释放 NAT-PMP 映射外，拒绝网关返回 `lifetime_seconds == 0` 的无效确认（`Error::ZeroLifetime`）、为 1 秒租约计算亚秒级 `half_lifetime` 续期，并通过 `PendingAllocation` 的 `Drop` 守卫在建链中途取消时尽力发出非阻塞释放请求。
  - **守护测试**：`verify.py l1`（`portmapper --lib`，含 `current_mapping::tests::mapping_change_wakes_the_latest_poller`、`nat_pmp::tests::zero_lifetime_does_not_confirm_a_mapping`、`nat_pmp::tests::one_second_lease_renews_after_half_a_second`）。
- **`swarm-discovery/src/{lib.rs,guardian.rs,receiver.rs,sender.rs,socket.rs,socket/ipv6_interfaces.rs,updater.rs}`**：沿用上游 `0.6.6` 的 `TTL=120` DNS-SD 与无默认路由容错；本地保留网卡热增删、跳过 `127.0.0.1`、按对端去重响应、IPv6 成员组 `ENOBUFS` 优先级驱逐和 `receive_scope`。注：上游 `examples/` 与集成测试 `tests/discovery.rs` 未迁入本地 vendor（`Cargo.toml` 置 `autotests = false`）。
  - **守护测试**：`verify.py l1`（`swarm-discovery --lib`，覆盖 `guardian.rs`、`lib.rs`、`sender.rs`、`socket.rs`、`socket/ipv6_interfaces.rs` 单元测试，以及 `miocube-mdns --lib`）。

### 5. `p2panda-auth` (`0.8.2`)、`p2panda-net` (`0.8.2`)、`p2panda-sync` (`0.8.2`)、`js-sys` (`0.3.106`)
- **`p2panda-auth/src/{graph.rs,group/mod.rs,group/resolver.rs,group/crdt/mod.rs,group/crdt/members.rs,group/crdt/state.rs,traits/resolver.rs,validation.rs,test_utils/mod.rs}`**：共享 `Arc` HAMT 成员快照，`process_checked` / `prepare_checked` 校验因果前态并拒绝重复操作 ID，兼容 `0.8.2` `heads_for_groups()`。
  - **守护测试**：`verify.py l1`（`p2panda-auth --lib` 的 `group::crdt`、`group::resolver`，及 `miocube-core --lib` 的 `management_auth_tests`）；`verify.py l2`（`tests/management_it.rs`）。
- **`p2panda-net`**：
  - `src/iroh_endpoint/{access.rs,actors/connection.rs,actors/endpoint.rs,api.rs,builder.rs,hooks.rs,mod.rs,tests.rs}`：保留 `EndpointAccess::{Ordinary, Restricted}`、`spawn_restricted`、显式 `connect_resolving`；
  - `src/address_book/{api.rs,builder.rs,supervisor.rs}`（`+55 / -12`）：在 `AddressBook` 内保留 `startup_store: SqliteStore`，使 `Builder::spawn_linked` 在 supervisor 启动子 actor 时直接复用调用方传入或默认创建的存储实例；
  - `src/sync/{actors/manager.rs,handle.rs}`（`+219 / -65`）：移除 `ToSyncManager::Close`，由 `drop_topic_manager` 统一回收 `TopicManagers`、中止并等待 gossip 任务及移除 gossip topic，`close_topic` 调用 `drain_and_wait`；`SyncHandle::close()` 改为 `OnceLock` 缓存共享 `Shared<oneshot::Receiver<()>>`，并发或首个调用者取消时后续调用者仍可共享确认结果并在管理器异常停止时返回 `SyncHandleError::CloseUnconfirmed`；
  - `src/discovery/{backoff.rs,mod.rs}` 调整发现重试；`src/gossip/{config.rs,actors/joiner.rs,actors/manager.rs,actors/receiver.rs,actors/sender.rs,actors/session.rs}` 衔接上游 Session；`src/{lib.rs,test_utils.rs,mdns/actor.rs,mdns/api.rs,mdns/builder.rs,mdns/config.rs,mdns/mod.rs,mdns/supervisor.rs,mdns/tests.rs}` 迁移 mDNS 模块并桥接 `miocube-mdns`（`mdns/actor.rs` 保持 `MdnsDiscoveryMode::Passive` 直接返回、不启动底层服务的契约）。
  - **守护测试**：`verify.py l1`（`p2panda-net --lib`，含 `address_book::supervisor::tests::linked_address_book_accepts_default_and_supplied_stores`、`sync::actors::manager::tests::remove_actor_clears_its_topic_and_handle_count_only_once`、`sync::handle::tests::concurrent_close_shares_confirmation_even_if_the_first_caller_cancels`、`discovery::backoff`、`iroh_endpoint`、`mdns`）；`verify.py l2`（`tests/management_it.rs` 含 `p2panda_high_level_active_publishes_while_its_passive_branch_is_inactive`、`tests/signaling_it.rs`）。
- **`p2panda-sync`**：
  - `Cargo.toml`（`+9 / -1`）：仅 `native-sqlite` 启用 `p2panda-store/sqlite` 与 `macros`，显式启用 `futures-channel/sink`，保持浏览器 WASM 图不依赖 SQLite；
  - `src/protocols/{mod.rs,log_sync.rs,topic_log_sync.rs}`（合计 `+399 / -232`，无线协议格式变更）：
    - `mod.rs`（`+60 / -0`）：新增 `PendingSend<M, C>` / `PendingFlush`，保证出站消息与完成计数在 `tokio::select!` 取消后可继续 `poll_ready` → `start_send` → `poll_flush`；
    - `log_sync.rs`（`+173 / -168`）：将串行 `Have`/`PreSync` 状态合并为并发双向 `ExchangeHave`/`ExchangePreSync`（避免 rendezvous 通道死锁），在 `Sync` 阶段使用 `PendingSend` 驱动发送与 `done_sent`/`done_received` 状态，饱和处理 `u32` 字节计数并通过借用操作正文统计发送字节（免拷贝）；
    - `topic_log_sync.rs`（`+166 / -64`）：初始同步出错时以 `now_or_never()` 非阻塞关闭 sink；live-mode 以 `PendingSend` 驱动发送/flush、在 flush 完成后累计指标、关闭或 flush 期间暂停新发送并允许在待发写入挂起时立即响应对端 `Close`。
  - **守护测试**：`verify.py l1`（`p2panda-sync --lib`，含 `pre_sync_keeps_operations_when_bytes_are_zero_or_exceed_the_wire_range`、`live_remote_close_does_not_wait_for_pending_write` 及 rendezvous 双向同步测试）；`cargo_cache.py` 的 `browser-wasm` 门禁。
- **`js-sys`**（冻结 `0.3.106`，绑定 `wasm-bindgen 0.2.129` ABI）：
  - `src/futures/{mod.rs,browser_queue.rs}`（`+11 / -2` 与 `+152 / -0`）：稀疏工作仍走微任务；连续就绪工作累计至 `10 ms`（`READY_WORK_BUDGET_MS = 10.0`）工作预算后，通过 `MessageChannel` 让出至下一宿主任务；
  - `src/lib.rs`（`+64 / -23`）：修正 `PromiseState<T>` 的 `From` 转换（改用 `fulfilled_value`/`rejection_reason` 直接取值，使 JS `null`/`undefined` 不触发 `Option::unwrap()` panic），并在 TypedArray 复制路径（`raw_copy_to_ptr_with_len`、`copy_to`、`copy_to_uninit`、`to_vec`、`initialize_copy_destination`）中先零初始化目标区间再按 `self.subarray(0, len)` 复制，防止缩放或重叠复制暴露未初始化内存或越界；
  - `Cargo.toml`（`+1 / -1`）：新增 `miocube-browser-executor` 特性并移除 `[lib]` 下的 `test = false` 以重新启用库单元测试。
  - **守护入口**：`rtk proxy python3 scripts/cargo_cache.py run -- test --locked --offline -p js-sys --lib`（含 `typed_array_copy_tests`）；`rtk proxy python3 scripts/cargo_cache.py quick --wasm` 与 `cargo_cache.py gate`（覆盖 `browser-wasm` / `browser-wasm-rtc-probe`）；`browser-probe/examples/browser_executor.rs` 提供队列调度专用 WASM 探针（旧的 `scripts/check_browser_executor.mjs` 已移除）；`rtk proxy python3 scripts/verify.py l3 --only browser` 用 Headless Chromium 验证浏览器集成（不单独断言 `10 ms` 调度预算）。


### netwatch — Android host interface inventory

- `src/interfaces/linux.rs`, `src/interfaces/netdev_impl.rs`: accept an in-process
  ConnectivityManager snapshot for state, default-route selection and local
  address enumeration on Android. A published empty snapshot is authoritative
  when disconnected; an unavailable snapshot restores the upstream probe.
- The host publishes actual interface names, indices when available and unicast
  address/prefix pairs, excluding its own VPN. State and its default interface
  are derived from the same snapshot. Linux, Windows and macOS retain their
  existing sources. No new dependencies.
