# 采用 NSH 作为产品界面框架

2026-11-24；2026-12-11 修订。选择 NSH，在已安装平台复用 Rust 界面和操作流程，同时用原生后端对接系统。独立浏览器节点使用 Web 后端，不把原生节点放进 WebView。

2026-12-10 锁定 Longbridge NSH，不引入 WebView、Electron 或 Tauri。UI v3 对齐[定稿工作台原型](../prototypes/ui-bench/scheme-2-v3.html)的布局、信息层级和操作路径；Windows 服务模式与 `--standalone` 共享 `HostControl` 客户端契约，不维护两套界面。跨平台本地运维入口另见 [ADR 0031](0031-unified-local-api-and-cross-platform-cli.md)。

MIOPUNCH-273 退役 Legacy Android 宿主和旧 `headless_host` 验证壳。F58 让独立浏览器 WASM 节点与原生端对齐成员协议、按用途授予资源许可、可靠业务通道配置和主动待命；不借浏览器宿主差异增设角色或审批（[ADR 0014](0014-browser-role-parity-with-contextual-reminders.md)）。

现行规范：[NSH 客户端与平台宿主](../specs/client/hosts.md) · [应用内访问内网 Web](../specs/services/web.md)。

决策与实测来源：[MIOPUNCH-107](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/6159ec62-a03e-4eb7-9b95-4ddc19ce7a02) · [MIOPUNCH-207](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/0136a473-c06d-46ac-b4a3-415a66c76197) · [NSH 宿主实测](../evidence/mio207-nsh-host-ownership-2026-11-29/README.md) · [Windows 协作实测](../evidence/mio207-windows-status-2026-11-30.md)。
