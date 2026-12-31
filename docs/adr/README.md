# MioCube 架构决策记录（ADR）

本目录按扁平 `NNNN-slug.md` 存放全部 **21 篇活跃 ADR**，记录不可轻易逆转的架构取舍、边界与代价；领域规范术语见 [GLOSSARY.md](../../GLOSSARY.md)，具体功能规格与交付状态在 Cartographer（`MIO-*`，见 [issue-tracker.md](../agents/issue-tracker.md)）维护，一手技术调研见 [调研档案](../research/README.md)。

下文采用与 [GLOSSARY.md](../../GLOSSARY.md) **同构的五大模块**索引全部活跃决策。新增 ADR 须扫描本目录与 `archive/adr-superseded/` 的全局最大编号 `+1`，严禁复用旧号或新建子目录。

---

## 1. 身份与授权（Identity）

- [ADR-0035 · 基于 p2panda 签名日志的去中心化创世权威与管理状态复制](0035-p2panda-signed-network-authority.md) — 用独立创世根凭证（锚定唯一规范 `Create`）、创世签名作者与因果前态校验、默认口令加密恢复卡及逐项确认建立无中心私网权威。
- [ADR-0036 · 网络准入秘密、受限准入边界与离线授权修正](0036-network-secret-and-restricted-admission-boundary.md) — 拆分网络准入秘密（公网引导预过滤）与一次性邀请凭证，严格隔离受限控制端点与业务放行，并采用离线补齐后的因果授权修正。
- [ADR-0037 · 单点核销入网、加密节点换机与先验后退私网迁移](0037-genesis-backup-node-replacement-and-migration.md) — 预授权邀请码绑定唯一核销节点防并发超兑，强制口令加密 `NodeBackup` 支撑同身份换机，跨私网迁移先验目的网再退源网。
- [ADR-0038 · 宿主角色平等、限时单服务来宾邀请与正式成员减法 ACL](0038-scoped-invitations-guests-and-subtractive-service-acl.md) — 浏览器与原生管理角色完全平等；正式成员服务采用总开关默认放行加按设备排除的减法 ACL，来宾严守限时单服务默认拒绝与即时断流撤权。

## 2. 网络与路径（Network）

- [ADR-0020 · 同一对成员设备的控制同步与全部业务收敛单条共享 QUIC 连接](0020-shared-member-business-connection.md) — 控制管理同步与全部应用业务共用唯一融合 QUIC 会话，禁止旁路轮询连接，实行就绪门控首拨、离线单调指数退避及增量入网不中断在途打洞。
- [ADR-0021 · 可靠业务通道保留原业务对象，健康流交由 QUIC 流控](0021-business-channel-continuity.md) — 数据与控制分流跨短断流保住原 shell、socket 与文件偏移，不叠应用层固定窗口，60 秒有界恢复窗内接回原对象。
- [ADR-0023 · 成员一跳数据中继、计量网络转发豁免与外层直连不变量](0023-default-member-data-relay.md) — 非计量桌面成员默认开启一跳 `MID1` 机会转发（计量网络仅豁免替他人转发、仍正常消费中继），强制外层直连禁嵌套 `iroh-relay`，以真实背压替代固定限速。
- [ADR-0026 · 全双工同路径 PATH_ACK、三级地址作用域、双端协同与中继路径收敛](0026-symmetric-multipath-ack-and-path-coordination.md) — 同路径 `PATH_ACK` 隔离拥塞采样，双向对称探测配合 1-RTT 认证对端反射候选（`prflx`）自动建路，双端协同主路径、连续 PTO 降级迟滞并主动回收冗余中继子流。
- [ADR-0039 · 协议中立的受限控制信令、浏览器 WebRTC/WSS 建路与原生 Socket 身份解耦](0039-browser-webrtc-relay-and-wss-fallback.md) — 端到端加密受限控制握手与底层信令载体（`iroh-relay`／成员代传／`MQTT`／`IRC`）解耦，准入前禁交付 `early-data`，浏览器采用 WebRTC + WSS，原生本地 socket 句柄与 IP 解耦。
- [ADR-0040 · 控制面与数据面解耦、三平面用户有序优先级主导及全网签名治理](0040-control-data-plane-split-and-relay-governance.md) — 解耦 `Observation`、`Signaling` 与 `DataRelay` 三张有序表并按用户优先级主导（真实打洞 socket 跨提供方多出口分簇观察、单活外部信令驻留、跨载体统一 `rank` 数据中继择优），全网签名下发并划清本机物理偏好边界。

## 3. 业务服务（Services）

