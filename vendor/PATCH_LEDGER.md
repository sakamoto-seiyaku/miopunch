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
| `netwatch` | `0.20.3` | `src/address_scope.rs`、`src/interfaces/linux/sane/snapshot.rs`、`src/udp/egress.rs`、`src/udp/traversal.rs` | [PATCH_NOTES.md](netwatch/PATCH_NOTES.md) |
| `portmapper` | `0.20.3` | 无独立文件（6 个原文件：`lib.rs` / `current_mapping.rs` / `mapping.rs` / `nat_pmp.rs` / `pcp.rs` / `upnp.rs`） | [PATCH_NOTES.md](portmapper/PATCH_NOTES.md) |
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
  - `src/portmapper.rs` / `src/socket.rs` / `src/endpoint.rs` / `src/endpoint/restricted.rs`：`PortmapperConfig` 支持三协议独立开关 `Enabled { upnp, pcp, nat_pmp }`（默认全开）与 `Disabled`；仅在绑定 IPv4 UDP 端口时启用后台热更新客户端（无 IPv4 UDP 时返回零开销 `Client::Disabled`）；暴露 `set_portmapper_config`、`set_portmapper_config_and_wait`（1s 有界等待）、`portmapper_status` 及受限关闭等待 `Client::deactivate_and_wait`。
  - `src/tls.rs`（`+28 / -2`）、`src/tls/misc.rs`（`+1 / -1`）：提供 `make_{client,server}_config_with_early_data`（受限端点禁用 0-RTT/early-data）、服务端优先 ChaCha20 套件协商，以及 `RustlsTokenKey` 显式筛选 32 字节 AEAD 密钥长度的 TLS 1.3 套件。
- **Endpoint、Connection、Hooks、QUIC 与路由注册（5 个原文件）**：
  - **IC29-01**：原生与浏览器在共享成员首拨中按不同对端共用八席；健康会话直接复用，同一对端的加入者不占新席。队列沿用原截止时间，最后一名等待者离开或本轮结束即释放。原生物理探测池仍独立限制实际出口。回归：`member_fusion::session::tests`、浏览器 `shared_browser_dials_wait_for_a_different_member_to_leave`。
  - **IC29-03**：原生首拨把获准的公共 relay、静态成员中继及 FIND 得到的成员中继放进同一两路拨号调度。FIND 并行，只交付候选；第二路从首次实际起拨错峰，赢家或原截止时间取消剩余拨号。备用信令窗口以首路起拨时已知候选为准，不因后续 FIND 延长。回归：`found_member_relays_share_the_public_relay_timeline`；纯公共 relay 的守护测试沿用 `route_stagger_uses_remaining_time_and_releases_losing_relay_slots`。
  - **R19-03**：原生与浏览器共享端点在 [`member_fusion/session.rs`](iroh/src/endpoint/member_fusion/session.rs) 按成员合并尚未交付的选择，仅弱引用最新连接。128 是清理失效项的阈值，不限制存活成员数；独立端点仍按有界队列背压。回归：`member_fusion::session::tests::shared_accept`、`scripts/verify.py` 的浏览器双向 Ping。
  - **R11-W3**：[`member_fusion/session.rs`](iroh/src/endpoint/member_fusion/session.rs) 统一管理共享首拨、加入与取消、候选计数、完成清槽和唤醒。入站候选未决时，原生端立即返回 `PermissionDenied`，浏览器等待入站结果或调用期限。回归：`member_fusion::session::tests`、`transport_it::member_building`、`signaling_it::member_standby`。
  - **R8-W2**：[`src/endpoint/restricted.rs`](iroh/src/endpoint/restricted.rs) 在准入前记录 `ControlConnection::initial_carrier`，不拿后续选路替代初始联系载体。`ControlHandle::qualify_permitted_data_path` 在端点内选择获准路径并绑定地址确认；仅原连接存活且已观察的路径消失时报告退役。成员准入复核原资格后才能在同一截止时间内重选并取得新 ACK。地址改变、许可拒绝和连接关闭不触发重选；控制专用分支不交付业务句柄。
  - `src/endpoint.rs`（`+115 / -24`）、`src/endpoint/connection.rs`（`+96 / -40`）：挂载 `RestrictedEndpoint`（禁 TLS 0-RTT、准入前拦截业务流暴露、暴露 `relay_statuses()` 透传非 Home 中继状态与鉴权拒绝原因）、`AttemptContext`（每次拨号独立的 bootstrap 路由、绝对截止时钟与取消令牌）与 `close-on-drop` 准入守卫，并委托扩展方法至 `src/endpoint_miocube.rs` / `src/connection_miocube.rs`。
  - `src/endpoint/hooks.rs`（`+16 / -2`）：新增默认方法 `EndpointHooks::before_connect_with_context`，经 `DynEndpointHooks` / `EndpointHooksList` 向钩子透传每次连接尝试上下文。
  - `src/endpoint/quic.rs`（`+31 / -1`）：增加 `with_active_connection_id_limit`、`with_congestion_control`（默认接管 `iroh_relay::quic::CongestionControl` BBRv3）及对应 builder 配置入口；每路径 MTU 提示优先通过 `PoolSocket::pinned_interface_for_noq_socket` 查询 `netwatch::egress_udp_payload_cap_for_interface`，缺省回退至 `egress_udp_payload_cap`。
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
  - **多 VPN 路由感知与物理旁路探测**：`remote_state/connection_routing.rs`（`observe_bound_address_with_interface`）与 `remote_state/miocube_ext.rs`（`PathSelectionContext::classify_path_scope`）接入实时出口路由判定 `classify_routed_path_scope`；`remote_state/member_udp.rs` 在任意未建立 `PrivateLan` 直连的活跃路径（含非发夹 `Public`、`HairpinPublic`、`Overlay` 与直连 TCP）下保留有界 `PrivateLan` 升级重试（`PRIVATE_LAN_UPGRADE_MAX_ATTEMPTS = 4`，`Overlay` 后续探测仍仅限 `only_hairpin_public`）；`remote_state/miocube_ext.rs` 提供连接级 `ensure_physical_bypass_socket` / `maybe_open_physical_bypass_path`（每连接每地址族至多 1 个、IPv4／IPv6 合计至多 2 个接口绑定物理旁路 `PoolSocket`，并纳入本连接 QNT `ADD_ADDRESS` / `REACH_OUT` 公告与双向回打洞），`socket/miocube_ext.rs` 为 `UdpTraversalLease` 接入物理源接口绑定及 `PermissionDenied` 回退。守护测试：`iroh --lib`（`member_udp::tests::hairpin_public_keeps_overlay_private_lan_retries_and_enhanced_fallback_active`、`member_udp::tests::non_hairpin_public_under_corporate_vpn_upgrades_to_late_private_lan_via_physical_bypass`、`physical_bypass_interface_valid_evicts_down_tunnel_or_readdressed_nic`）。
  - **守护测试**：`tests/services_it.rs`（`unsplit_forwarding_requeues_frames_when_an_old_path_stalls_after_switch`）、`tests/transport_it.rs`（`path_maintenance`、`tcp_direct`）。
