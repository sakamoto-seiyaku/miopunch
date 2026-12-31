# ADR-0037：单点核销入网、加密节点换机与先验后退私网迁移

Status: accepted
Date: 2026-12-25
Supersedes: ADR-0002, ADR-0006, ADR-0016

## 背景与问题（Context）

无中心私网没有全局分布式事务协调器，但日常生命周期必须安全覆盖三项高风险变更：防止限次预授权邀请码在离线分区下被并发超额兑现、支持用户淘汰旧硬件时平滑继承原设备节点身份与策略而不必逐项重配，以及支持节点跨私网迁移时避免迁到一半陷入新旧两边同时失联。

## 决策（Decision）

1. **预授权邀请码（`precode`）绑定唯一指定核销节点**：将限次扣减、主动撤码与中断续办裁决收敛至签发时绑定的单一核销节点本地账本，不设计多节点分布式防双花协议。
2. **加密节点备份支撑同身份换机，与新增并发设备严格区分**：`NodeBackup` 专用于替换退役硬件并完整继承原节点公钥、管理员槽位与服务策略（两台设备需同时在线时必须作为新节点另行入网）；强制采用 `Argon2id + XChaCha20-Poly1305` 口令加密信封、无明文导出路径，恢复至宿主目录时重封入本机安全边界（见 [ADR-0030](0030-local-trust-boundary-and-256bit-transport-security.md)）并与当前网络授权状态核对防回滚；创世根密钥仍独立由创世恢复卡管理（见 [ADR-0035](0035-p2panda-signed-network-authority.md)）。
3. **跨私网迁移遵循“先验证目的网，再切换退出源网”**：节点在完成目的私网连通性与准入验证前保留源私网凭据与活动能力，不在两张私网间引入跨网原子事务。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：邀请核销语义确定无竞态；换机免重复授权且离线备份包受强口令保护；目的网入网失败时节点安全留在原网不断联。
- **代价**：指定核销节点离线期间其签发的 `precode` 无法核销，需等其上线或由在线管理员另发新码；遗忘节点备份口令时只能作为新设备重新入网。
- **历史溯源**：整合归档 [ADR-0002](../../archive/adr-superseded/0002-precode-single-redemption-node.md)、[ADR-0006](../../archive/adr-superseded/0006-prepare-network-migration-before-switch.md) 与 [ADR-0016](../../archive/adr-superseded/0016-preserve-node-identity-on-device-replacement.md)；实测基线见 [入网续办](../evidence/client-onboarding-2026-10-23/README.md) 与 [换机验收范围](../evidence/device-authority-2026-10-29/effect-qualification.json)。
