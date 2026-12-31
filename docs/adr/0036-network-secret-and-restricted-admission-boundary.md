# ADR-0036：网络准入秘密、受限准入边界与离线授权修正

Status: accepted
Date: 2026-12-25
Supersedes: ADR-0003, ADR-0004

## 背景与问题（Context）

私网设备长期离线后再上线时，彼此可能尚未同步对方的最新入网或撤权记录。若在公网入口向任意陌生连接无门槛开放控制历史同步，会暴露成员拓扑并放大扫描与资源耗尽攻击；反之若要求未知对端先构造复杂的自包含历史证明包，或依赖全网在线投票才能裁定权限，则会破坏个人私网的简洁性与离线自治能力。

## 决策（Decision）

1. **拆分网络准入秘密与一次性入网凭证**：以网内共享的网络准入秘密（结合绑定传输信道的 `SCRAM-SHA-256-PLUS` 证明）作为未知成员恢复引导的入站预过滤门控；将新设备入网与外部临时分享交由一次性、带范围约束的邀请凭证处理（见 [ADR-0037](0037-genesis-backup-node-replacement-and-migration.md)、[ADR-0038](0038-scoped-invitations-guests-and-subtractive-service-acl.md)）。
2. **严格隔离受限准入端点与正式业务放行**：仅持准入秘密的连接只获准在受限控制通道交换引导与签名管理历史，绝不凭准入秘密开放应用业务流或交付 `early-data` 业务句柄（见 [ADR-0039](0039-browser-webrtc-relay-and-wss-fallback.md)）；业务放行必须通过签名成员资格与服务 ACL 独立核验。
3. **采用离线补齐后的因果授权修正**：不引入全网在线共识投票，依托 `p2panda-auth` 因果图合并规则在离线节点补齐缺失管理历史后自动修正本地授权视图，并在撤权收敛后即时驱逐已失效会话与活跃数据流。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：公网扫描器无法触发重型管理状态同步；网络分区期间已准入子集保持局部自治，恢复连通后确定性收敛。
- **代价**：移除成员后需配合准入秘密轮换以彻底剥夺旧秘密的受限引导预过滤资格；分区期间基于旧本地视图放行的会话在补齐撤权记录后会被事后纠偏切断。
- **历史溯源**：整合归档 [ADR-0003](../../archive/adr-superseded/0003-authorization-state-correction.md) 与 [ADR-0004](../../archive/adr-superseded/0004-network-admission-secret.md)；实测基线见 [受限准入实测](../evidence/native-restricted-admission-2026-10-19/README.md)。
