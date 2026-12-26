# 用共同准入秘密限制恢复引导

Status: superseded by ADR-0036

2026-09-28。用独立共享秘密保护未知成员的引导交流，避免为个人网络设计最小历史证明包。接受旧秘密持有者换新节点身份后仍可能得到有限引导信息；业务授权另行检查。

现行规范：[准入秘密的证明、交付与轮换](../specs/identity/secret.md) · [加入网络与邀请码核销](../specs/identity/join.md)。

决策与实测来源：[明确未知合法成员恢复所需的发现与证明交换](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/47998080-f6b1-4361-95b7-5d490bfa8503) · [SCRAM-SHA-256-PLUS 准入证明](../notes/2026-09-29-admission-proof-validation.md) · [原生未知成员恢复](../notes/2026-10-02-unknown-member-recovery.md) · [原生轮换 MIOPUNCH-191](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/4f7203ae-6713-4cef-b3eb-6acc38d390aa) · [跨端轮换 MIOPUNCH-192](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/5b097ee5-2216-44fe-9d16-3f449170e307)。
