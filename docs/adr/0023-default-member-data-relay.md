# 成员数据中继默认开启

2026-11-30。把已准入原生设备作为默认可用的一跳中继，降低双方缺少直连时的使用门槛。实测没有依据支持消费端或提供端的固定字节率／PPS 临时限额，改由真实承载能力、背压和有界队列约束。

现行规范：[一跳成员数据中继](../specs/network/relay.md) · [链路信息、手工 Ping 与日志](../specs/client/diagnostics.md)。

决策与实测来源：[MIOPUNCH-238 的实现与验收](../evidence/member-relay-backpressure-238.md) · [237 冻结门槛](../evidence/member-relay-performance-thresholds-237.json) · [MIOPUNCH-240](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/02a9d705-280c-4811-83d3-8b066578c512)。