- **Transports：聚合调度、Custom、IP 与 Relay（5 个原文件）**：
  - `src/socket/transports.rs`（`+383 / -313`）：衔接 `src/socket/transports_miocube.rs`，维护动态 GSO、本地套接字标识与多传输分派。
  - `src/socket/transports/custom.rs`（`+203 / -0`）：新增 `CustomEndpointShutdown` 及 `CustomSender` 生命周期、网络变更和建连钩子。R12-09：`path_qualification` 按原连接与地址返回 `CustomPathQualification`（不限制、禁止、仅验证、共享可用、独占可用）。Noq 的包准入与业务数据调度分别实时复核，建连和物理收发独立判断。回归：`tests/rtc_it/rtc_path_qualification.rs`。
  - `src/socket/transports/ip.rs`（`+130 / -16`）与 `src/socket/transports/ip/pool.rs`：接入 `SocketPool`、`poll_send_observing`（QAD 确认提交与 GSO 计数）、`max_transmit_segments_for` 与 `local_addr_for`；新增按接口绑定的 `SocketPool::bind_on_interface`、`IpTransport::bind_pool_with_interface` 与进程级 `PoolSocket::pinned_interface_for_noq_socket` 索引映射。
  - `src/socket/transports/relay.rs`（`+305 / -92`）、`src/socket/transports/relay/actor.rs`（`+629 / -142`）（保留 `RelaySendRoute` 说明）：经核验上游 `iroh 1.6.0` 的单中继满队列隔离在出站队列满时直接丢弃报文，不满足 MioCube 多中继并行 QUIC 多路径下「单路满队列返回 `Poll::Pending` 施加按路背压且不阻塞健康中继，并在路由取消时精确释放预留槽位与监听中继不可用状态」的不变量；本地保留 `RelaySendRoute` 钩子，底层沿用上游 `Relay v3`。
  - **纯信令 `iroh-relay` 物理隔离、Bearer `auth_token` 热重载与多 IP 观测采样**：`socket.rs`、`socket/mapped_addrs.rs`（`CustomMappedAddr` 透传 `transport_id` 供 `noq-proto` 识别 `miortc` 路径）、`transports/relay.rs`、`relay/actor.rs` 允许 `DataRelay || Signaling` 中继驻留/发包并在 `RelayMap` 变更（含 `RestrictedEndpoint::remove_relay`）时主动比对 `RelayConfig.auth_token` 触发断线重鉴权及非 Home 中继 `RelayStatus` 透出；`endpoint/member_fusion/{dial.rs,bootstrap.rs}`、`endpoint/member_fusion.rs` 与 `remote_state/miocube_ext.rs` 将 `!allows(DataRelay) && allows(Signaling)` 的 `RelayUrl` 分流进 `restricted` 控制引导桶（含 `member == None` 路径的 `DataRelay` 双层阻断），并在 `commit_data_path` 切入直连/数据中继后立即排干关闭纯信令中继路径；`socket/stun.rs` 与 `net_report/{mod.rs,reportgen.rs}` 支持单观测域名解析最多 2 个不同 Anycast `IpAddr` 并按不同远端 `IpAddr` 去重对称 NAT 样本。
  - **守护测试**：`iroh --lib`（`relay_pending_cancelled_actor_reservation_keeps_the_other_route`、`relay_pending_preserves_first_transmit_and_cancelled_queue_slot`、`endpoint::nat_execution::tests`、`endpoint::nat_selector::tests`）、`tests/signaling_it.rs`（`member_relay`、`a_refused_relay_candidate_can_recover_on_the_original_session`、`relay_signaling_only`）、`tests/transport_it.rs`（`https_observation`）。

### 2. `iroh-relay` (`1.6.0`)
- **上游已有**：`vendor-upstream` 的 `src/client.rs` 已按 `Relay Protocol v3` 对挑战签名绑定中继 URL。该行为随上游协议保留，不计为本地策略。
- **本地补丁**：
  - `src/quic.rs`、`src/server.rs` 和 `src/main.rs` 为 QAD 提供默认 BBRv3 的拥塞控制配置，保留 `sender_context`、`QuicClient::bind_client` 显式本地 socket 复用与 Initial SNI 分片设置；
  - `src/client.rs`、`src/relay_map.rs` 提供 `ObservationDialAddresses`（可分别覆盖 IPv4/IPv6 探测目标而保持 URL 身份），并在 `RelayConfig` 的 `PartialEq`/`Debug` 中对 `auth_token` 做热更新对比与脱敏掩码保护；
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

