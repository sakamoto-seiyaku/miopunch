# ADR-0036：网络准入秘密、受限准入边界与离线授权修正

Status: accepted
Date: 2026-12-25（收敛整合 2026-09-28 决策）
Supersedes: ADR-0003, ADR-0004

## 背景与问题（Context）

私网设备长期离线后再上线时，彼此可能尚未见过对方的最新入网记录，也无法看到全网所有因果依赖。如果在公网入口无差别向陌生节点敞开状态同步，会暴露成员拓扑并放大扫描与资源耗尽风险；如果要求每个未知成员先构造完备的最小历史证明包，或者依赖全网共识投票才能判定授权，则会大幅抬高个人私网的协议复杂度并破坏离线可用性。

## 决策（Decision）

1. **拆分网络准入秘密与一次性入网凭证**：引入网内共享的准入秘密（Admission secret）作为未知成员恢复引导的公网入站预过滤层（结合绑定传输信道的 `SCRAM-SHA-256-PLUS` 证明），避免为个人私网构造复杂的最小历史证明包；同时把新设备入网与临时分享交由一次性、带范围约束的邀请凭证处理（见 [ADR-0037](0037-genesis-backup-node-replacement-and-migration.md)、[ADR-0038](0038-scoped-invitations-guests-and-subtractive-service-acl.md)），实现防重放与最小权限。
2. **严格隔离受限准入端点与正式成员端点**：仅持准入秘密的未知连接只被允许在受限控制面交换有限的引导与管理历史，绝不凭准入秘密开放业务流或放行 early-data 业务句柄（见 [ADR-0039](0039-browser-webrtc-relay-and-wss-fallback.md)）。业务访问必须待签名成员资格与服务 ACL 独立核验通过后才放行。
3. **接受授权状态补齐后的因果修正**：放弃全网投票或不可逆的本地授权终局，复用 `p2panda-auth` 的因果冲突合并规则；离线节点同步补齐缺失历史后，允许后到的有效管理记录纠正本地授权视图，并在状态收敛后即时驱逐已失效的会话与数据流。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：公网暴露面极小，未知扫描器无法触发重型状态同步；断网分区下各节点仍可保持局部自治，恢复连通后确定性收敛，无单点仲裁瓶颈。
- **代价**：持有旧准入秘密的退网者若更换新节点身份，在秘密轮换完成前仍可能接触到有限引导交互（但拿不到任何业务授权），因此撤人后需支持带持久确认与创世接管的秘密轮换；分区期间本地暂态允许的连接在补齐撤销记录后可能被事后纠偏并强制切断。
- **历史溯源**：整合归档记录 [ADR-0003](../../archive/adr-superseded/0003-authorization-state-correction.md) 与 [ADR-0004](../../archive/adr-superseded/0004-network-admission-secret.md)；验收基线见 [受限准入实测](../evidence/native-restricted-admission-2026-10-19/README.md)。

## 现行规范（Owning Specs）

- [准入秘密的证明、交付与轮换](../specs/identity/secret.md)
- [加入网络与邀请码核销](../specs/identity/join.md)
- [成员、管理记录与状态复制](../specs/identity/authorization.md)
- [安全基线与信任边界](../specs/architecture/security.md)
