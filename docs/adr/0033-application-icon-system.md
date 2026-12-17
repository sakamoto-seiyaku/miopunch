# 0033 · 应用图标采用 F2 白昼原稿纸、D3 午夜原稿纸与 M2 单色单一真相源

2026-12-12。为 MioCube 全部客户端宿主确定统一品牌图标体系，并将单一矢量源固定在仓库顶层 [`assets/icons/`](../../assets/icons/README.md)，避免各平台手工分叉派生图。

## 选型与分层

- **浅色品牌主标（F2 · 白昼原稿纸）**：暖白原稿纸底（`#fffdf8 → #f5efe3`）+ 内缩 `15.5` 淡蓝原稿虚线 + 稳健晴蓝空框（`#539df2 → #4389e6`）+ 轻盈水彩暖木块（`#ffdca6 → #f2a058`）。全尺寸采用无阴影清透工艺，外沿自带透明圆角（`rx=28.5`）与低饱和暖灰细沿（`#837460`），在纯白背景与浅灰任务栏上无需依赖网页或宿主假投影即可辨识轮廓。
- **暗色配套（D3 · 静谧午夜蓝原稿纸）**：低饱和午夜蓝纸底（`#212d45 → #151e30`）+ 冰蓝空框（`#8ad0ff → #539df2`）+ 蜂蜜暖木（`#ffdda6 → #ec9a4e`）+ 冰蓝微沿（`#bfdbfe`）。不刻意提亮整张纸底以免读成高饱和蓝贴片，并与 F2 保持相同的零阴影工艺。
- **单色母稿（M2）**：`24×24` 骨架（左下实心木块 + 右上 `2.2px` 空心框），锁定用于系统托盘、通知小图、Android `<monochrome>`、Linux `symbolic` 以及未来 macOS 菜单栏 Template 图标。

所有正式单源 SVG 严格禁止使用 `<filter>`（例如 `<feDropShadow>`）：评审实测 `librsvg 2.54.7` 栅格化带阴影滤镜的组合时会直接丢失双块主体，零阴影母稿在各渲染器间表现一致。

## 分级与多平台落位

按显示尺寸提供同源分级母稿，而非拿一张大图硬缩到 16px：

- **`48px+`（`master.svg`）**：保留原稿虚线与双层细节。
- **`24px / 32px`（`24.svg`）**：移除原稿虚线，F2 暖灰沿增强至 `0.26`；32px 从 `24.svg` 独立矢量栅格化，不放大 24px 位图。
- **`16px`（`16.svg`）**：移除虚线与木块内白线，双块精确对齐 `[2, 14]` 整像素网格（蓝框外沿 `x=6..14, y=2..10, stroke-width=1.5`，木块 `x=2..10, y=6..14`），D3 冰蓝沿增强至 `0.22`。
- **满铺与自适应层**：`fullbleed.svg`（无外圆角满铺纸底，前景严格落入 40% 半径安全圆）同时服务 PWA `maskable`、Safari `apple-touch-icon` 与未来 iOS 1024px；Android Adaptive Icon 拆分为独立的 `108×108` 满铺背景、原坐标透明前景与 `mono/android-monochrome.svg`（`scale 2.6`，最远点 `31.30dp < 33dp`）。

各宿主职责边界固定如下：

- **Windows**：静态 `.exe` `.ico` 默认内嵌 F2（`16/24/32/48/256px` 透明帧），D3 仅用于支持主题切换的宿主路径；托盘 16px 使用 M2 单色，状态点限制在 `5×5px` 外径（含 `1px` 分隔环）并锚定在 `right=0 / bottom=0` 零溢出。
- **Browser / PWA**：Favicon 以 F2 为默认回退、D3 为 `prefers-color-scheme: dark` 候选；PWA Manifest 默认导出 F2 的 `192/512px` `any` 与 `maskable`，不承诺已安装图标随系统自动换主题。
- **Android / Linux**：Android 使用独立三层 Adaptive 资源与无纸底纯单色通知小图；Linux 映射到 Freedesktop `hicolor` 与 `symbolic`。
- **未来 macOS / iOS**：这套 `F2 / D3 / M2` 直接对应 Apple 的 Light / Dark / Tinted 三外观——iOS 从 `fullbleed.svg` 导出不透明 `1024×1024`，macOS Dock 将 `master.svg` 居中置于 `1024×1024` 内的 `824×824` 安全区，菜单栏直接复用 `mono/mark-24.svg` 导出 `18pt` Template 图标。
