所有四个开放分叉（fork）均已根据相关领域（`charliebot/approval-flow`、`charliebot/web-ui`、`charliebot/delegation`、`charliebot/runtime`、`engineering/verification`、`engineering/code-design`）的完整活跃行进行了判断。

已检查的行包括：T874、T1532、T1813、T1955 (`approval-flow`)；T1755 (`web-ui`)；T1158、T1957 (`delegation`)；T862、T348、T441、T650、T726、T797、T867、T1080、T1223 (`runtime`)；T58、T60、T80、T100、T145、T988、T1038 (`verification`)；T611、T649、T830、T1088、T1102、T1206、T1227、T1265、T1266、T423、T175 (`code-design`)；T478 (`scope`)。

---

`confirmed` | [F1] 选项 3：线上抽查的两个派生写 `fact_checkpoint.json` 与服务器请求日志行算不算「不点击、不写入」的例外，需你明确回复才定 | `high-consequence`；`T862`、`T1955` | 领域：`approval-flow`，`runtime`。`T862` — 写操作留在 `live home` 之外 — 和 `T1955` — 用户影响的步骤保持受控 — 设定了实时写入（live-write）边界，但都未对读取触发的派生写（derived writes）进行分类，因此用户对 `Q3` 的“不写入”回答留下了决策空白； crosses a write-to-live `Action Boundary` 并伴随用户，计划需要明确的“选项 3：A/B”回复； `T862` 在 `non-goals` 中引用（线上点击与线上写入），`T1955` 在第 5 节引言和已确定块（选项 2）中引用； 考虑到并排除了 `T1223`、`T1543` — 情况不同（`login self-checks`，`config-generated workflows`）

`confirmed` | [F2] 选项 5：`ux` 线能否获得 `prompts/*_template.html` 样式与版面的常设写权限，还是只报不修，需你明确回复才定 | `high-consequence`；`T874` | 领域：`approval-flow`，`web-ui`，`delegation`。授予 `cron line` 对受保护 `prompt` 模板的常设写权限是 `user` 在 `Q5` 自己回答中保留的 `Action Boundary`； 没有活跃的 `precedent` 解决权限授予本身的问题； `T874` — `prompt/skill` 变更不必每次都等待 `user` 审查 — 是匹配的活跃 `precedent`，并在 `fork-5` 的建议（rec）中引用； 考虑到并排除了 `T1158` — 情况不同（`run-scoped subagent` 权限与针对已保留受保护路径的常设权限，所以它既不解决也不被省略）

`confirmed` | [F3] 每轮启动前核对驱动文件 `MANIFEST`，对不上就拒跑 — 开放取舍，可逆，推荐每轮核对拒跑 | `uncovered`；无 | 领域：`engineering/verification`，`runtime`，`scope`。没有活跃 `precedent` 解决对改进循环（improve-round）驱动文件进行每轮 `sha256` 完整性检查，或者在不匹配时拒绝运行的问题； `T988` — `run-manifest` 的 `dirty-flag` 记录 — 和 `T478` — 完整性检查跳过的缺陷留作未修复 — 是不同的机制，在各自的情况下，`user` 没有做出与每轮驱动程序完整性检查相关的选择； 该决策是可逆的，无需 `user` 回复，按计划进行

`confirmed` | [F4] 驱动批次的安装做成入口脚本 `driver-batch-install.sh`，还是继续手工按安装记录做 — 开放取舍，可逆，推荐入口脚本 | `uncovered`；无 | 领域：`engineering/code-design`。没有活跃的 `precedent` 解决将重复执行两次的手动安装过程转换为带有预检查和停止检查的入口脚本的问题； `T649` — 通过每次运行 `uv sync` 而非受保护的部署设计 — 是关于 `venv` 漂移机制的选择，而不是使手动程序可重复； `T423`、`T1102`、`T1206` 考虑到并排除 — `ship-an-estimation-script`、`--help` 列表、`CLI` 选项形状，没有与种子匹配的情况； 计划反而基于编码原则 `Recipes are executable`（`prompts/task_base.md`），这不是一个偏好行（taste row）； 可逆，无需 `user` 回复

`RESULT`：通过
