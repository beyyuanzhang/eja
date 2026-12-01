# eja Host Protocol v3

`eja-host` 是 eja 的运行宿主，通过标准输入输出或 Unix 域套接字与前端通信，两种传输均使用逐行 JSON。

## 启动方式

```sh
eja-host --data-dir "<data_dir>"
eja-host --daemon --data-dir "<data_dir>"
```

默认数据目录为 `~/Library/Application Support/eja/`。启用 `--daemon` 时，宿主常驻后台并在内核目录监听 `0600` 权限的 Unix Domain Socket（`host.sock`），允许多个前端进程（macOS App、CLI 等）同时接入与断开而不中断宿主、守望或后台任务。

## 数据目录边界

- 内核与用户数据使用同级目录。数据目录名为 `eja` 时，内核目录为 `ai.eja.kernel`，其他目录名追加 `.kernel`。
- 内核目录保存 `subject.db`、`config.json`、HTTP MCP OAuth 凭证 `oauth.json`、单实例锁 `host.lock`（以及启用语义编码器时按需生成的衍生缓存 `memory.db`）。macOS Seatbelt 限制 Shell、exec 插件和 stdio MCP 进程访问该目录。
- `subject.db` 保存主体事实日志与宿主元数据。用户消息、普通唤醒与守望命中均按事实 ID 处理。命中时，宿主原子地写入世界观察并排入主动回合。回复与回合进度原子结算。
- 宿主在恢复时按照已保存的回合游标继续处理，将中断的执行记为未知。主体只接受 v4 日志格式。语义缓存会校验编码器与日志，失效时重建。
- `dispatch({title, goal, context?, max_steps?})` 派发独立后台任务，最多同时运行四个。任务 ID 对应派发动作的事实 ID。任务结算时，宿主把文字回执和触发主动回合的世界观察一起写入日志。宿主异常退出后，未结算任务在恢复时记为未知，由主对话获知中断。
- 模型默认看到的是历史工具动作与回执的简要事实。参数和原文仍可通过 `read` 读取。同一未完成回合在重试或重启后沿用首次处理的日志起点，按当前窗口预算保留本轮回执详情。
- 宿主通过同一个网关向模型和前端提供能力。宿主使用固定目录句柄读写 `capabilities.json` 和 `outputs/`，并在创建能力数据目录时拒绝沿路径跟随符号链接。能力数据目录是存储约定，进程访问范围由 OS 沙箱决定。关闭能力后，宿主在下一次执行前作废旧工具定义并拒绝该能力的新调用。前端自行决定交互方式，并通过宿主协议调用能力。
- macOS 的 `promote_tool({name, file, equals?, contains?, not_equals?})` 注册有固定名称的本地检查（至少提供 `equals`、`contains`、`not_equals` 之一）。规则按不可变名称独立持久保存，复用同名规则需要参数一致。宿主只读数据目录直属的普通文件，最多读取 4096 字节的 UTF-8 文本，忽略末尾换行后校验所有给定谓词。
- `wake({delay_seconds, reason, guard_tool, max_checks})` 可按间隔复查指定规则，默认最多 60 次。相同 `reason` 或相同 `guard_tool` 会覆盖旧预约；`delay_seconds: 0` 取消匹配预约。文件缺失或尚未匹配时，复查不写主体事实、不调用模型。读取出错时停止守望并报告错误。最多可同时保留 64 条待执行守望。省略 `guard_tool` 时仍是普通提醒。
- `keep({text, checker})` 可绑定检查规则。绑定后，`release({concern, witness_fact_id})` 要求引用当前挂念版本之后、由宿主记录的同一规则命中事实。通过校验的证据 ID 随 `Released` 事实一起写入。守望独立运行，需要停止时显式调用 `wake({delay_seconds: 0, reason, guard_tool})`。
- 模型回合至少需要 256 字节的上下文窗口。设置低于下限时，宿主保留待处理请求，并在设置恢复后继续处理。
- `search` 与相关学习回放共用本地向量检索。macOS 包自带默认模型，`eja_ONNX_MODEL_DIR` 可指定首选模型目录。模型、索引或向量查询不可用时使用关键词检索。
- 检索学习是普通用户回合的内建机制。模型可单独调用 `answer_with_receipt({text, receipt})` 结束回合，宿主验证该整数 ID 对应本回合检索已返回的已观测回执。候选线索必须来自首查事实，在两份独立回执的原快照和预算下提前召回目标，并保留首查的已观测回执。宿主用 `eja.recall` 的 `Acted/Returned` 提交更新。每个回合固定使用启动时可见的检索策略，更新从后续回合起生效。查询按忽略大小写、空白与标点后的文本共用策略。相同查询仅在学到的线索能保留原查询可见的已观测回执时采用它，并以 `used_cue` 标出线索；未能保留时，该版本在回合结束后以 `eja.recall` 的 `retired` 记录退回上一版本。
- 检索结果超出工具预算时按排序保留装得下的完整事实，并标记 `truncated`。检索仍受返回条数与字节预算限制，日志增长会改变同一线索的可见结果。
- `capabilities.json` 保存统一能力数组（内嵌默认常驻的 `builtin` `shell` 能力、自由实现的 `exec` 本地插件能力，以及 `stdio` / `http` MCP 能力），文件变更在运行期自动热加载。宿主在启动 `exec` 与 `stdio` 能力进程时注入 `EJA_CAPABILITY_ID`、`EJA_CAPABILITY_DATA_DIR`（即 `capabilities/<id>/data/`）与 `eja_DATA_DIR`。`exec` 插件通过 `stdin` 接收参数 JSON、向 `stdout` 输出结果文本（退出码 `0` 为 `Observed`，非 `0` 为 `Failed`），零协议框架绑定。HTTP 能力支持标准 MCP OAuth 2.1（RFC 9728 / RFC 8414 元数据发现、RFC 7591 动态客户端注册 + PKCE 本地回环回调，以及 RFC 8628 设备码授权流；要求预注册 Client ID 的服务可在能力键值中提供 `X-OAuth-Client-Id`）；OAuth Token 保存在内核目录 `oauth.json` 并由宿主自动注入与刷新，`capabilities.json` 无需保存明文 Token。
- `ui/` 保存用户空间前端源码，`ui/Sources/ejaClient` 归出厂应用所有并在更新时自动同步，`ui/libejaUI.dylib` 仅作为编译缓存。运行 `ui/apply.sh` 会生成 `ui/libejaUI.dylib`，eja 空闲时沿用当前数据目录重启，启动器加载新的动态库。应用更新时，启动器自动同步 `ejaClient` 并重编 `ui/`；重编失败、加载失败、上次启动异常退出或启动时按住 Option 键会回退到出厂界面，并将原因写入主体日志。
- 成功构建后，`ui/apply.sh` 会在本地 `ui/.versions/` 保存自定义界面源码 `Sources/ejaApp`。用 `ui/apply.sh --history` 列出版本，用 `ui/apply.sh --restore <版本>` 重新构建并恢复。恢复失败保留现有界面，恢复成功前也会保存当前源码草稿。

