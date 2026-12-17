# MioCube 应用图标单一真相源

本目录保存 **MioCube** 全平台应用图标的唯一矢量母稿与设计参数（决策见 [ADR 0033](../../docs/adr/0033-application-icon-system.md)，交互验收页见 [final-kit.html](../../docs/prototypes/app-icon/final-kit.html)）。

各平台宿主（Windows、Browser/PWA、Android、Linux 以及未来 macOS / iOS）所需的 `.ico`、`.png`、`.icns`、Android `res/` 等派生文件均应从本目录单源导出，**不要手工修改派生图或复制分叉源图**。

## 目录清单（14 份零 `<filter>` 官方 SVG）

| 路径 | 视图尺寸 | 用途说明 |
|---|---|---|
| `light/master.svg` | `128×128` | **浅色 F2 品牌主标**（48–512px、桌面快捷方式、`.ico` 48/256 帧、PWA `any`、Linux `scalable`、未来 macOS Dock 缩放源） |
| `light/24.svg` | `24×24` | 浅色 24px / 32px 任务栏与中尺寸独立栅格源（暖灰沿 `0.26`，去虚线） |
| `light/16.svg` | `16×16` | 浅色 16px 整像素对齐帧（蓝框外沿 `x=6..14, y=2..10`、木块 `x=2..10, y=6..14`，Browser 默认 Favicon / `.ico` 16px 帧） |
| `light/fullbleed.svg` | `128×128` | 浅色满铺原稿纸（40% 半径安全圆，PWA `maskable`、`apple-touch-icon` 180px、未来 iOS 1024px 同源） |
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

所有色值、比例与宿主导出映射的机器可读定义位于 [`tokens.json`](tokens.json)。

## 关键不变量

1. **禁止 `<filter>`**：所有正式母稿不得包含 SVG 滤镜（如 `<feDropShadow>`），避免 `librsvg` 等原生栅格化器丢图。
2. **分级构图**：仅 `48px` 及以上的 `master.svg` 保留原稿虚线（`inset=15.5`）；`24/32px` 与 `16px` 各自使用专用小帧，**32px 应从 `24.svg` 独立矢量栅格化，不放大 24px PNG**。
3. **宿主默认主标口径**：
   - **Windows**：`.exe` 静态 `.ico` 嵌入浅色 **F2**（`16/24/32/48/256px` 透明帧）；D3 仅用于支持主题切换的宿主路径；托盘 16px 使用 `mono/mark-24.svg`，状态点严格收在 16px 槽内（外径 `5×5px` 含 `1px` 分隔环，`right=0 / bottom=0`）。
   - **Browser / PWA**：Favicon 用 `light/16.svg` 作默认回退、`dark/16.svg` 作 `prefers-color-scheme: dark` 候选；PWA `manifest.webmanifest` 默认导出 F2 的 `192/512px` `any` + `maskable`。
   - **Android**：使用 108dp 独立背景、透明前景与 `mono/android-monochrome.svg`；通知小图由 `mono/mark-24.svg` 独立派生透明纯单色，不带纸底或状态点。
   - **Linux**：Freedesktop `hicolor` 目录对应 `light/{16,24,master}.svg`，`symbolic` 对应 `mono/mark-24.svg`。
   - **未来 macOS / iOS**：
     - **iOS**：使用 `light/fullbleed.svg`（Light）、`dark/fullbleed.svg`（Dark）导出不透明 `1024×1024`（不预裁圆角），Tinted 复用 `mono/mark-24.svg`。
     - **macOS**：Dock 图标按 HIG 在 `1024×1024` 画布内将 `master.svg` 居中置于 `824×824`（四周 `100px` 透明安全边距）生成 `.icns`；菜单栏复用 `mono/mark-24.svg` 导出 `18pt`（`18px / 36px @2x`）Template 图。
