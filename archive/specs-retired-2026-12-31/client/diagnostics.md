# 因果连接体检、链路信息与日志

MioCube 面向普通用户与运维排障采用**重事实、轻探测（Fact-over-Probe）且内网与外网严格解耦**的诊断体系：工作台展示 1~2 句人话结论与原位轻提示（L1），折叠「技术参数」抽屉与命令行提供结构化观测、手工 Ping、持续吞吐对照与脱敏日志（L2）。核心实现位于 `platform/nsh-onboarding/src/{diag_slots.rs,shell_overlays_v4.rs,links.rs}`、`src/netcheck.rs`、`vendor/netwatch/src/address_scope.rs` 与 `src/desktop_stream/{viewer_overlay.rs,playback_status.rs}`。

## 因果连接体检 DAG（`N0 → N1 → N2 → N3` 与正交 `N4`）

连接体检按严格因果顺序求值，避免把本地服务故障、虚拟网卡残留或纯内网无外网误报为“网络离线”：

### `N0`：本机后台服务与同步暂停检查

- 判定 `Ok` / `Paused`（手动暂停同步）/ `Starting` / `Disconnected`（守护断开、节点停机或 WASM 页面离线）。
- **与桌面代理隔离红线**：Windows 服务模式下 `ServiceAttached { pipe_connected: true, agent_active: false }` 表示后台节点联网正常但桌面代理未就绪——**此状态严格归入正交 `N4`（共享键鼠／远程桌面能力异常），绝不污染 `N0`，严禁误报为“后台服务未运行”或“网络离线”**。

### `N1`：物理网卡局域网检查（防虚拟网卡假阳性）

- **Fact-over-Probe**：只要当前已存在活跃对端连接（`connected_peers > 0`），`N1` 直接判为 `Ready`。
- 否则读取 `netcheck` 的 `local_ipv4` / `local_ipv6`，其底层严格取自 `netwatch::interfaces::State::physical_regular_ips()`——仅纳入 `is_up && InterfaceKind::Regular && !is_excluded_virtual_interface` 的物理常规网卡可用单播地址，**彻底剔除**以下虚拟或不可路由假阳性来源：
  - 虚拟网桥与容器开关：WSL2 / Hyper-V `vEthernet`、`docker*`、`br-*`、`virbr*`、`vmnet*`、`vboxnet*`、`podman*`、`cni*`、`lxcbr*` 等；
  - 虚拟隧道与代理接口：Tailscale / WireGuard / OpenVPN / ZeroTier / AnyConnect / Wintun / Clash / sing-box / mihomo / MioCube 自身 TUN；
  - 环回地址（`127.0.0.0/8`、`::1`）、APIPA 链路本地（`169.254.0.0/16`、`fe80::/10`）与 RFC 2544 / Fake-IP（`198.18.0.0/15`）。
- 仅当 `local_ipv4 == Some(false) && local_ipv6 == Some(false)` 且无活跃会话时，才判为 `LanNode::NoInterface`（未检测到 Wi-Fi 或有线网络）。

### `N2`：外网、中继与 Captive Portal 门户认证检测

- **Fact-over-Probe**：若已存在经公网或中继建立的活跃成员会话（`wan_or_relay_peers > 0`），`N2` 直接判为 `Ok`。
- 否则结合 `NetcheckReport` 判定 `Ok`（`DirectReady`）、`LanOnlyNoWan`（`Offline` 且 `N1 == Ready`）、`CaptivePortal`、`UdpRestricted`、`RelayFallback`（对称 NAT 或纯中继）、`Checking`、`Failed` 或 `Unknown`。
- **Captive Portal 检测规则（`src/netcheck.rs`）**：
  - 明确判定（`Definite`）：HTTP 中继探测收到 `511 Network Authentication Required`，或 `301/302/303/307/308` 指向**跨域主机**的重定向 → 该中继标为 `Unreachable` 并置 `captive_portal_suspected = Some(true)`。
  - 无 UDP 下的 HTML 劫持判定（`SuspectedOnNoUdp`）：HTTP `200` 响应携带 `Refresh` 响应头，或在前 `8 KiB` / `500 ms` 响应体嗅探中命中门户特征（`http-equiv=refresh`、`window/top/self/location` 跳转、认证表单或「校园网 / 上网认证 / 无线认证 / 门户认证 / 登录认证 / captive portal / drcom / eportal」等关键字），且本轮 `!udp_available` → 推翻假可达，置中继 `Unreachable` 并置 `captive_portal_suspected = Some(true)`。
