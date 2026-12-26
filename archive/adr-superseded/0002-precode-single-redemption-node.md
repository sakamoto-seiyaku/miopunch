# 所有 precode 绑定唯一核销节点

Status: superseded by ADR-0037

2026-09-28。为使限次、撤码和故障重试能由一份账本裁定，选择单点核销，接受指定节点离线时无法新兑旧码的代价。

现行规范：[加入网络与邀请码核销](../specs/identity/join.md) · [换机：迁移同一节点](../specs/identity/replacement.md)。

决策与实测来源：[MIOPUNCH-181](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/3c9fd093-3a9f-4ec6-a6f9-a41601191708) · [明确 precode 指定核销与故障恢复规则](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/0f43545c-b931-4936-aa6d-3ee57c9f0071) · [MIOPUNCH-33 核销账本](../notes/2026-10-01-precode-validation.md) · [MIOPUNCH-113 入网续办](../evidence/client-onboarding-2026-10-23/README.md)。