`exec` 插件可直接向 `stdout` 输出图像，MCP 服务可通过 `image` 内容块返回图像。JPEG、PNG、GIF 和 WebP 共用模型图像接口。图像只发给收到该工具回执的下一步模型请求。主体日志只保存文字回执，模型请求会用 `images_omitted` 表明超出窗口而省略的图像数。

`stdio` 和 Streamable HTTP MCP 服务须支持 `2026-07-28`。同一 MCP 连接同时处理一个调用。连接繁忙时，新的调用会立即返回失败，其它连接和对话可继续。OpenAI 和 Anthropic 官方端点的提示缓存参数由 Provider 适配器设置。

前端与 `eja-host` 使用同一构建的协议 v3，不做旧版本兼容。

## 输入指令（Frontend -> Host，每行一条 JSON）

- 发送消息 `{"cmd":"send","text":"你好"}`
  回合进行中发送的消息立即写入日志并推送状态快照，当前回合结束后按顺序触发新回合。
- 中止当前回合 `{"cmd":"cancel"}`。宿主立即终止进行中的模型流、本地进程与 MCP 等待，被中断的工具回执记为未知，当前回合不回复且不重试。空闲时忽略。
- 保存配置 `{"cmd":"save_config","id":"请求标识","config":{...}}`。各配置域可单独更新。带 `id` 时，保存后的状态快照会带回 `save_id`。空 `api_key` 只复用当前数据目录下同一 Provider ID、接口类型及 API 根地址的密钥。
- 测试 Provider `{"cmd":"test_provider","id":"openai","provider":{...},"model":"gpt-4o"}`。密钥复用规则与保存配置一致。
- 获取模型列表 `{"cmd":"list_models","id":"请求标识","provider":{...}}`。由宿主按当前数据目录和 Provider 配置请求。
- 发起 HTTP 能力 OAuth 授权 `{"cmd":"oauth_capability","id":"github"}`
- 立即重载能力 `{"cmd":"reload_capabilities"}`
- 调用能力 `{"cmd":"call_capability","id":"请求标识","capability":"cap.example","input":{...}}`。前端与模型共用宿主同一能力门禁与执行器；不写入主体事实日志，能力关闭时返回失败。
- 加载更早历史 `{"cmd":"history","before":120,"limit":80}`。返回 ID 小于 `before` 的至多 `limit` 条流条目，`limit` 默认 80、上限 200。
- 取消定时唤醒 `{"cmd":"dismiss_wake","id":"w-1"}`。宿主删除该唤醒并记录一条 `world` 通知，不触发回合，随后推送状态快照。
- 中止后台任务 `{"cmd":"cancel_aja","id":1}`。中止指定运行中的后台执行体 `aja`。
- 关闭守护进程 `{"cmd":"shutdown"}`。宿主中止在途执行并退出。更新应用时传入 `"if_idle":true`，宿主仅在没有活跃回合、后台任务或前端能力调用时退出，否则向请求者返回 `shutdown_blocked`。
- 记录自定义界面回退 `{"cmd":"ui_fallback","reason":"..."}`。前端连入已有守护进程后使用，宿主记录世界观察。