- **M1-06 · 成员流准入**：iroh 的 `member_fusion/stream.rs`、`connection_miocube.rs` 经 noq `miocube_ext.rs`、`connection.rs` 在 noq-proto `streams/mod.rs` 原子分配双向流。普通流留两席、维护流留配对末席；仅两席且本端无存活双向流时允许首项业务，不扩大发布窗口。`member_fusion.rs` 分队交付。回归：`bidi_control_reserve_preserves_zero_and_dynamic_application_capacity`、`maintenance_and_pairing_progress_with_ordinary_admission_saturated`。
- **M1-07 · DATAGRAM 换路**：noq-proto `connection/{mod.rs,datagrams.rs}` 在入队、黑洞降级与判断可发前共用含上界的载荷预算。预算收缩时两队只清除超限帧，返还容量并唤醒阻塞写者。回归：`smaller_path_and_black_hole_reconcile_both_turns_before_packetization`。
- **可撤回的 VN DATAGRAM**：noq-proto 独立维护 High 与带 tag 的 Normal FIFO；Normal 最多占发送预算的一半，两队都有积压时最多连发 8 个 High。noq 和 iroh 透出 `send_normal_datagram_wait` 与 `purge_datagrams_by_tag`；撤回只影响本连接尚未组包的同 tag Normal 帧，同时释放容量并通知等待方。
- **子基线（`< 1200B`）PLPMTU 防塌陷与 `miortc` 路径级硬顶（`1160B`）**：`noq-proto/src/{config/transport.rs,connection/mtud.rs,connection/miocube_ext.rs,connection/mod.rs,connection/paths.rs}` 将子基线阶梯细化为 `SUB_BASE_PLPMTU_STEPS = [1152, 1056, 960, 768, 548]`；`MtuDiscovery` 维护实证低顶 `proven_sub_base_cap`，未实证时稳态黑洞回退不低于 `1200B`；`PathChallengeLost` 须连续超时 `prior_losses >= 2` 才逐步下探且不污染记忆，仅在收到 `PATH_RESPONSE` 时经 `confirm_sub_base_cap` 确认并写入 `LOW_MTU_TUPLE_TTL = 120s` 的元组低 MTU 记忆，上探恢复至 `>= 1200B` 或网络变更时清除；针对 WebRTC `CustomAddr`（`TRANSPORT_ID == 0x6d696f727463` `"miortc"`）按路径自动施加 `set_initial_cap(1160, 1100, true)` 硬上界以规避外层 `dcSCTP` `1191B` 分片膨胀，原生 UDP/TCP 路径保持 `1452B` 上探不受影响。守护测试：`noq-proto --lib`（`mtud::tests::*`、`connection::tests::sub_base_path_challenge_loss_never_records_unverified_and_confirms_on_response`）、`tests/rtc_it.rs`（`rtc_trickle_ipv6_mtu`）。

### 4. `netwatch` (`0.20.3`)、`portmapper` (`0.20.3`)、`swarm-discovery` (`0.6.6`)
- **`netwatch/src/{lib.rs,address_scope.rs,ip.rs,interfaces.rs}`**：`interfaces.rs` 为 `+115 / -13`（已达 `< 350` 行薄钩子目标），地址分类引擎已抽至旁路模块 `src/address_scope.rs`（`PrivateLan → Public → Overlay` 优先级、虚拟网桥和隧道识别）。`netwatch/src/interfaces/{linux.rs,linux/sane/snapshot.rs,netdev_impl.rs,wasm_browser.rs}` 统一接口快照入口，`netdev_impl::home_router` 强约束默认网关与本机 IPv4 同网卡同子网并排除隧道、无默认网关虚拟网桥及已注册虚拟接口/IP；`netwatch/src/{netmon.rs,netmon/actor.rs,netmon/linux.rs}` 按快照更新接口状态；`netwatch/src/{udp.rs,udp/egress.rs,udp/traversal.rs}` 保留 `UdpSocket::poll_send_datagram` 的逐包 TTL／源地址控制与旁路接口绑定／出口判定模块。
  - **守护测试**：`verify.py l1`（`netwatch --lib` 的 `address_scope::tests` 与 `interfaces::netdev_impl` 的 `test_is_advertisable_v6`、`home_router_from_interface_prefers_same_subnet_and_rejects_virtual`）。
- **实际 UDP 出口**：netwatch 在提交前复核目的、源及系统路由所选接口（Linux RTM_GETROUTE / Windows GetBestRoute2）；Windows 路径通过零堆分配的 8 槽 2s TTL `RouteVerdictCache` 按 `(epoch, local, dst_ip, source)` 缓存路由判定并采用 MRU 提升/LRU 淘汰，在排除代次 `virtual_network_exclusion_epoch()` 变更时即时失效且拒绝读写旧代次判定；iroh 主 socket、池化探测、显式源 STUN/重传和 QAD 共用排除策略。Pending 恢复后重新判定，单路径拒绝不关闭共享 endpoint。守护测试：`netwatch --lib`（`udp::tests::route_verdict_cache_hits_within_ttl_and_expires_at_boundary`、`udp::tests::route_verdict_cache_invalidates_immediately_on_epoch_change`、`udp::tests::route_verdict_cache_avoids_multi_destination_thrashing_and_evicts_lru_past_capacity`）。
- **多 VPN 路由感知、Windows 默认路由与接口绑定出口**：`netwatch/src/interfaces/windows.rs` 改用 `GetIpForwardTable2` 解析默认路由（取代失效的 WMI `Win32_IP4RouteTable.Name`，按活跃度 → 有效跃点 → IPv4 优先选路）；`netwatch/src/interfaces/netdev_impl.rs` 允许携带默认路由的虚拟网桥（如 `vEthernet (bridge)`）保留 `HomeRouter` 端口映射资格，仍拒绝隧道与无默认网关虚拟网桥；接口绑定 FFI、Windows 别名／驱动描述（`MIB_IF_ROW2.Description`）检查、`UdpEgressRoute`／`UdpEgressVerdict`、`resolve_udp_egress`／`resolve_udp_egress_verdict` 与 `egress_udp_payload_cap_for_interface` 抽离至旁路模块 `netwatch/src/udp/egress.rs`，`netwatch/src/udp.rs` 仅保留 `BindOptions::bind_interface` 薄钩子与 `AtomicU32` `pinned_interface_index`（禁存 `Some(0)` 并在 `rebind()` 时刷新 Linux `ifindex`）；`netwatch/src/address_scope.rs` 新增 `State::classify_routed_path_scope`（命中 `Excluded` 出口或已排除绑定网卡时 fail-closed 为 `Overlay`，且允许显式物理绑定在重叠 VPN TUN CIDR 下保持 `PrivateLan`）与隧道劫持私网时的物理旁路选口 `State::physical_bypass_for_tunnel_routed_private`（仅在明确路由至活跃非排除隧道时触发，支持重叠 VPN TUN CIDR，对 `Excluded`/`Unknown` 零旁路）。守护测试：`netwatch --lib`（`interfaces::netdev_impl::tests::select_windows_default_route_prefers_active_then_lowest_metric_then_ipv4`、`interfaces::netdev_impl::tests::windows_default_route_join_skips_sourceless_vpn_ipv6_blackhole_and_returns_wifi_guid`、`interfaces::netdev_impl::tests::home_router_from_interface_prefers_same_subnet_and_rejects_virtual`、`udp::tests::pinned_interface_bind_and_egress_fail_closed_on_exclusions`、`address_scope::tests::routed_path_scope_and_physical_bypass_handle_multi_vpn_and_bridges`、`address_scope::tests::vpn_tun_overlapping_rfc1918_prefix_preserves_pinned_lan_and_physical_bypass`）。

