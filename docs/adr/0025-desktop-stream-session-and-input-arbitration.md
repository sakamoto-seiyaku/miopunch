# 桌面串流使用独立实时成员流、原生硬解窗口并与跨屏输入自动互斥

2026-12-04。桌面串流会话（Desktop stream session）复用[共享成员 QUIC 连接](0020-shared-member-business-connection.md)与既有服务访问策略，但不接入[可靠业务通道](0021-business-channel-continuity.md)的断线补发：媒体流限制排队、只保留最新可呈现画面，中断重连必须从带初始化头的新关键帧恢复，不补播积压旧帧，也不重放过期输入。

客户端由 [NSH 原生宿主](0022-native-shell-ux.md)依托本机托管的唯一原生节点（单进程模式在同进程内，Windows 服务模式下经受控本地 IPC 接入后台节点服务，见 [ADR 0028](0028-windows-service-desktop-agent-and-user-companion.md)）管理串流授权、编码选择、启停与实时诊断，并按需创建单个独立原生窗口直接承载硬件解码呈现与窗口内绝对坐标键鼠输入。这样既避免将视频帧拷入常规界面控件树损耗硬件解码管线，也避免外部独立进程与宿主争抢同一节点目录租约。

当观看端存在针对某对端的桌面串流窗口时，自动暂停对该同一对端的屏边越界输入，关闭串流窗口后恢复；窗口模式下指针可自由移出窗口，全屏模式保留本地逃生热键退回窗口或呼出控制条。窗口失焦、会话中断、关闭窗口或撤销权限时，立即释放当次会话按下的键盘与鼠标状态。

现行规范：[桌面串流与窗口远控](../specs/services/stream.md) · [桌面键鼠与跨屏拖放](../specs/services/input.md) · [NSH 客户端与平台宿主](../specs/client/hosts.md)。

决策与实测来源：[MIOPUNCH-257](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/9db0ef5a-b559-4667-94cb-6a0e06e38218) · [Windows 串流原型实测](../evidence/windows-streaming-prototype/README.md) · 后续低延迟与多屏演进见 [ADR 0027](0027-parsec-aligned-desktop-stream-pipeline.md)。
