# ADR-0033：建立零滤镜、分尺寸单一真相源的品牌图标管线

Status: accepted
Date: 2026-12-25

## 背景与问题（Context）

MioCube 同时交付 Windows、Browser／PWA、Android、Linux 以及未来 macOS／iOS 宿主。若各平台各自手工改图或把同一张高细节大图直接缩放到 16px，既会造成品牌识别漂移与小尺寸糊边，又会在原生 SVG 栅格化链路触发渲染缺陷——实测 `librsvg 2.54.7` 渲染带 `<feDropShadow>` 等 SVG `<filter>` 的组合图形时会直接丢失主体图元。

## 决策（Decision）

1. **顶层单一矢量真相源 + 自动化派生**：所有官方母稿与机器可读色彩令牌固定在 [`assets/icons/`](../../assets/icons/README.md)，由脚本统一派生各平台 `.ico`、`.png` 与 Adaptive／Manifest 资源，禁止手工编辑派生位图或复制分叉源图。
2. **三套外观母稿映射全平台规范**：确立 **F2（浅色白昼原稿纸，全平台默认主标）**、**D3（暗色午夜蓝原稿纸，支持主题切换的宿主路径）** 与 **M2（单色骨架，系统托盘、通知小图、Android `<monochrome>`、Linux `symbolic` 及 macOS 菜单栏 Template）**。
3. **硬性禁止 SVG `<filter>` 并按尺寸分级构图**：全部正式母稿采用零滤镜阴影清透工艺以保证跨渲染器一致性；按 `48px+`、`24/32px`、`16px` 及满铺／Adaptive 层提供分级矢量母稿（16px 对齐整像素网格并移除细碎虚线），消除小尺寸发虚。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：单点更新即可通过自动化脚本同步并校验全平台宿主图标，彻底规避 `librsvg` 滤镜丢图与小尺寸模糊。
- **代价**：需维护 14 份分级 SVG 母稿与自动化回归测试（`scripts/test_app_icons.py`），不采用单一 SVG 加动态滤镜的简省做法。
