# MioCube 在两台 Windows Explorer 之间拖单个文件

2026-11-30，MAIN 和 LAPTOP 运行由 `d7044265` 构建的 Windows NSH 宿主。MAIN 的双屏为 6400 × 2160，LAPTOP 为 3072 × 1920，保存在 MAIN 右侧。两端分别打开普通 Explorer 的 `Source` 和 `项目`。LAPTOP 的 Files 接收目录仍为系统 Downloads。

源文件为 `MioCube-Drag-Proof.txt`，正文为 35 个 ASCII 字节 `MioCube user-released Explorer copy`。自动操作使用 Windows 鼠标事件按下真实 Explorer 文件项，在 MAIN 的右缘 x=6399 跨屏。确认 MAIN 的产品面板显示「正在控制」后保持左键按下，独立读取 LAPTOP 的任务和目标目录，再允许取消或松手。

| 操作 | 从 LAPTOP 观察到的结果 |
| --- | --- |
| 在文件列表上悬停，然后按 Esc、松手 | 悬停时文件与新任务均未出现。取消后目标文件仍不存在，接收任务列表为空。 |
| 在同一文件列表上松手 | 悬停时文件与新任务均未出现。松手后，任务报告来自 MAIN 的原名文件已保存，35 / 35 字节。独立读取 `项目\MioCube-Drag-Proof.txt` 得到完整原文。 |
| 在同一 Explorer 顶部的非文件区松手 | UI Automation 命中 Pane，位于文件列表以外。松手前后目录均为原来的 35 字节文件与子文件夹，匹配该文件的任务行保持一致。 |

三次操作后，MAIN 的原件仍可读，与原来的 35 字节正文完全相同。本轮悬停检查观察了文件和 Files 任务。网络正文计数、悬停时可见文件名、实体拖回以及大文件传输中越回键入需要各自的证据。