- **`portmapper/src/{lib.rs,current_mapping.rs,mapping.rs,nat_pmp.rs,pcp.rs,upnp.rs}`**：
  - `src/lib.rs`：默认启用 UPnP/PCP/NAT-PMP 三协议并按 `PCP → NAT-PMP → UPnP` 严格优先级执行同轮探测与回退；禁用协议零发包；支持运行期 `update_config` / `update_config_and_wait` 热切（无关开关不中断租约、禁用当前协议立即并行释放并切换、全关清状态静默）；`NetworkChanged` 递增 `network_epoch` 并清空 `full_probe`/在途任务；`ip_and_gateway` 移除 `127.0.0.1` 回退并统一校验外网 IPv4 合法性；保留 `Client::deactivate_and_wait`；
  - `src/current_mapping.rs` / `src/mapping.rs`：修复 `CurrentMapping::poll` 中 `waker.will_wake` 反转条件，并暴露 `MappingProtocol` / `CurrentMapping::active_protocol`；
  - `src/nat_pmp.rs` / `src/pcp.rs` / `src/upnp.rs`：三协议统一拒绝非法或虚拟网段外网 IPv4；NAT-PMP 与 PCP 均拒绝 `lifetime_seconds == 0`（`Error::ZeroLifetime`）并保障 `half_lifetime` 合法；UPnP 绑定 `(local_ip, 0)` 仅 IPv4 SSDP、校验响应网关与默认网关一致、获取上限 4s / 释放上限 800ms。
  - **守护测试**：`portmapper --lib`（含 `protocol_priority_order_is_pcp_then_nat_pmp_then_upnp`、`all_disabled_config_stays_silent_with_zero_attempts`、`update_config_preserves_unrelated_lease_and_releases_when_disabled`、`network_changed_clears_full_probe_cache`、`upnp::tests::*`、`pcp::tests::*`、`nat_pmp::tests::*`）。
- **`swarm-discovery/src/{lib.rs,guardian.rs,receiver.rs,sender.rs,socket.rs,socket/ipv6_interfaces.rs,updater.rs}`**：沿用上游 `0.6.6` 的 `TTL=120` DNS-SD 与无默认路由容错；本地保留网卡热增删、跳过 `127.0.0.1`、按对端去重响应、IPv6 成员组 `ENOBUFS` 优先级驱逐和 `receive_scope`。注：上游 `examples/` 与集成测试 `tests/discovery.rs` 未迁入本地 vendor（`Cargo.toml` 置 `autotests = false`）。
  - **守护测试**：`verify.py l1`（`swarm-discovery --lib`，覆盖 `guardian.rs`、`lib.rs`、`sender.rs`、`socket.rs`、`socket/ipv6_interfaces.rs` 单元测试，以及 `miocube-mdns --lib`）。

### MIO-76 + MIO-75 · 跨网打洞、IPv4/IPv6 MTU、路径升级、主 Socket H3 观测与多播收敛

- **`noq-proto`（`src/connection/{mtud,miocube_ext,mod,spaces,paths,packet_builder}.rs`、`src/congestion{,/bbr3/mod}.rs`）**：
  - `query_local_egress_cap` / `query_local_egress_cap_all` 与 `MtuDiscovery::set_local_egress_cap` 改为双向有效（不再丢弃 `cap >= 1200B`，避免 `NlMtu=1400` 网卡发出 `1389B` 触发 `WSAEMSGSIZE`）；
  - IPv6 全面禁止子基线（`< 1200B`）PLPMTU 降阶与镜像（遵循 RFC 8200 / RFC 9000）；IPv4 `next_off_path_response_pad_size` 收紧至连续 4 次失败才下探，保留 120s 实证低顶缓存与 60s 周期上探恢复；
  - `SentPacket.is_mtud_probe` 与 `InFlight::non_probe_ack_eliciting` 将纯 MTUD 探测与业务 ACK 挂起解耦（防止未选中副路探测制造假 `suspect_paths` 死锁 6s 回收）；
  - `on_transmit_msg_too_big` 在 `on_msg_too_big` 之前先撤回纯 MTUD 探测包，并修补 `Bbr3::on_packet_discarded` 递减 `in_flight` 避免幽灵拥塞与负计数。
  - **守护测试**：`noq-proto --lib`（`mtud::tests::*`、`bbr3::tests::*`、`connection::tests::*`）。
