# 局域网 TCP 转发：放宽判丢、增大接收缓冲的结果

2026-12-03，Debian `r_proxy`（192.168.4.14）发送，Main WSL2（192.168.4.5）接收。单条真实 TCP、局域网 IPv4 UDP 直连、BBRv3、release。三场使用同一份无跨 QUIC 接回的实验程序；各发送 90 秒，按接收首字节后的 `[3,88)` 秒统计有效吞吐。

| 场次 | WSL UDP 接收缓冲上限 | 发送端判丢门槛：包号差 / RTT 倍数 | 吞吐（Mb/s） | QUIC 判丢包 | 后来确认了原包号 | 接收 UDP socket 丢弃 |
|---|---:|---:|---:|---:|---:|---:|
| [默认设置](../../.artifacts/runs/miocube-lan-sender-path-product-no-resume-c31218455a40/sender-path-summary.json) | 212,992 B | 3 / 1.125 | 459.07 | 80,712 | 76,197 | 273 |
| [只放宽判丢](../../.artifacts/runs/miocube-lan-sender-path-product-loss-tolerance-128-4-003916b02b13/sender-path-summary.json) | 212,992 B | 128 / 4 | 506.91 | 5,993 | 739 | 43 |
| [再放宽判丢并增大缓冲](../../.artifacts/runs/miocube-lan-sender-path-product-wide-window-512-16-1181fd5cc6f8/wsl-result.json) | 7 MiB | 512 / 16 | 531.31 | 10,595 | 0 | 0 |

最后一场的 socket 实测 `rb=14,680,064 B`（Linux 加倍计账），接收 [socket 计数](../../.artifacts/runs/miocube-lan-sender-path-product-wide-window-512-16-1181fd5cc6f8/receiver-udp-summary.json) 为零丢弃。测试结束后，`net.core.rmem_max` 恢复为 212,992 B。

## 已定位和待定位的问题

- **默认判丢大量过早。** 至少 94.4% 的判丢原包后来确认，接收端也观测到大量乱序。前两场同为 1452 B 的末段 `[63,88)`，发送窗口中位数为 66,988 → 267,168 B，吞吐为 388.85 → 437.79 Mb/s。乱序从哪一段开始，仍不清楚。
- **调大参数没有解决整体速度问题。** 组合场达到 531.31 Mb/s，比默认高 15.7%；它同时改了缓冲和判丢门槛，不能把增益单独算给某一项。两个干预场都发生过路径 MTU 回退；本记录不把场间差值当稳定收益，也不把实验门槛当产品默认值。
- **待定位：同一套成员传输条件下，完整转发比单流直搬慢多少。** 上表三场都是单流实验版，不能回答这个问题。下一轮拟用同版本、同成员连接配置的单流转发作基线，只对比完整转发；原版 iroh 留作外部参照。
