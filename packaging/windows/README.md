# MioCube Windows x64 安装器

在 Linux 仓库根目录执行。先用现有 NSH 构建入口得到一份完整的 Windows 包，取其 JSON 回执的 `bundle` 路径。日常双机回归用 `--debug`，终验时改为 `--release`。

```sh
rtk proxy python3 scripts/build_nsh_windows.py --debug
rtk proxy python3 scripts/build_windows_installer.py --bundle <bundle目录> --version 1.2.3
```

版本采用三个十进制整数（各 0–65535，不加前导零）。安装器使用这个版本作升级比较和系统登记；打包时应选取同版构建。输入包括 `MioCube-Onboarding.exe`、`miocube.exe`、`wintun.dll`、`WINTUN-LICENSE.txt` 和整个 `media-runtime/`，其中必须有桥接 DLL 和四个 FFmpeg DLL。打包器拒绝链接、Windows 重名和不安全的路径。机器安装不包含外部分享身份包、MSIX 或分享 Shell DLL，不启用开发者模式。

`/usr/bin/makensis` 生成 `.artifacts/runs/win-installer-*/MioCube-Setup-1.2.3-x64.exe`。同目录的 `manifest.json` 记录载荷相对路径、字节数和 SHA-256，`build.json` 与标准输出记录编译器版本、产物路径、大小、SHA-256 和文件表。沿用仓库产物缓存和最近 3 份运行目录的轮转规则。清单校验文件完整性，不提供发布者认证；当前阶段只分发可信构建机交付的测试件。

## 安装、修复和卸载

在 Windows 11 x64 上运行安装器并接受 UAC。默认目录为 `%ProgramFiles%\MioCube`。再次运行同版包可修复；较新版执行就地升级，较旧版默认拒绝。已有安装请沿用原目录。静默示例（cmd）：

```bat
MioCube-Setup-1.2.3-x64.exe /S
MioCube-Setup-1.2.3-x64.exe /S /D=C:\Program Files\MioCube-Lab
"%ProgramFiles%\MioCube\Uninstall.exe" /S
```

第二行是另选目录的示例，不能与第一行并装。`/D=` 放在最后，完整路径不加引号。只接受 64 位 Program Files 下的直接子目录 `MioCube` 或 `MioCube-*`。现有服务必须以 LocalSystem 运行，服务命令行、宿主和数据目录必须匹配。

首次从脚本部署升级时，只有未登记 NSIS 卸载项、已核实上述服务且缺少 `manifest.json` 的安装才可接管。目录必须包含非空的宿主、CLI 和 `wintun.dll`；此外只接受 `WINTUN-LICENSE.txt`、`.wintun-owner.json` 和 `media-runtime/` 中已知的媒体 DLL、许可证和回执。助手在停服前后核对文件，失败回滚时还原原目录，不给旧版补造清单。已有清单但内容损坏、存在重解析点或陌生文件时拒绝操作。请先由原部署流程处理冲突，不要直接删除机器数据。

服务将 Wintun 独占记录 `miocube-wintun.owner` 保存在受保护的服务数据目录中，默认是 `%ProgramData%\MioCube`。程序目录中只应有发布文件、清单和卸载器。

升级会短暂停机。请先结束传输和串流；若其他登录会话的伴随进程未退出，请从对应托盘退出再试。安装完成页可选择以交互用户启动，找不到非提升的 Shell 令牌时请自行从开始菜单打开。新终端用 `where miocube` 检查 PATH。

卸载默认保留 `%ProgramData%\MioCube` 的受保护机器身份。**仅在明确要丢弃身份时**勾选「同时删除本机身份和配置」，或执行：

```bat
"%ProgramFiles%\MioCube\Uninstall.exe" /S /PURGE_IDENTITY
```

清除只在卸载提交且确认服务已移除后执行。助手在停服时记录节点目录，清除该目录中已识别的身份、轮换材料和全部换机标记，重试时沿用同一目录。普通换机退役则保留来源暂停标记和退役凭据以便重试。已收文件、未知文件和非空的无关目录保留。清除本机身份不会替你在网络上撤销该节点。

## 中断恢复与返回码

NSIS 负责提升、向导、解包和生成卸载器。临时 `miocube.exe internal-installer apply` 从 `--payload-dir` 读取清单，并从它的同级读取 NSIS 生成的 `Uninstall.exe`。`apply` 和 `uninstall` 都要求 `--install-dir` 及 `--data-dir`。机器操作使用系统自带的 64 位 Windows PowerShell、CIM、任务计划和 SCM；服务登记、修复、注销由正式路径的宿主执行。助手管理开始菜单快捷方式、Toast 属性和 COM 登记，NSIS 只在助手返回 0 或 3010 后通知 Shell 刷新。

安装事务的命令期限和恢复由助手管理，NSIS 不设 `nsExec /TIMEOUT`。助手没能启动时返回 2；若执行层报告超时，事务结果未知，按 4 处理。此时先保留事务目录并检查日志，不要按已回滚重试。

