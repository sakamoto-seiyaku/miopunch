# 浏览器与 PWA 的管理权限平等，平台差异通过提醒表达

Status: superseded by ADR-0038

2026-10-20。浏览器可能是用户长期使用的设备，因此不按宿主类型降低管理权限。站点存储、页面信任和暂停造成的差异通过操作提示表达。

现行规范：[服务访问、单一 ACL 与限时来宾](../specs/identity/access.md) · [NSH 客户端与平台宿主](../specs/client/hosts.md)。

决策与实测来源：[建网和恢复卡确认](../evidence/client-onboarding-2026-10-23/README.md) · [文件服务权限管理](../evidence/service-acl-guests-2026-10-24/README.md) · [创世操作、凭证托管及管理恢复的非 UI 入口](../notes/2026-10-24-device-authority-and-node-replacement.md)。
