# ADR-0039：协议中立的受限控制信令、浏览器 WebRTC/WSS 建路与原生 Socket 身份解耦

Status: accepted
Date: 2026-12-31
Supersedes: ADR-0005, ADR-0009, ADR-0010, ADR-0011, ADR-0012

## 背景与问题（Context）

MioCube 需要在原生桌面／移动端与无法收发原始 UDP 的浏览器 WASM 端之间共享同一套节点身份、加密准入握手与会话模型，同时允许用户在 `iroh-relay`、网内成员代传以及 `MQTT`、`IRC` 等多种异构信令入口之间自由编排控制面联系通道（包括完全去 `iroh-relay` 的纯自建或纯公共消息信令拓扑）。若为不同信令载体设计各自独立的身份与加密体系，会撕裂安全边界；而在原生多物理网卡与旁路直绑场景下，若直接拿 IP 地址标识本地 socket 也会混淆真实绑定句柄的寿命。

## 决策（Decision）

1. **端到端加密受限控制握手与底层信令载体协议中立解耦**：将建连引导与打洞协调封装为统一的端到端加密端点联系信封，使外部 `iroh-relay`、网内已连成员代传（`MemberRelay` 信令）、`MQTT` 与 `IRC` 等异构信令载体均可无差别承载同一套身份绑定与受限准入引导（信令优先级与驻留调度见 [ADR-0040](0040-control-data-plane-split-and-relay-governance.md)）；任何信令入口仅提供控制联系可达性，不自动获得业务数据中继资格。
2. **统一成员会话语义，按宿主平台能力驱动数据承载**：浏览器沙盒端采用受认证信令引导的 **WebRTC DataChannel 直连 + WSS 外部盲中继回退** 数据承载，与原生多路径 QUIC（UDP／直连 TCP／成员一跳中继）共享同一成员会话状态机、授权模型与撤权条件，绝不把原生节点塞进 WebView。
3. **准入核验前严禁交付 `early-data` 业务句柄**：严格拆分“完成传输加密建立受限控制句柄”与“通过准入与成员核验放行业务流”两个阶段，封死未准入对端借 0-RTT／`early-data` 提前触碰业务流的攻击面。
4. **原生本地 socket 句柄与 IP 地址解耦**：原生融合端点为每个真实绑定 socket（主监听口与多网卡物理直绑池）分配显式本地句柄，使观察取样、路径验证与报文发送精确回到对应物理接口；成员传输栈仅承诺同版 MioCube 与标准中继互操作（见 [ADR-0019](0019-miopunch-application-on-p2panda-and-iroh.md)），`p2panda` 继续保持上游库契约兼容。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：无论用户选用 `iroh-relay`、网内成员还是 `MQTT`／`IRC` 作为首选或唯一信令，均复用同一套端到端加密握手与零信任准入边界；原生与浏览器业务代码零双栈分叉。
- **代价**：浏览器端受沙盒限制无法参与原生 UDP 打洞与原生成员 `MID1` 转发，在 WebRTC 直连受阻时需配置至少一处支持 WSS 的外部盲中继才能承载数据面流量（见 [ADR-0040](0040-control-data-plane-split-and-relay-governance.md)）。
- **历史溯源**：整合归档 [ADR-0005](../../archive/adr-superseded/0005-side-channel-control-bootstrap.md)、[ADR-0009](../../archive/adr-superseded/0009-unified-session-and-capability-based-paths.md)、[ADR-0010](../../archive/adr-superseded/0010-preserve-upstream-early-data-interface.md)、[ADR-0011](../../archive/adr-superseded/0011-native-local-socket-identity.md) 与 [ADR-0012](../../archive/adr-superseded/0012-preserve-library-contracts-and-defaults.md)；实测基线见 [受限端点验证](../evidence/restricted-endpoint-2026-10-18/README.md) 与 [Y700 公网 RTC 回执](../evidence/y700-public-rtc-2026-10-04/receipt.json)。
