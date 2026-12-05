# MioCube 直接使用 p2panda 和 iroh 修改版

2026-11-19；2026-12-05 修订。应用直接使用修改后的 p2panda 与 iroh。把原生建路、本地接口与地址作用域（`Address scope`）识别、候选排序以及单一路径路由状态机集中到融合端点，是因为两套调度器或上层重复过滤曾导致双方各占名额、虚拟隧道地址抢跑饿死物理内网 UDP，且真实绑定最终仍须交回原 QUIC 连接。为统一取消、资源寿命、重试和双端选路协同（[0026](0026-symmetric-multipath-ack-and-path-coordination.md)），接受维护较大 fork 的成本。

现行规范：[应用、依赖分工与兼容范围](../specs/architecture/dependencies.md) · [路径资格、维护与换路](../specs/network/paths.md) · [资源许可、维护预算与原生首拨](../specs/network/dial.md) · [增强 UDP 的特征、打法与预算](../specs/network/udp.md) · [传输拥塞控制与宿主调度](../specs/architecture/scheduling.md)。

## 原生首拨与备用联系

见[现行条款](../specs/network/dial.md#原生首拨与备用联系)。

决策与实测来源：[此前的兼容验收](../notes/2026-10-19-fork-compatibility-convergence.md) · [MIOPUNCH-205](../evidence/native-network-change-205.md) · [历史 ACK 契约](../notes/2026-10-19-backup-ack-contract.md) · [融合前对照](../notes/2026-11-19-native-iroh-fusion-baseline.md) · [切换验收](../evidence/native-iroh-cutover-155.md) · [融合前的 WebRTC 观察](../../archive/design-history/2026-11-19-webrtc-after-iroh-fusion.md) · [MIOPUNCH-240](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/02a9d705-280c-4811-83d3-8b066578c512)。
