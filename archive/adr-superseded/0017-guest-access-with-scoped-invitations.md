# 三种节点身份与专用来宾邀请

Status: superseded by ADR-0038

2026-10-20；2026-12-11 修订。临时分享通过专用、有限期的邀请表达，避免给来宾长期普通成员身份。服务管理采用单一有效 ACL，避免本机与远端管理各自叠加优先级。

服务可用性和访问授予分别决定。所有提供端业务默认关闭；开启后成员和来宾仍默认拒绝，需要逐设备明确授权。撤权、降级导致失权、来宾终止或关服后，提供端按已生效的规则撤销对应活跃数据流和控制资源（含 PTY、隧道、剪贴板供数）；虚拟组网另按 [ADR 0029](0029-virtual-network-l1-tun-and-l3-subnet-routing.md) 清理 SNAT 等状态，并在协商、授权和数据入口三层拒绝来宾。

F56 让限时邀请、终止及管理员代管远端 provider ACL 走统一宿主控制面，包括 Windows 服务模式；[本机调用权限](0031-unified-local-api-and-cross-platform-cli.md)不能代替网络授权。

现行规范：[服务访问、单一 ACL 与限时来宾](../specs/identity/access.md) · [文件任务、保存与手动继续](../specs/services/files.md) · [剪贴板接力](../specs/services/clipboard.md)。

决策与实测来源：[MIOPUNCH-207](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/0136a473-c06d-46ac-b4a3-415a66c76197) · [MIOPUNCH-115](../evidence/service-acl-guests-2026-10-24/README.md)。
