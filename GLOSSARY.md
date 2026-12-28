# MioCube 领域词汇表

**MioCube** 是去中心化私网与跨设备协作软件的产品名（源自《日常》中长野原美绪的两个木方块发饰）；包名、命令行、协议与技术标识符统一使用 `miocube`。本仓库为单一限界上下文（Single Bounded Context），所有术语按与[模块规范](docs/specs/README.md)和[架构决策记录](docs/adr/README.md)完全同构的五大模块组织，代码、界面与新文档须统一使用规范术语并避开 `_Avoid_` 所列废弃或歧义词。

## 身份与授权（Identity）

**网络身份（Network Identity）**:
独立于管理设备的私网唯一标识，由创世凭证所锚定的网络根确定。归属：[genesis.md](docs/specs/identity/genesis.md)。
_Avoid_: 网络显示名、单台管理员设备 ID

**节点身份（Node Identity）**:
一个逻辑节点的密码学唯一标识，独立于其网络地址、数据路径、所属私网或显示名。归属：[genesis.md](docs/specs/identity/genesis.md)。
_Avoid_: 设备显示名、IP 地址、临时会话 ID

**创世凭证（Genesis Credential）**:
特定私网的根权限材料，绑定网络身份并决定根管理权威。归属：[genesis.md](docs/specs/identity/genesis.md)。
_Avoid_: 日常管理员身份、网络准入秘密

**创世恢复卡（Genesis Recovery Card）**:
创世凭证的便携机密备份（默认经口令加密封装），独立于节点备份或管理历史副本。归属：[genesis.md](docs/specs/identity/genesis.md)。
_Avoid_: 节点备份（NodeBackup）、普通配置文件备份

**创世提权（Genesis Elevation）**:
针对单次高危特权操作（如修改虚拟网地址池或管理恢复）的逐项创世授权确认。归属：[genesis.md](docs/specs/identity/genesis.md)。
_Avoid_: 永久免确认管理员会话、操作系统 UAC 提权

**管理恢复（Management Recovery）**:
使用创世凭证在原私网内重建有效管理权威的流程，不创建新网络。归属：[genesis.md](docs/specs/identity/genesis.md)。
_Avoid_: 重新建网、私网迁移

**节点角色（Node Role）**:
节点在私网中的三类身份层级——访客（Guest）、普通成员（Ordinary Member）与管理员（Administrator）；创世凭证保管独立于节点角色之外，不构成第四种角色。归属：[access.md](docs/specs/identity/access.md)。
_Avoid_: 本机操作员（Operator）、本机管理员（Admin）

**日常管理员（Daily Administrator）**:
持有私网日常管理授权、负责普通成员审批与服务访问策略治理的成员节点。归属：[authorization.md](docs/specs/identity/authorization.md)。
_Avoid_: 创世凭证持有人、本机操作员（Operator）

**管理员撤权（Administrator Revocation）**:
撤销成员的日常管理员角色，但不终止其在私网中的普通成员资格。归属：[authorization.md](docs/specs/identity/authorization.md)。
_Avoid_: 成员移除（Member Removal）、主动退网

**成员资格与授权（Membership and Authorization）**:
区分“归属某个私网”（成员资格）与“获准执行某项管理或业务操作”（授权）的两层独立概念。归属：[authorization.md](docs/specs/identity/authorization.md)。

**本地授权状态（Local Authorization State）**:
节点基于本地已验证控制状态记录推导出的当前生效权限视图。归属：[authorization.md](docs/specs/identity/authorization.md)。

**本地网络状态（Local Network State）**:
节点本地持有的私网状态全集，涵盖成员资格、管理授权与对端联系信息。归属：[authorization.md](docs/specs/identity/authorization.md)。

**控制状态历史（Control-State History）**:
构成私网成员与策略演进的签名管理记录及其因果验证依赖集合。归属：[authorization.md](docs/specs/identity/authorization.md)。

**同步完成（Synchronization Completion）**:
单次状态交换中针对指定来源与范围的全部记录均已完成验证并持久落盘的节点状态。归属：[authorization.md](docs/specs/identity/authorization.md)。

**服务访问策略（Service-Access Policy）**:
决定某提供端向哪些设备开放特定服务的签名规则；正式成员遵循减法 ACL（开启总开关默认写入 `members: true` 放行同网正式成员，按设备通过 `denied` 排除且显式拒绝优先），访客严格默认拒绝并仅凭受限签名邀请获权。归属：[access.md](docs/specs/identity/access.md)。
_Avoid_: 成员默认拒绝（Default-Deny Member ACL）、服务能力声明

