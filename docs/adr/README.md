# MioCube 架构决策记录（ADR）

本目录按扁平 `NNNN-slug.md` 存放全部 **21 篇活跃 ADR**，记录“为什么做此取舍及代价是什么”；现行行为契约请查 [模块规范](../specs/README.md)，术语边界请查 [术语表](../../GLOSSARY.md)，一手技术调研请查 [调研档案](../research/README.md)。

下文采用与 [模块规范](../specs/README.md) 及 [术语表](../../GLOSSARY.md) **完全同构的五大模块**索引全部活跃决策。新增 ADR 须扫描本目录与 `archive/adr-superseded/` 的全局最大编号 `+1`，严禁复用旧号或新建子目录。

---

## 1. 身份与授权（Identity）

- [ADR-0035 · 基于 p2panda 签名日志的去中心化创世权威与管理状态复制](0035-p2panda-signed-network-authority.md) — 用独立创世根凭证（固定 canonical `Create`）、签名作者映射、默认口令加密恢复卡与逐项确认建立无中心网络权威。规范：[genesis.md](../specs/identity/genesis.md) · [authorization.md](../specs/identity/authorization.md)
- [ADR-0036 · 网络准入秘密、受限准入边界与离线授权修正](0036-network-secret-and-restricted-admission-boundary.md) — 拆分网络准入秘密（公网引导预过滤）与一次性邀请凭证，严格隔离受限端点与业务放行，并接受离线补齐后的因果授权修正。规范：[secret.md](../specs/identity/secret.md) · [join.md](../specs/identity/join.md) · [security.md](../specs/architecture/security.md)
- [ADR-0037 · 单点核销入网、加密节点换机与先验后退私网迁移](0037-genesis-backup-node-replacement-and-migration.md) — 所有 `precode` 绑定唯一核销节点防超兑，换机强制口令加密保留原节点身份，跨网迁移先验证目的网再退旧网。规范：[join.md](../specs/identity/join.md) · [replacement.md](../specs/identity/replacement.md) · [network-migration.md](../specs/identity/network-migration.md)
- [ADR-0038 · 宿主角色平等、限时单服务来宾邀请与正式成员减法 ACL](0038-scoped-invitations-guests-and-subtractive-service-acl.md) — 浏览器与原生管理权平等；修正原 ADR-0017，确立正式成员服务总开关减法 ACL（默认 `members: true` + `denied` 优先），来宾保持单服务限时白名单最小权限。规范：[access.md](../specs/identity/access.md) · [join.md](../specs/identity/join.md)

## 2. 网络与路径（Network）

- [ADR-0020 · 同一对成员设备的业务复用单栈共享 QUIC 连接](0020-shared-member-business-connection.md) — 全部成员业务共用单条 QUIC 连接并按流分配健康路径，局域网避免同空口 UDP/TCP 混跑，公网允许按流分摊。规范：[session.md](../specs/network/session.md) · [diagnostics.md](../specs/client/diagnostics.md)
- [ADR-0021 · 可靠业务通道保留原业务对象，健康流交由 QUIC 流控（合原 ADR-0024）](0021-business-channel-continuity.md) — 数据／控制分流保留原 shell、socket 与文件进度，彻底取消应用层额外发送额度与文件专用窗口，断流在 60 秒恢复窗接回。规范：[channel.md](../specs/network/channel.md) · [files.md](../specs/services/files.md)
- [ADR-0023 · 普通桌面成员默认开启一跳机会中继，以背压与有界队列替代固定限速](0023-default-member-data-relay.md) — 桌面原生节点默认作为 `P2` 加密一跳机会中继，取消固定速率硬限额，改由真实背压与有界目标队列隔离慢目标。规范：[relay.md](../specs/network/relay.md) · [diagnostics.md](../specs/client/diagnostics.md)
- [ADR-0026 · 全双工同路径 PATH_ACK、三级地址作用域与双端协同选路](0026-symmetric-multipath-ack-and-path-coordination.md) — 协议层默认同路径 `PATH_ACK` 隔离拥塞采样，双端按 `Client/Server` 协同主路径并双向健康一票否决，统一三级地址作用域与原生 UDP 优先。规范：[paths.md](../specs/network/paths.md) · [session.md](../specs/network/session.md)
- [ADR-0039 · 受限控制握手、浏览器 WebRTC/WSS 建路与原生 Socket 身份解耦](0039-browser-webrtc-relay-and-wss-fallback.md) — 放弃独立旁路实验，浏览器采用受认证中继引导的 WebRTC 直连与 WSS 回退，准入前禁交付 early-data，原生本地 socket 与 IP 解耦。规范：[contact.md](../specs/network/contact.md) · [dial.md](../specs/network/dial.md) · [relay.md](../specs/network/relay.md)
- [ADR-0040 · 控制面与数据面解耦、分级中继角色及全网签名治理](0040-control-data-plane-split-and-relay-governance.md) — 解耦 `Obs/Signaling` 控制面与 `DataRelay` 数据面；并存外部盲中继与网内三档成员中继（含 `Dedicated Relay Peer`）确立 `P0→P3` 选路瀑布；收口全网签名治理并显式否决单端按对端拒走中继。规范：[dial.md](../specs/network/dial.md) · [paths.md](../specs/network/paths.md) · [relay.md](../specs/network/relay.md)

