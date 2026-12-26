# ADR-0037：单点核销入网、加密节点换机与先验后退私网迁移

Status: accepted
Date: 2026-12-25（收敛整合 2026-09-28 至 2026-12-11 决策）
Supersedes: ADR-0002, ADR-0006, ADR-0016

## 背景与问题（Context）

去中心化私网缺乏全局分布式事务协调器，但日常运维必须处理三类高风险生命周期变更：限次邀请码防并发超兑、旧设备退役换机时免去重新赋权与重签策略，以及设备跨私网切换（或创世根丢失后整体迁往新网络）时避免迁到一半两边失联。

## 决策（Decision）

1. **所有入网 `precode` 绑定唯一核销节点**：将限次计数、主动撤码与故障续办裁定收敛至签发时指定的单一核销节点账本，而非设计多节点分布式防双花协议。
2. **换机迁移同一节点身份，与新增并行设备显式分离**：允许用户将原节点完整迁移至新硬件，沿用既有节点公钥、管理员槽位与服务策略，避免重走入网审批。`NodeBackup` 强制采用 `Argon2id + XChaCha20-Poly1305` 口令加密信封，**无明文导出或恢复路径**；Windows 离线恢复至服务目录时以目标机器的 Machine DPAPI 重封并以非继承 DACL 落盘（见 [ADR-0030](0030-local-trust-boundary-and-256bit-transport-security.md)），同时以当前网络授权视图核对防止旧备份触发状态回滚。创世私钥冷备仍独立归口于恢复卡体系（见 [ADR-0035](0035-p2panda-signed-network-authority.md)）。
3. **跨私网迁移坚持“先验证目的网，再切换并退出旧网”**：节点在完全验证新网络准入与连通性之前不清除来源网络凭据与成员关系；两张私网无需参与任何跨网原子事务。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：核销账本语义简单确定，杜绝离线并发超兑与撤码竞态；换机零重复赋权且备份包脱离本机也受强口令保护；跨网迁移失败时节点仍留在原网可用，不会陷入双失联僵局。
- **代价**：指定核销节点离线时旧 `precode` 无法兑现，需要等待该节点上线或由其他在线管理员重发新码；换机备份包若口令遗忘无法恢复，只能当作新设备重新入网。
- **历史溯源**：整合归档记录 [ADR-0002](../../archive/adr-superseded/0002-precode-single-redemption-node.md)、[ADR-0006](../../archive/adr-superseded/0006-prepare-network-migration-before-switch.md) 与 [ADR-0016](../../archive/adr-superseded/0016-preserve-node-identity-on-device-replacement.md)；实测基线见 [入网续办](../evidence/client-onboarding-2026-10-23/README.md) 与 [换机验收范围](../evidence/device-authority-2026-10-29/effect-qualification.json)。

## 现行规范（Owning Specs）

- [网络身份、创世凭证与恢复卡](../specs/identity/genesis.md)
- [加入网络与邀请码核销](../specs/identity/join.md)
- [换机：迁移同一节点](../specs/identity/replacement.md)
- [私网迁移：先验证目的网，再退出来源网](../specs/identity/network-migration.md)
