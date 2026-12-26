# 创世恢复凭证同时固定根私钥与 canonical Create

Status: superseded by ADR-0035

2026-09-29。根私钥可以签出不止一条创建记录。恢复凭证须同时认得原始 Create，才不会把同一把钥匙签出的另一段历史当成原网络。

现行规范：[网络身份、创世凭证与恢复卡](../specs/identity/genesis.md)。

决策与实测来源：[凭据恢复分页决定](../notes/2026-11-28-fork-architecture-review.md#凭据恢复) · [MIOPUNCH-25](../notes/2026-09-29-genesis-recovery-proof-validation.md) · [MIOPUNCH-116](../notes/2026-10-24-device-authority-and-node-replacement.md#恢复原网络的管理权限)。
