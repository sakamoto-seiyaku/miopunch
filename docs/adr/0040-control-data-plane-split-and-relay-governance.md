# ADR-0040：控制面与数据面解耦、分级中继角色及全网签名治理

Status: accepted
Date: 2026-12-25

## 背景与问题（Context）

当用户希望完全脱离官方公共中继、部署自建高带宽转发节点或运行纯 P2P 广域网直连时，旧有单层中继假设暴露出三类结构性缺陷：一是地址观察／打洞信令与大流量数据中继耦合，关掉外部中继就会顺带丧失广域网打洞协调能力；二是只靠外部 `iroh-relay` 迫使自建用户准备公网域名与 HTTPS 证书，而只靠网内普通节点又无法覆盖浏览器 WSS 与 HTTPS 443 穿透；三是如果允许单台设备按对端局部拒走某个中继，极易出现双端可用中继交集为空的控制面与数据面死锁。

## 决策（Decision）

1. **第一刀——控制面（Observation & Signaling）与数据面（DataRelay）解耦**：
   - 地址观察采用扁平统一可编辑列表（同层涵盖 HTTP/3 & HTTP/1.1 Obs、QAD 与 STUN，不设繁琐内部分类开关）；仅获单目标 IP 时允许 1 样本平滑降级基础直连打洞，具备 2+ 异构目标 IP 时自动启用对称 NAT 步长预测；
   - 微字节级加密打洞协调信令与高带宽业务 `DataRelay` 彻底分离。关闭全部外部 `DataRelay` 即可获得纯粹且能协调广域网打洞的 Pure P2P 数据面，无需暴露互斥的“4 模式单选开关”。
2. **第二刀——外部盲中继与网内三档成员中继并存，确立 `P0 → P3` 四级选路瀑布**：
   - **外部盲中继（`External Relay`）**：零成员身份的 `iroh-relay`，承载浏览器宿主与 HTTPS 443 严苛穿透，支持独立 `auth_token`（严禁拼入公开 `RelayUrl`）；
   - **网内成员转发三档角色**：① `Dedicated Relay Peer`（管理员指定的专职大带宽节点，支持固定端口／公网提示与常驻热会话，免域名与 TLS 证书门槛直接转发原始 QUIC UDP 数据报，并支持可选 `relay-only` 业务隔离，不继承 `members: true` 访问权）；② `Opportunistic Member Relay`（普通桌面成员默认开启机会中继，延续 [ADR-0023](0023-default-member-data-relay.md)）；③ `No Relay`（移动／计量网络默认关闭）；
   - **统一选路阶梯**：`P0 Direct（物理 LAN mDNS > 公网直连）→ P1 Dedicated Relay Peer 与自建外部 Relay（按 RTT／吞吐择优）→ P2 普通成员机会中继 → P3 官方公共兜底 Relay`。
3. **第三刀——全网签名治理收口，明确否决单端局部拒走开关**：
   - 地址观察列表、自建外部 Relay、专职中继 Peer 指派及 `P2 / P3` 启用策略均由创世／管理员经 p2panda 签名全网下发（彻底禁用 `P3` 官方兜底前必须执行连通性预检，邀请码打包当前生效引导快照）；单机只保留本地监听端口与本机流量计费转发豁免；
   - **明确否决“单 peer 拒走某中继”的局部配置**：根除成员间中继集合交集为空导致的失联死锁。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：以最小概念集同时满足“零证书自建高带宽中继”、“浏览器／443 严苛穿透”与“纯 P2P 零外部流量”三类诉求，且全网配置天然一致、不产生局部交集黑洞。
- **代价**：中继拓扑变更为全网治理动作，单机无法为特定对端定制例外黑名单；引入 `relay-only` 角色需在服务 ACL 判定中显式排除其 `members: true` 继承。
- **待界定（TBD）议题指针**（留待后续专项定案，不提前写死）：
  1. 自建裸公网 IP + 自签 TLS 证书的 SHA-256 指纹钉扎格式、轮换机制及浏览器 WSS 兼容约束；
  2. 创世根密钥（`anchor.root`）与日常管理员（`Access::Manage`）在关闭 `P3` 官方兜底等治理动作上的权限切线与并发冲突合并细则；
  3. 自建外部中继 `auth_token` 在 p2panda 复制中的信封加密分发、退网成员吊销轮换及来宾（Guest）访问边界；
  4. `Dedicated Relay Peer` 默认带宽／并发配额、`relay-only` 在各端设备列表的展示形态，以及设置页「网络中继与控制面」最终 UI 交互。
- **一手调研依据**：[自建地址观察（Obs）与数据中继（Relay）架构调研](../research/2026-12-08-self-hosted-obs-and-relay-research.md)。

## 现行规范（Owning Specs）

- [资源许可、维护预算与原生首拨](../specs/network/dial.md)
- [路径资格、维护与换路](../specs/network/paths.md)
- [一跳成员数据中继](../specs/network/relay.md)
- [受限联系与业务放行](../specs/network/contact.md)
- [共享成员会话、待命与按流分路](../specs/network/session.md)
- [成员、管理记录与状态复制](../specs/identity/authorization.md)
- [服务访问、单一 ACL 与限时来宾](../specs/identity/access.md)
