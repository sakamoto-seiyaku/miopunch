# ADR-0039：受限控制握手、浏览器 WebRTC/WSS 建路与原生 Socket 身份解耦

Status: accepted
Date: 2026-12-25（收敛整合 2026-09-28 至 2026-12-01 决策）
Supersedes: ADR-0005, ADR-0009, ADR-0010, ADR-0011, ADR-0012

## 背景与问题（Context）

MioCube 需要在原生桌面／移动端与沙盒受限的浏览器 WASM 端之间维持同一套成员身份、加密握手与业务语义。浏览器无法收发原始 UDP、不能直接运行 QUIC 或自建 UDP STUN；早期探索过的第三方旁路消息载体（如 MQTT／IRC）若再叠一层独立加密与身份系统，会造成双栈维护与安全边界分裂。同时，原生端存在多物理网卡与复用地址，直接用 IP 地址或虚构 IPv6 编码标识本地 socket 会混淆资源生命周期。

## 决策（Decision）

1. **在可替换受限控制载体上复用统一端点安全握手**：放弃早期 MQTT／IRC 等独立传输实验，让原生 QUIC 与浏览器宿主的受限控制引导共享同一套 iroh 端点加密握手与身份绑定；控制联系入口可替换，且仅凭联系资格不自动获得数据中继权限。
2. **统一会话语义，按平台能力驱动数据建路**：在浏览器沙盒约束下，收敛为受认证中继引导的 **WebRTC DataChannel 直连 + WSS 中继回退** 数据承载，与原生 UDP／TCP／成员中继共享同一成员会话模型、成员协议与取消条件，不把原生节点塞进 WebView。
3. **受限端点在准入前禁止交付 `early-data` 业务句柄**：把“完成加密握手建立受限控制句柄”与“通过准入校验放行业务流”拆成两步，杜绝未准入对端借 0-RTT／early-data 提前打开业务流。
4. **原生本地 socket 身份与真实地址解耦，兼容边界收敛至同版 MioCube**：原生融合端点为本地物理 socket 分配显式句柄，使收包、路径验证与发包准确回到真实绑定；成员联网不再背负第三方上游调用方的默认行为冻结包袱（见 [ADR-0019](0019-miopunch-application-on-p2panda-and-iroh.md)），仅保证同版 MioCube 与既有中继协议互操作，而 `p2panda` 保持上游库契约兼容。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：原生与浏览器共用身份认证、访问控制与业务通道状态机，大幅降低跨端漂移；浏览器在严苛企业网下仍有 WSS 443 兜底；受限端点彻底封死未准入 early-data 攻击面。
- **代价**：浏览器端无法绕过沙盒执行原生 UDP 打洞与直连 QUIC，长距离大吞吐及高级局域网发现仍弱于原生端，须通过外部中继完成引导与回退（见 [ADR-0040](0040-control-data-plane-split-and-relay-governance.md)）。
- **历史溯源**：整合归档记录 [ADR-0005](../../archive/adr-superseded/0005-side-channel-control-bootstrap.md)、[ADR-0009](../../archive/adr-superseded/0009-unified-session-and-capability-based-paths.md)、[ADR-0010](../../archive/adr-superseded/0010-preserve-upstream-early-data-interface.md)、[ADR-0011](../../archive/adr-superseded/0011-native-local-socket-identity.md) 与 [ADR-0012](../../archive/adr-superseded/0012-preserve-library-contracts-and-defaults.md)；基线实测见 [受限端点验证](../evidence/restricted-endpoint-2026-10-18/README.md) 与 [Y700 公网 RTC 回执](../evidence/y700-public-rtc-2026-10-04/receipt.json)。

## 现行规范（Owning Specs）

- [受限联系与业务放行](../specs/network/contact.md)
- [资源许可、维护预算与原生首拨](../specs/network/dial.md)
- [路径资格、维护与换路](../specs/network/paths.md)
- [共享成员会话、待命与按流分路](../specs/network/session.md)
- [一跳成员数据中继](../specs/network/relay.md)
- [NSH 客户端与平台宿主](../specs/client/hosts.md)
- [应用、依赖分工与兼容范围](../specs/architecture/dependencies.md)
