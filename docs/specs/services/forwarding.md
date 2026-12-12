# TCP 与 UDP 端口转发

消费端开启本地侦听，提供端访问它实际可达、已明确开放的协议和目标。开启本地监听不要求本机也开启提供服务；监听就绪不代表远端目标连接成功。按[服务访问、单一 ACL 与限时来宾](../identity/access.md)核权，不提供任意主机代理。提供端更改目标范围后停止不再获准的流，保留已保存的 ACL。

提供端用 `miocube serve list`、`miocube serve add <TARGET> [--label <LABEL>] [--allow <PEER>]...`、`miocube serve remove <TARGET>` 管理持久化 `serve.json` 的显式目标白名单。目标使用数字回环地址和非零端口，默认 TCP，可用 `tcp://` 或 `udp://`。目标规则和服务 ACL 都须放行；不给 `--allow` 不向任何设备开放该目标。

消费端用 `miocube forward <PEER> <LOCAL_BIND> <REMOTE_TARGET> [--proto tcp|udp] [--bg]` 建立转发。宿主绑定本地数字回环地址，端口 0 可由宿主分配；远端目标须为数字回环地址和非零端口。默认前台持有 LocalAPI 流租约，退出或断开该租约即停止；`--bg` 将监听交给运行中的宿主，使用 `miocube forward ls` 和 `miocube forward rm <ID>` 查看、停止。有效撤权立即关闭匹配的 TCP 流和 UDP 转发状态。

成员转发在[共享成员会话、待命与按流分路](../network/session.md)上开本次业务的流。TCP 支持双向字节、半关闭和取消；承载异常终止按[可靠业务通道：配对、背压与接回](../network/channel.md)尝试接回同一目标连接，不能另连目标冒充原会话。UDP 保持数据报边界，空数据报有意义，不承诺 TCP 式的字节流恢复。验证使用真实目标观察请求和回程数据，而非只看本地侦听成功。

[转发入口和已验证的目标范围](../../notes/2026-10-24-port-forwarding.md)记录各平台实现，具体目标范围表达由此服务负责。
