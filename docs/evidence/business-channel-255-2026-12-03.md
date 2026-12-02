# 文件恢复以原任务和保存回执验收

2026-12-03，MIOPUNCH-255 的 Native、Chromium/WASM 文件恢复入口及最终候选的 64 MiB 高 RTT 基准通过。短暂中断接回原任务；最终失去通道后保留暂停任务，恢复可达或重启不自动继续。完成仍要求匹配保存回执和独立完整读回。

## 接管全部字节仍不代表已保存

`scripts/check_file_persistence.py --case before-save` 在真实 OPFS 的 `move` 前阻塞保存。Native 发送的 4,194,327 字节全部获通道确认，接收任务处于 saving，但双方没有保存回执、目录中没有成品。

中断并重启两端后，原任务保持暂停，完整临时文件仍在。显式继续才开启新通道，双方 attempts=2、resumed_bytes=4,194,327；最终回执一致，独立完整读回的大小与 SHA-256 匹配。

## 浏览器关闭故障的根因与回归

最初浏览器双向恢复的业务断言全部完成，但关闭节点超时。首个错误是 Noq `RecvStream::drop` 的不变量断言：已读完数据的流仍有 blocked reader。取消 `received_reset()` 观察后，读取已缓冲的数据及 FIN 可以直接完成，旧 waker 却没有清理；后续 WASM panic 导致关闭等待无法结束。

`vendor/noq/src/recv_stream.rs` 在重新轮询读取或 reset 观察时移除旧注册，只在 Pending 时重新登记。原 Drop 断言保留。`tests/quic_stream_readiness.rs` 使用真实 QUIC 端点，等待 FIN 获确认，再取消 reset 观察、读尽缓冲并释放流；相同操作修复前触发原断言，修复后通过。

## 最终候选的真实入口结果

- Browser 文件恢复：140.132 秒通过。双向短中断仍为原任务；永久中断后暂停、手动继续；浏览器接收端在 ResumeReady 阶段再次中断后仍正确继续。匹配回执、独立读回与最终节点关闭均通过。
- 保存前中断及两端重启：11.139 秒通过。
- Native 文件恢复：71.139 秒通过，覆盖短暂恢复、最终暂停、恢复可达不自动继续和显式继续。
- Native 接收端重启：9.985 秒通过，覆盖持久暂停、关闭服务、权限撤销、错误源内容拒绝及原任务继续。

结果及完整事件：`/tmp/miocube-255-fixed-batch/results.json` 和其 `browser-resume`、`before-save`、`native-resume`、`receiver-restart` 子目录。最小回归红、绿日志分别为 `/tmp/miocube-255-readiness-red-selected/runtime.log`、`/tmp/miocube-255-readiness-green/runtime.log`。

## 64 MiB 高 RTT 原门槛全部通过

最终 Native 候选通过真实 MID1 成员路径传输并独立读回 67,108,864 字节。每条延迟 TCP 腿为 50 ms；负载前选中路径 RTT 为 407.581 ms。沿用 `member-relay-performance-thresholds-237.json` 的数值与统计口径。

| 指标 | 实测 | 门槛 |
| --- | ---: | ---: |
| 完整保存吞吐 | 2.533455 MiB/s | ≥ 2.233375 MiB/s |
| SDK Ping p95 | 700.084 ms | ≤ 1222.743 ms |
| 宿主请求 p95 | 704.407 ms | ≤ 2037.905 ms |
| 终端回显 p95 | 609.038 ms | ≤ 2037.905 ms |
| 实际进度最大间隔 | 753.361 ms | ≤ 2037.905 ms |
| 接收进度观察时长 | 21.792 秒 | ≥ 10 秒 |

完整保存用时 25.262 秒，发送方获得匹配保存回执用时 25.652 秒。共 35 次 Ping、18 次终端回显，无错误；负载内样本分别为 29、14。内层及两条外层连接保持原会话，最终当前保留字节归零。采集、交互和清理失败均为零。

原始记录：`/tmp/miocube-255-file-high-rtt-64m/measurements.jsonl`；门槛评价：同目录 `summary.json`。采集器只记录事实，其 `thresholds_evaluated=false`；上述通过结论来自独立门槛评价。

## 构建与审查

Native 构建回执：`/tmp/miocube-255-fixed-native-build/builds/001/receipt.json`；WASM 构建回执：`/tmp/miocube-255-fixed-wasm-build/builds/001/receipt.json`；浏览器包：`.artifacts/runs/miocube-255-fixed-wasm/pkg`。均复用共享缓存，最终产物不含临时诊断插桩。

独立 Standards 审查：硬违规 0、判断性气味 0。独立 Spec 审查：0 项发现；其报告中待主线程评价的 64 MiB 门槛现已通过。

按用户安排，252–256 全部修改完成后统一运行全量测试；本记录覆盖 255 的定点验证，不代替最终全量结果。
