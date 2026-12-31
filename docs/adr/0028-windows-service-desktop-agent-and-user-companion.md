# ADR-0028：Windows 宿主采用后台服务、高权限桌面代理与用户伴随进程分离

Status: accepted
Date: 2026-12-31

## 背景与问题（Context）

Windows 单进程用户态宿主同时受制于三项操作系统级硬约束：未登录或锁屏时普通用户进程无法开机保活；Medium IL 权限无法在 Winlogon 锁屏／UAC 安全桌面执行 DXGI 采集、向管理员窗口注入键鼠（UIPI 拦截）或发送 `Ctrl+Alt+Del`（`SendSAS`）；反之若把全部能力塞入 Session 0 或 `SYSTEM` 进程，又会破坏 Explorer 剪贴板 OLE 延迟渲染、跨屏文件拖放、用户通知采集与映射网盘访问，并引入高权限跨会话写盘风险。

## 决策（Decision）

1. **Windows 三进程特权分离（单二进制多角色）+ `--standalone` 调试回退**：
   - **Session 0 `LocalSystem` 后台节点服务**：独占本机节点身份、QUIC 联网、机器级状态目录与会话生命周期监听，负责授权后的 `SendSAS` 并在活动控制台会话拉起与监管 `DesktopAgent`；
   - **Session N `SYSTEM` 桌面代理（`DesktopAgent`）**：经仅限 `SYSTEM` 的命名管道受控于后台服务，专责跨 `Default / Winlogon / UAC` 桌面的 DXGI 采集、穿透 UIPI 的键鼠注入、显示模式切换／还原、息屏唤醒与系统音频回环；
   - **Session N 普通用户伴随进程（`UserCompanion`，Medium IL）**：随交互用户登录静默驻留托盘，经按角色与活动控制台会话严格隔离的命名管道接入后台服务（绝不另起第二个 QUIC 节点），承载 NSH 工作台（未打开主窗口时零后台重绘空转）、串流观看窗口，以及全部依赖交互用户安全上下文的剪贴板、跨屏拖放、用户通知桥接与文件落盘 I/O。
2. **明确排除 `<msix>` 外部位置清单声明**：Windows 11 AppModel 会拒绝带 `<msix>` 标识的可执行文件以 `LocalSystem` SCM 服务启动；右键菜单与系统外壳集成通过独立包配置与 COM 壳扩展交付。
3. **双作用域可补偿安装与升级代次收敛**：Machine 服务安装与 User Shell 注册分作用域执行、失败可逆回滚；服务升级或重启时必须同步收敛旧版 `DesktopAgent` 与活动会话的 `UserCompanion` 进程，杜绝旧二进制残留；在无交互用户登录／无 `UserCompanion` 连接的无头会话下，依赖用户上下文的能力（剪贴板、拖放、用户通知、直接写用户目录）显式报告不可用并拒绝，绝不静默假成功或由 `SYSTEM` 越权代写。
4. **托盘显式退出仅挂起桌面宿主能力**：用户显式退出托盘时挂起服务内存中的桌面采集／输入／用户桥接并还原显示与静音，但不篡改持久化服务开关与网络签名 ACL，底层节点联网继续保持在线。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：兼顾开机登录前无人值守在线、锁屏／UAC 安全桌面远控以及零提权越界的用户态剪贴板／拖放／通知／文件安全，彻底规避 `ImpersonateLoggedOnUser` 路径攻击面。
- **代价**：需维护三进程命名管道鉴权、升级时的跨会话进程代次握手以及无交互会话下的显式能力边界提示。
- **调研依据**：[Windows 后台服务、桌面代理与用户伴随进程调研](../research/2026-12-08-windows-service-architecture-research.md)。