- [ADR-0025 · 桌面串流复用自有 QUIC 实时流、独立硬解窗口与跨屏输入互斥](0025-desktop-stream-session-and-input-arbitration.md) — 在共享成员 QUIC 上自建有界实时流（旁路可靠通道重传与第三方 WebRTC 栈），由宿主弹出独立原生硬解窗口并与同对端跨屏越界输入自动互斥。
- [ADR-0027 · Windows 对齐 Parsec 的四通道低延迟串流、D3D11 零拷贝与无驱音频管线](0027-parsec-aligned-desktop-stream-pipeline.md) — `3/2/1` 四通道优先级分轨、DWM 原生节拍 + GPU 最新帧快照 + 紧缩 VBV、D3D11 Flip-Model 零拷贝呈像与 WASAPI Process Loopback 无驱音频。
- [ADR-0029 · 虚拟组网采用共享 QUIC DATAGRAM、确定性 L1 VIP、L3 用户态路由与 4via6](0029-virtual-network-l1-tun-and-l3-subnet-routing.md) — 聚焦 L1/L3 单播（不做 L2/DNS/Exit Node），复用共享 QUIC `DATAGRAM`、唯一地址池（排除自身池与系统路由缓存误报）、用户态 SNAT、三闸门授权与 4via6 解网段冲突。
- [ADR-0034 · 跨设备通知同步采用实时成员订阅、减法 ACL 与纯内存驻留](0034-cross-device-notification-sync.md) — 单向实时成员订阅、纯内存零落盘、源端前置敏感裁剪与单次不可重试动作令牌，统一采用正式成员减法 ACL 并三层硬拒来宾。

## 4. 客户端与宿主（Client & Hosts）

- [ADR-0022 · 采用原生 NSH UI v4（多平台皮肤、三透镜与因果体检）](0022-native-shell-ux.md) — 锁定纯 Rust + Longbridge NSH 原生宿主，确立“同魂异壳”平台皮肤（`FluentWin11`／`Material3Android`／`AppleDesktop`）、Daily／Dev／Mesh 三透镜与事实优先的因果连接体检 DAG。
- [ADR-0028 · Windows 宿主采用后台服务、高权限桌面代理与用户伴随进程分离](0028-windows-service-desktop-agent-and-user-companion.md) — 单二进制三进程特权分离兼顾开机无人值守、安全桌面穿透与交互用户态剪贴板／拖放／通知／文件安全，升级同步收敛跨会话进程并显式上报无头会话能力边界。
- [ADR-0031 · 宿主共用类型化 LocalAPI 控制契约、CLI 同版交付与统一脱敏诊断日志](0031-unified-local-api-and-cross-platform-cli.md) — Named Pipe／锚定 UDS 类型化双向通道、`ReadOnly/Operator/Admin` 三档本机正交鉴权、有界轮转的统一脱敏运行与链路诊断日志流，以及同版 CLI 交付。
- [ADR-0032 · Android 原生宿主持有节点，单非 root VpnService 与平台桥接隔离](0032-android-client-vpn-and-platform-bridges.md) — `HostService` 独占节点、`MediaCodec` 独立观看 Activity、Android 16 双前台服务拆分、单非 root `VpnService` 三代隔离与 `fromFd → bindSocket → protect` 防自环。
- [ADR-0033 · 建立零滤镜、分尺寸单一真相源的品牌图标管线](0033-application-icon-system.md) — 顶层 `assets/icons/` 统一维护零 `<filter>` 的 `F2/D3/M2` 分尺寸矢量母稿，自动化派生并回归校验全平台宿主图标。

## 5. 系统架构与安全（Architecture & Security）

- [ADR-0019 · 直接基于修改版 p2panda 与 iroh 构建融合端点及物理网卡优选直绑](0019-miopunch-application-on-p2panda-and-iroh.md) — 将原生建路、作用域与多路径路由收口至 vendored `iroh`/`noq` 融合端点，确立默认 `PhysicalPreferred` 仅在本地隧道劫持时介入绑定载波活跃且下一跳可达的物理网卡（配 `StrictSystemTunnel` 本地开关）。
- [ADR-0030 · 无人值守启动信任 OS 隔离边界，受保护传输强制 256-bit 流量套件](0030-local-trust-boundary-and-256bit-transport-security.md) — 运行态信任 OS DACL／DPAPI 与目录权限，离线导出强制口令加密信封；TLS 1.3 握手期 fail-closed 强制 256-bit 流量套件并沿 `tls-ring` 跟随上游 PQC 演进。

---

## 已归档早期与合并决策映射表（`0001–0018, 0024`）

下列历史编号已迁入 [`archive/adr-superseded/`](../../archive/adr-superseded/) 保留原始上下文，其有效架构决策已由对应活跃 ADR 接替：

