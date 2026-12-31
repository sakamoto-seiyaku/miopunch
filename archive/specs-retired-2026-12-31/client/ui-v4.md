# 产品界面规范（UI v4）

本规范定义 MioCube 在 Longbridge Native Shell（NSH）工作台上的产品界面契约（代码真相源位于 `platform/nsh-onboarding/src/`），取代早期 UI v3 静态原型基线。仍在服役的入网引导（`onboarding_v3.rs`）、恢复卡（`recovery_v3.rs`）与通知详情（`notifications_v3.rs`）页同样遵守本规范的主题调色板、对比度与平台宿主边界；宿主进程与权限归属见 [NSH 客户端与平台宿主](hosts.md)，连接体检面板与卡顿归因见 [因果连接体检、链路信息与日志](diagnostics.md)。

## 产品界面设计铁律（全透镜通用）

以下铁律适用于 MioCube 全部视图（日常、远程开发、虚拟私网、设置、入网 Day-0 与诊断）及全部平台皮肤（Windows 11 / macOS / Android / iOS / Web），优先级高于单个页面的局部方案：

1. **视觉克制与呼吸感（「少到不能再少，却完整到无需妥协」）**：
   - 首屏以**清晰视觉主体与留白**为中心，严禁沦为说明文字墙、后台 CRUD 表格或按钮/徽章堆砌。
   - 单张主体卡片严格收敛为：**视觉主体 + 1 个主名 + 至多 1 行极短副标 + 1 个高频核心动作 + 1 个次级入口（`•••` / `⋮`）**；禁止在首屏卡片内叠放多排操作按钮、微胶囊群或大段解释小字。
   - **健康态保持沉默**：正常连接不常驻 CPU/内存/延迟/协议统计等监控噪音；仅在异常退化（慢中继、能力故障、断网）或存在真实活跃会话时精准露出，且故障直接锚定在出错对象本身。
2. **渐进披露与交互纵深（「首屏零增重，推开一扇门才是专业机芯」）**：
   - 主画布仅保留物理对象与最高频动作；低频配置、批量操作、明细清单与技术诊断一律收进平台原生二级容器（Win11 `Inline SplitView` / macOS `Sheet` / Android `ModalBottomSheet` / 设置子页）。
   - 严禁为塞入低频功能而污染主卡片（如新增小盾牌、卡片底条、拆分出第二个 `•••` 入口），严禁堆砌无意义控件（如仅 2 行设置旁的「恢复默认」、多余的「仅观看」按钮、无实质功能的假预览框）。
   - 严守三透镜与平台边界，不做「功能大杂烩」：不向移动端硬塞重型内置终端，不在 Dev 混入虚拟网卡/子网，不在 Mesh 重复 Dev 入口。
3. **单向心智隔离与同屏零重复**：
   - **出站**（「我连接或操作这台远端设备」）与**入站**（「允许这台远端设备访问本机哪些能力」）在信息架构上严格分离，不得混排。
   - 同一权限、同一通道或同一操作绝不在同一视口重复呈现；确需从全局与单设备双入口触达时（如本机能力卡与「允许『X』访问本机」），采用一主一深入口并绑定同一事实源实时同步，不得在两处平铺同一组开关。
4. **同魂异壳：交互逻辑恒定，平台工艺彻底本地化**：
   - 跨平台的**业务语义、信息架构与交互路径保持一致**；在执行平台视觉适配或细节精修时，未经明确评审严禁擅自改动交互逻辑或改变入口归属。
   - 视觉壳层、导航骨架、控件比例与材质必须严格遵循各平台原生规范（Win11 Fluent 2 云母与左侧导航/内联检查器、macOS Sequoia 细线与 Sheet、Android M3 Expressive 2dp 分段圆角卡与底部导航/ModalBottomSheet、iOS 18 HIG），绝不照搬异平台惯例或把已本地化的平台退化回苹果/桌面壳层。
5. **文案的黄金中间带（精准人话，不啰嗦也不晦涩）**：
   - 既不允许用大片说明小字弥补混乱设计，也不允许把必要语义删成无主语黑话（禁止诸如「公共 MQTT」「官方主信令」「网内设备自动互助」「置默认中继」「公网 VPS 全能」等令人费解或归属失实的标签）。
   - 明确真实归属（如仅对上游节点标注 `iroh 官方节点`，不泛称 MioCube 官方，不给第三方服务乱加「官方」）；功能描述须覆盖完整业务范围（不窄化为「屏幕与文件」而遗漏剪贴板/开发等通道）；不堆砌配方型冗余解释。
