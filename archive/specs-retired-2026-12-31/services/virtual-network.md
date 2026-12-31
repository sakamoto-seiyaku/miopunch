# 虚拟组网：L1 虚拟 IP 与 L3 子网路由

成员可以使用虚拟 IP 互访，并按授权访问远端 LAN。架构取舍见 [ADR 0029](../../adr/0029-virtual-network-l1-tun-and-l3-subnet-routing.md) 与 [ADR 0032](../../adr/0032-android-client-vpn-and-platform-bridges.md)；正式成员一般服务的默认放行减法 ACL 与来宾默认拒绝模型见[服务访问](../identity/access.md)（虚拟组网独立授权并在三层严格禁止来宾）。

## 模型与不变量

- **L1**：成员 TUN 使用确定性 VIP，按需安装 peer IPv4 `/32` 和 IPv6 `/128`；仅 L3 单播 TCP／UDP／ICMP。**L3**：提供端发布具体 LAN 前缀，经管理员批准、本机接受后才可安装，仍须通过访问 ACL。无默认路由、TAP、广播、短域名 DNS／NRPT／`systemd-resolved` 或 L4 Exit Node。
- **Guest 禁止**：成员会话能力协商、策略规则校验、数据面入口三层均拒绝，绝不进入一般 `permits_service` 的访客分支；Android 端在调用 `VpnService.prepare()` 前即拒绝来宾，来宾不会看到系统 VPN 授权框。
- **地址池**：全网唯一 IPv4 与 IPv6 池，默认 `100.64.0.0/10`（避开常见 Fake-IP `198.18.0.0/15`）与按 `anchor.root` 和 `anchor.genesis` 派生的 `fdXX:XXXX:XXXX::/48`（`fd` 后五字节取 BLAKE3(`b"miocube-vn-ula-v1"` ‖ `anchor.root` ‖ `anchor.genesis`) 的前五字节）。节点由网络身份和公钥确定性派生 VIP；碰撞的地址在签名申领解决前不宣告。
- **4via6**：地址依次拼接 L1 的 ULA `/48`、16 位 `0x4601`、网络字节序 32 位 `site_id` 和原 IPv4 的 32 位；站点路由为前 96 位的 `/96`。`site_id` 是 BLAKE3(`b"miocube-vn-site-v1"` ‖ `anchor.root` ‖ `anchor.genesis` ‖ `route_id` UTF-8 字节) 的前 4 字节按大端解释，结果为 0 时取 1。提供端验证站点、路由和目标后做 v6↔v4 转换；ACL 始终使用原路由和原 IPv4 目标。
- **物理 LAN 优先**：支持物理优先的宿主检测到本地重叠时，裸 IPv4 显示 `blocked(local-overlap)`；Windows 与 Android 无同等内核优先查询保证（`guarantees_physical_precedence = false`），即使当前不重叠也不安装裸 IPv4 子网路由，统一使用 4via6。不覆盖物理前缀或用 `/32` 抢占物理主机。远端同网段同一时刻只允许接受一个裸 IPv4 站点；并用或跨同址 LAN 使用 4via6，只支持 IPv4 的应用可转发已显式开放的[回环服务](forwarding.md)；`forward` 不直接接受任意 LAN 目标。

仅经 `anchor.root` 签名的创世权限网络管理员可修改两个池。IPv4 必须完整处于 `10.0.0.0/8`、`172.16.0.0/12`、`192.168.0.0/16` 或 `100.64.0.0/10` 中，前缀长度不大于 24；拒绝公网、回环、链路本地和多播。IPv6 严格为 `fd00::/8` 内的 `/48`。成员验签后推进数据面代次，清空旧池流表，重算 VIP、peer 路由及 L3 冲突状态，再由驱动更新 TUN 地址和路由；现有虚拟 IP 连接可能中断；工作台提交前提示，CLI 在 `--vnet-pool` 帮助中提示。默认 IPv4 池与 Tailscale 等 overlay 重叠不阻断启用；为防止隧道套娃，启用时仍从外层发现和拨号中排除整个活动池。状态的 `overlay_probe_state` 区分已检查（`checked`）与不可用（`unavailable`，附原因）；后者即使告警为空也不代表无重叠。`pool_overlay_warnings` 提示重叠接口和前缀，以及对外层连接的影响。创世管理员可用 `miocube set --vnet-pool <IPV4_CIDR>` 改用不重叠的 IPv4 池；如需更换 IPv6 池，同时传入 `--vnet-ula <IPV6_ULA>`。

