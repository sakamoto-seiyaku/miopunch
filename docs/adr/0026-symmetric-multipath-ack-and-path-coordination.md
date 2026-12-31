# ADR-0026：全双工同路径 PATH_ACK、三级地址作用域、双端协同与中继路径收敛

Status: accepted
Date: 2026-12-31

## 背景与问题（Context）

多路径 QUIC 若默认借主路径回发非主路径的 `PATH_ACK`，会让跨路径 RTT 与抖动污染发送端 BBRv3 模型并制造单向静默假超时；在多网卡、企业 VPN 与移动热点共存环境中，若不区分物理网卡与第三方虚拟隧道、不裁剪已冗余的备选中继路径、也不为移动无线抖动设置降级迟滞，会话就会要么锁死在高损缩水 MTU 的第三方 VPN 隧道上，要么长期挂着 5～6 条空闲中继子流并在无线瞬时抖动时于直连与中继之间高频乒乓跳变。

## 决策（Decision）

1. **协议层默认同路径 `PATH_ACK` 与拥塞采样严格隔离**：凡已验证、未关闭且允许发送的数据路径，默认沿原收包路径回发 `PATH_ACK`（仅原路径关闭或确认停滞时才兜底借道）；仅当收包路径与被确认路径一致时才更新该路径的 `RttEstimator` 与 BBRv3 模型。
2. **三级地址作用域、端口映射与 ULA 准入边界及劣化第三方 `Overlay` 退让**：
   - 融合端点（见 [ADR-0019](0019-miopunch-application-on-p2panda-and-iroh.md)）统一判定 `PrivateLan`（载波活跃且有网关的物理局域网优先于无网关本地桥接）、`Public`（全球单播 IPv4/IPv6）与第三方 `Overlay`（`100.64.0.0/10` 及第三方 TUN／TAP／VPN），同作用域健康时原生 UDP 优先于直连 TCP，且严格排除回环、链路本地、系统临时路由缓存及 MioCube 自身的虚拟组网 TUN 与地址池；本地网关协议（UPnP／PCP／NAT-PMP）返回的外部端口映射地址必须通过相同的三级作用域分类（二层路由器返回的私网／CGNAT 映射严禁冒充 `Public` 候选），IPv6 唯一本地地址（`ULA`，`fc00::/7`）严禁作为 `Public` 候选对外广播；
   - `PrivateLan` 与 `Public` 直连统称 `P0 Direct`；第三方 `Overlay` 优先级低于 `P0 Direct`，且当第三方 `Overlay` 发生持续丢包、高延迟膨胀或受限隧道劣化时，允许向健康的数据中继（见 [ADR-0040](0040-control-data-plane-split-and-relay-governance.md)）退让，禁止因静态作用域层级将业务锁死在劣化的外部 VPN 隧道上。
3. **双向对称探测与对端反射建路、主路径协同、防抖降级迟滞及冗余中继收敛**：
   - **路径发现与主路径仲裁职责解耦**：出站探测能力与本地是否持有可广播候选解耦——即使本端在某地址族无公网可广播候选（如本机仅持 `ULA` 但具备旁路由 `NAT66` 出站默认路由），只要具备非黑洞出站选路，仍须主动探测对端已广播的合法候选。在尚未拥有对应或更优作用域的健康 `P0 Direct` 前，QUIC `Client` 与 `Server` 双端均须向对端广播的未验证候选发送有界 1-RTT off-path 探测；鉴于多路径 QUIC 规范仅允许 `Client` 分配新 `PathId`（`open_path`），当 `Client` 收到经本会话 1-RTT AEAD 认证通过的 off-path `PATH_CHALLENGE`（对端反射候选 `Peer-Reflexive Candidate`，如 `Server` 穿透 `NAT66` 或下级子路由后的真实反射端点）且当前缺少同级或更优健康直连路径时，`Client` 必须自动对该已认证反射端点触发 `open_path` 双向路径验证，彻底消除单向可达拓扑对首拨角色方向的依赖；
   - **双端主路径协同**：复用共享连接的确定性 `Client / Server` 角色（见 [ADR-0020](0020-shared-member-business-connection.md)）由 `Client` 通告已验证主路径、`Server` 在本端健康时镜像同一 `PathId`，任一端发送方向遭遇真实持续失速时可反通告 `PATH_STATUS_BACKUP` 驱动双端同步退避；
   - **降级迟滞（Hysteresis）**：从已验证的 `P0 Direct` 降级至中继路径必须基于连续发送侧 PTO 失速或路径不可达事实，单窗口瞬时 RTT 抖动交由 QUIC BBRv3 吸收，禁止在直连与中继之间秒级反复横跳；
   - **路径垃圾回收（Path GC）**：一旦 `P0 Direct` 验证通过并稳定承载流量，主动关闭冗余的后台成员中继路径与多余的外部盲中继子流（仅在必要过渡期保留最小切换余量），严禁在单条会话上无限期堆积多条空闲中继路径。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：消除跨路径 ACK 采样污染与无线弱网下的路径乒乓；`P0 Direct` 稳定后自动释放中继连接与保活探测开销，同时避免被劣化的第三方企业 VPN 隧道劫持锁死。
- **代价**：`vendor/noq`、`vendor/noq-proto` 与 `vendor/iroh` 需共同维护同路径 `PATH_ACK`、降级迟滞与冗余路径回收状态机，并由多路径回归测试持续守护。
- **调研依据**：[多路径地址作用域选路与传输控制调研](../research/2026-12-05-multipath-selection-and-transport-research.md)。
