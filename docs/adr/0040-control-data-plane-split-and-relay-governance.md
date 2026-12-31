# ADR-0040：控制面与数据面解耦、三平面用户有序优先级主导及全网签名治理

Status: accepted
Date: 2026-12-31

## 背景与问题（Context）

当用户希望脱离第三方公共中继、自建无域名高带宽转发节点、将 `MQTT`／`IRC` 设为首选或唯一信令，或运行零外部转发的纯 P2P 直连网络时，耦合式网络配置会暴露出四类结构性缺陷：一是把地址观察、~2 KB 打洞信令与大流量数据中继绑在一起，关掉外部数据中继即丧失广域网打洞协调能力；二是若代码暗自把 `MQTT`／`IRC` 硬编码为“永久常驻却永远排在 `iroh-relay` 之后”或把数据中继写死为不可重排的固定层级，既在空闲态浪费 7×24h 外部 TCP 连接，又会违背用户显式调整的优先级甚至在删除 `iroh-relay` 后失联；三是只靠外部 `iroh-relay` 迫使自建者准备域名与 TLS 证书；四是允许单机按对端局部拉黑某个中继会导致双端可用中继交集为空的死锁。

## 决策（Decision）

1. **控制面（`Observation` + `Signaling`）与数据面（`DataRelay`）三平面正交解耦**：
   - 将**地址观察（`policy.observation`）**、**轻量加密协调信令（`policy.signaling`）**与**高带宽业务数据中继（`policy.data_relays`）**拆为三张彼此独立的有序策略表。即使关闭或清空全部外部 `DataRelay`，节点仍可依托观察与信令完成纯 P2P 广域网直连打洞；任何仅用于 `Signaling` 的入口绝不暗中承载业务数据中继。
2. **三张策略表均以用户编排顺序为唯一运行权威，严禁代码硬编码层级反客为主**：
   - **有序地址观察、长尾有界金丝雀探路与多出口分簇（`policy.observation`）**：采用同层涵盖 `HttpsObserve`（HTTP/3 及同连接双栈回退）、`IrohQad` 与 `Stun` 的扁平有序列表。**所有产出 NAT 映射 `(ip, port)` 与端口步长的正式取样必须绑定节点真实打洞 QUIC UDP socket（含 `PhysicalPreferred` 按需物理直绑 socket，见 [ADR-0019](0019-miopunch-application-on-p2panda-and-iroh.md)）并尊重用户配置**，严禁拿临时随机端口的映射端口冒充主端口画像，或把排在首位的 `HttpsObserve` 硬编码倒置为末位兜底；未持有非隧道 `Public` IPv6 接口的通配绑定端点须跳过面向公网的 IPv6 观察轮次（不得把主机回环 `::1` 误作广域网 IPv6 出站凭证）。为防止下游外部透明分流网关（如 FullCone NAT + TPROXY 旁路由按首包目标将 `(src_ip, <main_port>)` 永久锁定至跨境代理／WARP 出口）因后台有序观察（`HttpsObserve`／`IrohQad`）首包而污染主打洞端口，非回环网络在端点绑定完成并放行任何上层观察发包前，须以**长尾有界并发 DNS 解析**（一旦至少 2 家观察源产出公网目标即启动短宽限窗口截断慢速海外域名，并为探路后的主端口正式取样预留独立时间预算）配合**每个目标独立的一次性临时 UDP 金丝雀端口（仅用于识别各观察站所属出口簇与 RTT，绝不作为端口映射样本）**完成毫秒级出口探路并按网络代际缓存，率先在主打洞端口钉住最低 RTT 一致物理直连簇的直连映射（且对已钉住的地址族跳过周期 `net_report` 主端口海外 QAD 盲发，仅经 HTTPS `:443` 测中继时延）；**正式观察样本须严格按返回的映射公网 IP 分簇建模 NAT 类型与端口步长**（严禁跨不同公网出口混算对称步长），优先选取**具备一致多样本且探测 RTT 最低**的物理直连簇作为主打洞画像——在同一网络代际内，一旦主端口已确认经金丝雀核验的多样本一致锥形主映射（`varies = false`），后续命中跨境分流代理的异 IP 单样本或发散样本不得将其覆盖，仅保留其余已观测公网端点作为附加直连候选。
   - **协议中立有序信令与单活外部驻留（`policy.signaling`）**：同表统一编排 `IrohRelay`、`MemberRelay`、`Mqtt` 与 `Irc`（握手安全边界见 [ADR-0039](0039-browser-webrtc-relay-and-wss-fallback.md)）。**被叫驻留**：节点仅在表中排位最高且当前健康的**单一**外部信令入口（`IrohRelay`／`Mqtt`／`Irc`）上维持常驻监听，排位更低的外部信令保持零连接待机（`Idle`），仅当前序入口不可达时才按序激活替补（若 `IrohRelay` 未启用信令或排在健康的 `Mqtt`／`Irc` 之后，则绝不在该 `IrohRelay` 上维持常驻 Home 连接）；已启用的 `MemberRelay` 信令零额外连接复用既有成员会话。**主叫寻址**：严格按 `policy.signaling` 表序阶梯拨号，无论默认排序、`Mqtt`/`Irc` 置顶还是彻底移除 `IrohRelay` 均遵循同一调度规则。
   - **有序数据中继与跨载体统一 `rank` 择优（`policy.data_relays`）**：当 `P0 Direct`（`PrivateLan > Public`，见 [ADR-0026](0026-symmetric-multipath-ack-and-path-coordination.md)）不可达时，数据中继的首拨建路与后台择优升级**严格服从 `policy.data_relays` 的 0-based `rank` 顺序**，同表统一调度三类载体：① `Dedicated Relay Peer`（管理员指派的网内高带宽节点，支持固定端口／公网提示与热会话，免域名与 TLS 证书直接一跳转发 QUIC UDP，可选 `relay-only` 业务隔离角色以排除正式成员默认 ACL）；② `External Blind Relay`（零成员身份的外部 `iroh-relay`，支撑浏览器 WSS 与 HTTPS 443 穿透，支持独立 `auth_token` 且严禁拼入公开 `RelayUrl`）；③ `Opportunistic Member Relay`（非计量桌面成员一跳转发，严守 [ADR-0023](0023-default-member-data-relay.md) 外层直连不嵌套约束）。严禁因排位更低的信令中继已处于连接态而抢占或阻断更高优先级 `DataRelay` 的拨号与切换；官方默认策略仅提供开箱初始顺序，用户的任意重排与裁剪原样生效。