- **`iroh`（`src/socket/remote_map/remote_state/{connection_routing,miocube_ext,member_udp}.rs`、`src/endpoint/member_fusion/direct.rs`、`src/socket/{stun.rs,../socket.rs}`、`src/endpoint{,_miocube,/restricted}.rs`）**：
  - 命名结构体 `AckedCustomTransports { direct_custom, member_relay_custom }` 与 `MemberPathPolicy` 四独立谓词（`is_direct_custom`、`is_member_relay_custom`、`is_member_direct_path`、`is_member_managed_path`），防止 `member-relay` 误归类为 `member_direct` 或绕过 `has_fresh_ack`；
  - 未选中副路不再因假 `suspect` 被 `retained_for_recovery` 死锁 6s `close_secondary_ip`；`schedule_verified_direct_redials` 在已有同级或更优直连路径时抑制 `business_reopened` 触发 30s Direct TCP 乒乓；
  - 完整打通 `Overlay → Public` 8 门控（含 `DirectPaths` 非 Overlay 直连判定、`ScopeUpgradeGates::compute`、`public_upgrade_attempts` 独立上限 4、`MemberUdpProbes::is_secondary_suppressed` 在任意健康 `best_healthy_udp_scope`——含 RTT > 10ms 广域网 `Public` / `PrivateLan`——下持续抑制已回收/跨 scope `Overlay` 重探与 QNT 交换，`known_targets` 双端拦截更劣 `Overlay`/同族 `Public` 与非升级 `explicit` 重试，Server `may_answer_balance_probe`、客户端 `secondary_close_is_scope_mismatch`）；
  - 主 UDP socket H3 观测与发布原语 `Endpoint::exchange_main_socket_h3` / `RestrictedEndpoint::exchange_main_socket_h3`（经 `ip_binding_for` + `QadSubmission::on_socket` 绑定真主 UDP 端口，独立精简 `TransportConfig` `uni=8`/`bidi=4`/`idle=5s`/无 multipath/QNT，`H3ExchangeGuard` 保活 3 条 client uni stream 与 server `RecvStream` 至 `0x0100` 关闭后防 `0x103`/`0x104`）及 `Endpoint::publish_main_socket_observation` / `RestrictedEndpoint::publish_main_socket_observation`（按族合并外网地址与 `mapping_varies_by_dest` 写入 `net_report` / `udp_observation` 并保留另一族观测与 QAD/STUN 兜底）；新增 `replace_observation_servers` 支持 `explicit_qad_servers == true` 策略热刷新；`socket.rs` 仅在 `LinkChangeMajor` 时刷新端口映射。
  - **守护测试**：`iroh --lib`（`member_udp::tests::*`、`main_socket_h3`、`dynamic_relay_updates_sync_implicit_observation_servers_only`）、`tests/transport_it.rs`（`https_observation`）。
- **`netwatch`（`src/interfaces.rs`、`src/interfaces/{windows,netdev_impl,linux,bsd}.rs`、`src/address_scope.rs`）**：
  - `Interface` 统一携带 `IFF_RUNNING`（`is_running`）与 `MIOCUBE_IFF_LAN_GATEWAY`（`has_lan_gateway`），提供 `lan_multicast_interface_eligible`；
  - `State::from_interfaces` 提纯 `have_v4`/`have_v6`（排除 MioCube TUN、非默认路由隧道与无默认网关接口）；`physical_regular_ips()` 纳入带默认路由或 LAN 网关的 `VirtualBridge`（修复 `MAIN` `vEthernet (bridge)`）；
  - `windows.rs` 与 `netdev_impl.rs` 按 `interface_index` 在 `netdev_impl::get_state()` 中调用 `select_windows_default_route_interface` 关联返回 GUID 并支持 `home_router` 回退，杜绝 VPN 黑洞 `::/0` 劫持默认路由与别名/GUID 错配。
  - **守护测试**：`netwatch --lib`（`address_scope::tests::*`、`interfaces::netdev_impl::tests::*`）。
- **`swarm-discovery`（`src/{lib,guardian,receiver,sender,updater}.rs`）& `portmapper`（`src/lib.rs`）**：
  - `swarm-discovery` 稳态轮询降频至 `30s`（仍低于 `120s` TTL），新增 `DropGuard::{replace_addrs, shutdown}` 与 `sender.rs` `TTL=0` Goodbye 广播（RFC 6762 §10.1）及 `receiver.rs`/`updater.rs` 的 `TTL=0` Goodbye 即时过期处理；配合 `crates/miocube-mdns` 差量缓存与 `30s` 冷却防 mDNS 多播风暴；
  - `portmapper` 增加 `UNAVAILABILITY_TRUST_DURATION`（`300s`）协议不可用缓存（`NetworkChanged` 与 `update_config` 立即失效），消除无 UPnP/NAT-PMP 网关环境下的周期 SSDP/PMP 重探。
  - **守护测试**：`swarm-discovery --lib`、`miocube-mdns --lib`、`portmapper --lib`。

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

## Wave 1 · Lane 2 — transport handoff

Paths below are relative to `vendor/`: **I** = `iroh/src`, **M** = `iroh/src/endpoint/member_fusion`, **A** = `iroh/src/socket/transports/relay/actor.rs`, **R** = `iroh-relay/src`, **S** = `swarm-discovery/src`. Lines refer to the Wave 1 working tree.