6. **主题与对比度全覆盖**：
   - 全量消费 `UiPalette` / `ThemeConfig` 语义令牌，同步保证浅色、暗色、强调色预设与系统动态色的清晰面阶与可读不透明度（暗色弹层/对话框不得透底失读），对比度严格满足 WCAG 2.1 AA（`>= 4.5:1`）。

## 渐进披露三透镜架构

工作台通过**三透镜**隔离日常用户与专业运维能力，默认不向普通用户堆砌底层网络或开发工具：

1. **日常透镜（默认唯一开启）**：包含「我的设备」画廊与本机协作能力卡片，覆盖日常高频协作——共享键鼠（仅桌面）、远程桌面、通用剪贴板、跨设备通知与文件传输。
   - **条件优先横幅**：仅在存在待审批入网申请（展示分组完整 NodeId 与批准/拒绝）或手动暂停联网（点击恢复）时于顶部出现；入站文件待收请求统一归口至浮动 Live Pill，不抢占设备画布。
   - **本机能力卡片隐藏与找回**：桌面端呈现 5 张均质日常能力卡（Android 端自动过滤共享键鼠，呈现 4 张）。用户可按需隐藏任意日常能力卡，状态持久化至 `ui-preferences.json` 的 `hidden_daily_cards`（编码时自动过滤非日常服务），并可在首页底部或设置中一键找回。
2. **远程开发透镜（`Dev`，按需开启）**：在「设置 → 进阶能力与调试」开启 `dev_lens_enabled` 后呈现。桌面端（Win11 / macOS）严格采用五层固定工作台布局（无全局机器选中联动）：L1 纯入站 3 卡（`远程终端` / `本机开放端口` / `访客链接`）→ L2 静态设备铭牌卡（`[终端]` + 可自定义第二启动器 `dev_secondary_launcher` + `[•••]`）→ L3 独立「会话」卡（按宿主色阶区分 + 2 步确认结束）→ L4 严格左右双列（左 `端口映射`、右 `快速内网服务` 跳板 Omnibar 与 `dev_web_bookmarks` 书签，经本机临时回环代理由系统浏览器打开）→ L5 折叠离线区；详情与配置统一进入 Win11 `344px Inline SplitView` 抽屉或 Apple `Sheet`。移动端（Android / iOS）采用四层同源布局（M1 顶栏 + 按需药丸 → M2 `快速内网服务` Omnibar 与书签 → M3 独立 `开发节点` 遥测卡与只读会话 Sheet → M4 折叠离线区），绝不塞入本地端口映射表或桌面终端启动器。同时在日常设备卡片操作行按需附带 `[终端]` 快捷入口。
3. **虚拟私网透镜（`Mesh`，按需开启）**：在「设置 → 进阶能力与调试」开启 `mesh_lens_enabled` 后呈现，承载 L1 虚拟 IP 状态、L3 子网路由发布/审批/接受与站点书签（`mesh_bookmarks`）。
4. **开发者实时诊断条（按需开启）**：在「设置 → 进阶能力与调试」开启 `developer_debug` 后于壳层底部展示底层连接与串流实时诊断条。

## 主题引擎与用户偏好持久化

主题系统由 `ThemeConfig`（`theme_v4.rs`）统一驱动，**所有界面元素必须消费解析后的 `UiPalette`，严禁在视图代码中硬编码亮色或纯黑字面量绕过主题引擎**：

- **外观模式（`AppearanceMode`）**：`System`（`system` · 跟随系统，默认）、`Light`（`light` · 浅色）、`Dark`（`dark` · 暗色）。
- **六档强调色预设（`AccentPreset`）**：
  - `Blue`（`blue` · 经典蓝，默认）：按平台皮肤与明暗提供各自旗舰蓝（Win11 浅 `#0067C0` / 深 `#60CDFF`；Android M3 浅 `#0B57D0` / 深 `#A8C7FA`；Apple Desktop 浅 `#0066D6` / 深 `#5AC8FA`）；
  - `Indigo`（`indigo` · 靛紫）、`Teal`（`teal` · 青碧）、`Green`（`green` · 翠绿）、`Amber`（`amber` · 琥珀）、`Coral`（`coral` · 珊瑚）。
