# 受限端点在准入前不得交付 early-data 业务句柄

Status: superseded by ADR-0039

2026-10-12。采用受限控制句柄，使建立握手和允许开业务流成为两个不同的操作。早期普通端点和 hooks 的接口隔离解决了当时的源码兼容问题；该兼容目标不再是成员联网门槛。

现行规范：[受限联系与业务放行](../specs/network/contact.md) · [应用、依赖分工与兼容范围](../specs/architecture/dependencies.md)。

决策与实测来源：[`RestrictedEndpoint` 与受限句柄](../notes/2026-10-18-restricted-endpoint-api.md) · [初次验证](../evidence/restricted-endpoint-2026-10-18/README.md) · [当时的最终验收](../notes/2026-10-19-fork-compatibility-convergence.md)。
