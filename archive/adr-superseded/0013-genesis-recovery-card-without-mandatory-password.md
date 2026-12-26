# 创世恢复卡默认以口令加密，明文仅用于显式纸质冷备

Status: superseded by ADR-0035

2026-10-20；2026-12-11 修订。最初为避免忘记额外密码妨碍恢复，普通导出不强制加密。2026-12-10 改判：根私钥泄露会暴露整个网络的创世权限，便携文件与普通剪贴板不能默认承载明文。

正常导出强制使用口令和 `Argon2id + XChaCha20-Poly1305` 加密信封；仅在用户选择纸质冷备并再次确认风险后，才可展示或按用户指示交付明文，不静默落盘、不留下明文临时文件。导出口令不成为节点启动密码；本机启动信任见 [ADR 0030](0030-local-trust-boundary-and-256bit-transport-security.md)。

现行规范：[网络身份、创世凭证与恢复卡](../specs/identity/genesis.md)。

决策与实测来源：[MIOPUNCH-113](../evidence/client-onboarding-2026-10-23/README.md) · [公开入口的状态](../notes/2026-10-23-client-onboarding.md#create-and-save-the-original-credential) · [研究报告](../../archive/design-history/2026-10-20-genesis-credential-backup-and-recovery-research.md)。
