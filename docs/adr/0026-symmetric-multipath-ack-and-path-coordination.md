# ADR-0026：全双工同路径 PATH_ACK、三级地址作用域与双端协同选路

Status: accepted
Date: 2026-12-05

## 背景与问题（Context）

早期受限于上游多路径默认约定，非主路径收包后默认借道主路径回发 `PATH_ACK`，协议栈既未按路径隔离跨路径确认的 RTT 与 BBRv3 拥塞采样，也未消费对端 `PATH_STATUS_AVAILABLE / BACKUP` 信号。在同时安装企业 VPN／overlay TUN 网卡与物理网卡的真机双端实测中，出现了“A 端发 TCP、B 端借虚拟网卡 UDP 回 ACK”的严重病态：跨路径延迟与抖动污染发送端 BBRv3，单向静默触发 TCP 假超时断流，且各层各自猜测私网范围导致物理局域网 UDP 被过早饿死。

## 决策（Decision）

1. **协议层默认同路径 `PATH_ACK` 与拥塞采样严格隔离**：凡已验证、未关闭且允许发送的数据路径，默认在原收包路径回发自身的 `PATH_ACK`（仅原路径关闭或确认停滞时才兜底借道）；仅当收包路径与被确认路径一致时才更新该路径的 `RttEstimator` 与 BBRv3 模型。
2. **双端主路径协同与双向健康一票否决**：复用共享连接既有的确定性 `Client / Server` 角色（见 [ADR-0020](0020-shared-member-business-connection.md)）：`Client` 选定主路径并通告 `PATH_STATUS_AVAILABLE`，`Server` 在该路径本端获准且健康时镜像同一 `PathId`；任一端在自身发送方向检测到连续 PTO、重度丢包或严重排队膨胀时，零冷却立即切换至健康路径并反通告 `PATH_STATUS_BACKUP`，驱动对端同步退避。
3. **融合端点统一三级地址作用域与同作用域原生 UDP 优先**：由融合端点（见 [ADR-0019](0019-miopunch-application-on-p2panda-and-iroh.md)）结合物理网卡属性与多 VPN 物理直绑旁路规则，统一判定 `PrivateLan`（有默认网关的物理内网优先于无网关虚拟网桥）、`Public`（全球单播）与 `Overlay`（`100.64.0.0/10` 及 TUN／TAP／VPN），禁用回环／链路本地／基准测试段；同作用域健康时原生 UDP 优先于直连 TCP，不再在平局时偏向 TCP。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：彻底消除跨路径回程污染与不对称单向静默断流；物理内网稳定胜出虚拟隧道；单边链路劣化时双端可秒级收敛至同一健康路径。
- **代价**：`vendor/noq` 与 `vendor/noq-proto` 偏离上游默认 ACK 路由语义，须在对应 `UPSTREAM.md` 中长期维护多路径回归用例。
- **调研依据**：[多路径地址作用域选路与传输控制调研](../research/2026-12-05-multipath-selection-and-transport-research.md)。

## 现行规范（Owning Specs）

- [路径资格、维护与换路](../specs/network/paths.md)
- [共享成员会话、待命与按流分路](../specs/network/session.md)
- [应用、依赖分工与兼容范围](../specs/architecture/dependencies.md)
