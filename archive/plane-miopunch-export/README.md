# Plane `MIOPUNCH` 历史工单离线归档（2026-12-27）

本目录保存 MioCube 早期在 Plane Plus（workspace `work` / project `MIOPUNCH`）管理的全部 **305 条工单历史**，用于只读溯源。自 **2026-12-27** 起，MioCube 的活跃需求、缺陷、排期与项目追踪正式迁移至 **Cartographer**（Team `MIO`）。

## 归档清单

- `metadata.json` — 原 Plane 项目元数据、状态与标签定义。
- `work-items.json` — 全部 305 条工单（含完整标题、状态、父子层级与 `305/305` 正文）。
- `key-open-comments.json` — 2026-12 关键未关闭条目的历史评论快照。
- `migration-map.json` — Plane 遗留未关条目与 Cartographer `MIO` 新工单的映射表。

## 迁移摘要

- Plane `MIOPUNCH` 自 `2026-12-11` 后未再同步更新，期间代码库已通过 `docs/specs/` 与 `ADR-0019..0040` 完成多轮重构与演进。
- 早期 `2026-10`–`2026-12-02` 的 59 条历史规格/故事票与 239 条已关票仅做离线只读归档，不污染新看板。
- 当前活跃推进项收口至 Cartographer `MIO` 团队的 **`v0.1 初版发布`** Project（`MIO-33`–`MIO-37`），并保留 3 条真实遗留 Backlog（`MIO-38` ← `MIOPUNCH-274`、`MIO-39` ← `MIOPUNCH-299`、`MIO-40` ← `MIOPUNCH-122`）。