**邀请信任（Invitation Trust）**:
通过人工可信渠道交付邀请，从而确认目标私网身份与初始联系信息的信任根基。归属：[join.md](docs/specs/identity/join.md)。

**预授权邀请码（Precode）**:
附带预先核准额度的入网邀请凭证，用于在指定核销节点上完成免人工二次审批的快速入网。归属：[join.md](docs/specs/identity/join.md)。
_Avoid_: 公开加入链接、网络准入秘密

**指定核销节点（Designated Redemption Node）**:
唯一持有并裁决某份预授权邀请码核销账本的成员节点。归属：[join.md](docs/specs/identity/join.md)。

**网络准入秘密（Network Admission Secret）**:
用于门控受限控制引导接入的共享私网秘密（俗称网络密钥），本身既不是节点身份，也不是成员或管理授权。归属：[secret.md](docs/specs/identity/secret.md)。
_Avoid_: 管理员私钥、创世凭证、节点身份、成员授权凭证

**准入秘密交付（Admission-Secret Delivery）**:
向已获批准入网的节点安全提供当前网络准入秘密的过程。归属：[secret.md](docs/specs/identity/secret.md)。

**准入秘密轮换（Admission-Secret Rotation）**:
用新秘密替换私网现有共享网络准入秘密并逐步失效旧秘密的操作。归属：[secret.md](docs/specs/identity/secret.md)。

**准入成功（Admission Success）**:
加入节点已持久接收并验证其成员授权记录与网络准入秘密的终态，标志着正式入网成立。归属：[join.md](docs/specs/identity/join.md)。

**待完成入网（Pending Admission Completion）**:
成员批准记录已产生但加入节点尚未收齐全部必需材料（授权或准入秘密）的中间状态。归属：[join.md](docs/specs/identity/join.md)。

**新邀请码补完入网（Admission Completion via a New Precode）**:
通过签发新的预授权邀请码完成未竟入网流程，而非转移原核销节点的邀请账本。归属：[join.md](docs/specs/identity/join.md)。

**手动入网拒绝（Manual-Admission Rejection）**:
明确终止单次人工入网申请的裁决操作。归属：[join.md](docs/specs/identity/join.md)。

**访客节点（Guest Node）**:
凭限时、单提供端、单服务的签名邀请临时接入的外部设备，不享有正式成员的 `members: true` 默认访问权，亦不可访问桌面输入、桌面串流、通知同步与虚拟组网。归属：[access.md](docs/specs/identity/access.md)。
_Avoid_: 临时正式成员、普通成员、只读成员

**成员有效期（Membership Lifetime）**:
成员或访客资格本身的存续时长，独立于邀请码可被核销的有效窗口。归属：[join.md](docs/specs/identity/join.md)、[access.md](docs/specs/identity/access.md)。
_Avoid_: 邀请码核销窗口

**断连（Disconnection）**:
节点与对端之间网络通信的暂时中断，不改变节点在私网中的成员资格或授权。归属：[join.md](docs/specs/identity/join.md)。
_Avoid_: 主动退网、成员移除

**主动退网（Leaving a Network）**:
节点自愿终止自身在当前私网成员资格的显式操作。归属：[join.md](docs/specs/identity/join.md)。
_Avoid_: 断连、关闭应用窗口、暂停节点

**成员移除（Member Removal）**:
由有权管理员签署记录撤销目标设备私网成员资格的操作，生效后须立即切断活跃业务。归属：[authorization.md](docs/specs/identity/authorization.md)。
_Avoid_: 管理员撤权、断连

**重新入网（Rejoining）**:
节点在主动退网或被移除后，作为新成员授权重新加入私网的流程。归属：[join.md](docs/specs/identity/join.md)。
_Avoid_: 节点替换（Node Migration）、恢复联网

**私网迁移（Network Migration）**:
将节点从一个 MioCube 私网迁至另一个私网的操作，由目标私网独立授予新的成员资格。归属：[network-migration.md](docs/specs/identity/network-migration.md)。
_Avoid_: 接入网络变化（Access-Network Change）、节点替换（Node Migration）

**迁移预备（Migration Preparation）**:
在源私网仍保持活动时先行验证目标私网连通性与入网条件的预检阶段。归属：[network-migration.md](docs/specs/identity/network-migration.md)。

**单一活动网络（Single Active Network）**:
节点同一时刻仅在一个活动私网中运行常规业务服务的单网约束模型。归属：[network-migration.md](docs/specs/identity/network-migration.md)。

**节点替换（Node Migration）**:
将同一逻辑节点身份迁移到替换硬件的换机流程；若两台设备需并发在线，则应新建另一节点。归属：[replacement.md](docs/specs/identity/replacement.md)。
_Avoid_: 重新入网（Rejoining）、新增并发设备