## 3. 业务服务（Services）

- [ADR-0025 · 桌面串流复用自有 QUIC 实时流、独立硬解窗口与跨屏输入互斥](0025-desktop-stream-session-and-input-arbitration.md) — 在共享成员 QUIC 上自建独立实时流而非塞入第三方 WebRTC 或可靠补发通道，由宿主弹出独立硬解窗口并与同对端跨屏输入自动互斥。规范：[stream.md](../specs/services/stream.md) · [input.md](../specs/services/input.md)
- [ADR-0027 · Windows 对齐 Parsec 的四通道低延迟串流、D3D11 零拷贝与无驱音频管线](0027-parsec-aligned-desktop-stream-pipeline.md) — 确立 `3/2/1` 四通道优先级分轨、DWM 原生节拍 + GPU 快照 + 紧缩 VBV、D3D11 Flip-Model 零拷贝、WASAPI 无驱音频回环与减法授权。规范：[stream.md](../specs/services/stream.md) · [access.md](../specs/identity/access.md)
- [ADR-0029 · 虚拟组网采用共享 QUIC DATAGRAM、确定性 L1 VIP、L3 用户态路由与 4via6](0029-virtual-network-l1-tun-and-l3-subnet-routing.md) — 仅做 L1/L3 单播（不做 L2/DNS/Exit Node），复用共享 QUIC `DATAGRAM`、唯一地址池、用户态 SNAT、三闸门授权与确定性 4via6 解决多站点网段冲突。规范：[virtual-network.md](../specs/services/virtual-network.md) · [access.md](../specs/identity/access.md)
- [ADR-0034 · 跨设备通知同步采用实时成员订阅、减法 ACL 与纯内存驻留](0034-cross-device-notification-sync.md) — 实时单向成员订阅、纯内存零落盘、源端前置敏感裁剪与原设备掌握真实动作，并对齐正式成员减法 ACL 与三层硬拒来宾。规范：[notifications.md](../specs/services/notifications.md) · [access.md](../specs/identity/access.md)

## 4. 客户端与宿主（Client & Hosts）