VIP 候选使用 BLAKE3，输入依次为 `b"miocube-vn-vip-v1"`、`anchor.root`、`anchor.genesis`、IPv4 池的规范网络地址字节及一字节前缀长度、IPv6 池的规范网络地址字节及一字节前缀长度、成员公钥、网络字节序 `u32 salt`。无申领时 salt 为 0。哈希前 8 字节按大端取值，以 `1 + hash % (IPv4 地址数 - 2)` 为池内偏移，排除网络及广播地址；IPv6 为 ULA `/48` + `0x0001` + 哈希第 8–15 字节，末 64 位全零时改为 1。

同 CIDR 不代表同 LAN。只有管理员明确批准多个提供者属于同一站点、同一逻辑路由，才能主备；本机接受绑定到逻辑路由的 IPv4 前缀和 `site_id`；主备切换保留同一站点的接受状态，换前缀或换站点必须重新接受。新流选择健康主提供者，旧流不跨提供者迁移状态。ACL 拒绝不得回退更宽前缀。

## 数据面与帧契约

共享成员 QUIC 连接使用 RFC 9221 DATAGRAM；唯一 `read_datagram` 循环按版本化帧头分流 `b"VN"`、`b"DI"`、`b"DS"`，禁止第二读循环抢包。TCP fallback 仍使用 QUIC DATAGRAM。TUN MTU 固定 `1280`，发送时按当前路径 `max_datagram_size()` 判断：单帧可容纳则直接发送，否则在隧道层分片，绝不重传。重组完成后才执行内层 IP 与 ACL 检查。

接收端在认证成员连接上协商不复用的 64 位句柄，绑定 offer 摘要、站点 ID 和授权代次。完整包和每一片都携带该句柄；分配重组槽前检查，交付时复核，撤权或换路后旧句柄失效。

`b"VN"` v2 字节布局如下；多字节整数使用网络字节序，索引从 0 开始：

| 字节偏移 | 完整包 | 分片 |
| --- | --- | --- |
| 0–1 | `magic: [u8; 2] = *b"VN"` | 同左 |
| 2 | `version: u8 = 2` | 同左 |
| 3 | `flags: u8 = 0x00` | `flags: u8 = 0x01` |
| 4–11 | `flow_binding_handle: u64` | 同左 |
| 12–15 | 载荷 | `pkt_id: u32` |
| 16 | 载荷 | `frag_idx: u8` |
| 17 | 载荷 | `frag_cnt: u8` |
| 18 起 | 载荷 | 载荷切片 |

完整包载荷从偏移 12 延续到帧末；完整包头 12 字节，分片头 18 字节；分片数为 2–4，`frag_idx < frag_cnt`，没有完整长度字段。TUN `VN_MTU = 1280`；帧编解码器接受的非空内层包上限为 1500 字节。单帧不适合路径预算时，分片预算至少 340 字节：预算为 340 时每片承载至多 322 字节，1280 字节内层包在此预算下需要 4 片。超过 4 片或预算不足则丢弃，不重传。

重组以认证且当前获授权的对端、绑定句柄及 `pkt_id` 为键；默认最多 256 个对端、每对端 32 个未完成包和 64 KiB，TTL 为自建项起 750 ms；构造器可配置这些值。超出对端槽位或字节预算时逐出该对端最旧的其他包；无法容纳新对端则拒绝。相同重复片忽略，片数或重复片内容冲突时删除该项并拒绝；非空切片及重组总长须不超过 1500 字节。重组后先严格解析内层单播 IP 并校验认证对端及本机 VIP，再做 conntrack／ACL：有效的匹配回包先通过 conntrack；其他入站包必须通过本地 ACL，且满足新流状态要求才能建立或更新状态，不能用片段绕过检查。