**节点备份（Node Backup / `NodeBackup`）**:
既有节点的便携备份数据，专用于同身份换机替换，不包含私网创世根私钥。归属：[replacement.md](docs/specs/identity/replacement.md)。
_Avoid_: 创世恢复卡（Genesis Recovery Card）

**加密信封（Encrypted Envelope）**:
供节点备份与创世恢复卡共用的口令保护、用途绑定的密文封装格式。归属：[genesis.md](docs/specs/identity/genesis.md)、[replacement.md](docs/specs/identity/replacement.md)。

## 网络与路径（Network）

**信令（Signaling）**:
设备首次入网配对或打洞直连前，用于交换极轻量（约 ~2 KB）端到端加密地址与握手信息的协调通道（涵盖外部 `iroh-relay` 的 `ResourceUse::Signaling` 与网内已连成员代传的 `MemberSignaling`），本身不承载远程桌面或文件等业务数据流量。归属：[contact.md](docs/specs/network/contact.md)、[dial.md](docs/specs/network/dial.md)。
_Avoid_: 数据中继（Data Relay）、把信令与数据中继混为一谈

**打洞（Hole Punching）**:
节点通过地址观察（`Obs` / `QAD` / `STUN`）获知公网映射地址，并经信令协调穿透双端 NAT／防火墙以建立点对点直连（UDP／TCP）的过程。归属：[udp.md](docs/specs/network/udp.md)、[paths.md](docs/specs/network/paths.md)、[dial.md](docs/specs/network/dial.md)。
_Avoid_: 内网穿透端口映射（Port Forwarding）

**中继（Relay / `DataRelay`）**:
当双端打洞无法建立直连时，代为转发端到端加密业务流量的通道，按载体分为外部盲中继（`iroh-relay`）与网内成员数据中继（`MID1`）。归属：[relay.md](docs/specs/network/relay.md)。
_Avoid_: 明文代理、控制面信令

**接入网络变化（Access-Network Change）**:
设备底层物理或运营商网络切换（如 Wi-Fi 切蜂窝网络），只影响对端可达路径，不改变 MioCube 私网成员资格。归属：[paths.md](docs/specs/network/paths.md)。
_Avoid_: 私网迁移（Network Migration）

**联系与发现（Contact / Discovery）**:
节点定位对端候选地址并交换建连控制消息的过程。归属：[contact.md](docs/specs/network/contact.md)。

**私有信令（Private Signaling）**:
面向目标端点端到端加密保护的建连与打洞协调消息。归属：[contact.md](docs/specs/network/contact.md)。

**控制引导（Control Bootstrap）**:
在常规业务会话可用之前，经受限且受保护通道完成身份与准入核验的初始通信阶段。归属：[contact.md](docs/specs/network/contact.md)。

**默认资源配置（Default Resource Configuration）**:
节点初始化或未自定义时使用的默认联系、地址观察与中继资源基线配置。归属：[dial.md](docs/specs/network/dial.md)。

**控制面资源（Control-Plane Resource）**:
由扁平可编辑的地址观察列表（`Obs` / `QAD` / `STUN`）与约 2 KB 轻量加密打洞信令（`Signaling`）构成的控制面基础设施，与业务数据面中继彻底解耦；即使关闭全部外部数据中继，仍可独立完成纯 P2P 直连打洞。归属：[dial.md](docs/specs/network/dial.md)、[contact.md](docs/specs/network/contact.md)。
_Avoid_: 数据中继服务器、把中继当成唯一打洞入口

**节点维护策略（Node Maintenance Policy）**:
约束节点后台对端联系、待命保活与路径探索预算的策略配置。归属：[dial.md](docs/specs/network/dial.md)。

**地址作用域（Address Scope）**:
独立于传输协议对端点地址进行的分类：物理私网 LAN、公网互联网或虚拟隧道/共享 Overlay（`AddressScope`）。归属：[paths.md](docs/specs/network/paths.md)。
_Avoid_: 把虚拟隧道/VPN 网卡归为物理局域网

**多 VPN 物理网卡旁路（Physical-NIC QUIC Bypass）**:
当企业 VPN 或代理隧道劫持私网路由时，通过 4 级选口直接绑定物理网卡收发 QUIC/UDP 探测与直连流量的旁路机制，防止隧道套娃与内网流量绕路（`src/nat_direct.rs`、`vendor/iroh`）。归属：[paths.md](docs/specs/network/paths.md)、[dial.md](docs/specs/network/dial.md)。
_Avoid_: Overlay 隧道套娃、强制走 VPN 默认路由

