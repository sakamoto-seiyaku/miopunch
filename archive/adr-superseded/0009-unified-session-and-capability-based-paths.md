# 统一会话与能力驱动的数据建路

Status: superseded by ADR-0039

2026-10-05。让原生传输和浏览器 RTC 以同一端点会话、不同数据路径交付业务，复用身份保护与取消条件。后来的融合端点选型改变了原生调度的位置，未改变受限控制与业务放行的区别。

现行规范：[受限联系与业务放行](../specs/network/contact.md) · [路径资格、维护与换路](../specs/network/paths.md) · [资源许可、维护预算与原生首拨](../specs/network/dial.md) · [应用、依赖分工与兼容范围](../specs/architecture/dependencies.md)。

决策与实测来源：[2026-10-04 的 Y700 实机回执](../evidence/y700-public-rtc-2026-10-04/receipt.json)。