| Finding | Status | Implementation, focused test or remaining owner |
| --- | --- | --- |
| R2P1-01 | PARTIAL_FOUNDATION_FOR_WAVE2 | `netwatch/src/udp.rs:26,102,271,1708`: Linux sender reuses netlink socket and scratch, verifies sequence and exclusion epoch. Live route/name lookup remains synchronous on Linux/Windows: no authoritative physical pin or safe positive cache. |
| R2P1-02 | IMPLEMENTED | `netwatch/src/udp.rs:1419,1726`: single read guard, repair outside it, receive failure injected after readiness. |
| R2P1-04 | IMPLEMENTED | `A:469,594,602,620,1142,1984`: staged FIFO head, 3 s packet age across reconnects, 60 s non-home idle measured from real demand. |
| R2P1-05 | IMPLEMENTED | `I/socket/mapped_addrs.rs:345,365,402`, `I/socket/remote_map.rs:102,237`, `I/socket/miocube_ext.rs:901,2115`, `I/socket/transports_miocube.rs:552`: exact-generation two-way retirement, no source-less retry of retired mappings. Core MID1 sender implements the callback; map test cycles 10,000 keys. |
| R3P1-03 | IMPLEMENTED | `R/server/clients.rs:49,65,164,249,340`, `R/server/client.rs:219,471`: weak bidirectional edges span duplicate promotion, unlink on last disconnect, recheck generation before notification. |
| P1-05 | IMPLEMENTED | `I/socket/remote_map/remote_state/miocube_ext.rs:8,19,1251`: keep scoring; skip healthy member PING only with current ACK and exact return evidence. Idle window capped by heartbeat; active interval unchanged. |
| P1-06 | PARTIAL_FOUNDATION_FOR_WAVE2 | `I/socket.rs:786`, `I/net_report.rs:304`, `I/net_report_qad.rs:26,137,224`: periodic explicit maps stagger extra stations 100 ms and stop per family after two fresh independent successes. Cold resampling retained: unchanged observer values lack a new observation timestamp; no HTTPS substitution. |
| P1-12 | PARTIAL_FOUNDATION_FOR_WAVE2 | `I/endpoint/connection.rs:1088,1113,1776`: atomic head and bulk recall; scheduler must trim its ledger under the revocation fence. |
| P1-13 | PARTIAL_FOUNDATION_FOR_WAVE2 | `I/endpoint/connection.rs:1088,1097,1776`: owned immediate try and concrete pressure wait. Wave 2 owns writer cancellation, burst and desktop payload transfer. |
| P1-15 | PARTIAL_FOUNDATION_FOR_WAVE2 | `I/socket/transports_miocube.rs:78,275`, `I/socket/transports.rs:1377`: minimum over eligible senders, rechecked on submit. TCP must advertise its batch limit and enforce byte credit and write-time exclusions. |
| P1-20 | PARTIAL_FOUNDATION_FOR_WAVE2 | `I/endpoint/restricted.rs:1799`, `M/direct.rs:736,1425`, `M/session.rs:1144,1179,1378`, `M/udp/execute.rs:479`: await exact Noq proofs, path changes and original grace. Unstarted probes and stalled-session checks still have timer fallbacks; TCP readiness is external. |
| P1-23 | IMPLEMENTED | `M/udp.rs:610,673,790,989,1442`, `I/socket/network.rs:138`: pace before resolving and after reservation, wake on binding loss, reject unneeded responder work; plan-only bypass retained. |
| P2-07 | PARTIAL_FOUNDATION_FOR_WAVE2 | `I/endpoint/connection.rs:1108,1113,1776`: live backlog and multi-tag purge; scheduler owns fragment-group retirement. |
| R2P1-11 | PARTIAL_FOUNDATION_FOR_WAVE2 | `S/sender.rs:41,49,319`, `S/updater.rs:33`, `S/guardian.rs:83,150`, `S/lib.rs:431`: pinned timers, 4 fast rounds then 2τ plus jitter for quiet interactive swarms; below legacy 3τ expiry. Link changes refresh; lookup owner must call refresh on demand. |
| R2P1-13 | IMPLEMENTED | `I/socket/transports/relay.rs:118,547,670`, `I/socket/transports.rs:1089`, `A:864`, `R/protos/relay.rs:486,1014`, `R/client/conn.rs:161`: one prefix-ready frame after credit; unique receive payloads move to Noq, shared payloads use scratch. |
| R3P1-04 | NO_CHANGE_NEEDED | `p2panda-sync/src/protocols/log_sync.rs:97` is per-page and cannot attest durable application. REPL negotiation, anchor, digest, applied frontier, legacy fallback and final settlement belong in core replica_snapshot and the native caller. |
| R3P1-06 | IMPLEMENTED | `A:87,724,1009,2010`, `R/server/client.rs:359,374,456`: alternating client I/O, eight-frame batches, rotating server read/packet/control. Reverse latency under load remains unmeasured. |
| R3P1-07 | IMPLEMENTED | `A:111,469,2023,2792`: reset only after established uptime ≥15 s; attachment check interrupts backoff without clearing streak. |
| R3P1-08 | IMPLEMENTED | `netwatch/src/netmon/actor.rs:61,97,186`: 250 ms quiet deadline, 1 s batch cap, immediate explicit refresh. |
| R3P2-02 | PARTIAL_FOUNDATION_FOR_WAVE2 | `I/endpoint/connection.rs:1097,1108,1776`: per-admission frame ceiling and drain counters. Scheduler must provide flow fairness, aggregate credit and latency/goodput validation. |
| R3P2-03 | PARTIAL_FOUNDATION_FOR_WAVE2 | `I/endpoint/member_fusion.rs:1625,1630`, `M/activity.rs:189,206,220`, `M/session.rs:1378`: 5 s renewable finite-standby lease; VN owner must record authorized data only and clear on withdrawal. |
| P1-25 | PARTIAL_FOUNDATION_FOR_WAVE2 | `I/endpoint/member_fusion.rs:245`, `I/endpoint/restricted.rs:185,315`, `M/udp.rs:754,1409,1425`: watch binding and effective authority, check again at completion. Existing providers keep 10 ms fallback until they cover both membership and observer permissions. |
| P1-26 | PARTIAL_FOUNDATION_FOR_WAVE2 | `I/socket/remote_map/remote_state.rs:1397`, `I/socket/remote_map/remote_state/connection_routing.rs:197`, `I/socket/remote_map/remote_state/miocube_ext.rs:2838`, `I/endpoint/connection.rs:1735`: cached observation identity and close callback. Core selector owns sharding, close removal and missed-close sweep. |
| P1-30 | PARTIAL_FOUNDATION_FOR_WAVE2 | `M/udp.rs:226,238,1457`: weak slots retain live mutual exclusion; contact expiry belongs to src/resources.rs. |
| R2P1-18 | PARTIAL_FOUNDATION_FOR_WAVE2 | `I/socket.rs:986`, `I/socket/transports.rs:261,1346`, `I/socket/transports/custom.rs:38`: endpoint supplies monitor before bind. TCP must retain both watchers and use the initial snapshot. |
| R2P1-19 | DEFERRED_WITH_REASON | `p2panda-net/src/codec.rs:67,99` is outside Lane 2's whitelist. The codec and ControlExchange adapter must agree on payload-only framing. |
| R2P1-20 | IMPLEMENTED | `portmapper/src/lib.rs:229,496,747,759,932,943`, `I/portmapper.rs:80`, `I/socket.rs:765`: jittered acquisition backoff capped at 240 s, per-service protocol and source/gateway/port reset, off-worker gateway snapshot; renewal bypasses cooldown. |
| R3P1-09 | IMPLEMENTED | `M/activity.rs:20,175,395,467`, `M/session.rs:1378`: stable weak enrollment, constant-time enrolled check completion, unlink on activation/end and pressure-only pruning. |
| WaveB1 | IMPLEMENTED | `I/endpoint/restricted.rs:712,1441` (`relay_statuses()`), `I/endpoint/member_fusion.rs:1745` + `M/udp.rs:345,688` (`reset_punch_cooldown()`), `I/net_report/reportgen.rs:773,832` (cross-family DNS `continue`), `I/socket/stun.rs:735` (`tracing::debug!` replaces `eprintln!`). |
| P1Tail | IMPLEMENTED | `I/endpoint_miocube.rs:83` (`RelayResourcePolicy::with_signaling_priority`), `I/endpoint.rs:2156` (`RelayStatus::is_connecting`), `I/net_report/options.rs` + `I/net_report.rs:594,673,753` (group-first `select_preferred_relay` + poison-safe lock), `I/socket.rs:1016` (`initial_home` signaling rank), `I/socket/transports/relay/actor.rs` (`HOME_FAILOVER_COOLDOWN = 30s`, `failed_homes` hysteresis, never demote connected/connecting higher-priority home), `I/endpoint/member_fusion/dial.rs` (`MemberDialOptions::with_contact_lookup` wired into `RelayPacing::contact_ready()`), `I/socket/mapped_addrs.rs:380` (poison-safe locks). |

