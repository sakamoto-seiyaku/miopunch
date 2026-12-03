# MioCube 局域网 TCP 转发：修正发送窗口和升速，实测仍有波动

**转发有额外 CPU 成本，但它解释不了全部慢速。** 在同一条已热身连接上，绕过业务通道能跑到 729 Mb/s，也会掉到 468 Mb/s。完整转发位于两者之间。保留断线接回；不要靠重写业务通道或切换全局算法来承诺追平原版 iroh。

## 不换连接：绕过业务通道仍会慢

在同一对已打开的节点、同一条 BBRv3 成员 QUIC 连接上，连续打开三条 Debian → Windows 的 TCP 转发。每条完整收尾后才打开下一条；只在业务打开时选择普通转发或可接回转发。两端进程和连接身份不变，三条流均核对完整字节和实际 LAN 路径。[原始三段对照](../../.artifacts/runs/miocube-256-release-124907132f66/same-connection-comparison.json)

| 真实 TCP 转发 | 接收速度（Mb/s） | Debian 进程 CPU 秒/GiB | Windows 进程 CPU 秒/GiB |
| --- | ---: | ---: | ---: |
| 普通，第一段 | 728.55 | 12.37 | 11.26 |
| 可接回，第二段 | 509.08 | 24.29 | 22.42 |
| 普通，第三段 | 467.90 | 19.06 | 12.46 |

这里看到了两个不同的问题。**速度上**，两段普通转发相差 35.8%，完整转发比第一段低 30.1%，却比第三段高 8.8%；因此没有测出一个固定的“可接回功能限速比例”。三段沿用同一传输状态，顺序也可能影响下一段。**成本上**，完整转发的 Windows 接收进程每 GiB 用了两侧普通转发的 1.80–1.99 倍 CPU，回程 UDP 包每 GiB 约 21.1 万个，普通转发约 8.6 万和 9.9 万个。进程 CPU 包括转发、控制和收尾，不能全部归给某一函数；包数也不是进度消息数。

慢段的共同现象在发送端：完整和末段普通的窗口中位数都是 66,988 B，在途字节都在 20 个采样点中的 16 个达到窗口的 90%。两段也都采到过 5,808 B 窗口，此时确有 5,808 B 在途——最后一包现在发得出去，但窗口本身仍会变小。采样按驱动时钟 [4,14) 秒，只用于解释，吞吐统一按接收方时钟计算。这说明应分别看共享 QUIC 的发送限制和业务每 GiB 的 CPU 成本；CPU 增量本身不是两段普通转发出现速度差的解释。

## 完整转发的真机结果

Debian `r_proxy` 和原生 Windows `MAIN`，真实成员连接、单路 LAN IPv4 UDP、同一份节点配置、BBRv3。每场发 16 秒；按接收首字节后的 [3,14) 统计有效载荷，而不是网卡字节或发送峰值。六场均校验全流内容、字节数和连接身份。旧端使用既有对照程序的完整业务分支，新端使用产品 release；Linux 的 522 项、Windows 的 529 项编译产物，其包名、目标、特性和编译配置在新旧两版之间分别一致。

| 方向 | 旧版（Mb/s） | 新版（Mb/s） |
| --- | ---: | ---: |
| Debian → Windows，第一次相邻比较（先旧后新） | 617.29 | 469.99 |
| Debian → Windows，第二次相邻比较（先新后旧） | 173.48 | 390.60 |
| Windows → Debian | 515.62 | 536.59 |

反向两对一降一升。合并均值 395.39 → 430.30 Mb/s 不能证明稳定提高 8.83%。反向各 64 个发送端采样中，旧版有 6 个窗口不超过 6,000 B 的点，新版为 0 个；上述同连接实验后来仍采到了四包窗口，所以不能解释成低窗口已经消失。[逐场吞吐、窗口与完整性记录](../../.artifacts/runs/miocube-256-release-16a29ca4778e/comparison.json)

## 修复了什么

