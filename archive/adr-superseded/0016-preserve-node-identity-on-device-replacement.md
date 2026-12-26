# 换机迁移同一节点身份

Status: superseded by ADR-0037

2026-10-20；2026-12-11 修订。把换机与新增并行设备分开，让用户可以迁走原节点，而不必重新入网、任命管理员和交付凭证。以当前授权核对限制旧备份带来的回滚。

同一节点的备份携带足以冒用该节点的私有材料，不能沿用普通文件导出。现行 `NodeBackup` 只接受 `Argon2id + XChaCha20-Poly1305` 口令加密信封，无明文导出或恢复路径。Windows 离线恢复到服务目录时，以目标机器的 Machine DPAPI 重封敏感材料，再以服务非继承 DACL 发布；本机信任边界见 [ADR 0030](0030-local-trust-boundary-and-256bit-transport-security.md)。

现行规范：[换机：迁移同一节点](../specs/identity/replacement.md)。

决策与实测来源：[MIOPUNCH-116](../notes/2026-10-24-device-authority-and-node-replacement.md#完整节点备份与换机) · [效果与验收范围](../evidence/device-authority-2026-10-29/effect-qualification.json) · [换机流程记录](../../archive/design-history/2026-10-03-shared-web-client-ui-direction.md#换机的-kiss-决定区分新增设备与整节点迁移)。