3. **全网签名治理收口与单机本地偏好边界**：
   - `observation`、`signaling`、`data_relays` 与 `Dedicated Relay Peer` 指派由创世／管理员经 p2panda 签名全网一致复制（修改导致无可用联系路径前执行连通性预检，新签发邀请码内嵌当前生效引导快照），**明确否决“单机按对端局部拒走某中继”的碎片开关**以根除交集为空死锁；
   - 单机本地配置（`LocalNetworkPrefs`）严格限定于本机物理与计费属性：固定监听端口、计量网络豁免替他人转发（`pause_member_relay_on_metered`）以及本机出站物理网卡优选模式（`PhysicalPreferred` 默认／`StrictSystemTunnel`）。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：一套正交无特例的有序表模型同时覆盖开箱默认、零证书自建高带宽节点、`MQTT`/`IRC` 主信令、无 `iroh-relay` 纯自主拓扑与纯 P2P 直连，且空闲态外部信令连接收敛至最多 1 条、数据路径严格忠于用户优先级。
- **代价**：控制面与中继列表属于全网治理配置，单台设备不能针对特定对端维护私有中继黑名单；`relay-only` 节点须在服务 ACL 核权时显式排除正式成员默认放行。
- **待界定（TBD）后续专项议题**：
  1. 自建裸公网 IP + 自签 TLS 证书外部盲中继的 SHA-256 指纹钉扎、轮换及浏览器 WSS 兼容限制；
  2. 创世根密钥与日常管理员在裁剪全网兜底信令／中继时的权限切线与并发编辑合并细则；
  3. 自建外部盲中继 `auth_token` 在签名复制中的加密信封分发、成员移除后的令牌轮换及来宾访问边界；
  4. `Dedicated Relay Peer` 资源配额与 `relay-only` 设备在各端工作台的展示细节。
- **一手调研依据**：[自建地址观察（Obs）与数据中继（Relay）架构调研](../research/2026-12-08-self-hosted-obs-and-relay-research.md)。
