# ADR-0038：宿主角色平等、限时单服务来宾邀请与正式成员减法 ACL

Status: accepted
Date: 2026-12-25（整合 2026-10-20 至 2026-12-21 决策，并显式修正原 ADR-0017 旧结论）
Supersedes: ADR-0014, ADR-0017

## 背景与问题（Context）

个人私网中，用户既会从浏览器／PWA 长期管理网络，也需要向外部协作者提供短时文件或剪贴板分享，同时在自己的多台设备间频繁启用服务。早期 [ADR-0017](../../archive/adr-superseded/0017-guest-access-with-scoped-invitations.md) 曾规定“服务总开关打开后，正式成员仍默认拒绝、必须逐台加白”。在多设备日常实践中，这种纯加法白名单导致每新入网一台设备都要在全部提供端逐项补白，摩擦极高且违背“先开服务总闸、默认信任同网正式成员”的个人私网心智。

## 决策（Decision）

1. **浏览器／PWA 与原生安装版管理权限完全平等**：不因宿主形态降低成员、管理员或创世保管权限；浏览器站点存储易失、后台暂停等平台差异通过上下文提示表达，而不分裂角色体系。
2. **正式成员服务 ACL 采用“总开关 + 减法模型”（显式修正原 ADR-0017）**：
   - 提供端九项业务中，除文件接收在建网／入网初始化时默认开启外，其余八项总开关默认关闭；
   - **修正旧结论**：正式成员日常开启某项服务总开关时，默认写入 `members: true` 自动放行同网全部正式成员，仅需对个别不信任设备通过 `denied` 做减法屏蔽（`denied` 始终优先；离线并发编辑按 `members` 取交集、`denied` 取并集合并）。提供端与网络管理员共编同一套签名 ACL，不设相互覆盖的多层规则表。
3. **来宾（Guest）坚持限时单服务签名邀请与严格 Default Deny**：临时分享通过专用、带固定截止时间的单服务签名邀请绑定首台接入设备，不授长期成员身份，绝不受 `members: true` 影响。桌面输入、桌面串流、通知同步与虚拟组网在协商、授权与数据入口三层硬拒来宾。
4. **撤权、失权或关服即时生效**：提供端验证生效变更后立即切断匹配活跃数据流、租约、PTY、隧道与订阅，不能仅改 UI 或等待下次重连；本机控制面鉴权（见 [ADR-0031](0031-unified-local-api-and-cross-platform-cli.md)）不能替代网络签名核权。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：新设备入网后对已开启的服务开箱即用，同时保留一键按设备拉黑的减法兜底与并发冲突下的安全收敛；来宾权限被死锁在最小单服务与固定截止时间之内；浏览器不会沦为二等管理端。
- **代价**：若用户将半信任设备纳为正式成员而非来宾，需主动在对应提供端将其加入 `denied`（或使用 [ADR-0040](0040-control-data-plane-split-and-relay-governance.md) 的 `relay-only` 隔离角色，以免继承 `members: true`）。
- **历史溯源**：整合归档记录 [ADR-0014](../../archive/adr-superseded/0014-browser-role-parity-with-contextual-reminders.md) 与 [ADR-0017](../../archive/adr-superseded/0017-guest-access-with-scoped-invitations.md)（显式废止其“正式成员默认拒绝”条款）；实测基线见 [服务 ACL 与来宾验收](../evidence/service-acl-guests-2026-10-24/README.md)。

## 现行规范（Owning Specs）

- [服务访问、单一 ACL 与限时来宾](../specs/identity/access.md)
- [加入网络与邀请码核销](../specs/identity/join.md)
- [NSH 客户端与平台宿主](../specs/client/hosts.md)
