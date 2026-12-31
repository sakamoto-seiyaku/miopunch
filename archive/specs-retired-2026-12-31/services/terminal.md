# 远程终端与保留的工作区

终端工作区、用户打开的标签和网络承载各有自己的寿命。用户可并发打开多个会话。配置提供端为显式本地操作，绝不自动安装 WSL、`tmux` 或 shell，也不因探测到环境就自动开启服务。宿主或 `tmux` 已终止时不承诺恢复消失的进程。

## 提供端运行模式与跨平台适配

- **生产默认模式（`TerminalProvider::directory == ""`）**：
  - **Linux**：直接调用用户默认 `tmux`（保留当前用户 `HOME`/`USER`/`PATH`/`LANG`/`SHELL`/`TMUX_TMPDIR`，仅移除嵌套冲突的 `TMUX` 并在缺失 `TERM` 时补 `xterm-256color`），**不传 `-S` 和 `-f`**，不强行覆盖 `/bin/bash --noprofile --norc`，直接复用用户日常 `tmux` 会话、配置与环境。`configure()` 仅校验 `tmux -V`，不创建私有目录或覆盖用户配置。
  - **Windows（WSL 全形态）**：通过用户态 `wsl.exe --distribution <distro> -- tmux ...` 或 Session-0 `LocalSystem` 服务令牌适配器执行（自动检测 `ProcessIdToSessionId == 0`，经 `WTSGetActiveConsoleSessionId` / `WTSEnumerateSessionsW(WTSActive)` + `WTSQueryUserToken` + `DuplicateTokenEx(TokenPrimary)` + `CreateEnvironmentBlock` + `CreateProcessAsUserW(..., CREATE_NO_WINDOW)` 在活跃已登录 Windows 用户会话上下文启动 `wsl.exe`，不清除用户环境）。若当前无活跃已登录 Windows 用户会话，诊断返回明确双语错误并在 `TerminalEnvironmentsDto` 中上报 `active_user_session = false`。
  - **热切换**：无活跃提供端附着时，允许通过 `configure_terminal_provider` / `enable_terminal` 热切换 WSL 发行版或配置；存在活跃附着时拒绝重配以防破坏正在运行的控制客户端。
  - 浏览器和 Android 仅作消费端。
- **测试隔离模式（`TerminalProvider::directory` 为非空绝对路径）**：保留私有目录 `-S <dir>/server.sock -f <dir>/tmux.conf`、`owner` 标记与 `/bin/bash --noprofile --norc` 沙箱语义，避免自动化测试污染开发者本机 `tmux`。

## 会话生命周期、命名契约、控制模式与退出码传播

- **工作区命名与 `list` 语义**：`validate_workspace` 接受 `1..=64` 字节、ASCII 字母或数字开头且仅含 `[a-zA-Z0-9_-]` 的名称（兼容 tmux 原生数字名 `0`/`1`、自定义语义名 `main`/`api-prod` 及历史 `mio-<32hex>`，拒绝 `.`、`:`、空白或 `-` 开头）。
  - `TerminalRequest::Create { workspace: Some(name) }` 校验合法性及容量（`provisional ∪ list()` 无重名且未达 `MAX_WORKSPACES`）后在生产态执行 `tmux new-session -d -s <name>`；
  - `TerminalRequest::Create { workspace: None }` 在生产态检查容量后执行 `tmux new-session -d -P -F "#{session_name}"` 采用 tmux 原生命名，测试隔离态保留确定性 `mio-<32hex>` 槽位保护；
  - `list()` 解析 `tmux list-sessions -F "#{session_name}"`，跳过不满足 `validate_workspace` 的异常外部会话名并截断至 `MAX_WORKSPACES`（16），支持用户在 `tmux` 内 `rename-session` 后实时反映新名。
- **精确目标加固**：控制模式所有目标均使用 `=` 精确匹配且不硬编码 `:0` / `:0.0`：
  - 输入：`send-keys -t ={workspace} -H ...`
  - 尺寸同步：`resize-window -t ={workspace} -x {columns} -y {rows}`
  - 附着／结束：`attach-session -t ={workspace}`、`kill-session -t ={workspace}`（Windows 用户默认模式以 `exec tmux -N -C attach-session -t "=$workspace"` 附着并保留 `mio-tmux-client` 身份上报与安全退出清理）
  以此同时兼容用户 `base-index 1` / 多窗口，并防止短名（如 `api`）前缀匹配串台到长名（如 `api-prod`）。
- **工作区与附着分离**：关闭标签、断连、停用服务或失权只关闭活跃附着并保留工作区；只有显式结束操作才终止选定的远端会话。工作区名称不授予权限，终端沿用提供端宿主账户的实际文件系统权限，不承诺文件系统沙盒或凭据隔离，亦不额外授予网络管理或凭据 API 权限。
- **通道恢复与尺寸／退出码同步**：成员终端附着在[共享成员会话、待命与按流分路](../network/session.md)上开流，承载故障按[可靠业务通道：配对、背压与接回](../network/channel.md)尝试接回原 shell，不重复执行已送达的输入。`miocube ssh <PEER> [--workspace <WORKSPACE>] [-- <CMD>...]` 使用 MioCube 终端服务与[LocalAPI](../client/local-api-and-cli.md)双向流，不依赖远端 SSH 服务：未给命令时附着交互工作区并随附着实时同步终端窗口尺寸（PTY resize）；给定命令时执行单次命令并将远端实际退出码完整传播至调用方。
- **持续核权与有界背压**：每次新操作及持续的输入／输出均复核当前[服务访问 ACL](../identity/access.md)与来宾原始截止时间；撤权、服务关闭或来宾到期立即切断活跃 PTY 附着，工作区保留不可作为绕过授权的入口。单节点有界配额：原生至多 **16 个**并发附着、浏览器至多 **8 个**并发附着、至多 **16 个**工作区；单次输入上限 `16 KiB`，未读输出缓冲上限 `16 MiB`（不把无界终端历史放入节点状态）。发送准备串行化并与取消信号竞争，保证队列饱和或高频输入突发时仍能即时响应分离与取消（浏览器端按记录让出事件循环避免卡死计时器）。

## 验收口径

验收必须严格区分三件独立事实：**远端实际执行效果**（独立观测目标文件或进程副作用）、**消费端收到回显**以及**承载连接仍然存活**；超时错误不代表正常分离、已排队输入全部送达或远端工作区已终止。须实测多工作区并发、tmux 原生命名与自定义命名、同名冲突拒绝、前缀相似名（`api` vs `api-prod`）并发隔离、`base-index 1` 兼容、`tmux rename-session` 实时反映、分离后后台任务续跑与重新附着、窗口尺寸同步、单次命令退出码传播、慢读背压隔离、撤权即时断流及无活跃附着热切换配置。