**端口映射（Port Mapping）**:
节点借助本地网关 UPnP / PCP / NAT-PMP 申请入站 UDP/TCP 映射端口以提升公网直连可达性的机制，运行状态由 `PortMappingRuntimeStatus` 上报（`src/resources.rs`）。归属：[dial.md](docs/specs/network/dial.md)。
_Avoid_: TCP/UDP 端口转发业务服务（Forwarding）

**数据路径（Data Path）**:
实际承载两端加密会话报文的传输路径（直连或中继）。归属：[paths.md](docs/specs/network/paths.md)。

**主路径协同（Primary-Path Coordination）**:
令共享成员 QUIC 会话双端就同一活动主数据路径达成一致的机制，同时允许任一端否决单向劣化的路径。归属：[paths.md](docs/specs/network/paths.md)。

**数据面中继（Data-Plane Relay）**:
在直连不可达时转发端到端加密业务流量的转发平面，按 `P0 直连 → P1 专职中继节点与自建外部盲中继 → P2 机会成员中继 → P3 官方公共兜底` 阶梯择优，且与控制面资源解耦。归属：[relay.md](docs/specs/network/relay.md)。
_Avoid_: 控制面信令服务器、明文流量代理

**外部盲中继（External Blind Relay）**:
不具备 MioCube 私网成员身份的外部 `iroh-relay` 服务节点（官方兜底或自建，支持独立 `auth_token` 鉴权且严禁拼入公开 `RelayUrl`），仅透传端到端加密流量而无法窥探业务内容。归属：[relay.md](docs/specs/network/relay.md)。
_Avoid_: DERP（Tailscale 专有旧称，MioCube 统一称外部盲中继或 iroh-relay）、成员中继节点

**成员数据中继（Member Data Relay）**:
经由已准入同网原生设备通过外层共享 QUIC 会话（`MID1`）一跳转发端到端加密 QUIC 数据报的网内转发机制，按职责分为专用中继节点与机会成员中继。归属：[relay.md](docs/specs/network/relay.md)。
_Avoid_: 外部盲中继、多跳路由转发

**专用中继节点（Dedicated Relay Peer）**:
由管理员通过签名治理指定的网内高带宽常驻转发成员，支持固定端口/公网提示与常驻热会话，免公网域名与 TLS 证书配置直接执行 QUIC UDP 转发；可选 `relay-only` 仅转发角色，不享有 `members: true` 的默认业务访问权。归属：[relay.md](docs/specs/network/relay.md)。
_Avoid_: 机会成员中继、外部盲中继、普通业务成员

**机会成员中继（Opportunistic Member Relay）**:
默认在桌面等非计量原生正式成员上按需开启的网内一跳兜底转发档位（`P2`），在无直连且无更优 `P1` 中继时借用既有健康外层会话转发流量；移动或计量网络默认关闭（`No Relay`）。归属：[relay.md](docs/specs/network/relay.md)。
_Avoid_: 专用中继节点、常驻公网中继

**共享成员 QUIC 会话（Shared Member QUIC Session）**:
一对已准入成员设备之间共用的底层 QUIC 连接，所有常规业务流、实时媒体流与虚拟组网数据报均复用该会话。归属：[session.md](docs/specs/network/session.md)。
_Avoid_: 每项服务各自独立建连

**按流分路（Per-Stream Load Balancing）**:
将同一共享成员会话上并发打开的多条业务流分派到多条合格直连路径承载的调度机制。归属：[session.md](docs/specs/network/session.md)。

**业务通道（Business Channel）**:
已授权应用的持久化读写上下文，独立于当前承载它的底层传输流，支持短时断流接回；通道层字节确认不代表接收方已将文件落盘保存。归属：[channel.md](docs/specs/network/channel.md)。
_Avoid_: MQTT 数据通道 / IRC 数据通道（早期传输原型，已由单栈 iroh QUIC 会话与业务通道取代）、单次 QUIC 传输流

**通道接管位置（Channel Takeover Position）**:
接收端业务通道已承接连续字节流交付责任的偏移位置，即使当前底层传输流断开仍可从此接续；此时上层应用未必已读取该批字节。归属：[channel.md](docs/specs/network/channel.md)。
_Avoid_: 应用已消费完成、文件已落盘确认

## 业务服务（Services）

**应用服务（Application Service）**:
构建在成员会话之上、面向用户交付的具体跨设备业务能力（文件、剪贴板、通知、键鼠、串流、端口转发、内网 Web、远程终端与虚拟组网）。归属：[docs/specs/README.md](docs/specs/README.md)。