- **系统动态强调色（`use_dynamic_system_accent`）**：
  - **Android 12+**：默认开启（`true`），跟随 Material You 系统壁纸动态取色；当系统色不可得时平滑回退至当前 `AccentPreset`。
  - **Windows**：默认关闭（`false`），开启后按序读取注册表 `HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\Accent\AccentPalette`（取第 4 槽 `index 3` RGBX 主色）→ `HKCU\Software\Microsoft\Windows\DWM\AccentColor`（`0xAABBGGRR` 解码）→ `DWM\ColorizationColor`。
  - **动态色对比度归一化**：任意系统原始强调色均经 `normalize_dynamic_accent` 与 `ensure_ink_contrast` 迭代校正，确保全皮肤、全明暗下 **`accent` 与 `on_accent`、`accent_ink` 与 `accent_soft` 均严格满足 WCAG 2.1 AA（对比度 `>= 4.5:1`）**。
- **原生窗口外观同步**：Windows 端通过 `DwmSetWindowAttribute` 同步 `DWMWA_USE_IMMERSIVE_DARK_MODE`（兼容 Windows 10 1903–2004 自动回退至属性 ID `19`），保持标题栏与工作台明暗一致。
- **用户偏好持久化（`ui_preferences.rs`）**：
  - 独立于节点数据目录保存为 `ui-preferences.json`，采用同目录临时文件写入、`sync_all` 后原子 `rename` 替换；读取时忽略旧版或未知键，字段损坏或类型不符时按字段回退默认值。
  - 核心持久化键包括：`appearance_mode`、`accent_preset`、`use_dynamic_system_accent`、`close_to_tray`、`developer_debug`、`dev_lens_enabled`、`mesh_lens_enabled`、`preferred_terminal`、`dev_secondary_launcher`、`dev_web_bookmarks`、`hidden_daily_cards`、`dismissed_slow_peers`、`dismissed_capability_faults`、`notification_preview`、`notif_allow_dismiss`、`notif_allow_reply`、`notif_muted_until_ms`、`mesh_bookmarks`、`mesh_l1_guide_dismissed`。
  - Windows 服务模式下若 `--data-dir` 指向受保护的 `%ProgramData%\...`，用户偏好与观看偏好自动重定向至当前交互用户的 `%LOCALAPPDATA%\org.miocube.onboarding`，不向机器级服务目录写入用户态 UI 配置。

## 三套平台原生皮肤与业务等价契约

工作台提供三套平台原生视觉壳层（`PlatformSkin`），底层复用同一套 `Snapshot`、`Action`、因果体检引擎与权限模型，**业务能力与安全契约 100% 等价**（仅裁剪平台物理不支持的能力，如移动端无跨屏键鼠）：

| 皮肤枚举 | 目标平台 | 导航壳层与设置容器 | 设备详情容器 | 关键视觉与交互特征 |
| --- | --- | --- | --- | --- |
| `FluentWin11` | Windows 11 / 10 | `38px` Mica 标题栏（含 Day-0 无侧栏壳层）+ 左侧 `48px` 极简图标 `NavigationView` 导航轨；设置采用全页 `BreadcrumbBar` + 最大 `820px` `SettingsCard` 栈（6 组卡片 / 子页 + 策略脏态吸底 Sticky Commit Bar 与离开确认） | `Route::Devices` 与 `Route::Dev` 右侧固定 **`344px` `Inline SplitView`**（设备检查器三态与开发抽屉，成员离网自动静默收起） | Fluent 2 `40×20` 开关（带前置 `开`/`关` 文案）；浅色画布 `#F3F3F3`、暗色画布 `#202020` / 卡片 `#2B2B2B` / 100% 不透明弹层底色 |
| `Material3Android` | Android 16（API 36） | `TopAppBar`（`pt_safe_area()`）+ 底部 `68px` `NavigationBar`（3→4→5 动态 Tab，`64×32` `primary_container` 激活胶囊，`pb_safe_area()`）+ 边缘到边缘 Day-0 壳；设置采用全页 `TopAppBar`（`>=48×48dp` 热区）+ 2dp 间距 Expressive 分段圆角卡（外圆角 `24px` / 内圆角 `6px`，全端零 `›` 箭头） | 原生 **`ModalBottomSheet`**（顶部 `28px` 圆角 + 居中 `32×4` 拖拽条 + `pb_safe_area()`） | 移动端自动过滤仅桌面可用的 **`共享键鼠`**（本机能力 4 项手风琴）；`52×32`（`>=52×48dp` 热区）宽轨开关；暗色 5 级面阶严禁纯黑 `#000000` 并混入 4%~6% 强调色调和 |
| `AppleDesktop` | Linux 桌面 / macOS / Web | 顶栏透镜分段切换 + 独立状态胶囊与设置入口；设置以浮层 `SettingsSheet` 呈现 | 居中的毛玻璃弹层 **`DeviceSheet`**（宽 `480px`） | Sequoia 风格中性灰面阶（浅色 `#F5F5F7` / 暗色 `#1E1E1E` + `#2C2C2E` 卡片） |

