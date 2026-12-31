# ADR-0035：基于 p2panda 签名日志的去中心化创世权威与管理状态复制

Status: accepted
Date: 2026-12-25
Supersedes: ADR-0001, ADR-0007, ADR-0008, ADR-0013, ADR-0015

## 背景与问题（Context）

MioCube 面向无中心服务器的个人与小团队私网：设备可能长期离线、并发调整成员权限，且任一管理设备都可能损坏或遗失。系统需要一套可离线独立核验的管理权威模型，既不能依赖中心认证服务端，也不能将私网身份绑死在单台设备私钥上，更不能把日常管理员权限直接等同于不可轻易让渡的创世根主权。

## 决策（Decision）

1. **网络身份锚定独立创世根凭证与唯一规范 `Create`**：每张私网以独立创世根私钥及其签出的唯一规范 `Create` 记录定义网络身份；恢复凭证同时固定根私钥与规范 `Create`，防止同一私钥签出的分叉历史冒充原私网。管理设备可更换，另起新根即视为新建私网。
2. **独立创世签名作者与因果前态校验**：依托 p2panda 单写入者签名日志与因果图复制承载节点公钥、管理员任免与成员移除；将创世主权映射为独立签名作者并在操作自身的因果前态核验权限，使“仅创世可任免管理员或变更全网根参数”与日常 `Manage` 权限严格区分。
3. **创世恢复卡默认口令加密，明文仅限显式纸质冷备**：普通恢复卡导出强制采用 `Argon2id + XChaCha20-Poly1305` 口令加密信封；仅在用户显式选择纸质冷备并二次确认风险后才展示明文，严禁静默落盘明文或遗留临时文件。导出口令与节点本机无人值守启动解耦（见 [ADR-0030](0030-local-trust-boundary-and-256bit-transport-security.md)）。
4. **创世高危操作逐项绑定前态确认**：不设免确认提权时间窗；每次创世操作（任免管理员、修改虚拟网地址池、接管准入秘密轮换等）均逐项绑定具体目标与当前授权前态，单次消费即失效，支持异机确认而不必长期留存根私钥。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：零中心服务器即可离线验证成员资格与撤权；单台管理设备损毁不影响私网主权；逐项前态确认与加密信封把根密钥误用和泄露风险压至最低。
- **代价**：若遗忘恢复卡口令且无纸质冷备则无法找回创世权，只能按 [ADR-0037](0037-genesis-backup-node-replacement-and-migration.md) 迁往新私网；高频创世操作需逐笔确认。
- **历史溯源**：整合归档 [ADR-0001](../../archive/adr-superseded/0001-network-identity-genesis-credential.md)、[ADR-0007](../../archive/adr-superseded/0007-signed-management-authority-mapping.md)、[ADR-0008](../../archive/adr-superseded/0008-genesis-recovery-credential-pins-create.md)、[ADR-0013](../../archive/adr-superseded/0013-genesis-recovery-card-without-mandatory-password.md) 与 [ADR-0015](../../archive/adr-superseded/0015-confirm-each-genesis-operation.md)；复盘见 [p2panda / iroh 融合复盘](../research/2026-11-28-fork-architecture-review.md)。