- [ADR-0022 · 采用原生 NSH UI v4（多平台皮肤、三透镜与因果体检）](0022-native-shell-ux.md) — 锁定纯 Rust + Longbridge NSH 取代 Vue／Tauri，确立三平台原生皮肤（`FluentWin11`／`Material3Android`／`AppleDesktop`）、Daily／Dev／Mesh 三透镜与因果连接体检 DAG。规范：[ui-v4.md](../specs/client/ui-v4.md) · [hosts.md](../specs/client/hosts.md) · [diagnostics.md](../specs/client/diagnostics.md)
- [ADR-0028 · Windows 宿主采用后台服务、高权限桌面代理与用户伴随进程分离](0028-windows-service-desktop-agent-and-user-companion.md) — 单二进制三进程特权分离兼顾开机无人值守、安全桌面穿透与用户态 OLE 剪贴板／拖放／文件安全，禁 `<msix>` 并实行 Machine／User 双作用域可补偿安装。规范：[hosts.md](../specs/client/hosts.md) · [local-api-and-cli.md](../specs/client/local-api-and-cli.md)
- [ADR-0031 · 宿主共用类型化 LocalAPI 控制契约，CLI 与节点同版交付](0031-unified-local-api-and-cross-platform-cli.md) — Named Pipe／UDS 类型化双向通道加 `ReadOnly/Operator/Admin` 三档本机鉴权（与网络身份正交），CLI 与节点同工作区同版交付。规范：[local-api-and-cli.md](../specs/client/local-api-and-cli.md) · [hosts.md](../specs/client/hosts.md)
- [ADR-0032 · Android 原生宿主持有节点，单非 root VpnService 与平台桥接隔离](0032-android-client-vpn-and-platform-bridges.md) — `HostService` 独占节点、`MediaCodec` 独立观看 Activity、Android 16 双前台服务类型拆分、单非 root `VpnService` 三代隔离与 `fromFd → bindSocket → protect` 防环回。规范：[hosts.md](../specs/client/hosts.md) · [virtual-network.md](../specs/services/virtual-network.md)
- [ADR-0033 · 建立零滤镜、分尺寸单一真相源的品牌图标管线](0033-application-icon-system.md) — 顶层 `assets/icons/` 统一管理零 `<filter>` 的 `F2/D3/M2` 分尺寸母稿，自动化派生全平台图标避免分叉与 `librsvg` 丢图。规范：[assets/icons/README.md](../../assets/icons/README.md) · [ui-v4.md](../specs/client/ui-v4.md)

## 5. 系统架构与安全（Architecture & Security）

- [ADR-0019 · MioCube 直接基于修改版 p2panda 与 iroh 构建融合端点](0019-miopunch-application-on-p2panda-and-iroh.md) — 将原生建路、地址作用域与路径路由集中收口至 vendored `iroh`/`noq` 融合端点消除双层调度竞态，`p2panda` 保持上游契约兼容。规范：[dependencies.md](../specs/architecture/dependencies.md) · [scheduling.md](../specs/architecture/scheduling.md)
- [ADR-0030 · 无人值守启动信任 OS 隔离边界，受保护传输强制 256-bit 流量套件](0030-local-trust-boundary-and-256bit-transport-security.md) — 运行态信任 OS DACL／DPAPI 与文件权限（暂缓 SQLite 静态加密），离线导出强制口令加密；握手层强制 256-bit TLS 1.3 套件并沿用 `tls-ring` 跟随上游 PQC 演进。规范：[security.md](../specs/architecture/security.md) · [session.md](../specs/network/session.md)

---

## 已归档早期与合并决策映射表（`0001–0018, 0024`）

下列历史编号已迁入 [`archive/adr-superseded/`](../../archive/adr-superseded/) 保留原始上下文，其有效决策已收敛合并或被更替至对应活跃 ADR：

