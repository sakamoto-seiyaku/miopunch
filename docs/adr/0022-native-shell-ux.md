# 采用 NSH 作为产品界面框架

2026-11-24。选择 NSH，在已安装平台复用 Rust 界面和操作流程，同时用原生后端对接系统。独立浏览器节点使用 Web 后端，不把原生节点放进 WebView。

现行规范：[NSH 客户端与平台宿主](../specs/client/hosts.md) · [应用内访问内网 Web](../specs/services/web.md)。

决策与实测来源：[MIOPUNCH-107](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/6159ec62-a03e-4eb7-9b95-4ddc19ce7a02) · [MIOPUNCH-207](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/0136a473-c06d-46ac-b4a3-415a66c76197) · [NSH 宿主实测](../evidence/mio207-nsh-host-ownership-2026-11-29/README.md) · [Windows 协作实测](../evidence/mio207-windows-status-2026-11-30.md)。
