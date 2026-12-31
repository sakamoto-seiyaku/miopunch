---
name: miocube-ui-design
description: >-
  Product UI design ironclad laws, HTML-first prototyping workflow, cross-platform
  native craft guide (Win11 Fluent 2, macOS Sequoia, Android M3 Expressive, iOS 18),
  and copywriting calibration for MioCube UI v4. Activate whenever designing,
  prototyping, critiquing, localizing, or modifying MioCube UI views, settings,
  onboarding, or HTML prototypes across Daily, Dev, and Mesh lenses.
---

# MioCube UI v4 设计、原型与跨平台本地化工作流

在起草任何 MioCube UI 方案、HTML 原型或 `platform/nsh-onboarding/src/*_v4.rs` 视图改动前，必须先遵循 [CODING_STANDARDS.md §4](../../../CODING_STANDARDS.md)、[ADR-0022](../../../docs/adr/0022-native-shell-ux.md) 及本技能内聚的 UI v4 契约执行。

## 1. HTML 先行与安全迭代纪律

1. **先对齐当前真实运行界面**：动笔前先核对现有 `platform/nsh-onboarding/src/*_v4.rs` 及已确认基线原型的结构、状态模型与真实后端边界（不可虚构后端不支持的权限或交互）。
2. **高风险改版必先复制基线**：修改已有用户认可的 HTML 基线前，先复制一份新 HTML 文件做实验；确认获批后再合并回主基线，禁止直接覆盖母版导致无法回退。
3. **HTML 全平台过审再同步 Rust**：新视图、交互改造或平台本地化精修一律先在 HTML 原型打磨并获用户认可，再移植到 `platform/nsh-onboarding/src/*_v4.rs`。
4. **交付前必须实拍截图自检**：任何 HTML 原型改动交付用户前，必须用 Playwright / 无头浏览器渲染关键平台与浅/暗主题截图并逐张视觉核查（严禁凭源码臆测布局正常）。

## 2. 不可违背的六条结构自检红线（交付前逐项核对）

交付原型或代码前，只要命中以下任意一条即**打回重写，不得呈现给用户**：

- [ ] **文字墙 / CRUD 后台感**：首屏出现大片说明小字、多行状态解释、3 排以上微型标签/徽章，或把低频明细表整张摊在主画布上。
- [ ] **卡片过载**：主体卡片超出「清晰视觉主体 + 1 个主名 + 至多 1 行极短副标 + 1 个高频动作 + 1 个次级入口（`•••`/`⋮`）」，或在卡片上贴小盾牌、拆出两个 `•••`、增加多余按钮（如独立 `[看桌面]`、2 项设置旁加「恢复默认」、假预览框）。
- [ ] **噪音常驻**：健康正常态下常驻 CPU/内存/RTT/协议参数等监控字块，或未把故障直接锚定在出错对象上。
- [ ] **出站/入站混排或同屏重复**：把「我连远端」与「远端访本机」混在同级平铺，或在同一屏幕两处重复展示相同开关/通道。
- [ ] **越界塞功能**：违背三透镜与平台定位（例如在移动端塞入内置终端、在 Dev 混入 TUN/VIP、在 Mesh 重复 Dev 入口、对无头设备渲染屏幕预览/串流上限）。
- [ ] **视觉溢出或暗色失读**：按钮/文案折行错位、暗色弹窗透明度过低透底、文字与强调色对比度不足 `4.5:1`、Android 触控目标 `< 48dp`。

## 3. 多平台本地化工艺与「同魂异壳」分工

多平台打磨或启用多代理评审时，**必须把「交互逻辑守门」与「各平台视觉精修」显式拆开**：

