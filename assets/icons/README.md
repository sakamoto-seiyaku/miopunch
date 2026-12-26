# MioCube 应用图标单一真相源

本目录保存 **MioCube** 全平台应用图标的唯一矢量母稿、设计令牌与派生规范（架构取舍见 [ADR 0033](../../docs/adr/0033-application-icon-system.md)，机器可读定义见 [`tokens.json`](tokens.json)；早期交互验收页 `docs/prototypes/app-icon/final-kit.html` 已随原型归档保存在 Git 分支 `archive/evidence-and-prototypes-2026-12-25`）。

各平台宿主（Windows、Browser/PWA、Android、Linux 以及未来 macOS / iOS）所需的 `.ico`、`.png`、`.icns`、Android `res/` 等派生文件均须从本目录单源导出，**严禁手工修改派生图或复制分叉源图**。

## 视觉选型与设计令牌（F2 / D3 / M2）

- **浅色品牌主标（F2 · 白昼原稿纸，零阴影）**：
  - 暖白原稿纸底：`#fffdf8 → #f5efe3`，`128×128` 基准自带透明外圆角 `rx=28.5`；
  - 低饱和暖灰细沿：`#837460`（透明度 `master 0.20` / `24px 0.26` / `16px 0.22`），在纯白背景与浅灰任务栏上无需依赖假投影即可清晰辨识轮廓；
  - 原稿虚线：`#93c5fd @ 0.44`，内缩 `15.5`（仅 `≥48px` 显示）；
  - 稳健晴蓝空框：大图 `#539df2 → #4389e6`，小图 `#4b9bea → #3f82db`，淡蓝叠底 `#93c5fd`（透明度 `0.18 / 0.12 / 0.06`）；
  - 轻盈水彩暖木块：大图 `#ffdca6 → #f2a058`，小图 `#f6bd78 → #ec9c53`，木块内白线 `#ffffff`（透明度 `master 0.56` / `24px 0.40`）。
- **暗色配套（D3 · 静谧午夜蓝原稿纸，零阴影）**：
  - 低饱和午夜蓝纸底：`#212d45 → #151e30`（不刻意提亮整张纸底以免读成高饱和蓝贴片），保持与 F2 一致的零阴影清透工艺；
  - 冰蓝微沿：`#bfdbfe`（透明度 `master 0.16` / `24px 0.18` / `16px 0.22`）；
  - 原稿虚线：`#93c5fd @ 0.28`（仅 `≥48px` 显示）；
  - 冰蓝空框：大图 `#8ad0ff → #539df2`，小图 `#86ccff → #529bf0`，叠底 `#7bc4ff`（透明度 `0.18 / 0.12 / 0.06`）；
  - 蜂蜜暖木：`#ffdda6 → #ec9a4e`，木块内白线 `#ffffff`（透明度 `master 0.48` / `24px 0.40`）。
- **单色母稿（M2）**：
  - `24×24` 骨架（左下实心木块 + 右上 `2.2px` 空心框），锁定用于 Windows 系统托盘、Android 通知小图、Android `<monochrome>`、Linux `symbolic` 及未来 macOS 菜单栏 Template 图标（支持宿主单色/模板着色）。

## 目录清单（14 份零 `<filter>` 官方 SVG）