## 设备卡片与设备详情红线

为保持首页画廊清晰、避免重复入口与概念混淆，所有平台皮肤严格执行以下红线：

1. **设备卡片零多余按钮红线**：
   - 具备桌面串流能力的远端设备卡片直接展示屏幕缩略图画布，**点击屏幕缩略图直接进入对应显示器的远程桌面画面**。
   - **全平台严禁在设备卡片操作行额外渲染独立的 `[看桌面]` 按钮**；卡片底部操作行严格保持 **`[↑ 发文件]`**（开启远程开发透镜且对端支持终端时按需增加 `[终端]`）与 **`[•••]`**（桌面）/ **`⋮`**（Android）打开设备详情面板。
   - 无头服务器（对端 `DesktopStream` 报告 `supported == false`）不渲染屏幕缩略图及远程桌面出站项。
2. **设备详情面板（`DeviceSheet` / Win11 `Inline SplitView` / Android `ModalBottomSheet`）三段结构**：
   - **顶部单行摘要**：严格单行不折行——在线状态点 + 设备名（超长省略）+ 路径健康胶囊（可点击直达单设备体检）+ `[↑ 发文件]`；Win11 检查器与 Android 底部弹层顶部不重复堆放看桌面按钮（`AppleDesktop` 弹层在无卡片可见时可提供直接入口）。
   - **纯出站「远程桌面」单设备上限**（按 `NodeId` 持久化至 `PeerStreamCaps`，详见 [桌面串流与窗口远控](../services/stream.md#视频码率上限自动画质预算与单设备上限peerstreamcaps)）：
     - **最高帧率**（5 档分段控件）：`默认`（`None`，遵循全局 120fps 基线）/ `144` / `160` / `165` / `240`；
     - **最高码率**（5 档分段控件）：`默认`（`None`，遵循全局 50M 基线）/ `80M` / `100M` / `150M` / `200M`；
     - 高于默认上限时，仅对观看此设备在串流悬浮球菜单中增加对应高帧率/高码率档位。
     - **显式禁止项**：此区域**严禁出现**悬浮球预览框、独立「恢复默认」按钮或 `以「仅观看」方式看桌面` 行。
   - **底部入站授权与成员治理两行**：
     - **`允许「X」访问本机`**：展示当前允许计数（如 `已允许 5/5`），点击进入二级页管理本机对该设备的入站服务规则（与首页顶部本机能力卡片及[单一 ACL](../identity/access.md) 双向实时同步），顶部提供一键 **`全部禁止`** / **`恢复全部允许`** 批量操作；开启远程开发或虚拟私网透镜后，可在该二级页下钻配置开发与私网入站规则。
     - **`高级权限与成员治理`**：进入成员角色任命/降权、设备移除与完整身份信息治理页。

## 跨端品牌图标单源规范

本节承接 [ADR 0033](../../adr/0033-application-icon-system.md) 的全部跨端图标硬契约。所有平台宿主的 `.ico`、`.png`、`.icns` 与 Android `res/` 派生资源均须从仓库顶层唯一矢量源 [`assets/icons/`](../../../assets/icons/README.md)（14 份官方 SVG + `tokens.json`）单源导出，禁止各平台手工分叉母稿。

### 视觉分层与渲染禁令

- **浅色品牌主标（F2 · 白昼原稿纸）**：暖白原稿纸底（`#fffdf8 → #f5efe3`）+ 内缩 `15.5` 淡蓝原稿虚线 + 晴蓝空框（`#539df2 → #4389e6`）+ 水彩暖木块（`#ffdca6 → #f2a058`），外沿自带透明圆角（`rx=28.5`）与低饱和暖灰细沿（`#837460`），在纯白背景与浅灰任务栏上无需假投影即可清晰辨识。
- **暗色配套（D3 · 静谧午夜蓝原稿纸）**：低饱和午夜蓝纸底（`#212d45 → #151e30`）+ 冰蓝空框（`#8ad0ff → #539df2`）+ 蜂蜜暖木（`#ffdda6 → #ec9a4e`）+ 冰蓝微沿（`#bfdbfe`），保持零阴影清透工艺。
- **单色母稿（M2）**：`24×24` 骨架（左下实心木块 + 右上 `2.2px` 空心框），统一用于系统托盘、Android 通知小图、Android `<monochrome>`、Linux `symbolic` 及未来 macOS 菜单栏 Template 图标。
- **严禁 SVG `<filter>`**：所有正式母稿禁止使用 `<feDropShadow>` 等 SVG 滤镜，规避 `librsvg 2.54.7` 栅格化丢双块主体的渲染缺陷。

### 分级母稿与多平台落位

按显示尺寸使用同源分级母稿，不得将一张大图硬缩至 16px：

- **`48px+`（`master.svg`）**：保留内缩 `15.5` 原稿虚线与双层细节。
- **`24px / 32px`（`24.svg`）**：移除原稿虚线，F2 暖灰沿增强至 `0.26`；**`32px` 必须从 `24.svg` 独立矢量栅格化，禁止放大 `24px` 位图**。
- **`16px`（`16.svg`）**：移除虚线与木块内白线，双块精确对齐 `[2, 14]` 整像素网格（蓝框外沿 `x=6..14, y=2..10, stroke-width=1.5`，木块 `x=2..10, y=6..14`），D3 冰蓝沿增强至 `0.22`。
- **满铺与自适应层**：`fullbleed.svg`（无外圆角满铺纸底，前景严格落入 40% 半径安全圆）同时服务 PWA `maskable`、`apple-touch-icon` 与未来 iOS 1024px；Android Adaptive Icon 拆分为 `108×108` 满铺背景、原坐标透明前景（66dp 安全圆内最远 `30.01dp`）与 `mono/android-monochrome.svg`（`scale 2.6`，最远点 `31.30dp < 33dp`）。
- **各宿主默认落位**：
  - **Windows**：静态 `.exe` `.ico` 默认嵌入 F2（`16/24/32/48/256px` 透明帧），D3 仅用于支持主题切换的宿主路径；托盘 16px 使用 M2 单色，状态点外径严格限制在 `5×5px`（含 `1px` 分隔环）并锚定 `right=0 / bottom=0` 零溢出。
  - **Browser / PWA**：Favicon 以 F2（`light/16.svg`）为默认回退、D3（`dark/16.svg`）为 `prefers-color-scheme: dark` 候选；PWA `manifest.webmanifest` 默认导出 F2 的 `192/512px` `any` 与 `maskable`，不承诺已安装图标随系统自动换主题。
  - **Android / Linux**：Android 使用三层 Adaptive 资源与无纸底纯单色通知小图；Linux 映射至 Freedesktop `hicolor`（`light/{16,24,master}.svg`）与 `symbolic`（`mono/mark-24.svg`）。
  - **未来 macOS / iOS**：F2 / D3 / M2 直接对应 Apple Light / Dark / Tinted 三外观——iOS 从 `fullbleed.svg` 导出不透明 `1024×1024`（不预裁圆角）；macOS Dock 在 `1024×1024` 画布内将 `master.svg` 居中置于 `824×824` 安全区（四周 `100px` 边距）生成 `.icns`，菜单栏复用 `mono/mark-24.svg` 导出 `18pt` Template 图。
