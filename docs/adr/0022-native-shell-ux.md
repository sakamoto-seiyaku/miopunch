# ADR-0022：采用原生 NSH UI v4（多平台皮肤、三透镜与因果体检）

Status: accepted
Date: 2026-12-25
Supersedes: ADR-0018

## 背景与问题（Context）

WebView／Tauri 混合架构会引入系统 WebView 版本漂移、多进程 IPC 开销以及与原生硬件视频解码、系统托盘、OLE 剪贴板和跨屏拖放的割裂；同时，把日常协作、开发者隧道与虚拟组网平铺在同一界面的工作台既难以适配桌面与移动端的差异化交互，也容易因外部公网探针超时而在健康的纯内网环境下误报“断网”。

## 决策（Decision）

1. **锁定纯 Rust + Longbridge NSH 原生宿主**：已安装平台（Windows、Android、Linux 及后续 Apple Desktop）复用核心状态与交互逻辑并直连平台原生能力；独立浏览器节点采用 WASM Web 后端（管理角色平等，见 [ADR-0038](0038-scoped-invitations-guests-and-subtractive-service-acl.md)），不把原生节点包进 WebView。
2. **确立“同魂异壳”平台原生皮肤与渐进披露三透镜架构**：
   - **平台原生皮肤**：`FluentWin11`（左侧 `NavigationView` + Mica 标题栏 + 右侧内联检查器）、`Material3Android`（M3 Expressive 动态底栏 + `ModalBottomSheet`，自动过滤移动端不适用的宿主机能力）与 `AppleDesktop` 严格本地化各自平台视觉工艺，由统一 `ThemeConfig` 驱动深浅外观与强调色；
   - **三透镜解耦**：将日常协作（`Daily`）、开发运维（`Dev`）与虚拟组网（`Mesh`）按用户心智分离，严守出站／入站分区、零重复开关与健康态静默（如点击屏幕缩略图直入观看，不设冗余按钮）。
3. **以因果连接体检 DAG 取代平铺探针告警**：按 `N0 本机服务 → N1 物理局域网 → N2 外网／中转 → N3 对端路径`（辅以正交 `N4 本机能力`）归因，坚持“事实优先于探针（Fact-over-Probe）”，已有健康直连会话时绝不因外部探针失败误亮红灯。
4. **单套界面贯穿托管形态**：Windows 后台服务伴随模式（见 [ADR-0028](0028-windows-service-desktop-agent-and-user-companion.md)）与 `--standalone` 单进程模式共用同一 `HostControl` 契约。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：启动与常驻开销远低于 WebView 壳层；可无损衔接 D3D11／MediaCodec 零拷贝渲染、延迟剪贴板与原生系统外观；三透镜与因果体检显著降低日常使用认知负担。
- **代价**：需在仓库内自行维护跨平台原生皮肤组件及免协议栈的纯 UI 快照测试能力（`--no-default-features`），不能直接复用现成 Web 组件库。
- **历史与实测依据**：接替归档 [ADR-0018](../../archive/adr-superseded/0018-shared-vue-ui-with-tauri-shells.md) · [NSH 宿主所有权实测](../evidence/mio207-nsh-host-ownership-2026-11-29/README.md) · [Windows 协作状态实测](../evidence/mio207-windows-status-2026-11-30.md)。
