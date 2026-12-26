# ADR-0025：桌面串流复用自有 QUIC 实时流、独立硬解窗口与跨屏输入互斥

Status: accepted
Date: 2026-12-04（2026-12-25 精炼职责边界）

## 背景与问题（Context）

MioCube 需要在已有成员加密连接上提供低延迟远程桌面控制。如果为了桌面串流额外塞入一套完整的第三方 WebRTC 媒体栈，不仅会引入重复的 ICE／DTLS／SRTP 建路与证书信任边界，还会破坏统一撤权与多路径调度；如果直接把视频帧塞进 [ADR-0021](0021-business-channel-continuity.md) 的可靠业务通道，断线补发又会制造数秒级队头阻塞和过期画面回放。

## 决策（Decision）

1. **复用共享成员 QUIC，自建独立实时流而非引入 WebRTC 媒体栈或可靠通道补发**：桌面串流直接复用 [ADR-0020](0020-shared-member-business-connection.md) 共享连接、成员鉴权与路径切换，但严格旁路可靠业务通道的断线重放——队列有界、只保最新可呈现画面，中断或超预算时重置媒体流并从新 IDR 关键帧秒级恢复，绝不补播积压旧帧或重放过期输入。
2. **宿主托管唯一节点 + 独立原生硬解呈像窗口**：由 [NSH 宿主](0022-native-shell-ux.md)依托本机唯一原生节点管理串流授权、会话启停与参数控制（Windows 服务模式经受控 IPC 接入后台服务，见 [ADR-0028](0028-windows-service-desktop-agent-and-user-companion.md)），并按需创建独立顶层原生窗口直接承载硬件解码呈像与绝对坐标输入，避免把视频帧拷入常规 UI 控件树损耗零拷贝管线，也避免外部独立进程争抢节点目录租约。
3. **与跨屏越界输入按对端自动互斥，异常时即时释放键鼠**：当本机打开某对端的串流窗口时，自动暂停对该同一对端的屏边越界输入，关窗后恢复；窗口失焦、移出、断流、切参、关窗或撤权时，立即释放本次会话按下的全部按键与鼠标状态，防止卡键。

## 取舍与后果（Consequences & Trade-offs）

- **优势**：零第三方媒体信令栈负担；撤权、路径切换与加密策略天然与全网一致；实时性不受可靠通道重传拖累，且硬件解码呈像路径最短。
- **代价**：需自行维护媒体分轨重置、硬件编解码与音画解耦管线（Windows 端具体管线取舍见 [ADR-0027](0027-parsec-aligned-desktop-stream-pipeline.md)，Android 观看端见 [ADR-0032](0032-android-client-vpn-and-platform-bridges.md)）。
- **实测依据**：[Windows 串流原型实测](../evidence/windows-streaming-prototype/README.md)。

## 现行规范（Owning Specs）

- [桌面串流与窗口远控](../specs/services/stream.md)
- [桌面键鼠与跨屏拖放](../specs/services/input.md)
- [NSH 客户端与平台宿主](../specs/client/hosts.md)
