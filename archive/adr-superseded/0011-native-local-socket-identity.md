# 原生本地 socket 身份与真实地址分离

Status: superseded by ADR-0039

2026-10-12。同一地址可能对应多个物理 socket，用地址或虚构 IPv6 编码不能表示资源寿命。选择端点内的显式标识，使收包、验证和发送能回到真实绑定。

现行规范：[路径资格、维护与换路](../specs/network/paths.md)。

决策与实测来源：[实施回执](../notes/2026-10-12-native-socket-api-and-demo.md)。