加密前虚拟 IP 发送队列上限为 `MAX_VN_QUEUE_PACKETS = 128` 个**内层 IP 包**（同一包的所有分片共占一个包槽）及 `MAX_VN_QUEUE_BYTES = 256 KiB`；批量入队原子执行 drop-tail，满队丢新包而非逐出旧包。统一仲裁器优先 `DI`／`DS`，`HIGH_PRIORITY_BURST_LIMIT = 8` 防止虚拟 IP 饥饿；通过 `send_datagram_wait` 发送并在撤权或换路时取消待发（避免原生 `send_datagram` 静默逐出旧包）；若 VN 发送受阻且有 `DI`／`DS` 等待，则丢弃受阻的 VN 帧。收包循环用有界队列将 VN 交给独立处理任务，拥塞时只丢新来的 VN 帧。撤权或换路推进对端 VN 代次，清理匹配队列并取消待发，不能关闭共享 QUIC。`netwatch`／`iroh` 发现及候选拨号必须排除 MioCube 自身 TUN 接口与活动虚拟池，Overlay 分类本身不是排除。

## 签名记录与授权

复用独立签名 `ServiceLedger`，引用 p2panda 管理图因果头并随成员同步；提供端与有 `Access::manage()` 的管理员编辑同一份有效规则。授权按已验证的因果前态判断；管理权限不能绕过提供端本机 TUN 硬开关或替消费端接受路由。

| 签名动作 | 对象与授权 |
| --- | --- |
| `SetVirtualNetworkPool` | 全网唯一池；仅创世权限网络管理员以 `anchor.root` 签名。 |
| `SetVirtualIpRule` | 提供端的 L1 选择器；提供端或 `Access::manage()` 管理员。 |
| `SetSubnetRule` | 提供端的 L3 选择器；提供端或 `Access::manage()` 管理员。 |
| `AdvertiseSubnetOffer` | 提供端发布其子网 offer。 |
| `WithdrawSubnetOffer` | 提供端或网络管理员按精确 offer 摘要撤回。 |
| `ApproveSubnetOffer` / `RevokeSubnetOffer` | 管理员批准／撤销批准指定 offer；主备关联也须明确批准。 |
| `ClaimVirtualIpConflict` | 成员本人或管理员对目标成员签名申领 `peer`、`salt: u32`。 |

每个成员的因果寄存器写入仅替换已观察的版本；并发前沿按记录哈希最小值选取申领。各成员使用选中 salt 重算候选，对每种地址分别统计碰撞：所有重复候选均不分配，唯一的另一地址仍可分配，任一地址冲突即标记未解决。建议申领从 `0..=u32::MAX` 选取第一个使 IPv4 和 IPv6 均不与其他成员候选冲突的 salt；只有签名申领重放后才改变分配。显式 deny 优先；同选择器并发冲突按 deny-first 合并。同一签名申领只携带一个 salt，IPv4 和 IPv6 同时重算，不是两份可独立提交的地址记录。

L1 由目标提供端对发起设备授权新流，默认可按设备放行，也可按协议／端口细化；TCP 状态、限时 UDP 元组及关联 ICMP 的匹配回包有状态放行，不允许反向主动发起。L3 依次要求提供端发布、管理员批准、消费端本机接受，并在路由器按发起设备、路由及可选子 CIDR／协议／端口核验 ACL；批准或接受不授访问权限。

撤权生效时立即清理匹配 conntrack、SNAT 表和发送队列；接收端按授权代次丢弃迟到包。不得断开共享 QUIC 连接或影响文件、剪贴板、串流等其他服务。

## CLI 与本地权限

```text
miocube set --vnet <on|off>
miocube set --vnet-pool <IPV4_CIDR> [--vnet-ula <IPV6_ULA>]
miocube set [--vnet-claim-ipv4-salt <SALT>] [--vnet-claim-ipv6-salt <SALT>]

miocube acl vnet [--provider <PEER>]
miocube acl vnet-set [--provider <PEER>] --rule <SPEC> [--clear]
miocube acl subnet-set [--provider <PEER>] --rule <SPEC> [--clear]

miocube route status
miocube route ls
miocube route advertise <CIDR> [--label <LABEL>] [--site-route-id <NEW_ID> | --backup-for <EXISTING_ID>]
miocube route withdraw <OFFER_ID_OR_ROUTE_ID> [--provider <PEER>]
miocube route approve <OFFER_ID_OR_ROUTE_ID> [--provider <PEER>] [--route-id <ROUTE_ID>] [--priority <PRIORITY>]
miocube route revoke <OFFER_ID>
miocube route accept <ROUTE_ID> [on|off] [--via6]
miocube route accept <ROUTE_ID> --off
miocube route unaccept <ROUTE_ID>
```

