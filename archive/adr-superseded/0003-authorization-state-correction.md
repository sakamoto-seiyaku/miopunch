# 接受授权状态补齐后的修正

Status: superseded by ADR-0036

2026-09-28。离线节点无法同时看到所有因果依赖。复用 p2panda-auth 的冲突规则，允许后到的有效记录纠正本地授权，不另设全网投票或不可逆本地终局。

现行规范：[成员、管理记录与状态复制](../specs/identity/authorization.md)。

决策与实测来源：[明确管理记录的替代、撤销与冲突验证规则](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/2c7388f6-d5f5-4c73-9de7-cdc261855096) · [MIOPUNCH-181](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/3c9fd093-3a9f-4ec6-a6f9-a41601191708) · [MIOPUNCH-115 文件业务验收](../evidence/service-acl-guests-2026-10-24/README.md)。
