# 已建立的业务通道可以跨底层连接继续收发

2026-11-23；2026-12-01 修订。高铁回放中，新连接成立并不表示原终端仍能收全回显。选择保留应用读写对象及双向接管进度。逐笔申请额度虽隔离慢读，却给正常回显增加一次往返，故改为每通道配对数据流与控制流。

现行规范：[可靠业务通道：配对、背压与接回](../specs/network/channel.md) · [文件任务、保存与手动继续](../specs/services/files.md)。

## 通道恢复与文件任务续传

见[现行条款](../specs/services/files.md#任务何时暂停何时完成)。

决策与实测来源：[测试报告](../evidence/hsrnet-terminal-replay-2026-11-23.md) · [取值依据及验收](../evidence/business-channel-173-2026-11-24.md) · [MIOPUNCH-240](http://192.168.4.22:2080/work/projects/aa58cd82-2afc-404b-a097-58ef553c7ca4/issues/02a9d705-280c-4811-83d3-8b066578c512)。