## 输出事件（Host -> Frontend，每行一条 JSON）

历史分页、配置保存回执、Provider 测试与模型列表、能力调用结果发送给发起请求的客户端。普通状态快照和任务进度向已同步的客户端广播。

- 状态快照 `{"event":"state","protocol_version":3,"kernel_version":"1.0.12","resources_dir":"...","status":"idle","status_detail":"在线","data_dir":"...","configured":true,"config":{...},"capability_statuses":[...],"stream":[...],"concerns":[...],"wakes":[...],"ajas":[...]}`
  `config.providers[].api_key` 始终为空字符串，`has_api_key` 表示是否已保存密钥。工具事件可附带 `outcome_status`、原始回执 ID `receipt_id` 与 `truncated`，这些字段由事实日志生成。`wakes[]` 可附带 `guard`，其中 `checker` 为规则名，`remaining` 为剩余检查次数。
- 历史分页 `{"event":"history","items":[...],"more":true}`。`items` 与 `stream` 条目格式相同，`more` 表示是否还有更早的日志。
- 回合内活动 `{"event":"activity","status_detail":"执行 Shell"}`。回合开始和结束仍发送状态快照。
- 流式文本增量 `{"event":"delta","text":"..."}`。用户回合中模型生成文本时实时推送增量，转入工具调用（`activity`）或回合结算（`state`）时收束。
- 单实例冲突 `{"event":"already_running","ui_pid":12345}`（同一数据目录已有运行中的 `eja-host` 时立即发出并退出，前端可激活已有实例后退出自身）
- Provider 测试结果 `{"event":"provider_test","id":"openai","ok":true,"message":"..."}`
- 模型列表 `{"event":"provider_models","id":"请求标识","models":["..."]}`。请求失败时返回 `error` 字段。
- 能力调用结果 `{"event":"capability_result","id":"请求标识","capability":"cap.example","ok":true,"output":"..."}`。失败时 `ok` 为 `false` 并返回 `error` 字段。
- 能力变更通知 `{"event":"capability_changed","id":"example","capability":"cap.example"}`。非 `shell` 能力在模型回合成功执行后广播，供任意前端按需刷新（前端主动发起的 `call_capability` 仅返回 `capability_result`，避免只读查询触发刷新回环）。
- 后台任务状态更新 `{"event":"aja_update","aja":{"id":1,"title":"...","goal":"...","status":"running","detail":"执行 Shell (2/24)","step":2,"max_steps":24,"started_at":...}}`。后台执行体 `aja` 进度变更或结束时实时广播。
- 后台任务移出近期列表 `{"event":"aja_update_removed","aja_id":1}`。完整结果仍可从事实日志读取。
- 系统通知 `{"event":"notify","title":"eja","body":"..."}`
- 错误提示 `{"event":"error","message":"..."}`