- **逻辑守门者（唯一跨平台约束）**：锁定信息架构、入口归属、能力清单与真实后端边界——**各平台视觉精修只允许改容器形态、材质、间距、圆角、控件原生样式，严禁增删能力或偷改交互逻辑**。
- **平台原生工艺基线**：
  - **Windows 11（Fluent 2）**：Mica 云母背景 + 左侧可折叠 `NavigationView`（宽态展开 / 窄态图标）+ 设备页右侧固定 `344px` `Inline SplitView` 检查器 + 全页 `BreadcrumbBar` & `SettingsCard` 栈 + `40×20` 带前置 `开`/`关` 开关；克制低调、避免生硬纯色方块；严禁退化为居中弹窗设置或 Apple Sheet。
  - **macOS（Sequoia）**：中性灰细发丝边框 + 顶栏分段切换 + 居中毛玻璃 `Sheet` + 充足留白；不做 Windows 侧边栏风格堆叠。
  - **Android（M3 Expressive）**：`TopAppBar` + 底部 `68px` `NavigationBar` + Extended FAB + 原生 `ModalBottomSheet`（顶部 `28px` 圆角 + 拖拽条）+ `2dp` 间距 Expressive 分段圆角卡（外 `24px`/内 `6px`，**零 `›` 箭头**）+ `52×32` 带 `✓` 开关 + Monet 动态色 + 暗色 5 级面阶（**严禁纯黑 `#000000`**）+ 全触控区 `>= 48dp` + 自动过滤移动端不支持项。
  - **iOS 18（HIG，原型）**：遵循原生导航栏、分组列表与底部 Sheet/Tab 惯例，不照搬 Android 或桌面控件。

## 4. 文案校准标准（来自 MioCube 真实评审）

文案必须落入**「克制且一眼就懂」**的中间带：既不靠冗长副标题解释，也不留无主语黑话。

| 反例（曾被明确否决） | 问题根因 | 正确方向 |
| --- | --- | --- |
| 整段小字说明每个设置项的工作原理 | 文字墙令人眼花，抓不到重点 | 信息分层清晰，仅在必要处保留 1 句极短精准提示 |
| `公共 MQTT` / `官方主信令` / `官方公共中继` | 主语缺失或归属失实（MioCube 不自建官方中继；具体域名并非抽象「公共」） | 明确真实实体与归属，如 `relay.n0.iroh.link · iroh 官方节点`；第三方服务不滥加「官方」 |
| `网内设备自动互助` / `置默认中继` / `公网 VPS 全能` | 生造词或极客黑话，用户一眼看不懂 | 用自然产品人话，如「由网内其他在线设备中转」、具体能力名而非「全能」 |
| `按顺序加密中继屏幕与文件` | 范围写窄，遗漏剪贴板与未来开发通道 | 覆盖完整协作数据（如「加密转发跨设备协作数据」） |
| `STUN（兼容网页等）` / `IRC 适用于受限网络` | 多余的配方/臆测高低之分 | 客观简洁（如 `STUN 标准探测`，不强加无依据优劣评判） |
| `密钥错误` 等无必要独立提示项 / 冗余「恢复默认」按钮 | 增加无效认知噪音 | 仅保留用户真能理解且有行动价值的反馈与控件 |

## 5. 多代理 UI 评审推荐编排

当任务涉及跨透镜新页面或四端视觉精修且已获用户授权启用多代理时：
1. **先锁定后端真实能力与交互骨架**（1 位逻辑/工程守门者给出不可越界清单与极简信息架构），**未定骨架前不堆视觉细节**。
2. **主画布过「少到不能再少」审校**：由极简产品视角删减一切非首屏必需的文字、按钮、徽章与表头。
3. **分平台并行本地化精修**：Win11 / macOS / Android / iOS 各设独立评审者，**输入明确约束「不得修改交互逻辑」**；统一回填并做 Playwright 多端浅/暗截图验收后再交付。

## 6. 主题令牌、偏好持久化与单设备串流上限不变量

- **主题与色彩系统（`theme_v4.rs`）**：`AppearanceMode::{System, Light, Dark}` + 6 种 `AccentPreset`（`Cobalt` 默认 `#2563EB`、`Indigo`、`Teal`、`Emerald`、`Amber`、`Slate`）+ `PlatformSkin::{FluentWin11, Material3Android, AppleDesktop}`。业务视图必须消费语义 `UiPalette` 令牌，禁止写死亮色十六进制色值；主按钮与文本在浅色/暗色下均须满足 WCAG 2.1 AA（正文对比度 `>= 4.5:1`）。
- **界面偏好原子持久化（`ui-preferences.json`）**：保存主题、透镜选择、按 `slot_key:cause_code` 抑制的体检提示与按对端 `NodeId` 绑定的 `PeerStreamCaps`（`max_fps`: 不限/120/60/30/15；`max_bitrate_kbps`: 自动/50M/20M/10M/5M，新建串流时在前端拦截收敛请求上限）。写盘采用同目录临时文件原子替换；Windows 服务伴随模式重定向至 `%LOCALAPPDATA%\MioCube\ui-preferences.json`，严禁触碰 `C:\ProgramData\MioCube` 机器级目录。