失败时，交互界面会显示助手步骤和返回码；静默和交互模式都会在提升进程的 `%TEMP%` 写入 `*.MioCube-apply.log` 或 `*.MioCube-uninstall.log`（UTF-16LE）。按修改时间找到本次日志，查看命令、退出码及助手输出的首个错误。若同时报告回滚错误，请先保留事务目录。

助手在机器锁内先将日志写入受保护的 `%ProgramFiles%\MioCube.install.new`，刷盘后将整个目录发布为 `MioCube.install`。恢复程序、暂存和备份在独立的 `MioCube.install-<id>` 下。每次事务使用新 ID，延迟删除只针对该次事务的目录。SYSTEM 启动任务 `MioCube Installer Recovery` 在异常重启后执行恢复。

- 首次发布前中断或清理收尾中断，可重跑安装包。只有可识别的准备或清理残留才会自动移除。正式日志缺失、损坏或目录内有未知项时，保留现场并返回 4。
- `Staging` 丢弃暂存；`Applying`、`Rollback` 或 `RecoveryNeeded` 恢复旧目录与服务；`Verified` 完成提交；`Committed` 完成已授权的清除。进入 `Cleaning` 后只解除任务和清理事务文件，最后连同日志一起移走正式目录名。
- 如需手动恢复，在提升的 PowerShell 中按正式日志的 ID 选择恢复程序，不要运行其他事务留下的副本。若日志或程序缺失，请保留现场，不要手动清空目录。

```powershell
$j = Get-Content -Raw -Encoding UTF8 "$env:ProgramFiles\MioCube.install\transaction.json" | ConvertFrom-Json
if ($j.id -cnotmatch '^[0-9a-f]{32}$') { throw '无效的事务 ID' }
& "$env:ProgramFiles\MioCube.install-$($j.id)\recover.exe" internal-installer recover
```

| 退出码 | 操作 |
| --- | --- |
| 0 | 已完成 |
| 3010 | 已提交，有延迟清理；重启后再操作 |
| 1 | 操作失败，已回滚；检查日志、占用及服务状态 |
| 2 | 参数或预检拒绝；检查目录、版本、清单及服务归属 |
| 4 | 事务结果未知，或恢复、清理尚未完成；保留日志和备份，排除冲突后运行恢复入口 |

NSIS 默认卸载会自复制并交给子进程。自动化若需取得实际事务返回码，先把 `Uninstall.exe` 复制到独立受保护的临时目录，再等待该副本执行 `/S _?=C:\Program Files\MioCube`（目标改成实际目录，`_?=` 最后且不加引号），不要直接用原目录的卸载器加 `_?=` 锁住程序目录。

## 主线程验证

```sh
rtk proxy python3 scripts/cargo_cache.py run -- test --locked --offline -p miocube-native -p miocube-cli --lib
rtk proxy python3 scripts/build_nsh_windows.py --check
rtk proxy python3 -m unittest scripts/test_windows_installer.py
```

Python 测试使用模拟载荷和真正的 makensis，检查 PE、DPI 声明及 JSON 回执。再用实际 NSH 包构建相邻两个版本，在两台测试机分别检查：

- 交互和静默新装后确认 64 位卸载登记、开始菜单、机器 PATH 和托盘的普通用户令牌。运行 `miocube status --service-name MioCubeHostService --json`，要求 `snapshot.host_mode=windows_service`；未配置时为 `stage=unconfigured`、退出码 3。
- 配置后记录节点 ID。验证升级、同版修复、拒绝降级、默认卸载后重装；在线时要求退出码 0、节点 ID 不变。另一台保留服务停止和原启动类型，安装后仍停止，人工启动后对比节点 ID。
- 用脚本部署的无清单目录验证接管和回滚；在根目录和媒体目录分别加入陌生文件，确认静默拒绝并检查失败日志。开启、关闭 VPN，再在 VPN 活跃时升级；停服前后均要核对程序清单和服务数据目录中的记录。自定义服务数据目录单独验证。
- 安装、修复、回滚和卸载后独立读回公共开始菜单快捷方式的 AppUserModelID、Toast 激活类和对应的机器级 COM LocalServer32。确认实际伴随进程接受安装的身份；该检查独立于系统通知开关和提示权限。
- 用可丢弃身份分别验证轮换、换机暂停和退役，默认卸载保留状态；明确清除后可新建节点，已收文件和无关备份保留。
- 分别在创建准备目录、写临时日志、首次发布、替换前后、注册后、健康核验前、已验证未清理、解除任务和移除最后日志后终止助手。用独立助手连续恢复两次，再开始下一次安装。核对节点 ID、文件、服务运行与启动类型、卸载登记和 PATH 归属。锁住旧文件触发 3010 后，确认重启只删除原事务残留。