| 历史编号 | 归档原文 | 接替的活跃 ADR | 说明 |
| --- | --- | --- | --- |
| `0001` | [0001-network-identity-genesis-credential.md](../../archive/adr-superseded/0001-network-identity-genesis-credential.md) | [ADR-0035](0035-p2panda-signed-network-authority.md) | 合并至创世权威与管理复制 |
| `0002` | [0002-precode-single-redemption-node.md](../../archive/adr-superseded/0002-precode-single-redemption-node.md) | [ADR-0037](0037-genesis-backup-node-replacement-and-migration.md) | 合并至单点核销入网与迁移 |
| `0003` | [0003-authorization-state-correction.md](../../archive/adr-superseded/0003-authorization-state-correction.md) | [ADR-0036](0036-network-secret-and-restricted-admission-boundary.md) | 合并至准入边界与离线授权修正 |
| `0004` | [0004-network-admission-secret.md](../../archive/adr-superseded/0004-network-admission-secret.md) | [ADR-0036](0036-network-secret-and-restricted-admission-boundary.md) | 合并至网络准入秘密与受限边界 |
| `0005` | [0005-side-channel-control-bootstrap.md](../../archive/adr-superseded/0005-side-channel-control-bootstrap.md) | [ADR-0039](0039-browser-webrtc-relay-and-wss-fallback.md) | 合并至受限控制握手与建路 |
| `0006` | [0006-prepare-network-migration-before-switch.md](../../archive/adr-superseded/0006-prepare-network-migration-before-switch.md) | [ADR-0037](0037-genesis-backup-node-replacement-and-migration.md) | 合并至先验后退私网迁移 |
| `0007` | [0007-signed-management-authority-mapping.md](../../archive/adr-superseded/0007-signed-management-authority-mapping.md) | [ADR-0035](0035-p2panda-signed-network-authority.md) | 合并至创世签名作者与前态校验 |
| `0008` | [0008-genesis-recovery-credential-pins-create.md](../../archive/adr-superseded/0008-genesis-recovery-credential-pins-create.md) | [ADR-0035](0035-p2panda-signed-network-authority.md) | 合并至创世凭证固定 canonical `Create` |
| `0009` | [0009-unified-session-and-capability-based-paths.md](../../archive/adr-superseded/0009-unified-session-and-capability-based-paths.md) | [ADR-0039](0039-browser-webrtc-relay-and-wss-fallback.md) | 合并至统一会话与能力驱动建路 |
| `0010` | [0010-preserve-upstream-early-data-interface.md](../../archive/adr-superseded/0010-preserve-upstream-early-data-interface.md) | [ADR-0039](0039-browser-webrtc-relay-and-wss-fallback.md) | 合并至准入前禁交付 early-data |
| `0011` | [0011-native-local-socket-identity.md](../../archive/adr-superseded/0011-native-local-socket-identity.md) | [ADR-0039](0039-browser-webrtc-relay-and-wss-fallback.md) | 合并至原生本地 socket 身份解耦 |
| `0012` | [0012-preserve-library-contracts-and-defaults.md](../../archive/adr-superseded/0012-preserve-library-contracts-and-defaults.md) | [ADR-0019](0019-miopunch-application-on-p2panda-and-iroh.md) · [ADR-0039](0039-browser-webrtc-relay-and-wss-fallback.md) | 兼容范围收敛至同版 MioCube |
| `0013` | [0013-genesis-recovery-card-without-mandatory-password.md](../../archive/adr-superseded/0013-genesis-recovery-card-without-mandatory-password.md) | [ADR-0035](0035-p2panda-signed-network-authority.md) | 合并至恢复卡默认口令加密 |
| `0014` | [0014-browser-role-parity-with-contextual-reminders.md](../../archive/adr-superseded/0014-browser-role-parity-with-contextual-reminders.md) | [ADR-0038](0038-scoped-invitations-guests-and-subtractive-service-acl.md) | 合并至浏览器与原生管理权平等 |
| `0015` | [0015-confirm-each-genesis-operation.md](../../archive/adr-superseded/0015-confirm-each-genesis-operation.md) | [ADR-0035](0035-p2panda-signed-network-authority.md) | 合并至创世高权限逐项确认 |
| `0016` | [0016-preserve-node-identity-on-device-replacement.md](../../archive/adr-superseded/0016-preserve-node-identity-on-device-replacement.md) | [ADR-0037](0037-genesis-backup-node-replacement-and-migration.md) | 合并至加密换机迁移同一节点 |
| `0017` | [0017-guest-access-with-scoped-invitations.md](../../archive/adr-superseded/0017-guest-access-with-scoped-invitations.md) | [ADR-0038](0038-scoped-invitations-guests-and-subtractive-service-acl.md) | 合并并修正为正式成员减法 ACL |
| `0018` | [0018-shared-vue-ui-with-tauri-shells.md](../../archive/adr-superseded/0018-shared-vue-ui-with-tauri-shells.md) | [ADR-0022](0022-native-shell-ux.md) | Vue／Tauri 早期选型已退役 |
| `0024` | [0024-file-channel-window.md](../../archive/adr-superseded/0024-file-channel-window.md) | [ADR-0021](0021-business-channel-continuity.md) | 文件不设专用窗口，合并至通道流控 |
