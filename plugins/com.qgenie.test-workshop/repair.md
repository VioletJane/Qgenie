# 缺陷与修复
只测试就止于报告。可一次提交实测与判断，例如 {"id":"C02","status":"failed","steps":["打开列表","清除筛选"],"expected":"恢复全部","actual":"仍为空","evidence":"页面显示零项，原有两项","decision":"confirmed","note":"重复两次一致"}。仅更新判断传 id、decision、note。误报 dismissed，符合设计 by_design，暂缓 deferred。源码仅辅助定位。

仅在用户要求修复时加载匹配的开发插件。应用工坊用 project_list 找同包构建，project_open 精确打开；有歧义先确认，无源码只分析。用 test_record 的 provider、project 记录来源。先确认缺陷，改完传 id、decision="changed"、note，构建成功再补 candidate=实际构建 id。
核实授权、安装和版本，再 test_open(action="regress",run=基线编号,device=实例,package=包名,build=新构建,installation=核验依据,ids=原问题及受影响编号)。可改用 only="failed" 或省略两者回归全部。已有对应回归先 resume 新编号。按新 run 实测，复用原步骤与验收条件，不复用旧证据。仅 fixed 表示已修复，pending 或 partial 仍需验证。检查现场恢复情况，汇报回退与限制。