**服务能力声明（Service Capability Declaration）**:
节点向对端宣告自身具备并开启了哪些服务能力的元数据，不构成对任何对端的访问授权。归属：[access.md](docs/specs/identity/access.md)。
_Avoid_: 服务访问策略（Service-Access Policy）、已获准访问

**虚拟组网（Virtual Networking）**:
基于共享成员 QUIC DATAGRAM 的三层单播覆盖网络，用于成员间 L1 虚拟 IP 互访及经批准的远端 L3 子网路由访问；无默认出口路由、无二层广播。归属：[virtual-network.md](docs/specs/services/virtual-network.md)。
_Avoid_: Exit Node（默认出口代理）、二层 TAP 桥接

**网络地址池（Network Address Pool）**:
全网唯一的 IPv4 私有段（默认 `100.64.0.0/10`）与按网络锚派生的 IPv6 ULA `/48` 地址池，用于确定性派生全部成员 L1 VIP 与 4via6 站点前缀，仅创世权限管理员可签名修改。归属：[virtual-network.md](docs/specs/services/virtual-network.md)。
_Avoid_: 物理局域网网段、动态 DHCP 地址池

**L1 虚拟 IP（L1 VIP）**:
按网络身份、地址池与成员公钥在全网地址池内确定性派生给成员节点的专属虚拟 IPv4/IPv6 地址。归属：[virtual-network.md](docs/specs/services/virtual-network.md)。
_Avoid_: 物理网卡 IP、公网反射地址

**L3 子网路由（L3 Subnet Route）**:
指向某个提供端背后物理 LAN 子网的逻辑路由对象，独立于其访问 ACL 规则及各个提供端发出的路由通告。归属：[virtual-network.md](docs/specs/services/virtual-network.md)。
_Avoid_: 路由通告（Route Offer）、默认路由

**4via6**:
将远端站点的 IPv4 目标编码进本私网 IPv6 ULA `/48` 前缀内的 `/96` 站点路由映射方案，用于无冲突区分多个重叠私网 IPv4 子网。归属：[virtual-network.md](docs/specs/services/virtual-network.md)。
_Avoid_: 裸 IPv4 子网强制覆盖

**路由通告（Route Offer）**:
某个特定提供端针对一条逻辑 L3 子网路由发布的供给宣告，须经管理员批准与消费端本机接受后方可生效。归属：[virtual-network.md](docs/specs/services/virtual-network.md)。
_Avoid_: 已生效子网路由

**L3 路由三闸门（L3 Route Three-Gates）**:
子网路由生效必须依次通过的三道独立关口：提供端发布（Publish）、管理员批准（Approve）与消费端本机接受（Accept）；通过三闸门仍须在路由器接受访问 ACL 校验。归属：[virtual-network.md](docs/specs/services/virtual-network.md)。
_Avoid_: 发布即全网自动安装、批准即免 ACL 放行

**剪贴板接力（Clipboard Relay）**:
由源设备通告当前剪贴板条目摘要并按需向获授权参与者提供实际内容的跨设备共享服务。归属：[clipboard.md](docs/specs/services/clipboard.md)。

**粘贴租约（Paste Lease）**:
在接收方确认粘贴剪贴板文件后，跨短暂路径切换或重连保留该次文件选择可读性的会话租约，直至传输完成、取消或撤权。归属：[clipboard.md](docs/specs/services/clipboard.md)。
_Avoid_: 本地控制面流租约（Stream Lease）

**通知同步（Notification Sync）**:
将已授权同网成员设备新产生的系统通知实时镜像到订阅设备的协作服务，严格拒绝访客接入。归属：[notifications.md](docs/specs/services/notifications.md)。

**通知生命周期（Notification Lifetime）**:
自源设备观测到一条新通知起至其退场止的唯一生命期；操作系统复用同一通知键会开启新的通知生命周期。归属：[notifications.md](docs/specs/services/notifications.md)。

**通知展示租约（Notification Display Lease）**:
约束观看端在未收到源端新鲜确认时最长可继续展示一条镜像通知的时限边界。归属：[notifications.md](docs/specs/services/notifications.md)。

**通知动作（Notification Action）**:
针对源通知特定版本签发的一次性操作许可（如关闭或快捷回复），与观看端仅在本地隐藏副本的行为相互独立。归属：[notifications.md](docs/specs/services/notifications.md)。
_Avoid_: 本地隐藏镜像通知

**文件任务（File Task）**:
面向特定接收方追踪一次文件发送或接收全过程（含校验与落盘保存确认）的业务对象。归属：[files.md](docs/specs/services/files.md)。
_Avoid_: 业务通道字节接收完成

