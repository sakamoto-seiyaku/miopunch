# 同一对成员设备的业务共用 QUIC 连接

2026-11-19；2026-12-01 修订。共享成员连接摊薄了各服务重复联系与探测的成本，也使大流与交互争用同一发送预算。按本地业务流分配健康路径，避免逐包拆流；第二条路可服务已经打开的流。

现行规范：[共享成员会话、待命与按流分路](../specs/network/session.md) · [链路信息、手工 Ping 与日志](../specs/client/diagnostics.md)。

## 发送优先级只在本端生效

见[现行条款](../specs/network/session.md#发送优先级只在本端生效)。

## 并发业务的按流负载均衡

见[现行条款](../specs/network/session.md#并发业务的按流负载均衡)。

## 浏览器与原生端的共同成员协议

见[现行条款](../specs/network/session.md#浏览器与原生端的共同成员协议)。

## 链路信息与诊断日志

见[现行条款](../specs/client/diagnostics.md)。

决策与实测来源：[原生入口切换与实测](../evidence/native-iroh-cutover-155.md) · [MIOPUNCH-240](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/02a9d705-280c-4811-83d3-8b066578c512) · [双直连对照](../evidence/warm-quic-terminal-2026-11-24.md)。