- **纯内网免误报红线**：当 `N0 == Ok`、`N1 == Ready`、`N2 == LanOnlyNoWan` 且存在活跃局域网（`"private-lan"`）成员会话时，**完全旁路外网离线告警**——不弹顶部全局故障横幅，顶栏健康胶囊与全局连接体检标题保持**绿色「局域网连接正常」**，并在网络步骤附蓝色信息提示「仅局域网可用（不影响内网设备）」。
- **全局故障横幅克制规则**：顶部故障横幅仅在三种阻塞情形渲染——`N0 Disconnected`（红，不可关闭）、`N1 NoInterface`（红，可按会话点 `×` 关闭，恢复后自动清零）、`N2 CaptivePortal && online_count == 0`（黄，可按会话点 `×` 关闭）。纯内网在线、手动暂停、启动中与健康状态永不弹全局横幅。

### `N3`：单设备事实优先诊断与分级中继展示

单设备状态胶囊与单设备体检严格以当前实时路径事实为先（离线时才沿 `N0 → N1 → N2 → N3` 逐级归因并在本机网络正常时自动发起单次探测）：

| 实时连接事实 | 卡片胶囊与色调 | 体检 L1 结论原则与静默机制 |
| --- | --- | --- |
| 物理局域网直连（`private-lan`）或低延迟公网直连（`< 150 ms`） | `局域网直连 · Xms` / `直连 · Xms`（绿色 `Normal`） | 静默正常，不打扰。 |
| **快速中转（`Relay` 且 RTT `< 80 ms`）** | `中转 Xms`（**静默 `Normal`，不标黄**） | 日常协作与远程桌面流畅，不产生告警噪声。 |
| **慢速中转（`Relay` 且 RTT `>= 80 ms`）** | `中转偏慢 · Xms`（黄色 `SlowRelay`，带 `×`） | L1 结论控制在 1~2 句人话（提示文件/剪贴板正常、同屋建议连同 Wi-Fi 或关 VPN、异地属正常限制），**不向普通用户推销自建中继**。 |
| 经第三方 VPN Overlay 且 RTT `>= 80 ms` | `经 VPN · Xms`（黄色 `DegradedDirect`，带 `×`） | 提示关闭 VPN 可恢复直连提速。 |
| 直连高延迟波动（RTT `>= 150 ms`） | `直连波动 · Xms`（黄色 `DegradedDirect`，带 `×`） | 提示 Wi-Fi 信号弱或网络拥堵。 |
| 手动关闭数据中转导致受限网络建连受阻 | `中转已关闭`（黄色） | 给出「开启数据中转」主操作按钮。 |

- **持久化静默与自动重激活**：点击慢速中转／劣化直连胶囊的 `×` 或体检页「不再提醒」，将该对端 ID 写入 `ui-preferences.json` 的 `dismissed_slow_peers`，胶囊降为平静中性文案（`中转 Xms` / `直连 Xms`）；一旦该对端恢复为健康的非 Overlay 直连（RTT `< 100 ms`）或快速中转（RTT `< 60 ms`），自动清除静默记录并在下次劣化时重新提醒。
- **分级中继与路径来源展示**：L2 技术参数与「链路信息」按[分级数据中继规范](../network/relay.md)如实标注当前路径属于 `P0` 物理/公网直连、`P1` 专职中继 Peer／自建外部 Relay、`P2` 成员机会转发（附 `relay_via` 设备别名）或 `P3` 公共兜底 Relay。

### `N4`：正交的本机能力原位故障提示

5 项本机日常能力的宿主故障独立于网络连通性，仅在对应服务开启（文件服务含近期传输错）且 `N0 == Ok` 时于对应本机能力卡片原位展示：

| 服务 | 规范故障键 | 典型触发条件 |
| --- | --- | --- |
| 文件传输 | `files:dir` | 默认保存目录无法写入或存在近期文件传输错误 |
| 跨设备通知 | `notifications:perm` | 采集、接收或弹窗权限处于 `PermissionRequired` / `Denied` |
| 通用剪贴板 | `clipboard:unavailable` | 本机剪贴板服务不可用或最近同步出错 |
| 共享键鼠 | `desktop_input:agent` | Windows 桌面代理离线或底层输入宿主未就绪 |
| 远程桌面 | `desktop_stream:host` | Windows 桌面代理离线或硬件采集/授权严重失败 |

每条故障提示支持点击 `×` 持久化静默至 `ui-preferences.json` 的 `dismissed_capability_faults`；当故障条件消失且 `N0 == Ok` 时自动清除静默状态。

## 串流悬浮球 HUD 极简卡顿归因

桌面串流观看窗口（`src/desktop_stream/viewer_overlay.rs` 的 `LagClassifier`）在悬浮球旁按需提供极简 4~5 字卡顿归因徽章，**正常播放、静态低帧画面、快速中转（`< 80 ms`）与正常 60Hz VSync 等待下严格零提示**：

