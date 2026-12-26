# ADR-0033：建立零滤镜、分尺寸单一真相源的品牌图标管线

Status: accepted
Date: 2026-12-12（2026-12-25 精炼，规格明细归口资产真相源）

## 背景与问题（Context）

MioCube 同时交付 Windows、Browser／PWA、Android、Linux 以及未来 macOS／iOS 宿主。如果各平台各自手工改图或把同一张高细节大图直接硬缩到 16px，既会造成品牌识别割裂与小尺寸糊边，又会在原生 SVG 栅格化链路踩坑——评审实测 `librsvg 2.54.7` 渲染带 `<feDropShadow>` 等 SVG `<filter>` 的组合图形时会直接丢失双块主体。

## 决策（Decision）

1. **顶层单一矢量真相源 + 自动化派生**：所有官方母稿与机器可读 token 固定在 [`assets/icons/`](../../assets/icons/README.md)，由脚本统一派生各平台 `.ico`、`.png` 与 Adaptive／Manifest 资源，禁止手工编辑派生位图或复制分叉源图。
2. **三套外观母稿映射全平台规范**：确立 **F2（浅色白昼原稿纸，全平台默认主标）**、**D3（暗色午夜蓝原稿纸，支持主题切换的宿主路径）** 与 **M2（单色骨架，系统托盘、通知小图、Android `<monochrome>`、Linux `symbolic` 及 macOS 菜单栏 Template）**，直接对应桌面／移动与 Apple Light／Dark／Tinted 体系。
3. **硬性禁止 SVG `<filter>` 并按尺寸分级构图**：全套正式母稿采用零阴影清透工艺以保证跨渲染器一致性；按 `48px+`、`24/32px`、`16px` 及满铺／Adaptive 层提供分级母稿（如 32px 从 `24.svg` 独立矢量栅格化，16px 对齐整像素网格、移除虚线），彻底避免小尺寸发虚。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：一次修改即可自动化回归验证并同步全部宿主图标，杜绝 `librsvg` 丢图与小尺寸糊边，提前兼容未来 macOS／iOS 外观体系。
- **代价**：需维护 14 份分级 SVG 母稿及自动化回归脚本（`scripts/test_app_icons.py`），不能通过单一主 SVG + 滤镜特效偷懒生成全套图标。

## 现行规范（Owning Specs）

- [应用图标单一真相源与导出不变量](../../assets/icons/README.md)
- [UI v4 多平台工作台与皮肤契约](../specs/client/ui-v4.md)
- [NSH 客户端与平台宿主](../specs/client/hosts.md)