**桌面串流会话（Desktop Stream Session）**:
连接至对端某一显示器的实时画面、系统音频与窗口内绝对键鼠控制会话，采用独立低延迟四通道媒体传输，区别于可断线补发的业务通道，亦与屏边越界桌面输入自动互斥。归属：[stream.md](docs/specs/services/stream.md)。
_Avoid_: 可恢复业务通道、屏边越界键鼠输入

**宿主机显示模式（Host Display Mode）**:
决定桌面串流会话期间保持宿主机显示器物理分辨率不变，还是临时匹配观看端分辨率并在结束后自动还原的显示策略。归属：[stream.md](docs/specs/services/stream.md)。
_Avoid_: 编码分辨率上限（Encode Resolution Cap）

**编码分辨率上限（Encode Resolution Cap）**:
在不改变宿主机物理显示模式的前提下，仅对编码端 GPU 输出视频帧尺寸进行等比封顶的上限设置。归属：[stream.md](docs/specs/services/stream.md)。
_Avoid_: 宿主机显示模式、宿主机物理分辨率修改

**恒定帧率（Constant FPS）**:
桌面串流可选的编码输出节拍模式，开启后在画面静止或刷新率低于目标帧率时于 GPU 侧复用最新纹理快照维持恒定输出帧率，拥塞时仍遵循分级降频策略。归属：[stream.md](docs/specs/services/stream.md)。
_Avoid_: 禁用拥塞降频、软件轮询死等

**沉浸模式（Immersive Mode）**:
桌面串流窗口聚焦时的可选系统键透传模式，将 `Win`、`Alt+Tab`、`Alt+Esc` 转发至被控端；逃生热键 `Ctrl+Alt+~` 始终由本地拦截以随时退出并释放按键。归属：[stream.md](docs/specs/services/stream.md)。
_Avoid_: 永久接管全部本地系统热键

**远程终端会话（Remote Shell Session）**:
存活于远端节点的工作区上下文，独立于当前附着在其上的临时终端窗口连接，断线重连后可继续接回原工作区。归属：[terminal.md](docs/specs/services/terminal.md)。
_Avoid_: 一次性终端窗口连接

## 客户端与宿主（Client & Hosts）

**NSH v4 客户端宿主（NSH v4 Host）**:
基于 Longbridge Native Shell（NSH）构建的 MioCube 桌面、移动与 Web 唯一工作台界面壳，只订阅本机唯一 Rust 节点而不自建第二个节点（`platform/nsh-onboarding`）。归属：[hosts.md](docs/specs/client/hosts.md)。
_Avoid_: Tauri 壳 / Vue 前端 / UI v3（均已退役）、Electron / WebView 壳

**平台原生皮肤（PlatformSkin）**:
UI v4 面向三大操作系统交互范式的原生皮肤枚举——`FluentWin11`、`Material3Android` 与 `AppleDesktop`，配合外观模式与强调色令牌驱动对应壳层布局（`platform/nsh-onboarding/src/theme_v4.rs`）。归属：[hosts.md](docs/specs/client/hosts.md)。
_Avoid_: Tauri 壳 / Vue 前端 / UI v3（均已退役）、跨平台一套硬编码样式

**日常透镜（Daily Lens）**:
UI v4 面向日常跨设备协作的默认工作台视角，聚焦设备列表、本机能力状态、文件/剪贴板/通知与一键串流观看，不将底层运维与组网细节铺满首页（`platform/nsh-onboarding/src/daily_lens_v4.rs`）。归属：[hosts.md](docs/specs/client/hosts.md)。
_Avoid_: 全功能平铺控制台、调试面板

**开发透镜（Dev Lens）**:
UI v4 面向开发者远程运维的工作台视角，集中管理远程终端工作区、端口转发（`forward`）与内网 Web 暴露（`serve`）（`platform/nsh-onboarding/src/dev_lens_v4.rs`）。归属：[hosts.md](docs/specs/client/hosts.md)。
_Avoid_: 日常协作首页、系统设置页

**私网透镜（Mesh Lens）**:
UI v4 面向虚拟组网运维的工作台视角，集中呈现 L1 虚拟 IP 拓扑、地址池配置、L3 子网路由审批/接受与 4via6 规则（`platform/nsh-onboarding/src/mesh_lens_v4.rs`）。归属：[hosts.md](docs/specs/client/hosts.md)。
_Avoid_: 因果连接体检页、系统网卡面板

**单设备串流上限（PeerStreamCaps）**:
观看端按被控设备 `NodeId` 独立绑定并持久化的桌面串流最高帧率与最高码率上限，用于在多台被控机之间保留差异化的画质与带宽边界（`crates/miocube-types/src/desktop_stream.rs`）。归属：[stream.md](docs/specs/services/stream.md)、[hosts.md](docs/specs/client/hosts.md)。
_Avoid_: 全局串流默认偏好、宿主机显示模式

