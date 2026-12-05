# 全双工同路径确认、统一地址作用域与双端协同选路

2026-12-05 决定。

[2026-10-19 备用路径确认契约](../notes/2026-10-19-backup-ack-contract.md)曾在 [0012](0012-preserve-library-contracts-and-defaults.md) 旧兼容约束下让非主路径默认借道主路径回发 `PATH_ACK`，且协议栈未隔离跨路径确认的 RTT 与拥塞采样，也未消费对端通告的 `PATH_STATUS_AVAILABLE / BACKUP`。在同时装有虚拟隧道网卡（如 `100.64.0.0/10` 或企业 VPN TUN）与物理网卡的真机双端实测中，这导致一端发 TCP、另一端经虚拟网卡 UDP 回发确认：回程延迟与抖动污染发送端 BBRv3，单向静默触发 TCP 承载读超时断流，且各层各自判断私网范围使物理局域网 UDP 被过早放弃。

2026-12-01 修订 [0012](0012-preserve-library-contracts-and-defaults.md) 后，MioCube 不再背负外部库默认行为包袱。现做出三项收敛决策：

1. **协议层默认同路径 `PATH_ACK` 与采样隔离。** 凡已验证、未关闭且允许发送的路径默认在原收包路径回发自己的 `PATH_ACK`，仅在原路径关闭或确认停滞时兜底借道；只有收包路径与被确认路径一致的 `PATH_ACK` 才更新该路径的 `RttEstimator` 与 BBRv3 模型。
2. **双端主路径协同与双向健康一票否决。** 复用共享连接既有的确定性 `Client / Server` 角色（[0020](0020-shared-member-business-connection.md)）：`Client` 选定主路径并发送 `PATH_STATUS_AVAILABLE`，`Server` 在该路径本端获准且健康时镜像同一 `PathId`；任一端在自身发送方向观测到连续 PTO、重度丢包或严重排队膨胀时，零冷却立即切换至健康路径并反通告 `PATH_STATUS_BACKUP`，驱动对端退避劣化路径并收敛到同一健康承载。
3. **融合端点统一三级地址作用域与同作用域协议偏好。** 由融合端点（[0019](0019-miopunch-application-on-p2panda-and-iroh.md)）按本地接口属性与地址段统一判定 `PrivateLan`（有默认网关的物理内网优先于本机无网关虚拟网桥）、`Public`（全球单播）与 `Overlay`（`100.64.0.0/10` 及 TUN/TAP/VPN 虚拟隧道），禁止广播未指定、回环、链路本地及基准测试段地址。同作用域健康时优先原生 UDP，不再在平局时偏向 TCP；公网下原生 UDP 与直连 TCP 保持同档救场与并发分流能力。

现行规范：[路径资格、维护与换路](../specs/network/paths.md) · [共享成员会话、待命与按流分路](../specs/network/session.md) · [应用、依赖分工与兼容范围](../specs/architecture/dependencies.md)。