`vnet-set` 的 `SPEC` 为 `<allow|deny>:<peer>:<any|tcp|udp|icmp>[:<port|start-end>]`；`subnet-set` 在 `peer` 后加 `:<route_id>:<cidr|any>`。`--clear` 删除指定选择器，忽略其中的 allow／deny。省略或留空 `--vnet-ula` 时只提交一次写请求，由后端在写锁内保留当前 ULA；申领至少给一个 salt，两者同给时值必须相等，不接受指定 VIP 字面量。

`route list` 是 `route ls` 的别名。发布新站点用 `--site-route-id` 命名；`--label` 仅作显示。提供端以 `--backup-for` 申请加入现有路由，管理员须用 approve 的 `--route-id` 显式确认同一目标；名称或 CIDR 相同不构成确认。

approve／withdraw 同时按逻辑 ID 与摘要解析裸输入；不同候选返回 `ambiguous_peer`（退出码 5），零匹配返回 `not_found`（1），均不写入。可用 `offer:<64 位十六进制摘要>` 强制精确选择；如指定 `--provider`，两种语法都必须匹配提供端。撤销批准只接收 offer 摘要。本机接受绑定逻辑路由，CLI `LocalAPI` 当前不通过 `route accept --provider` 指定主提供者，宿主 UI 控制通道（含 Windows UI 服务模式）支持为已接受路由指定首选提供端（`preferred_provider`），返回的路由视图显示 `local_accepted`、`installed`、`preferred_provider` 和 `blocked_reason`。Windows 裸 IPv4 接受但不能安装时改用 `--via6`；`off` 回报取消接受，不得同时指定模式。

宿主 UI 控制通道（含 Windows UI 服务模式）支持触发冲突虚拟 IP 重新申领（`ClaimVirtualIp`）；CLI 可通过 `--vnet-claim-ipv4-salt`／`--vnet-claim-ipv6-salt` 提交 salt。

本地入口权限见[本地控制面与 CLI](../client/local-api-and-cli.md)。本地授权不代替网络签名：池修改还须 `anchor.root`，远端规则与审批还须相应网络权限。

## 平台与转发

Linux 单元以 `miocube:miocube` 运行，从 `CAP_NET_ADMIN` 调用 TUN 和 Netlink。每个网络命名空间只允许一个活动 TUN 所有者。每个需要路由的目的前缀分别安装规则：优先级 `5200` 查 `main suppress_prefixlength 0`，`5210` 查专用表 `5200`；其他目的不经过这对规则。增、查、接管和删除使用同一非零 `FRA_PROTOCOL`（242），核对族、目的前缀、优先级、表、动作和抑制参数。该标记是管理约定，不是授权凭据；无标记旧规则或归属不清的规则保留并报告冲突。

Windows 仅 `LocalSystem` 服务模式使用随包官方签名的 `wintun.dll` 0.14.1 和 IP Helper。只从程序目录加载 DLL，先校验 SHA-256 `e5da8447dc2c320edc0fc52fa01885c103de8c118481f683643cacc3220dafce`；进程级 `OnceLock` 持有模块，适配器关闭后不调用 `FreeLibrary`（关闭适配器可能残留异步收尾工作）。Windows 没有 Linux RPDB 的内核查询顺序保证，`guarantees_physical_precedence = false`；通过池重叠检查的裸 IPv4 子网路由仍显示 `blocked(physical-precedence-unavailable)`，改用 4via6。单进程模式不启用组网、不静默弹 UAC。

漫游重新核对直连及经网关的物理前缀。Windows 按接口描述识别 AnyConnect、OpenConnect 等企业 VPN，不把 overlay 作为物理 LAN 前缀或提供端物理出口；连接选路的物理直连优先级见[路径策略](../network/paths.md)。请求发布的网段若不属于本机可宣告的物理 LAN，`miocube route advertise` 返回 `invalid_argument`，不会创建 offer。MioCube 自身 TUN／池始终排除于发现及外层拨号，其他 overlay 不因分类本身被禁用。

