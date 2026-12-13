# MioCube 模块规范

开发、拆票或核对验收时，先查负责该行为的篇目。跨模块操作沿正文链接读：例如，跨屏拖放由桌面输入确定落点，由文件任务确认保存，短断网时由可靠业务通道接回原对象。

## 身份与成员

- [网络身份、创世凭证与恢复卡](identity/genesis.md)
- [成员、管理记录与状态复制](identity/authorization.md)
- [加入网络与邀请码核销](identity/join.md)
- [准入秘密的证明、交付与轮换](identity/secret.md)
- [私网迁移：先验证目的网，再退出来源网](identity/network-migration.md)
- [换机：迁移同一节点](identity/replacement.md)
- [服务访问、单一 ACL 与限时来宾](identity/access.md)

## 成员联网

- [受限联系与业务放行](network/contact.md)
- [资源许可、维护预算与原生首拨](network/dial.md)
- [路径资格、维护与换路](network/paths.md)
- [共享成员会话、待命与按流分路](network/session.md)
- [一跳成员数据中继](network/relay.md)
- [可靠业务通道：配对、背压与接回](network/channel.md)
- [增强 UDP 的特征、打法与预算](network/udp.md)

## 应用服务与设备协作

- [文件任务、保存与手动继续](services/files.md)
- [剪贴板接力](services/clipboard.md)
- [跨设备通知同步](services/notifications.md)
- [桌面键鼠与跨屏拖放](services/input.md)
- [桌面串流与窗口远控](services/stream.md)
- [TCP 与 UDP 端口转发](services/forwarding.md)
- [虚拟组网：L1 虚拟 IP 与 L3 子网路由](services/virtual-network.md)
- [应用内访问内网 Web](services/web.md)
- [远程终端与保留的工作区](services/terminal.md)

## 客户端与宿主

- [NSH 客户端与平台宿主](client/hosts.md)
- [链路信息、手工 Ping 与日志](client/diagnostics.md)

## 应用与依赖

- [应用、依赖分工与兼容范围](architecture/dependencies.md)
- [传输拥塞控制与宿主调度](architecture/scheduling.md)

[术语](../../GLOSSARY.md)区分概念，[ADR](../adr/README.md)记录选择理由。Plane 的[14 · 网络基础](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/4700bf29-2a4e-40bc-93fe-7f5148207189)、[107 · 客户端](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/6159ec62-a03e-4eb7-9b95-4ddc19ce7a02)、[207 · 设备协作](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/0136a473-c06d-46ac-b4a3-415a66c76197)、[240 · 成员联网](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/02a9d705-280c-4811-83d3-8b066578c512)保留跨模块用户故事及验收。性能数值沿用[237 冻结门槛](../evidence/member-relay-performance-thresholds-237.json)，并发判定及已测结果见[成员中继验收](network/relay.md#并发容量与证据)。