- **拥塞窗口允许四包时确实能发四包。** 旧代码把“刚好用满”也判成超额，已发送三包时第四包发不出去。旧慢场观察到窗口 5,808 B、在途 4,356 B；修复后的实际 QUIC 发包回归可用满 2/4 包且不超窗。这个错误能解释少发一包，不能独自解释窗口为什么降到四包。
- **BBRv3 不再把每次往返都当作一轮新的带宽探测。** 探测结束后退出反馈状态，普通过程中的丢包不再误记成探测过头。加速时按这次确认前的上限判断是否已经用满；否则每刚提高一点上限，就会误判为没有用满、提前减速。原 10→100 Mb/s 模拟用例以 22 轮达到原 97% 门槛，25 个相关用例通过。这是算法验证，不是局域网实测速度。[BBR 草案的探测反馈规则](https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-06.html#section-5.3.3.9)
- **少复制一次，保留原来的接回能力。** 健康发送直接借用尚未被对端确认的连续字节；网络写不动时，不另存一份发送快照。短写只推进实际提交的字节。真实双向 TCP 在传输途中断线后接回原 socket，两个方向内容完整、有序，没有重开目标连接。

这版产品 release 还通过了原来的高延迟文件门槛：402.5 ms 路径上，64 MiB 文件在 18.17 秒保存，吞吐 **3.522 MiB/s**（门槛 2.233 MiB/s）。发送者拿到匹配的保存回执，接收者独立读回，终端回显、Ping 和进度停顿也通过。它与旧版高延迟验收的构建和场次不同，不能将两者直接折算成加速百分比。[文件结果](../../.artifacts/runs/miocube-lan-transfer-final-build/high-rtt-file.json) · [双向 TCP 接回](../../.artifacts/runs/miocube-lan-transfer-final-build/reconnect.log) · [窗口边界](../../.artifacts/runs/miocube-lan-transfer-final-build/cwnd-boundary.json) · [BBRv3 用例](../../.artifacts/runs/miocube-lan-transfer-final-build/bbr-tests.log)

## 对照入口与方向

下表记录修复前的接收有效吞吐（Mb/s）。原版与 fork 使用最小 iroh 端点；普通成员流经过与完整转发相同的成员认证以及两端本地 TCP，唯独绕过可接回业务通道的数据和进度处理。底层 TCP 和原版流只作参照，不能拿两个格子的差直接归因给某一层。

| 入口 | 拥塞算法 | Debian → Windows | Windows → Debian |
| --- | --- | ---: | ---: |
| 裸 TCP，1 条连接（不含相同内容校验负载） | OS TCP | 931.76 | 948.78 |
| 原版 iroh，内存流 | Cubic | 719.23 | 929.93 |
| 项目 fork，内存流 | Cubic | 726.40 | 928.48 |
| 普通成员流，含本地 TCP | Cubic | 550.55 | 636.12 |
| 完整 TCP 转发 | Cubic | 484.95 | 589.37 |
| 普通成员流，含本地 TCP | BBRv3 | 508.98 | 649.81 |
| 完整 TCP 转发 | BBRv3 | 251.24 | 614.70 |

原版和 fork 各方向各两次，后四行来自同一组交错测量（Debian 发送每格四次，Windows 发送每格两次）。参考数据见 [裸 TCP](../../.artifacts/runs/miocube-raw-tcp-febd3724d3aa/summary.json)、[原版第一批](../../.artifacts/runs/miocube-upstream-native-d12260d6da00/path-verified-summary.json)、[第二批](../../.artifacts/runs/miocube-upstream-native-207a78df974c/path-verified-summary.json)、[fork 第一批](../../.artifacts/runs/miocube-fork-native-release-3b52b43162b7/path-verified-summary.json)、[第二批](../../.artifacts/runs/miocube-fork-native-release-3f1e4697511b/path-verified-summary.json)与[第一次](../../.artifacts/runs/miocube-256-release-a5a04bc35a96/cc-comparison.json)、[反序](../../.artifacts/runs/miocube-256-release-d17002b60bc9/cc-comparison.json)成员对照。原版/fork 在最小入口没有明显差距；即使跳过可接回通道，普通成员流仍承担两端本地 TCP 的读取、写入以及测试程序的内容校验。

## 已排除的捷径

一次真实 Debian → Windows 完整转发中，每 MiB 发送的进度回报从 73.18 降到 16.74，接收速度却从 694.72 降到 368.33 Mb/s。这一对结果不足以说少报必然更慢，但不能把它作为加速修复。[接收端回报和速率](../../.artifacts/runs/miocube-256-release-567d5b0c0240/progress-comparison.json)

252–256 去掉了额外业务额度，修复了通道恢复与文件保存问题。高延迟中继上的 64 MiB 文件，旧版为 0.61 MiB/s，255 最终候选为 2.53 MiB/s；这批修改同时保住了断线接回和终端交互。局域网是另一项验收。[文件读回与旧版基线](business-channel-255-2026-12-03.md) · [完整通道验收](business-channel-256-2026-12-03.md)