提供端发布时固定物理接口与源 IPv4；接口消失、源地址迁移或 LAN 目标等于任一宿主接口地址时拒绝转发。用户态转发器只在固定接口上做限定范围 SNAT；不启用宿主 `ip_forward`、不污染 iptables 或 WinNAT。非 root Linux 提供端要求内核允许对新建、尚未绑定的 socket 首次执行 `SO_BINDTOIFINDEX`；只授 `CAP_NET_ADMIN` 的服务在不支持该能力的内核上不能提供 LAN 转发，不能退回不绑定接口的发送。Linux 非 root 服务使用 ICMP echo ping socket；若系统限制创建该 socket，请在 `net.ipv4.ping_group_range` 中包含服务进程的组 ID，无需为 echo 授予原始套接字权限。LAN 设备无需配置回程静态路由，不能主动发起 LAN→成员连接，也不自动互联站点。平台驱动通过 `TunDriver` 接入；Web 无 TUN。

### Android `MioCubeVpnService`、双栈旁路与三代状态机

Android 成员经系统授权后，通过独立前台服务 **`MioCubeVpnService`**（Android 16 API 36 `specialUse` 前台服务类型，仅允许 `android.permission.BIND_VPN_SERVICE` 绑定，清单显式声明 `META_DATA_SUPPORTS_ALWAYS_ON = false` / `android.net.VpnService.SUPPORTS_ALWAYS_ON=false` 以禁止系统脱离 MioCube 宿主上下文单独拉起 Always-On VPN）在普通应用 UID 下复用单个 VPN 租约（固定 MTU `1280`）同时参与 L1、消费 4via6 并提供经本机确认的直连 Wi-Fi 子网。VPN 系统授权仅决定能否建立接口，不授予成员身份或网络访问权。

- **严格路由与自环防护**：
  - 每次构建 `VpnService.Builder` 必须调用 `addDisallowedApplication(packageName)` 将 MioCube 自身流量排除在 VPN 之外；无法排除则拒绝建立接口。外层 `netwatch`／`iroh` 同时排除自身 TUN 与整个活动地址池。
  - 消费端仅安装获准的 L1 主机路由（IPv4 `/32`、IPv6 `/128`）与已批准且本机已接受的 L3 4via6 站点 `/96`；私有 JNI 保留结构化路由意图，Rust 与 Kotlin **双向分别校验**活动池 ULA `/48` + `0x4601` + 非零 `site_id` + `/96` 的组合，拒绝普通 IPv6 `/96`、裸 IPv4 子网、默认路由（`0.0.0.0/0` 或 `::/0`）以及用途／地址族／前缀不符的输入。
  - 按当前分配地址族显式调用 `allowFamily(AF_INET)` 与 `allowFamily(AF_INET6)`，使仅分配单栈 VIP 时未被具体路由匹配的另一地址族流量仍可正常联网，不以默认路由实现旁路。
- **三代单调递增状态机（互不替代）**：
  1. **`vpn_lease_generation`（即 `lease_generation`）**：进程内单调递增、不可复用，贯穿 Kotlin `MioCubeVpnService`、JNI 与 Rust Android `TunDriver`，约束系统 VPN 接口与 `protect()` 权限。重配先关闭旧 fd 并等待旧服务退役再登记下一代；异步 `onRevoke()`、旧实例 `onDestroy()` 与延迟关停只能关闭匹配的建立中或活跃租约。`establish()` 成功后，`detachFd()` 所有权经独立于元数据的 JNI 返回值一次性移交 Rust `OwnedFd` 并以非阻塞模式注册到 `AsyncFd`（元数据或配置失败时亦由当时唯一所有者释放 fd；JNI 留在宿主内不进入节点库）。真实接口名或 ifindex 暂不可得时标为待确认，严禁猜测 `"tun0"`，继续按地址池与目的前缀防环，收到匹配当前代次及 VIP 的 `LinkProperties` 后就地回填，无须重建 TUN。
  2. **`network_generation`**：由进程级 Wi-Fi 回调在 `onAvailable` 与 `onLost` 单调推进，并与精确 `networkHandle` 绑定。丢失先使旧绑定失效再读取新清单；即便新网络接口名、ifindex、CIDR、源 IP 及复用的 handle 全相同，旧授权也绝不跨代复用（立即撤销就绪与收发句柄、取消 SNAT 流与待发回包）。签名 offer 可保留，物理确认仅在本进程有效，换网或重启后须重新确认；同一网络与绑定未变的 DHCP 续租不撤流。
  3. **`session_generation`**：约束成员会话流与回包归属，防止旧会话迟到报文进入新会话。