1. **五档原因与严格优先级**（由高到低）：
   - **`正在重连`**（`Reconnecting`）：处于重连阶段连续超过 **`2 秒`** 激活；
   - **`对方编码满`**（`HostEncodeBusy`）：网络 RTT 正常且无媒体重置、实测呈现帧率 `< 85%` 目标帧率且对端 `encode_us >= 85%` 帧预算（且 `>= 7.5 ms` @120fps+ 或 `>= 12 ms` @<120fps）；
   - **`本机解码慢`**（`LocalDecodeSlow`）：**以 `PlaybackStatusSnapshot` 3 秒滑动窗口内真实解码丢帧 `recent_decode_drops >= 6` 为主要判据**；仅当用户明确关闭 VSync 时才结合 `decode_present_us >= 22 ms` 辅助判断——**绝不把 60Hz VSync 正常等待（`decode_present_us ≈ 8–16 ms` 且零丢帧）误报为本机解码慢**；
   - **`中转较慢`**（`RelaySlow`）：中转路径且 RTT `>= 80 ms`（展示 `中转较慢 · Xms`）；
   - **`网络波动`**（`NetworkJitter`）：直连 RTT `>= 150 ms`（展示 `网络波动 · Xms`）、媒体重置增长，或 2 秒以上音频欠载累计 `>= 6` 次。
2. **防抖与会话级关闭**：所有直播期归因（除 `正在重连` 为 `> 2 秒` 外）均须**连续恶化满 `4 秒`** 才激活，**连续健康满 `2 秒`** 自动消除；点击徽章 `×` 在当前观看会话的位图（`dismissed_mask`）中永久静默该类原因，关闭或重建观看会话后重置。

## L2 技术参数、链路信息、手工 Ping 与吞吐对照

- **L2 折叠「技术参数」抽屉与脱敏摘要**：全局体检与单设备体检底部提供默认折叠的「技术参数」抽屉，展示宿主运行模式、在线与直连/中转会话统计、`NetcheckReport` 摘要码/地址族/UDP/Portal 状态、首选探测中继、端口映射运行态（`PortMappingRuntimeStatus`：UPnP / PCP / NAT-PMP 配置及 UDP/TCP 实测租约）及对端路径详情（`kind` / `scope` / `rtt` / `loss` / `relay_via`）。提供「复制排障摘要」，所有输出经过脱敏过滤，**绝不包含私钥、准入秘密、中继 `auth_token`、设备媒体内容、原始驱动错误、本机敏感路径或隐私地址**。
- **CLI 与 JSON 诊断接口**：
  - `miocube status --json` 输出节点状态快照；
  - `miocube netcheck [--json]` 执行有界异步网络体检（超时上限 5 分钟，默认 5 秒单中继探测；不把本地 socket 绑定当作公网可达证据；中继 URL 仅保留公开源 `scheme://host:port`）；
  - `miocube ping <PEER> [-c <COUNT>]`（默认 4 笔，范围 `1–10`）：逐笔实时输出时延或错误（`--json` 时逐笔事件走 `stderr`，最终汇总走 `stdout`），路径切换由链路快照与日志体现；
  - `miocube links [<PEER>] [--throughput]` 查看路径快照或触发吞吐测试；
  - `miocube logs [--max-bytes <N>]` 导出脱敏后的当前守护进程运行日志。
- **工作台「链路信息」与手工 Ping**：按已准入对端展示成员会话数、数据路径数、展开的直连/中继候选及当前选中路径（无会话显示「当前无连接」）；打开页面仅读快照不触发拨号。手工 Ping 走普通成员业务流（复用现有会话或沿用普通拨号），立即发首笔、随后每秒一笔（上笔超 1 秒则等其完成），单笔失败继续探测，「停止 Ping」取消等待并保留最近结果，每笔返回同步刷新对端路径与 RTT。
- **四按钮持续链路测速**：在同一对端提供「通道 1 流」「通道 4 流」（运行在共享成员会话的[可靠业务通道](../network/channel.md)上，跟随动态换路与并发按流分路不报错中断）与「裸 TCP 1 流」「裸 TCP 4 流」（仅借会话协商端口与一次性令牌，另开临时系统 TCP 直连对照网卡与路由器物理基线）。测速不读写磁盘，每秒刷新对端实收速率（十进制 MB/s 与 Mb/s）、承载路径、RTT 与丢包变化，直至手动停止或触发 **5 分钟防忘自动停止**；每对端同时只允许一场测速，采样与路径增量记入本次日志。
- **本机运行日志与串流诊断条**：节点每次启动创建本次运行日志（Windows 后台服务落盘机器级目录，伴随进程另存界面日志），「链路信息」提供「打开本次日志」始终指向当前运行节点日志；手工 Ping 日志串联发起、拨号、路径验证、选路与回包耗时及失败阶段。串流开发者诊断条报告被控占用、编解码器、选中路径、观看状态、呈现帧率、最近 1 秒净码率与解码到呈像耗时（切换编码或中断期间保留帧不计入新帧），错误使用固定脱敏原因码。