| 路径 | 视图尺寸 | 用途说明 |
| --- | --- | --- |
| `light/master.svg` | `128×128` | **浅色 F2 品牌主标**（48–512px、桌面快捷方式、`.ico` 48/256 帧、PWA `any`、Linux `scalable`、未来 macOS Dock 缩放源） |
| `light/24.svg` | `24×24` | 浅色 24px / 32px 任务栏与中尺寸独立栅格源（去虚线，暖灰沿 `0.26`） |
| `light/16.svg` | `16×16` | 浅色 16px 整像素对齐帧（蓝框外沿 `x=6..14, y=2..10, stroke-width=1.5`、木块 `x=2..10, y=6..14`，Browser 默认 Favicon / `.ico` 16px 帧） |
| `light/fullbleed.svg` | `128×128` | 浅色满铺原稿纸（无外圆角，前景严格落入 `40%` 半径安全圆；PWA `maskable`、`apple-touch-icon` 180px、未来 iOS 1024px 同源） |
| `light/adaptive-bg.svg` | `108×108` | Android Adaptive Icon 浅色满铺背景层 |
| `light/adaptive-fg.svg` | `108×108` | Android Adaptive Icon 浅色透明前景层（原坐标零重缩放，66dp 安全圆内最远 `30.01dp`） |
| `dark/master.svg` | `128×128` | **暗色 D3 午夜蓝配套主标**（48–512px，永久零阴影） |
| `dark/24.svg` | `24×24` | 暗色 24px / 32px 主题宿主帧 |
| `dark/16.svg` | `16×16` | 暗色 16px 整像素对齐帧（冰蓝沿 `0.22`，深色 Favicon 候选） |
| `dark/fullbleed.svg` | `128×128` | 暗色满铺夜蓝原稿纸（暗色 `maskable`、未来 iOS Dark 1024px 同源） |
| `dark/adaptive-bg.svg` | `108×108` | Android Adaptive Icon 暗色满铺背景层 |
| `dark/adaptive-fg.svg` | `108×108` | Android Adaptive Icon 暗色透明前景层（与浅色同坐标） |
| `mono/mark-24.svg` | `24×24` | **锁定 M2 单色母稿**（Windows 托盘、Android 通知小图、Linux `symbolic`、未来 macOS 菜单栏 Template 图） |
| `mono/android-monochrome.svg` | `108×108` | Android `<monochrome>` 独立图层（`translate(54 54) scale(2.6) translate(-12.55 -11.45)`，最远 `31.30dp < 33dp`） |

## 关键不变量与红线

1. **严禁 `<filter>`**：所有正式单源 SVG 不得包含任何 SVG 滤镜（如 `<feDropShadow>`）。评审实测 `librsvg 2.54.7` 栅格化带阴影滤镜的组合时会直接丢失双块主体；零阴影母稿可保证全平台渲染一致。
2. **按尺寸分级构图（禁止大图硬缩或小图放大）**：
   - `48px+` 使用 `master.svg`（保留原稿虚线与双层细节）；
   - `24px / 32px` 使用 `24.svg`（移除原稿虚线，F2 暖灰沿增强至 `0.26`；**32px 必须从 `24.svg` 独立矢量栅格化，不得放大 24px 位图**）；
   - `16px` 使用 `16.svg`（移除虚线与木块内白线，双块精确对齐 `[2, 14]` 整像素网格：蓝框外沿 `x=6..14, y=2..10, stroke-width=1.5`，木块 `x=2..10, y=6..14`，D3 冰蓝沿增强至 `0.22`）。
3. **Android Adaptive Icon 分层红线**：
   - **严禁把外框、圆角裁切或纸底放进 `adaptive-fg.svg` 前景层**；外轮廓裁切必须完全交由系统遮罩处理。
   - 必须保持 `108×108` 满铺背景层（`adaptive-bg.svg`）、透明前景层（`adaptive-fg.svg`，前景点严格落于 `66dp` 安全圆内，最远 `30.01dp`）与独立单色层（`mono/android-monochrome.svg`，最远 `31.30dp < 33dp`）三层分离。
4. **Windows 托盘状态点零溢出**：
   - 16px 托盘槽复用 `mono/mark-24.svg`；状态点外径严格限制为 `5×5px`（含 `1px` 分隔环），锚定 `right=0 / bottom=0`，`inset=0 / overflow=0`。

## 宿主派生矩阵

与 [`tokens.json`](tokens.json) 中 `host_mapping` 一一对应：