**因果连接体检（Causal Health Check）**:
UI v4 遵循重事实轻探测（Fact-over-Probe）且内网与外网解耦的 `N0..N4` 因果诊断图——沿 `N0 本机服务 → N1 物理局域网 → N2 外网/中转 → N3 对端路径` 归因，并独立标注正交的 `N4 本机能力异常`，纯内网在线时不误报断网（`platform/nsh-onboarding/src/diag_slots.rs`）。归属：[diagnostics.md](docs/specs/client/diagnostics.md)。
_Avoid_: Netcheck 面板（netcheck 仅为底层本地探测手段，不得直接作为日常用户界面概念暴露）、单一全局在线红绿灯

**底层网络探测（Netcheck）**:
经 `miocube netcheck` 触发的一次性本地 UDP 可达性、地址族、NAT 映射类型与外部中继探测，仅作因果连接体检与 CLI 排障的底层输入事实之一。归属：[diagnostics.md](docs/specs/client/diagnostics.md)。
_Avoid_: 因果连接体检（Causal Health Check）、节点最终在线判定

**产品 Ping（Product Ping）**:
经普通共享成员业务流向对端 Ping 服务发起的手工连通性与时延探测，复用正常拨号与选路策略。归属：[diagnostics.md](docs/specs/client/diagnostics.md)。
_Avoid_: 操作系统 ICMP Ping、后台维护心跳

**链路信息（Link Information）**:
本机面向已准入对端汇总展示成员会话、活跃数据路径、选路结果及 RTT/丢包观测值的诊断视图。归属：[diagnostics.md](docs/specs/client/diagnostics.md)。

**链路吞吐基准测速（Link Throughput Benchmark）**:
在已准入成员对端间不落盘执行的「通道 1流/4流」与「裸 TCP 1流/4流」持续速率对照测速，用于实测业务通道吞吐并与物理链路基线比对（`src/native_link_throughput.rs`）。归属：[diagnostics.md](docs/specs/client/diagnostics.md)。
_Avoid_: 文件传输任务、带宽限速配置

**浏览器客户端（Browser Client）**:
通过 NSH Web 后端与自身 Rust/WASM 节点独立参与私网的浏览器或 PWA 实例，页面关闭仅表示断连而不结束成员资格。归属：[hosts.md](docs/specs/client/hosts.md)。
_Avoid_: 无状态网页代理终端

**浏览器角色平等（Browser Role Parity）**:
浏览器与原生安装版共享完全一致的成员、管理与创世权限模型，平台能力限制只通过上下文提示表达，不衍生额外的受限身份层级。归属：[hosts.md](docs/specs/client/hosts.md)、[access.md](docs/specs/identity/access.md)。

**后台节点服务（Host Service）**:
独立于图形窗口与用户登录会话运行的机器级后台服务，独占设备节点身份、联网、授权与异常恢复（Windows Session 0 `LocalSystem` 或 Linux `miocube daemon`）。归属：[hosts.md](docs/specs/client/hosts.md)。
_Avoid_: 用户托盘进程、独立 UI 节点

**桌面代理（Desktop Agent）**:
Windows 后台服务模式下运行在当前活动控制台会话的 `SYSTEM` 进程角色，负责跨锁屏、UAC 与管理员窗口的采集、编码与键鼠注入，随控制台会话切换自动迁移。归属：[hosts.md](docs/specs/client/hosts.md)。
_Avoid_: Session 0 后台节点服务、用户伴随进程

**用户伴随进程（User Companion）**:
运行在登录用户 Medium-IL 会话中的图形与协作进程，承载 NSH 工作台、串流观看窗口、剪贴板、拖放与用户文件 I/O，经受控本地 IPC 接入唯一后台节点而不另建节点。归属：[hosts.md](docs/specs/client/hosts.md)。
_Avoid_: 后台节点服务、独立第二节点

**单进程独立模式（Standalone Mode）**:
未安装系统服务或显式指定 `--standalone` 时，由桌面进程在同一用户会话内直接托管原生节点的运行形态；用于免提权调试与测试，不提供 Windows 锁屏/UAC 穿透与开机登录前在线能力。归属：[hosts.md](docs/specs/client/hosts.md)。
_Avoid_: 后台服务模式

**节点代次（NodeEpoch）**:
本地宿主在节点重启、私网切换或控制连接重建时单调递增的生命周期代次号，用于阻止旧代异步回调与迟到事件写回当前界面视图（`platform/nsh-onboarding/src/node/command_loop.rs`）。归属：[hosts.md](docs/specs/client/hosts.md)。
_Avoid_: 控制状态历史修订、媒体流 epoch