- **生命周期与 `VirtualNetworkRuntimeDto`**：
  - `VirtualNetworkRuntimeDto` 独立区分保存的接受状态（`acceptance`）与实际安装状态（`installability`：未接受、策略阻止、已停用、系统撤权、池冲突、缺本机 IPv4／IPv6 VIP、TUN 待建、已安装）。
  - `running` 严格表示当前存在可用 TUN 数据面：双 VIP 均撤回时立即关闭 fd 并报 `running=false`，重获至少一个 VIP 后重建；**用户主动关闭**（含通知栏）走持久控制面 `set_enabled(false)`，保存停用偏好、拆除数据面并清除撤权状态；**系统撤权**（`onRevoke()`）立即拆数据面，保留启用偏好并报 `Revoked`，重新授权前先复核成员资格再经 `VpnService.prepare()` 确认；**随宿主停止**仅结束当前租约，不改启用偏好也不标为撤权。
  - `ConnectivityManager` 向 Android `netwatch` 发布网络与链路快照或使其失效（区分有效的空网络与快照不可用），当前活跃节点据此刷新组网重叠判断并异步非阻塞触发 `Endpoint::network_change()` 与 TCP 载体刷新（不持组网锁、不在 Kotlin 主线程等待）。

### Android 提供 Wi-Fi 子网（防环回绑定与无 root Echo 代理）

在「网络 → 虚拟组网」启用组网并取得本机 IPv4 VIP 与活动 VPN 租约后，可从直连 Wi-Fi 私网候选（仅收 Wi-Fi、`NOT_VPN` 且不含 VPN transport、具正 ifindex、真实 IPv4 `LinkAddress` 与同接口无网关非默认直连 RFC 1918 路由，不要求为默认网络或通过互联网验证）中选择整个 CIDR 或更小网段并经本机确认后发布。等优先级多网络覆盖、与活动 VIP 池或其他 overlay 重叠、指向本机的单主机前缀均不可发布；转发时逐个拒绝所有本机接口地址与非单播目标。提供端不将自身发布的 IPv4 前缀写入本机 TUN，可同时经远端 4via6 `/96` 访问同址站点。

- **底层 socket 防环回绑定顺序**：Rust 在发起连接或发送前同步借出新 socket；Kotlin 严格按 **`ParcelFileDescriptor.fromFd`（复制副本）→ `Network.bindSocket`（绑定匹配的 Wi-Fi `Network`）→ `VpnService.protect`（受当前活动 VPN 租约保护）** 执行，随后关闭副本并复核 `vpn_lease_generation` 与 `network_generation`；Rust 复核后绑定源 IPv4 再执行连接或发送。原 fd 不转移、裸 fd 不跨异步边界，不采用进程级选网。
- **无 root 环境下的 `SOCK_DGRAM + IPPROTO_ICMP` Echo 代理**：因单个 offer 不协商协议子集，提供端独立探测 TCP、UDP 与 ICMP Echo 的实际建套接字及绑定能力。Echo 使用非特权 `AF_INET` / `SOCK_DGRAM` / `IPPROTO_ICMP` 套接字，逐包校验来源、类型、线上 ID、序号、载荷与校验和后恢复成员 ID。系统拒绝局域网访问、VPN 未就绪、Wi-Fi 不可用须区分上报，不误报为成员 ACL 拒绝；无法绑定、保护或非特权 Echo 不可用时不得宣告就绪，严禁降级到 root、RAW socket、默认网络或第二个 VPN。前台服务不承诺熄屏持续可达。

### L3 TCP 窗口与流寿命

成员侧 TCP 不协商窗口扩大（window scale）。桥从 LAN socket 读取数据时，每段最多为对端 MSS 与路径 MSS 的较小值（IPv4 为 1,220 字节，4via6 为 1,200 字节）；多个段可在首个 ACK 前发出。在途序列空间不超过对端通告窗口及单流 65,535 字节，另限 128 段。累计 ACK 释放整段或段前缀；超时或连续三个重复 ACK 仅重传队首未确认部分。窗口用尽即停止读 LAN，不改变 1,280 字节的内层 MTU。

