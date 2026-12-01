# 原生组网观测 demo：11 月部署与验证

测试网络已有 `u22s`、`u22sx` 两个 Linux 成员、`u22sz` Windows 成员及本机
`Main (WSL)`。前三台处于同一个远端内网；Main 在本地 WSL 中独立入网。
这次只运行 u22sz → Main WSL：u22sz 发起请求，Main 接收并返回本地视图。
u22s、u22sx 已停止组网，保留 HTTP 宿主和原身份；成员总数仍为四。
Main 的 `peers` 为空，由 u22sz 发起请求；接收侧日志以 `network-demo-incoming-ready` 记录就绪。

## 当时的实现与诊断条件

复用 `NativeNetwork`、`MaintainedNetwork`、既有准入和成员历史同步、路径协调及
原连接修复。资源连接入口修正了将本地 relay 列表混入对端有效 relay 提示的问题；
未新增依赖或修改用户的 VPN 配置。
业务使用 SDK 的 `MEMBER_ALPN`，进入统一协调器的 `member-business` 流程。
Native 主动升级复用原业务连接 M 的身份、socket 和路径，独立控制连接 C 承载
协商消息，避免与 M 上持续打开的业务流争抢。失败回滚保留原连接和已有路径。
`unified-path-ready`、`unified-native-active-start`、`NAT_DIRECT_LOCAL/PEER`、
`NAT_CONNECTION_ROUND` 和 `UNIFIED_ACTIVE_CANDIDATE_FAILED` 可关联同一 M 的
Stable ID；`active-improvement-committed` 记录候选提交，最终选路仍以当前路径快照为准。
诊断请求只在真实操作期间持有业务优先级，两次采样之间允许正常维护。
初始联络提示沿用维护接口的八地址上限，完整地址仍供诊断查看。

## 现场结果与边界

真实入口回归曾复现自定义 ALPN 绕过统一协调器，以及主动升级协商抢占 M 业务流。
修复后，本机真实节点持续六次请求仅建连一次，统一流程与业务使用相同 Stable ID，
Native 升级提交期间新旧业务流均可使用。核心 48 项、Native 网络 5 项、受限准入
11 项、带真实 MQTT broker 的维护 11 项及物理 UDP socket 三项针对性回归通过。
构建前置与清理的既有七项回归检查通过，Linux 和 Windows 冻结输入构建通过。
Main Windows 回环访问 WSL 页面成功，Main 的停止、刷新、开始已通过浏览器验证。
u22sz 也已在本机 Edge 中完成停止、刷新、开始：身份与宿主 PID 保留，重新开始后
恢复向 Main 的真实请求，页面脚本错误为零。
当次修复版已部署两端：u22sz 持续向 Main 请求，同一业务 Stable ID 保持，统一
成员准入和后台 Native UDP 尝试均有实机日志。当时选中 APS relay；升级超时后
原业务继续。Main 的完整地址快照仅有私网地址，STUN 观测超时；发送给对端的
直接候选按既有 LAN 优先规则取前 64 项。u22sz 获得公网 IPv4/IPv6 候选，STUN
对两个目的地观测到不同映射端口。以上事实尚不能证明公网 UDP 穿透成功或不可能。
relay 选择回归先复现超时，再通过真实 relay 上的准入验证；资源测试 30/31 通过，
既有 p2panda 高层 mDNS 发布测试单独运行也超时，尚未解决。
实际手动启停 VPN／切网后的恢复速度尚待用该 demo 观察，
这些基线结果不构成其完成证明。

[运行和停止说明](../../demo/network/README.md)
