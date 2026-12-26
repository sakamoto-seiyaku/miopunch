# 先验证新网，再切换并退出旧网

Status: superseded by ADR-0037

2026-09-29。先验证目的网再离开来源网，避免单机迁移失败时两边都无法工作。不要求两个私网参与全局事务。

现行规范：[换网：先验证目的网，再退出来源网](../specs/identity/network-migration.md)。

决策与实测来源：[迁移完整决议](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/99a8c5ee-77af-4559-97cc-bf00749da64d) · [MIOPUNCH-193](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/549de102-fb69-40e7-9586-3b399f54ff0b) · [MIOPUNCH-194](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/dca4ec96-5090-4f82-9003-97e454bbe9db) · [共用阶段的决定与验收](../notes/2026-11-28-fork-architecture-review.md#旧网退出进度)。
