# ADR-0035：基于 p2panda 签名日志的去中心化创世权威与管理状态复制

Status: accepted
Date: 2026-12-25（收敛整合 2026-09-28 至 2026-12-11 决策）
Supersedes: ADR-0001, ADR-0007, ADR-0008, ADR-0013, ADR-0015

## 背景与问题（Context）

MioCube 面向无中心服务器的个人与小团队私网：设备长期离线、并发变更成员权限，且管理设备随时可能损坏或更换。系统需要一套可离线验证的成员与管理权威模型，既不能依赖中心认证服务器，也不能把网络身份绑死在某一台设备私钥上，更不能把上游通用的 `Manage` 权限直接等同于不可轻易让渡的创世权。

## 决策（Decision）

1. **网络身份绑定独立创世根凭证与 canonical `Create`**：每个私网以独立创世根私钥及其签出的唯一规范 `Create` 记录定义网络身份；恢复凭证必须同时固定根私钥与 canonical `Create`，防止同一把私钥签出的另一段历史被误认为原网络。管理设备可更换，另起新根则视为创建新网络。
2. **独立签名作者与因果前态校验**：依托 p2panda 签名日志（单写入者操作日志 + 因果图复制）承载设备公钥（节点身份）、管理员任免与成员撤销。将创世权限映射为独立签名作者并在动作自身因果前态校验权限，弥补上游通用 `Manage` 无法表达“仅创世可任免管理员或换根配置”的语义缺口。
3. **创世恢复卡默认口令加密，明文仅限显式纸质冷备**：鉴于根私钥泄露将暴露整网创世权，普通恢复卡导出强制使用 `Argon2id + XChaCha20-Poly1305` 口令加密信封；仅在用户明确选择纸质冷备并二次确认风险后才可展示明文，严禁静默落盘或遗留明文临时文件。导出口令与节点无人值守本机启动解耦（见 [ADR-0030](0030-local-trust-boundary-and-256bit-transport-security.md)）。
4. **创世高权限操作逐项绑定前态确认**：不设通用“提权时间窗”；每次创世操作（任免管理员、改地址池、接管准入秘密轮换等）均逐项绑定具体目标与当前授权前态，消费后即失效，支持异机确认而不必长期迁移根凭证。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：整网无需中心认证节点即可离线核验成员资格与撤销；丢失单台管理设备不会丧失网络主权；逐项确认与强制加密信封把根密钥误用和旁路泄露面压到最低。
- **代价**：遗忘恢复卡口令且无纸质冷备时无法找回创世权，只能按 [ADR-0037](0037-genesis-backup-node-replacement-and-migration.md) 迁移至新网络；创世高频批量操作需逐项确认，交互略重。
- **历史溯源**：整合归档记录 [ADR-0001](../../archive/adr-superseded/0001-network-identity-genesis-credential.md)、[ADR-0007](../../archive/adr-superseded/0007-signed-management-authority-mapping.md)、[ADR-0008](../../archive/adr-superseded/0008-genesis-recovery-credential-pins-create.md)、[ADR-0013](../../archive/adr-superseded/0013-genesis-recovery-card-without-mandatory-password.md) 与 [ADR-0015](../../archive/adr-superseded/0015-confirm-each-genesis-operation.md)；架构复盘见 [p2panda / iroh 融合复盘](../research/2026-11-28-fork-architecture-review.md)。

## 现行规范（Owning Specs）

- [网络身份、创世凭证与恢复卡](../specs/identity/genesis.md)
- [成员、管理记录与状态复制](../specs/identity/authorization.md)
- [准入秘密的证明、交付与轮换](../specs/identity/secret.md)