反方向仅按序接收，累计确认已进入待写队列的数据；缺段时回当前 ACK，不重复写入 LAN。成员发送方向开放时，接收窗等于 65,535 减去尚未写入 LAN socket 的字节数。队列满时通告零窗，写出腾空后主动通知窗口恢复；收到成员 FIN 后先写完排队数据，再半关闭 LAN 写方向。

消费端绑定与提供端桥对同一 TCP 连接使用以下期限（已建立空闲时限依据 RFC 5382 §5）：

| 状态 | 回收规则 |
| --- | --- |
| 建连／握手 | LAN connect 最多 5 秒；成员握手最多 30 秒，重复 SYN 不续期。SYN-ACK 有界重传先耗尽时立即结束。 |
| 已建立，包括仅一方已发 FIN | 自有效活动起空闲满 7,440 秒（2 小时 4 分）回收。仍开放的方向可传回迟到的响应。 |
| 双方均已发 FIN | 双向 FIN 均获确认即结束；未完成的收尾最多 15 秒，不因重复包延期，仍执行有界重传。 |

只有当前成员、路由和授权代次上的有效 TCP 活动续期。成员发来序号为下一接收序号减一、载荷为 0 或 1 字节的合法 keepalive 探针时，桥回 ACK，不向 LAN 写入探针。桥自身重传、发出的零窗探针和无效／越窗包均不续期；不周期性主动发送 keepalive。有效 RST、撤权、绑定失效或服务停止立即清理 TCP 流。提供端所有协议共用 1,024 个 SNAT 名额，每成员最多 256 个；满额拒绝新流，不逐出现有流。UDP 和 ICMP 空闲期限分别为 60 秒和 15 秒。L1 TCP 保持原有 300 秒已建立空闲期限。

## 验收

[服务集成测试](../../../tests/services_it/virtual_network.rs)覆盖组网闸门、SNAT、4via6 与模拟漫游重叠；[Linux 驱动测试](../../../src/virtual_network/tun/linux.rs)覆盖 RPDB 规则编码。它们不替代下列真机路径验收。

- 验证默认池、合法性和创世签名、VIP 碰撞未解决时不宣告、池切换与旧流清理；验证三层 Guest 拒绝和本机硬开关。
- 验证三个路由闸门与独立 ACL、deny-first 并发合并、物理及远端重叠、4via6 原目标核权、明确主备、拒绝不回退宽前缀，以及仅指定接口 SNAT 和无 LAN 主动反连。
- 验证唯一读循环、动态报文大小下的分片及有界重组、满队丢新包、`DI`／`DS` 优先与防饥饿，以及撤权／换路取消待发和防路由套娃。
- **真机硬门槛**：① `1280 B` 内层包实穿直连 UDP、TCP carrier、获准 relay 及动态切换；② Windows／Linux 漫游进入同址 LAN 时物理流量仍走物理网卡；③ 提供端撤权实时掐断现有流、回包与队列，同时共享连接的其他服务不中断。
- **Android 真机**：使用可启用 TUN 的隔离对端，实测双向 VIP 和已批准 4via6；另用非 MioCube 应用验证单栈 VIP（`allowFamily`）不阻断另一族普通联网。核对双 VIP 撤回、非法路由拒绝、迟到的旧租约回调不影响新接口，以及系统撤权后立即降级并可重新授权。Wi-Fi／蜂窝切换和断网恢复须实测虚拟组网流量及 iroh／TCP 载体刷新；共享会话恢复不能替代组网数据面验收。
- **Android 提供端真机**：用普通应用 UID 和第三台 LAN 设备实测 TCP、UDP 与 `SOCK_DGRAM/IPPROTO_ICMP` Echo 往返并记录来源；并行验证独立应用的 L1 与远端同址 4via6、双栈旁路及无本机发布段 TUN 路由。验证 Guest、拒绝端口、本机其他地址、权限拒绝、VPN 撤权和绑定失败。对照同网续租与同址换网，检查换网立即停流、迟到包无效、重确认后仅新流恢复；再测蜂窝切换和自然熄屏。系统 shell 的 ping 不能替代应用 UID 的 Echo 验收。