### Lane 2 public API additions

```rust
// iroh::endpoint::Connection<T: ConnectionState>
pub fn try_send_datagram_non_evicting(&self, data: Bytes, normal: Option<(u64, std::num::NonZeroUsize)>) -> Result<(Option<Bytes>, Option<u64>), SendDatagramError>
pub fn send_normal_datagram_wait_bounded(&self, data: Bytes, tag: u64, max_pending: std::num::NonZeroUsize) -> SendDatagram<'_>
pub fn normal_datagram_backlog(&self) -> (Option<u64>, usize, usize, u64)
pub fn purge_datagrams_by_tags(&self, tags: &[u64]) -> usize

// Native iroh::endpoint::MemberConnection
pub fn record_vn_activity(&self)
pub fn clear_vn_activity(&self)
// Native MemberFusionAdmission; default None, watch = tokio::sync::watch
fn udp_authorization_revision(&self, _connection: &Connection) -> Option<watch::Receiver<u64>>

// iroh::endpoint::transports::{CustomTransport, CustomSender, ConnectionPathSelector}, respectively
fn bind_with_network_monitor(&self, config: &crate::endpoint::PortmapperConfig, policy: &crate::endpoint::RelayResourcePolicy, _monitor: &netwatch::netmon::Monitor) -> io::Result<Box<dyn CustomEndpoint>>
fn mapping_created(&self, _addr: &CustomAddr, _retire: Box<dyn FnOnce() + Send + Sync>)
fn connection_closed(&self, _observation_generation: usize)

// iroh_relay::protos::relay
pub struct PreparedDatagrams { /* private fields */ }
pub fn new(dst: EndpointId, ecn: Option<noq_proto::EcnCodepoint>, segment_size: Option<NonZeroU16>, contents: &[u8]) -> Self
pub fn datagrams(&self) -> &Datagrams
// New outbound-only ClientToRelayMsg variant:
Prepared(PreparedDatagrams)

// portmapper::Client
pub fn network_changed(&self)
// swarm_discovery::DropGuard
pub fn refresh(&self)
```

- Try with `None` for high or `Some((tag, limit))` for normal. First result field: `None` admitted; `Some(original)` blocked. Second: oldest pending normal tag under the same lock. Poll the Noq wait with `poll_with_oldest` for the corresponding admission watermark. Backlog = head, frames, charged bytes, wrapping packetized payload bytes. Retire only the prefix before the head in admission order; purge returns removed normal frames.
- Monitor binding defaults to the previous portmapper-aware bind. Subscribe to `interface_state()` and `network_activity()`. Mapping and selector callbacks default to no-op. Only the owning carrier retains retirement until paths and sends drain. Close identity is `QualifiedRound::identity().0`, not `stable_id()`.
- Verification: `rtk proxy rustfmt --edition 2024 --check` and `rtk git diff --check --` passed for Lane 2. Compilation, unit tests and performance measurements await the shared integration run.

### MIO-81 · PhysicalPreferred 物理旁路泛化、非信令 Home Relay 抑制、PTO 滞回防抖与冗余路径 GC

