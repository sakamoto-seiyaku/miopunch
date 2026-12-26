# ADR-0029：虚拟组网采用共享 QUIC DATAGRAM、确定性 L1 VIP、L3 用户态路由与 4via6

Status: accepted
Date: 2026-12-11（2026-12-25 精炼并理清与 ADR-0032 分工）

## 背景与问题（Context）

成员设备需要稳定的虚拟 IP 直访彼此，也需要按授权访问远端局域网子网，但绝不能以牺牲现有物理局域网直连优先权、破坏宿主路由表或篡改系统 DNS 为代价。若另建独立 VPN 隧道协议栈或引入 L2 TAP／全局 Exit Node，不仅重复造轮子，还会引发广播风暴、默认路由劫持、DNS 污染以及多站点私网网段（如多个 `192.168.1.0/24`）冲突难题。

## 决策（Decision）

1. **聚焦 L1 确定性 VIP 与 L3 单播子网路由，明确不做 L2／DNS／Exit Node**：仅承载 TCP、UDP 与 ICMP 单播，拒绝 L2 TAP、LAN 广播、短域名 DNS／NRPT 注入与默认路由接管；来宾（Guest）在协商、授权与数据面入口三层硬拒。
2. **复用共享成员 QUIC `DATAGRAM`，统一解复用与发送仲裁**：沿用 [ADR-0020](0020-shared-member-business-connection.md) 共享连接的打洞、中继、256-bit 加密与撤权能力，与键鼠数据报共享同一 `read_datagram` 循环和发送仲裁器（交互输入优先、虚拟 IP 队列有界防饥饿，带授权代次句柄拦截撤权后的迟到包），同时从 `netwatch`／`iroh` 候选中排除自身 TUN 与虚拟地址池以防自环。
3. **全网唯一地址池 + 确定性 VIP + 物理 LAN 优先 + 4via6 解冲突**：默认全网唯一 IPv4 池（避开常见 Fake-IP）与网络锚派生 ULA `/48`，仅创世根签名可改池；按需只安装对端主机路由，绝不吞并整个网段或默认路由。Linux 通过精确标记的策略路由保障物理 LAN 优先；Windows 与 Android 无法保证物理前缀优先，因此**不安装裸 IPv4 子网路由**，统一通过同一 ULA `/48` 内的确定性 **4via6** 映射访问远端重叠或非重叠 LAN。
4. **提供端用户态 SNAT + 三闸门路由治理与单一 ACL**：提供端绑定指定物理网卡执行纯用户态 SNAT（零污染宿主 `ip_forward`、防火墙与 WinNAT，远端 LAN 无需静态路由且不能反向主动回连）；L3 生效须同时满足“提供端发布 + 管理员批准 + 消费端本机接受”三闸门，并叠加 deny-first 访问 ACL，撤权即时清理 conntrack／SNAT／队列而不中断其他共享服务。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：零额外隧道握手开销，天然继承多路径切换与即时撤权；多站点同网段可同时并发访问且不抢占物理内网；无系统路由表／防火墙残留污染。
- **代价**：纯 IPv4 老旧应用在无法安装裸 IPv4 子网路由的宿主上需配合本地回环 [端口转发](../specs/services/forwarding.md) 或升级支持 IPv6；不支持依赖 L2 广播的局域网发现协议。Android 非 root `VpnService` 的专属桥接与三代隔离取舍另见 [ADR-0032](0032-android-client-vpn-and-platform-bridges.md)。

## 现行规范（Owning Specs）

- [虚拟组网：L1 虚拟 IP 与 L3 子网路由](../specs/services/virtual-network.md)
- [服务访问、单一 ACL 与限时来宾](../specs/identity/access.md)
- [共享成员会话、待命与按流分路](../specs/network/session.md)
