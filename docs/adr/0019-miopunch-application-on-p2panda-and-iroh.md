# ADR-0019：MioCube 直接基于修改版 p2panda 与 iroh 构建融合端点

Status: accepted
Date: 2026-11-19（2026-12-05 修订）
Supersedes: ADR-0012（成员联网兼容范围部分，与 ADR-0039 共同接替）

## 背景与问题（Context）

早期版本在上游 `iroh` 外部叠加了一层应用级拨号调度与路径过滤。双层调度在真实多网卡与企业 VPN 环境下暴露出严重摩擦：两套调度器各自争抢拨号预算、上层无法感知底层真实 socket 绑定寿命，且虚拟隧道地址反复抢跑并饿死物理局域网 UDP；与此同时，成员联网的验收对象已收敛至同版 MioCube 与既有中继协议，无需再为无关外部调用方冻结协议栈内部接口。

## 决策（Decision）

1. **直接消费仓库内修改版 `p2panda` 与 `iroh`（含 `noq` / `noq-proto`）**：将原生首拨、本地物理网卡与三级地址作用域（`Address scope`）识别、候选排序、资源预算及单一路径路由状态机集中收口到 `iroh` 融合端点内。
2. **明确两套上游的兼容边界**：`iroh` / `noq` 面向 MioCube 成员联网演进（含 [ADR-0026](0026-symmetric-multipath-ack-and-path-coordination.md) 同路径确认与双端协同选路），所有改动同步记录在对应 `vendor/*/UPSTREAM.md`；`p2panda` 保持上游库契约兼容以便复用管理与复制语义。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：消除双层调度竞态、统一取消与资源寿命管理，能够直接在传输层落实物理局域网优先、同路径 `PATH_ACK` 采样隔离与多 VPN 物理直绑旁路。
- **代价**：接受长期维护较大规模 vendored fork 的升级与合并成本；上游版本升级须对照 `UPSTREAM.md` 逐项验证补丁语义。
- **调研与实测依据**：[p2panda / iroh 融合架构复盘](../research/2026-11-28-fork-architecture-review.md) · [原生切换验收](../evidence/native-iroh-cutover-155.md) · [网络切换实测](../evidence/native-network-change-205.md)。

## 现行规范（Owning Specs）

- [应用、依赖分工与兼容范围](../specs/architecture/dependencies.md)
- [路径资格、维护与换路](../specs/network/paths.md)
- [资源许可、维护预算与原生首拨](../specs/network/dial.md)
- [增强 UDP 的特征、打法与预算](../specs/network/udp.md)
- [传输拥塞控制与宿主调度](../specs/architecture/scheduling.md)