- **`netwatch/src/address_scope.rs`**：新增 `State::physical_bypass_for_tunnel_routed_direct` 与 `State::source_routed_physical_bypass_works_for_direct`，将物理旁路选口从仅 `PrivateLan` 泛化至 `PrivateLan | Public`（IPv4 及 Global IPv6，为 `Public` IPv6 过滤掉 ULA 源地址）；保留旧 `*_private` 方法向后兼容。守护单测：`address_scope::tests::physical_bypass_for_tunnel_routed_direct_supports_public_v4_and_v6_and_skips_ula`。
- **`iroh/src/socket.rs`、`socket/stun.rs`、`socket/remote_map.rs`、`socket/remote_map/remote_state.rs`、`remote_state/{member_udp,miocube_ext}.rs`**：将 `Socket::physical_egress_preferred: Arc<AtomicBool>` 贯通至 `RemoteMap` / `RemoteState` / `MemberUdpProbes` 与主 socket STUN/H3 观测（`EndpointInner::physical_bypass_source_for_observation`）。`PhysicalPreferred`（默认 `true`）下对被隧道劫持的 `PrivateLan` 与 `Public` 直连目标及主 socket 观测启用物理 NIC 源路由或每连接至多 2 个临时端口接口绑定 `PoolSocket`（避免固定监听端口 `AddrInUse`）；`StrictSystemTunnel`（`false`）完全禁用物理旁路并释放未用旁路 `PoolSocket`。守护单测：`member_udp::physical_preferred_vs_strict_system_tunnel_controls_public_and_private_bypass`。
- **`iroh/src/socket/miocube_ext.rs`、`socket/transports/relay/actor.rs`**：在 `HomeRelayWatch` 增加 `signaling_enabled: Arc<AtomicBool>`，`Socket::set_home_relay_signaling_enabled` 热切换同步唤醒 `RelayActor`。当 `!home_relay_signaling_enabled()` 时，启动不拨 `initial_home`、`on_network_change` 与重连循环清空并抑制常驻 `my_relay`（同时保留按需 `DataRelay` 的 `resolve_send_route`）；切回 `true` 后恢复 Home Relay 选路。守护单测：`actor::tests::home_relay_signaling_disabled_suppresses_home_residency_and_allows_toggle_and_data_relay`。
- **`iroh/src/socket/remote_map/remote_state.rs`、`remote_state/{miocube_ext,connection_routing}.rs`**：
  - 将 `MEMBER_DIRECT_ACK_STALL_MIN` 提升至 `1800ms`，并在 `evaluate_member_path_health` 中检查 `last_ack_received_at`（新鲜 ACK 推进时抑制瞬时 RTT 尖峰误判为发包停滞）；
  - 在 `ConnectionRouting::select` 接入 `apply_direct_downgrade_and_holddown_guard`（`ADR-0019` / `ADR-0026`）：健康 `P0 Direct`（`PrivateLan` / `Public`）严禁仅因 RTT 波动降级至 `iroh-relay` / `member-relay`，仅在真实发包停滞（`suspect`）、路径不可用或对端下发 `Backup` 时降级，并对同级/降级切换施加 `5s` 保持期（严格升级立即放行）；
  - 在 `MemberPaths` 跟踪 `direct_primary_stable_since`，当健康 `P0 Direct` 主路径无 PTO 稳定达 `DIRECT_PRIMARY_STABLE_GC_GRACE`（`18s`）后，客户端通过 `should_close_redundant_path` 回收冗余 `iroh-relay`、`member-relay` 及空闲次级直连 QUIC 子流（严格保护活跃业务/分流路径、候选租约、切换中/恢复保留路径及 `remaining_open_paths > 1` 不变量）。
  - 守护单测：`miocube_ext::overlay_public_upgrade_gate_tests::direct_path_holds_during_transient_rtt_spike_with_advancing_acks_and_stalls_after_floor`、`miocube_ext::overlay_public_upgrade_gate_tests::redundant_relay_and_member_relay_close_after_direct_stabilization_respecting_invariants`、`connection_routing::tests::p0_direct_vetoes_relay_downgrade_while_healthy_and_enforces_lateral_holddown`。
- **`iroh/src/endpoint/member_fusion{,.rs,/session.rs,/dial.rs}` & `PrimaryPathTier::DataRelay`（MIO-82 / MIO-87）**：
  - `MemberFusionEndpoint::supplement_in_flight_dial` 通过有界 `mpsc::channel(16)`（单次尝试上限 16 条）向在途 `Dial` 补充新到达显式路由，消除后台陈旧地址拨号阻塞前台新路由的竞态；守护测试：`tests/services_it.rs`（`native_service_parallel::udp_first_reply_keeps_the_started_tcp_round`）；
  - `MemberDialOptions` 新增 `with_relay_route_rank`（在 `schedule_relays` 统一对 `ExternalRelay` 与 `MID1` `MemberRelay` 按 `policy.data_relays` 0-based `rank` 排序并在首槽前排空就绪 `MID1` 候选）、`with_signaling_route_rank`、`with_restricted_immediate` 与 `with_contact_lookup_immediate`；
  - `connection_routing.rs` 将 `MemberRelay` 与 `ExternalRelay` 合并为对称 `PrimaryPathTier::DataRelay`，并由 `PathSelection::with_priority_upgrade` 放行任意方向的 `policy.data_relays` `rank` 升级跨越 5s 同级保持期。
- **分流／全局 VPN／旁路由 NAT66 下的三机直连收敛与稳态静默（`fix/netlab-3host-convergence`）**：
  - `netwatch/src/{interfaces.rs,interfaces/linux/sane/snapshot.rs,interfaces/netdev_impl.rs,address_scope.rs}`：候选枚举与物理旁路统一要求 `is_running()`（剔除 `NO-CARRIER` 断线虚桥）；将 Tailscale ULA（`fd7a:115c:a1e0::/48`）与主机前缀（`/32`+`/128`）镜像 Wintun 虚网卡归入 `Overlay`；Windows 弱主机全局 VPN 下对锚定物理网卡的 `Public` 对端保留 `AddressScope::Public`；
  - `noq-proto/src/connection/mod.rs`：`send_off_path_response` 对 QUIC `Client` 收到的 1-RTT off-path `PATH_CHALLENGE` 施加合成映射前缀过滤、`abandoned_paths` 已淘汰远端地址过滤及 `nat_traversal_probe_gate` 门控，既支持跨子网／NAT66 对端反射（`prflx`）双向建路，又杜绝已淘汰 `Overlay` 路径借迟到探测帧自激重开；
  - `iroh/src/{socket.rs,endpoint_miocube.rs,endpoint/restricted.rs,endpoint/nat_plan.rs,endpoint/nat_selector.rs,endpoint/member_fusion/udp.rs}` 与 `iroh/src/socket/{miocube_ext,stun,transports_miocube}.rs`、`remote_state/{member_udp,miocube_ext}.rs`：流式 STUN DNS `+90ms` 尾延迟截断与主 socket 同步预观测（`prime_main_socket_coherent_stun`）+ 同代次 Cone 一致映射防单点海外代理覆写；多源采样按最低 RTT 优选直连外网 IP 簇；`local: None` 直连 UDP 发包自动注入物理旁路源 IP；UPnP 外部映射强校验 `AddressScope::Public`；解耦机会式 QNT 出站 IPv6 探测与本地公网门控的 `member_fusion::udp` IPv6 协调；QUIC `Client` 与 `Server` 在 25s 升级窗口内对称保持 `Overlay -> Public` 增强打洞准入。
