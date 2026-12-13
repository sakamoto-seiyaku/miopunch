# 0029 · 虚拟组网采用共享成员 QUIC DATAGRAM、L1 确定性 VIP、L3 子网路由与 4via6

2026-12-11；2026-12-11 修订至 Wave 4D 实装口径。统一 L1 与 L3 的数据面；修订明确无 RPDB 宿主的安全回退、Wintun 生命周期与实际运维入口。

## 背景与范围

成员需要稳定的虚拟地址，也需要按授权访问远端 LAN，且不能牺牲现有成员连接、物理网络优先级或宿主控制权。纳入 L1（TUN 与确定性虚拟 IP）和 L3（Subnet Router），仅支持 TCP、UDP、ICMP 的 L3 单播；不做 L2 TAP、LAN 广播、L2 短域名 DNS／NRPT／`systemd-resolved` 或 L4 Exit Node，避免 DNS 污染、重名消歧及默认路由抢夺。Guest 在成员会话能力协商、策略校验和数据面入口三层严格禁止，不能借常规 `permits_service` 访客分支放行。

## 决策

### 共享数据面与有限队列

复用 `iroh 1.6.0` 成员共享 QUIC 连接和 RFC 9221 QUIC DATAGRAM，沿用已验证的 UDP／TCP 双栈打洞、Relay、成员数据中继、256-bit TLS 1.3 加密及身份撤权。`b"VN"` 版本化帧与 `b"DI"`／`b"DS"` 由同一 `read_datagram` 循环解复用，禁止第二读循环抢包。TCP fallback 仍承载 QUIC DATAGRAM。`b"VN"` v2 的每个帧（包括各分片）携带认证连接内不复用的句柄，绑定 offer 摘要、站点和授权代次，防止旧包被当作新授权的数据。

TUN MTU 固定 `1280`：QUIC 初始／最小 MTU 为 `1200`，且 `max_datagram_size()` 随路径变化；能装入单帧则直发，否则进行无重传、按认证对端限制在途字节、包数和寿命的隧道分片重组，重组后检查内层 IP 与 ACL。加密前虚拟 IP 队列限制为 128 个内层 IP 包和 256 KiB；分片仍按一个内层包计数，满时丢新包；统一发送仲裁器优先处理 `DI`／`DS`、防止虚拟 IP 饥饿，用 `send_datagram_wait` 发送并在撤权或换路时取消待发，避免原生 `send_datagram` 逐出旧包。MioCube 自己的 TUN 接口及活动虚拟地址池必须从 `netwatch`／`iroh` 发现和候选拨号中排除；默认池与其他 overlay 重叠不阻断启动，也不按接口放行池内地址。报告探测结果或不可用原因；重叠时告知启用状态、接口、前缀、外层连接影响及改池办法。

### 唯一地址池与路由

全网只有一组池，不另设随机哈希 IPv4 别名池：默认 IPv4 为 `100.64.0.0/10`，避开常见 Fake-IP `198.18.0.0/15`；IPv6 为网络锚派生的 ULA `/48`。节点 VIP 由网络锚、地址池、公钥及派生 salt 确定；冲突地址不宣告，`ClaimVirtualIpConflict` 签名申领一个 IPv4／IPv6 共享的 salt。按需仅安装 peer `/32`／`/128`，不吞整个池。

仅创世权限的网络管理员以 `anchor.root` 签名网络配置事件修改池。IPv4 仅允许私有或 CGNAT 单播段，前缀长度至多 `/24`，且完全落在 `10.0.0.0/8`、`172.16.0.0/12`、`192.168.0.0/16` 或 `100.64.0.0/10`；IPv6 必须是 `fd00::/8` 内的 ULA `/48`。验签后各成员推进数据面代次、清空旧池流表，重算 VIP 与路由并协调本机 TUN 配置；现有虚拟 IP 连接可能中断。

物理 LAN 优先，不以裸 IPv4 或 `/32` 抢占。Linux 每个 netns 只允许一个活动 TUN 所有者。按目的前缀设置 RPDB 规则：`5200` 查 main 的非默认路由，`5210` 查专用表 5200；不截获其他目的。认领和清理只针对目的、非零 `FRA_PROTOCOL` 及其他属性均精确匹配的规则，无标记或含混者保留并报冲突。Windows 无同等查询顺序保证，因此不安装裸 IPv4 子网路由，即使当前不重叠也使用 4via6。企业 VPN 虚拟接口不冒充物理 LAN；可达物理直连不因 AnyConnect／OpenConnect 活动而让位于 overlay。仅安装本机明确接受的具体远端前缀，绝不安装默认路由。

多个远端重叠时，同一时刻仅能裸 IPv4 接受一个站点；同时访问或跨同址 LAN 使用同一 ULA `/48` 内的确定性 4via6：`/48 + 16b type 0x4601 + 32b site_id + 32b IPv4`，其中 `site_id` 非零，站点前缀取前 96 位。提供端验证并做 v6↔v4 转换，ACL 匹配原路由和原目标；只支持 IPv4 的应用可使用经显式开放的回环服务做[端口转发](../specs/services/forwarding.md)。仅管理员明确批准同一站点、同一逻辑路由的多个提供者才可主备：新流选择健康主提供者，旧流不迁移状态；ACL 拒绝时不得回退更宽前缀。同 CIDR 不代表同一 LAN。