| 平台宿主 | 默认与主题派生规则 |
| --- | --- |
| **Windows** | `.exe` 静态 `.ico`（`platform/nsh-onboarding/windows/miocube.ico`）内嵌浅色 **F2** 5 帧透明图：`16px`（`light/16.svg`）、`24px`（`light/24.svg`）、`32px`（`light/24.svg`）、`48px`（`light/master.svg`）、`256px`（`light/master.svg`）；其中 `16/24/32/48px` 必须编码为 32-bit BGRA `BI_RGB` DIB + 1-bit AND 掩码以兼容 NSIS，`256px` 编码为 PNG。D3（`dark/24.svg`）仅用于支持主题切换的宿主路径；AppX 磁贴源为 `light/master.svg`；托盘 16px 使用 `mono/mark-24.svg`。 |
| **Browser / PWA** | Favicon 默认回退 `light/16.svg`，`prefers-color-scheme: dark` 候选 `dark/16.svg`，`favicon.ico` 包含 `16/32px`；Safari `apple-touch-icon`（180px）源为 `light/fullbleed.svg`；PWA `manifest.webmanifest` 默认导出 F2 的 `192/512px` `any`（`light/master.svg`）与 `maskable`（`light/fullbleed.svg`），不承诺已安装图标随系统自动切换主题。 |
| **Android** | 启动图标使用 `light/adaptive-bg.svg` + `light/adaptive-fg.svg` + `mono/android-monochrome.svg`（可选暗色对应 `dark/adaptive-{bg,fg}.svg`），旧版图标回退 `light/master.svg`；通知小图由 `mono/mark-24.svg` 独立派生透明纯单色，不带纸底或状态点。 |
| **Linux** | Freedesktop `hicolor` 目录：`scalable` 与 `48–512px` 对应 `light/master.svg`，`24/32px` 对应 `light/24.svg`，`16px` 对应 `light/16.svg`；`symbolic` 对应 `mono/mark-24.svg`。 |
| **未来 macOS / iOS** | `F2 / D3 / M2` 直接映射 Apple 的 Light / Dark / Tinted 三外观：**iOS** 从 `light/fullbleed.svg` / `dark/fullbleed.svg` 导出不透明 `1024×1024`（不预裁圆角），Tinted 复用 `mono/mark-24.svg`；**macOS** Dock 按 HIG 在 `1024×1024` 画布内将 `light/master.svg` / `dark/master.svg` 居中置于 `824×824`（四周 `100px` 透明安全边距）生成 `.icns`，菜单栏复用 `mono/mark-24.svg` 导出 `18pt`（`18px / 36px @2x`）Template 图。 |

## 自动化生成与回归校验

Windows `.ico` 派生与规范回归由仓储脚本统一执行（通过本地 Headless Chromium 独立矢量栅格化，零手工导出）：

```sh
# 仅校验已入库的 platform/nsh-onboarding/windows/miocube.ico
rtk proxy python3 scripts/generate_app_icons.py --verify

# 从 tokens.json 与 14 份 SVG 重新生成 Windows .ico（可选 --preview-dir 导出各帧 PNG 预览）
rtk proxy python3 scripts/generate_app_icons.py

# 运行单源令牌、禁止 <filter>、帧尺寸/DIB/PNG 格式及透明角/截断掩码回归单测
rtk proxy python3 scripts/test_app_icons.py
```

`scripts/test_app_icons.py` 强制校验：
1. `tokens.json` 中 Windows 5 帧映射（`16/24/32/48/256px`）全部解析至真实存在且不含 `<filter>` 的单源 SVG；
2. 已入库 `platform/nsh-onboarding/windows/miocube.ico` 严格为 4 帧 32-bit DIB（`16..48px`）+ 1 帧 PNG（`256px`），且每帧四角全透明（`alpha == 0`）、中心不透明（`alpha >= 200`）；
3. 损坏头、缺失帧、非透明角、截断 DIB/AND 掩码或在 `≤48px` 帧误用 PNG 均被明确拒绝。
