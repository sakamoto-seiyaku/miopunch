# 将创世权限映射为独立签名作者，并在因果前态校验管理动作

Status: superseded by ADR-0035

2026-09-29。用独立签名作者表达创世权威，让管理动作在自身因果前态可验证；上游的通用 Manage 权限不足以表达本产品的任免限制。

现行规范：[成员、管理记录与状态复制](../specs/identity/authorization.md) · [网络身份、创世凭证与恢复卡](../specs/identity/genesis.md)。

决策与实测来源：[MIOPUNCH-14 父规格](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/4700bf29-2a4e-40bc-93fe-7f5148207189) · [MIOPUNCH-23](../notes/2026-09-29-management-auth-validation.md) · [签名记录的持久提交与崩溃重放](../notes/2026-09-29-management-store-recovery-validation.md) · [有效移除后的连接拒绝与断开](../notes/2026-10-01-revocation-validation.md)。