提供端使用绑定指定 LAN 接口、限定于该路由的用户态 SNAT 转发，不污染宿主 `ip_forward`、iptables 或 WinNAT；远端 LAN 无须添加静态路由，也不能主动反向发起 LAN→成员连接或自动站点互联。

### 一套 ACL 与本机硬开关

复用引用 p2panda 管理图因果头、随成员同步的独立签名 `ServiceLedger`。提供端或有 `Access::manage()` 的管理员修改同一份有效规则，不建立可绕过提供端的覆盖 ACL；宿主保留 TUN 和路由接受硬开关。L1 按新流发起方向核权，支持设备级规则及协议／端口细化；有状态回包自动放行，不允许借此反向主动发起。L3 的提供端发布、管理员批准、消费端本机接受是三个独立路由闸门，均不代替路由器的访问 ACL。

显式 deny 优先，同选择器并发冲突按 deny-first 合并。撤权立即清理匹配 conntrack、SNAT 和发送队列，按授权代次丢弃迟到包，不中断共享连接上的文件、剪贴板或串流等其他服务。

### 操作与平台

组网沿用 `miocube status`、`set`、`acl`，用 `route` 管理提供、审批和本机接受。approve／withdraw 可用 `--provider` 限定提供端或以 `offer:<摘要>` 精确选择，裸 ID 有歧义时拒绝写入。本机 accept 回显接受、安装与阻塞原因，Windows 裸 IPv4 受阻时提示 `--via6`。完整命令契约见[虚拟组网规范](../specs/services/virtual-network.md)。Windows 仅在 `LocalSystem` 服务模式加载随包官方签名 `wintun.dll` 0.14.1；从程序目录校验固定 SHA-256 后加载。关闭适配器会留下异步工作，故用进程级 `OnceLock` 持有模块，不调用 `FreeLibrary`。Linux 以 `miocube:miocube` 运行 systemd daemon，仅赋予所需 `CAP_NET_ADMIN`；提供端依赖内核允许非 root 首次对未绑定 socket 使用 `SO_BINDTOIFINDEX`。不支持时不降级为未绑定转发。平台差异在 `TunDriver` 下收口，Web 无 TUN。

Android 普通应用 UID 可在同一个 `VpnService` 租约下同时参与 L1、消费 4via6 和提供经本机确认的 Wi-Fi 直连私网。提供端复用成员入口和用户态 SNAT，不把发布的 IPv4 前缀装进本机 TUN。每个新 LAN socket 必须在连接前选定物理 `Network`、受活动 VPN 保护并绑定源地址。无法绑定、保护或使用非特权 Echo socket 时不宣告就绪；不使用 root、RAW socket 或默认网络回退。

Android 不保证物理前缀优先。作为消费端仅安装获准的 L1 主机路由和已批准、本机已接受的 L3 4via6 站点路由。Rust 和 Kotlin 通过结构化意图区分两类路由，分别校验活跃池 ULA `/48`、`0x4601`、非零 `site_id` 与 `/96` 的组合；拒绝普通 IPv6 `/96`、裸 IPv4 子网、默认路由和意图与前缀不符的输入。单栈 VIP 时通过 `allowFamily(AF_INET)` 和 `allowFamily(AF_INET6)` 保留另一族的普通联网，不以默认路由实现旁路。

Android TUN 的 fd 和接口标识归属于同一单调、不复用的 `lease_generation`；迟到的撤权、销毁和停止回调只可关闭匹配的租约，`detachFd()` 后即使元数据或配置失败也要释放 fd。接口标识待确认时使用池及目的前缀排除，不猜 `"tun0"`；与当前租约匹配的 `LinkProperties` 到达后就地回填。接入网络变化发布 Android `netwatch` 快照或失效，区分空网络和不可用，同时由活跃节点非阻塞刷新 iroh 端点与 TCP 载体。

Android 通过 `android.net.VpnService.SUPPORTS_ALWAYS_ON=false` 禁用系统 Always-On VPN。用户主动关闭（含通知栏）持久化 `set_enabled(false)`；系统撤权立即拆数据面，保留启用偏好和 `Revoked` 状态；随宿主停止只结束数据面租约。Android 专属桥接与生命周期见 [ADR 0032](0032-android-client-vpn-and-platform-bridges.md)。

## 真实机器硬验收

1. `1280 B` 内层包实穿直连 UDP、TCP carrier、获准 relay 及其动态切换。
2. Windows／Linux 漫游进入同址 LAN 时，物理流量仍走物理网卡。
3. 提供端撤权实时掐断现有流、回包及队列，其他共享连接服务不中断。
4. Android 的 VPN 租约、双栈旁路、4via6、Wi-Fi 提供与同址漫游撤流、外层漫游按[虚拟组网验收](../specs/services/virtual-network.md#验收)验证。

现行规范：[虚拟组网](../specs/services/virtual-network.md) · [服务访问](../specs/identity/access.md) · [共享成员会话](../specs/network/session.md)。决策依据：[专题 7](../notes/2026-12-10-architecture-and-security-decisions.md)。
