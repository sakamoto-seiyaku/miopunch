# 换路保留原流，承载异常接回原 TCP 与 shell

2026-12-02，MIOPUNCH-254 的十项 Native 定点检查及五项 Chromium/WASM 真实入口检查通过。换路沿用原连接和流；流对异常只替换该流对；连接真正终止后，仍在原恢复期限内接回原业务对象。

## UDP 换路不启动通道恢复

真实 TCP 转发先使用 UDP，丢弃该路径的数据包后转到中继。原 QUIC 连接、数据流、控制流均不变，两端的通道接回与恢复计数没有增加；原应用数据继续到达。

最初的夹具在注入故障前已选中更快的本地 TCP，因而没有满足“业务正在使用 UDP”的前置条件。现在仅在该测试关闭直接 TCP，并为自有中继增加每跳 20 ms 延迟；测试仍要求 UDP 实际业务帧增加，不用初始路径标签代替实际使用证据。

结果：`/tmp/miocube-254-path-build/result.json`，16.55 秒。

## 异常只影响对应通道，截止时间不会重置

其余九项 Native 检查覆盖：

- 终端控制流异常只接回受影响的附件。
- 首次 Ready 超期与打开记录丢失返回打开结果未知，不重复接受目标；明确容量拒绝不影响已有流。
- 恢复到期先交付已接管的未读尾部，再报告中断。
- 替换流的 Ready 握手和单边核对都不能重置原恢复截止时间。
- 等待中取消、移除目标及服务撤权不复活原对象；撤权只终结相应服务。

九项均独立执行且各有一个通过结果，记录在 `/tmp/miocube-254-native-remaining/results.json` 及同目录逐项日志。配对先后顺序、首次 Ready 丢失后只接受一次、确认丢失、FIN、断网期间新字节留在原应用 socket 等路径，复用[252 的同实现验证](business-channel-252-2026-12-02.md)。

## 浏览器保留原 shell、精确字节与关闭结果

以下检查均通过公开浏览器 SDK 驱动真实 Chromium/WASM 与 Native/tmux 提供端。

- **单对控制流异常：** 两个 shell 共用健康成员连接。故障附件的数据流和控制流更换，兄弟附件的双流不变；原附件、提供端通道身份、shell PID 以及 `before\nafter\n` 文件效果保持。结果：`/tmp/miocube-254-browser-pair-schema/entry/`。
- **一次重拨失败后继续接回：** 首次尝试剩余预算 59,997 ms，第二次为 28,983 ms，共用原截止时间；恢复原附件与提供端通道，命令和输出各发生一次。结果：`/tmp/miocube-254-browser-retry-current-observer/entry/`。
- **到期先排空尾部：** 黑洞前确认浏览器通道保留 65,536 B 未读数据。到期后公开读取入口交付 313,931 B 有序输出，逐字节匹配独立生成的内容前缀，再报告失败；排队的新输入没有执行，工作区保留。结果：`/tmp/miocube-254-browser-expiry-queued-tail/entry/`。
- **退避期间取消：** 在配置的 5,000 ms 重试间隔内取消，5.55 ms 返回；没有后续拨号，恢复网络后排队输入仍未执行，同一对端的后续设置操作可继续。结果：`/tmp/miocube-254-browser-cancel/entry/`。
- **共享连接真正终止：** 黑洞期间确认原浏览器 QUIC 已关闭，随后以新成员连接接回原附件、原通道及原 shell；文件内容精确为 `before\nrecovered\n`，恢复回显只出现一次。结果：`/tmp/miocube-254-browser-member-replacement/entry/`。

每个目录均保留 `result.json` 和 `events.jsonl`；五项均完成宿主清理、移除私有状态，控制脚本无运行中漂移。

## 观察实际成员通道重开，而非旧拨号路径

恢复检查原先观察普通协调器的 `route-dial` 日志；当前成员通道走成员连接入口，不经过该事件。浏览器现在在实际 `terminal_channel` 重开调用周围复用现有连接诊断，记录剩余预算及固定结果类别；控制脚本据此判断重试和共同截止时间。

恢复夹具保留一个空闲成员连接，使创建工作区到附加终端之间的空闲回收不抢先成为故障。产品空闲保留策略没有改变。单对控制流注入命令仅在 `nat-lab-test-hooks` 下可用。

构建使用共享缓存、8 个作业和冻结输入。Native 收据位于 `/tmp/miocube-254-build/builds/builds/`；换路测试只重编一个目标，收据为 `/tmp/miocube-254-path-build/builds/001/receipt.json`。WASM 只重编浏览器目标，耗时 22.50 秒，收据为 `/tmp/miocube-254-wasm-build/builds/001/receipt.json`，包收据为 `.artifacts/runs/miocube-254-wasm/package-receipt.json`。

独立 Standards 审查：0 项发现。独立 Spec 审查：0 项发现。全量回归按约定在 252–256 的修改全部收敛后统一执行。
