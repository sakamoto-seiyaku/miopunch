# ADR-0019：直接基于修改版 p2panda 与 iroh 构建融合端点及物理网卡优选直绑

Status: accepted
Date: 2026-12-31
Supersedes: ADR-0012

## 背景与问题（Context）

在上游 `iroh` 外部另叠应用级拨号器与路径过滤器时，两套调度器会争抢探测预算且上层无法感知底层 socket 的真实接口寿命；当宿主机开启全局企业 VPN 或透明代理 TUN 接管默认路由（`0.0.0.0/0`、`::/0`）及私网路由时，系统默认选路会把地址观察与公私网打洞报文全部塞进虚拟隧道，导致物理公网 IPv4/IPv6 直连饿死与隧道套娃。同时，成员联网的互操作目标已明确为同版 MioCube 与标准中继协议，无需为外部第三方库调用方冻结传输内部接口。

## 决策（Decision）

1. **直接维护仓库内修改版 `iroh`（含 `noq` / `noq-proto` / `netwatch`）与 `p2panda`**：将原生建路、本地 socket 句柄、三级地址作用域识别、候选排序、资源预算及多路径路由状态机统一收口至 `iroh` 融合端点内；`iroh` / `noq` 面向 MioCube 成员联网演进（含 [ADR-0026](0026-symmetric-multipath-ack-and-path-coordination.md)），`p2panda` 保持上游库契约兼容以复用签名日志与因果同步语义。
2. **本机出站默认物理上联优选（`PhysicalPreferred`），严格按需介入并校验接口载波与下一跳可达，保留系统隧道开关（`StrictSystemTunnel`）**：
   - 默认 `PhysicalPreferred` 下，**仅当操作系统通往目标地址的选路确实落入本机第三方虚拟隧道（全局 VPN、代理 TUN 或第三方 `Overlay`）时**，融合端点才介入旁路，直接绑定物理上联网卡（Wi-Fi／以太网／蜂窝）收发**地址观察（`Obs` / `QAD` / `STUN`）以及 `PrivateLan` 与 `Public`（IPv4/IPv6）直连探测和打洞流量**，并与用户可选的本机固定监听端口协同工作；当系统路由本就指向非隧道物理接口（含多物理/桥接网卡、WSL2 镜像网络或下游接外部透明分流旁路由）时，严格尊重操作系统内核路由表与自然未指定源（`local: None`，不强塞 `IP_PKTINFO` / `IPV6_PKTINFO`），严禁无故钉死源地址导致虚拟化桥接网卡丢弃回包或破坏多网卡逆向路径；
   - 凡纳入本地直连候选或作为物理旁路承载的接口，必须同时满足**链路载波活跃（OperUp / `IFF_RUNNING`，剔除无载波虚桥）与对应地址族物理下一跳路由真实可达**（剔除路由器上联已断的历史残留 SLAAC 前缀与黑洞默认路由）；
   - 当用户显式在本机启用 `StrictSystemTunnel` 时，关闭物理网卡旁路直绑，严格交由操作系统当前路由表与隧道出口承载全部外发流量。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：消除双层调度竞态；开启全局 VPN／代理软件的设备仍能稳定发现真实公网 IPv4/IPv6 映射并建立物理局域网或公网直连，同时为合规强隧道场景保留显式本地开关。
- **代价**：需长期维护 vendored 传输栈补丁（在 `vendor/PATCH_LEDGER.md` 与各 `UPSTREAM.md` 跟踪）；`PhysicalPreferred` 在多网卡切网时须由融合端点同步维护物理绑定 socket 池的生灭。
- **调研与实测依据**：[p2panda / iroh 融合架构复盘](../research/2026-11-28-fork-architecture-review.md) · [原生切换验收](../evidence/native-iroh-cutover-155.md) · [网络切换实测](../evidence/native-network-change-205.md)。
