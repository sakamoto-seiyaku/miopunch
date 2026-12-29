# ADR-0022：采用原生 NSH UI v4（多平台皮肤、三透镜与因果体检）

Status: accepted
Date: 2026-11-24（2026-12-11、2026-12-25 升级至 UI v4）
Supersedes: ADR-0018

## 背景与问题（Context）

早期 [ADR-0018](../../archive/adr-superseded/0018-shared-vue-ui-with-tauri-shells.md) 采用的 Vue + Tauri 路线引入了系统 WebView 兼容性、多进程 IPC 膨胀以及与原生硬件解码／托盘／剪贴板／拖放割裂等问题；随后过渡期的单一固定桌面布局（旧 UI v3）又难以同时兼顾 Windows 11 桌面工作台、Android 移动端手势与开发／组网高级能力的渐进披露，且传统平铺式网络诊断经常在纯局域网场景误报“断网”。

## 决策（Decision）

1. **锁定纯 Rust + Longbridge NSH 原生宿主，彻底弃用 WebView／Electron／Tauri**：已安装平台（Windows、Android、Linux 及后续 Apple Desktop）复用核心状态与界面逻辑并直连平台原生能力；独立浏览器节点走 WASM Web 后端（且保持管理角色平等，见 [ADR-0038](0038-scoped-invitations-guests-and-subtractive-service-acl.md)），不把原生节点塞进 WebView。
2. **NSH UI v4 确立“三平台原生皮肤 + 渐进披露三透镜”信息架构**：
   - **平台原生皮肤**：`FluentWin11`（左侧 `NavigationView` + Mica 标题栏 + 右侧内联检查器）、`Material3Android`（M3 Expressive 动态底栏 + `ModalBottomSheet`，本机服务去除不适用的 KVM）与 `AppleDesktop` 各自遵循所在平台人机规范，由统一 `ThemeConfig` 驱动深浅色与强调色；
   - **三透镜隔离**：将日常协作（`Daily`）、开发运维（`Dev`）与虚拟组网（`Mesh`）按心智解耦，首页遵循渐进披露与“零多余按钮”原则（如点击屏幕缩略图直入观看）。
3. **以因果连接体检 DAG 取代平铺探测告警**：按 `N0 本机服务 → N1 物理局域网 → N2 外网／中转 → N3 对端路径`（辅以正交 `N4 本机能力`）归因，坚持“事实优先于探针（Fact-over-Probe）”，避免纯内网健康直连时因公网探针不可达而误亮红灯。
4. **单套界面贯穿托管形态**：Windows 后台服务伴随进程（见 [ADR-0028](0028-windows-service-desktop-agent-and-user-companion.md)）与 `--standalone` 调试模式共享同一 `HostControl` 契约，不维护两套分叉界面。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：内存与启动开销远低于 WebView 壳层；能无损集成 D3D11／MediaCodec 零拷贝视频窗口、OLE 延迟剪贴板与原生系统外观；三透镜与因果体检大幅降低日常用户认知负荷。
- **代价**：需在仓库内自行维护跨平台原生皮肤组件与纯快照测试能力（`--no-default-features`），无法直接照搬现成 Web 前端生态组件库。
- **历史与实测依据**：取代归档 [ADR-0018](../../archive/adr-superseded/0018-shared-vue-ui-with-tauri-shells.md) · [NSH 宿主所有权实测](../evidence/mio207-nsh-host-ownership-2026-11-29/README.md) · [Windows 协作状态实测](../evidence/mio207-windows-status-2026-11-30.md)。

## 现行规范（Owning Specs）

- [UI v4 多平台工作台与皮肤契约](../specs/client/ui-v4.md)
- [NSH 客户端与平台宿主](../specs/client/hosts.md)
- [链路信息、因果体检与日志](../specs/client/diagnostics.md)
- [经节点代理访问内网 Web](../specs/services/web.md)
