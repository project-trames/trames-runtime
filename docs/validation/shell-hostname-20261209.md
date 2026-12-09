# Shell boot 尊重 guest 静态主机名（2026-12-09）

Windows shell入口此前仅准备/run和/dev/shm，未执行init导入/etc/hostname的工作。
实机Alpine UTS为trames，但/etc/hostname为localhost，hosts也仅有localhost别名。
getent hosts trames用3.949s返回2，localhost用0.022s成功。Firefox主线程的定向
syscall时间线在1.227–3.736和3.917–6.421s分别出现一次2500ms poll超时，前后为
IPv4 UDP的24B查询/回答；结合主机名探针与手动对照，定位为本机名解析等待。
手动按guest文件设置hostname后，首窗12.295→7.022s，不改变hosts或Firefox偏好。

新增平台无关boot::prepare_hostname：经正常VFS路径读取已有/etc/hostname，导入
原UTS namespace；缺失或无效可选配置保留默认，读取/关闭与原set_uts_name权限继续
使用已有接口。配置文件内容不被改写，不向宿主解析器添加别名。Windows仅在无
systemd的启动分支、凭据切换与guest任务启动前调用；systemd仍自行完成其初始化。
本次未改变Runtime的默认UTS值，其他产品可显式复用helper。

Apple、Linux真机、Windows各3项测试通过：VFS目录别名与原文件保留、缺失/无效
配置容错、原UTS变更权限。Apple产品workspace check及定向strict clippy通过；
Windows按实际guest-amd64配置strict clippy通过。首次验证脚本误加Windows不支持的
native-code JIT feature，修正验证配置后通过，未为此修改生产Memory实现。

Windows自动启动无手动hostname命令：普通首窗6.773s、WebGL2 PAGE11.283s；
profiler首窗7.270s、PAGE10.780s，均RTX GPU plane/12帧/像素/正常关闭通过。
两份生产源码SHA固定后构建验证。此处移除了约5s的可复现等待，未声称已达3s。
Systemd的Geekbench路径未改变，复用前阶段完整32项/687.027s/exit0与1291/2978
已上传成绩；未因这项shell启动配置重新跑完整CPU、Linux和图形矩阵。

完整平台日志和应用证据见Windows产品对应验证目录。私有原始trace不发布，只保留
按本任务PID筛选的间隔摘要；未包含系统ETW、NGEN PDB或claim key。