| 历史编号 | 归档原文 | 接替的活跃 ADR | 说明 |
| --- | --- | --- | --- |
| `0001` | [0001-network-identity-genesis-credential.md](../../archive/adr-superseded/0001-network-identity-genesis-credential.md) | [ADR-0035](0035-p2panda-signed-network-authority.md) | 合并至创世权威与管理复制 |
| `0002` | [0002-precode-single-redemption-node.md](../../archive/adr-superseded/0002-precode-single-redemption-node.md) | [ADR-0037](0037-genesis-backup-node-replacement-and-migration.md) | 合并至单点核销入网与迁移 |
| `0003` | [0003-authorization-state-correction.md](../../archive/adr-superseded/0003-authorization-state-correction.md) | [ADR-0036](0036-network-secret-and-restricted-admission-boundary.md) | 合并至准入边界与离线授权修正 |
| `0004` | [0004-network-admission-secret.md](../../archive/adr-superseded/0004-network-admission-secret.md) | [ADR-0036](0036-network-secret-and-restricted-admission-boundary.md) | 合并至网络准入秘密与受限边界 |
| `0005` | [0005-side-channel-control-bootstrap.md](../../archive/adr-superseded/0005-side-channel-control-bootstrap.md) | [ADR-0039](0039-browser-webrtc-relay-and-wss-fallback.md) | 合并至协议中立受限控制握手与建路 |
| `0006` | [0006-prepare-network-migration-before-switch.md](../../archive/adr-superseded/0006-prepare-network-migration-before-switch.md) | [ADR-0037](0037-genesis-backup-node-replacement-and-migration.md) | 合并至先验后退私网迁移 |
| `0007` | [0007-signed-management-authority-mapping.md](../../archive/adr-superseded/0007-signed-management-authority-mapping.md) | [ADR-0035](0035-p2panda-signed-network-authority.md) | 合并至创世签名作者与前态校验 |
| `0008` | [0008-genesis-recovery-credential-pins-create.md](../../archive/adr-superseded/0008-genesis-recovery-credential-pins-create.md) | [ADR-0035](0035-p2panda-signed-network-authority.md) | 合并至创世凭证锚定规范 `Create` |
| `0009` | [0009-unified-session-and-capability-based-paths.md](../../archive/adr-superseded/0009-unified-session-and-capability-based-paths.md) | [ADR-0039](0039-browser-webrtc-relay-and-wss-fallback.md) | 合并至统一会话与能力驱动建路 |
| `0010` | [0010-preserve-upstream-early-data-interface.md](../../archive/adr-superseded/0010-preserve-upstream-early-data-interface.md) | [ADR-0039](0039-browser-webrtc-relay-and-wss-fallback.md) | 合并至准入前禁交付 `early-data` |
| `0011` | [0011-native-local-socket-identity.md](../../archive/adr-superseded/0011-native-local-socket-identity.md) | [ADR-0039](0039-browser-webrtc-relay-and-wss-fallback.md) | 合并至原生本地 socket 句柄解耦 |
| `0012` | [0012-preserve-library-contracts-and-defaults.md](../../archive/adr-superseded/0012-preserve-library-contracts-and-defaults.md) | [ADR-0019](0019-miopunch-application-on-p2panda-and-iroh.md) · [ADR-0039](0039-browser-webrtc-relay-and-wss-fallback.md) | 兼容范围收敛至同版 MioCube |
| `0013` | [0013-genesis-recovery-card-without-mandatory-password.md](../../archive/adr-superseded/0013-genesis-recovery-card-without-mandatory-password.md) | [ADR-0035](0035-p2panda-signed-network-authority.md) | 合并至恢复卡默认口令加密 |
| `0014` | [0014-browser-role-parity-with-contextual-reminders.md](../../archive/adr-superseded/0014-browser-role-parity-with-contextual-reminders.md) | [ADR-0038](0038-scoped-invitations-guests-and-subtractive-service-acl.md) | 合并至浏览器与原生管理角色平等 |
| `0015` | [0015-confirm-each-genesis-operation.md](../../archive/adr-superseded/0015-confirm-each-genesis-operation.md) | [ADR-0035](0035-p2panda-signed-network-authority.md) | 合并至创世高权限逐项确认 |
| `0016` | [0016-preserve-node-identity-on-device-replacement.md](../../archive/adr-superseded/0016-preserve-node-identity-on-device-replacement.md) | [ADR-0037](0037-genesis-backup-node-replacement-and-migration.md) | 合并至加密换机迁移同一节点 |
| `0017` | [0017-guest-access-with-scoped-invitations.md](../../archive/adr-superseded/0017-guest-access-with-scoped-invitations.md) | [ADR-0038](0038-scoped-invitations-guests-and-subtractive-service-acl.md) | 接替为正式成员减法 ACL 与限时来宾 |
| `0018` | [0018-shared-vue-ui-with-tauri-shells.md](../../archive/adr-superseded/0018-shared-vue-ui-with-tauri-shells.md) | [ADR-0022](0022-native-shell-ux.md) | 接替为纯 Rust + NSH UI v4 原生宿主 |
| `0024` | [0024-file-channel-window.md](../../archive/adr-superseded/0024-file-channel-window.md) | [ADR-0021](0021-business-channel-continuity.md) | 接替为健康流由 QUIC 全权流控 |