**只读调用方（ReadOnly）**:
本地控制面上仅获授只读查询与诊断白名单权限的本机调用身份，不等同于私网内的只读成员角色。归属：[hosts.md](docs/specs/client/hosts.md)。
_Avoid_: 访客节点、网络只读成员

**操作员（Operator）**:
获本机委派执行日常联网启停、常规配置与有权业务操作的本地身份，本身不授予私网管理员权限。归属：[hosts.md](docs/specs/client/hosts.md)。
_Avoid_: 日常管理员（Daily Administrator）、本机管理员（Admin）

**本机管理员（Admin）**:
可管理本机宿主特权、委派操作员及调用受限本地操作（建网、入网、备份恢复）的本机最高调用身份；其本机权限仍须与私网签名授权及创世确认分开核验。归属：[hosts.md](docs/specs/client/hosts.md)。
_Avoid_: 日常管理员（Daily Administrator）、创世凭证持有人

## 系统架构与安全（Architecture & Security）

**MioCube / `miocube`**:
产品名称在所有界面与文档中统一写作 **MioCube**；包名、命令、协议、目录与服务前缀等技术标识符统一使用 `miocube`。归属：[AGENTS.md](AGENTS.md)、[dependencies.md](docs/specs/architecture/dependencies.md)。
_Avoid_: MioPunch（仅保留在历史仓库路径与已归档 Plane 票号 MIOPUNCH-* 中）

**减法服务访问控制（Subtractive Service ACL）**:
MioCube 对正式成员采用的服务授权模型：开启某项服务总开关时默认写入 `members: true`（对同网正式成员自动放行），单设备例外仅通过 `denied` 做减法屏蔽且显式拒绝始终优先；访客严守默认拒绝（Default Deny），必须凭受限签名邀请显式授权。归属：[access.md](docs/specs/identity/access.md)。
_Avoid_: 成员默认拒绝（Default-Deny Member ACL，已被正式成员默认放行 + 按设备排除取代）、正式成员白名单模型

**LocalAPI**:
经本机 Named Pipe（Windows）或 Unix Domain Socket（Linux）暴露的类型化本地命令、响应与实时事件接口，供同版 CLI 与图形宿主复用，严格独立于跨节点成员协议。归属：[hosts.md](docs/specs/client/hosts.md)。
_Avoid_: 成员网络协议、开放式本地 HTTP API

**HostControl**:
NSH 工作台跨越不同宿主进程布局（后台服务模式、单进程独立模式、Android 进程内服务与 Web 适配器）调用唯一节点的统一本地控制契约。归属：[hosts.md](docs/specs/client/hosts.md)。
_Avoid_: 底层管道帧协议、单平台私有桥接

**流租约（Stream Lease）**:
本地控制面为活跃长生命周期流、协作桥接或事件订阅签发的会话绑定许可（`src/local_frame.rs`、`src/windows_service/leases.rs`），在撤权、用户会话切换或节点代次推进时即时吊销。归属：[hosts.md](docs/specs/client/hosts.md)。
_Avoid_: 粘贴租约（Paste Lease）、通知展示租约（Notification Display Lease）

**融合会员端点（Fused Member Endpoint）**:
将受限控制引导、成员身份校验与多路径 QUIC 数据面融合在单一 `iroh` 端点实例上的原生传输载体（`src/native_network/member_fusion.rs`），确保未准入连接绝不触及业务句柄。归属：[contact.md](docs/specs/network/contact.md)、[session.md](docs/specs/network/session.md)。
_Avoid_: 多端点并行拨号、旁路外部代理进程

**命名管道安全边界（Named Pipe DACL）**:
Windows 后台服务为代理、用户四通道与 CLI 命名管道设置的非继承访问控制列表与 `PipeRole` 角色隔离边界（`src/windows_service/ipc.rs`），拒绝远程管道客户端并禁止非服务进程抢占创建实例，同时在每笔请求前复核令牌与会话权限。归属：[hosts.md](docs/specs/client/hosts.md)。
_Avoid_: 匿名全局命名管道、仅连接时一次性鉴权

**锚定套接字目录（PinnedDirectory）**:
Linux 宿主以目录文件描述符（`openat`、`O_NOFOLLOW`）结合属主与权限校验锁定 Unix Domain Socket 所在目录的防符号链接劫持安全抽象（`src/unix_local_api.rs`），用于保护本地控制面套接字与跨 UID 委派边界。归属：[hosts.md](docs/specs/client/hosts.md)。
_Avoid_: 基于路径字符串的普通目录权限检查
