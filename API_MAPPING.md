# QBridge 接口与消息对照表

本文说明 QBridge 对外提供的 OneBot v11 能力，以及这些能力如何映射到 QQ 官方机器人 API v2。

## 1. 标识与状态

- 对外 `user_id`、`group_id`、`message_id` 均为本地数字 ID；事件的 `qq` 扩展字段保留 QQ OpenID 和官方消息 ID。
- `self_id` 来自顶层 `self_id` 配置。
- 用户编号与群编号各自唯一；同一用户的私聊与群成员 OpenID 相同时共用一个用户编号。每个数据库绑定一个 `app_id`。
- `[identity].mode` 默认为 `hash`，按应用、身份类型和 OpenID 计算确定性编号，发生冲突时报错；`sequence` 从已分配的最大自动编号递增并跳过已占用编号。两种模式均保留 `self_id` 供机器人使用。
- `mappings.toml` 中的自定义编号优先生效。服务启动或调用 `set_restart` 时加载全量映射；通过 Web 面板或内置指令修改时仅更新目标 OpenID 并立即生效。如需更改 `mode`、`salt` 或 `bits`，需[使用新数据库](README.md#数据库)。
- Web 管理接口以十进制字符串返回 `self_id` 和映射编号，也接受 JSON 整数输入。OneBot v11 接口仍使用 JSON 数字，JavaScript 客户端建议保持 `bits = 52`。
- 本地 `message_id` 为 int32。引用、被动回复和撤回按消息所属会话的 OpenID 定位。`get_msg` 按当前生效的编号映射重建 OneBot 事件（含发送者、群号及提及目标）。`delete_msg` 根据本地 `message_id` 查出 QQ 官方消息 ID 与会话 OpenID 后发起撤回。

## 2. 动作

### 2.1 标准动作

OneBot v11 共 38 个标准动作，QBridge 已实现 22 个标准动作及 `.handle_quick_operation`；其余 16 个未实现标准动作统一返回 `UNSUPPORTED_ACTION`（retcode 100，见第 9 节），不会返回伪造的成功结果。

| 动作 | 说明 |
| --- | --- |
| `send_private_msg` | 单聊发送；`user_id` 必填 |
| `send_group_msg` | 群聊发送；`group_id` 必填 |
| `send_msg` | 按 `message_type` 或传入的 `group_id` / `user_id` 选择场景 |
| `delete_msg` | 撤回机器人消息；群聊中可撤回已缓存的群成员消息（需机器人具备对应权限） |
| `get_msg` | 从本地缓存还原 OneBot 事件并使用当前生效编号；过期或不存在返回 `MESSAGE_NOT_CACHED` |
| `get_image` | 仅查询入站消息缓存中的图片 URL，不下载文件 |
| `get_stranger_info` | 优先返回未过期且含昵称的本地资料；未命中或 `no_cache=true` 时查询 `GET /v2/users/{user_openid}/info`，失败返回 QQ 错误 |
| `get_friend_list` | 按当前 `user_id` 升序返回收到过私聊消息的用户；昵称取未过期资料，备注固定为 `""` |
| `get_group_info` | 调用 QQ 群信息接口 |
| `get_group_list` | 枚举本地已知群并以有界并发查询 QQ 群名和人数；跳过 QQ 返回 HTTP 404 的群，权限及其他错误原样返回 |
| `get_group_member_info` | 允许缓存时优先读本群未过期资料；未命中或 `no_cache=true` 时查 QQ，失败时回退至本群已有缓存，无缓存时返回 QQ 错误 |
| `get_group_member_list` | 按 QQ `next_cursor` 翻页拉取；完整成功时按 QQ 顺序返回并校准本群名单，中途失败时合并已验证前序页并按当前 `user_id` 升序返回本群缓存（含过期资料） |
| `set_group_ban` | 群成员禁言；`duration` 单位为秒，`0` 表示解除禁言 |
| `set_group_kick` | 移出群成员；`reject_add_request` 或 `add_blacklist` 为真时同步加入群黑名单 |
| `set_group_add_request` | 仅支持 `sub_type=add`；原样回传由 QBridge 生成的 `flag` |
| `get_login_info` | 返回配置的 `self_id` 与机器人昵称（Gateway 来自 `READY`，Webhook 启动时后台自动同步 `GET /users/@me`，未同步完成时首次调用按需拉取） |
| `get_status` | `online`/`good` 反映 QQ 事件源连接状态；`identity` 返回映射与资料统计；`event_delivery` 返回 HTTP POST 上报状态（见第 7 节） |
| `get_version_info` | 返回 `app_name="qbridge"`、`app_version`、`protocol_version="v11"` |
| `can_send_image` | 固定返回 `{"yes": true}` |
| `can_send_record` | 固定返回 `{"yes": true}` |
| `clean_cache` | 清理过期消息、过期个人资料及其他到期缓存；过期群成员资料继续保留用于失败回退 |
| `set_restart` | 进程内重启桥接服务（非重启操作系统进程）；`delay` 单位为毫秒；受理后返回 `async` |
| `.handle_quick_operation` | 先展开并校验全部动作，再按展开顺序依次执行 |

### 2.2 扩展动作

| 动作 | 说明 |
| --- | --- |
| `send_to_group` | `send_group_msg` 兼容别名 |
| `send_private_msg_wakeup` | 单聊互动召回消息（等价于 `send_private_msg` 附加 `[CQ:wakeup]`） |
| `send_private_forward_msg` | 合并转发（单聊）；`messages` 为 node 数组，渲染为一条 Markdown |
| `send_group_forward_msg` | 合并转发（群聊）；同上 |
| `send_forward_msg` | 合并转发；按 `message_type` 或 `group_id`/`user_id` 选择场景 |
| `delete_group_msg` | 撤回已缓存的群聊消息（可选传 `group_id` 校验归属） |
| `put_interaction` | 回应按钮互动事件；参数 `interaction_id`、`code` |
| `get_group_ban` | 查询群禁言列表，并将成员 OpenID 映射为本地 `user_id` |
| `get_group_join_request_list` | 拉取入群申请列表，每项附带的 `flag` 可直接传给 `set_group_add_request` |
| `get_group_bot_state` | 查询机器人在群内的角色、推送设置和入群时间 |
| `get_group_member_blacklist` | 分页查询群黑名单 |
| `set_group_member_blacklist` | 群黑名单增删；`op=add/del`，单次 1–20 人 |
| `get_avatar` | 按本地 `user_id` 解析 OpenID，返回 QQ 头像直链 |
| `get_robot_share_link` | 生成机器人资料页分享链接 |
| `join_approval_strategy_create` / `join_approval_strategy_list` / `join_approval_strategy_update` / `join_approval_strategy_execute` / `join_approval_strategy_whitelist` / `join_approval_strategy_delete` | 入群自动审批策略管理（创建、查询、修改、执行、白名单、删除） |
| `get_custom_menu` / `set_custom_menu` | 单聊自定义菜单读取与覆盖设置 |
| `get_panel_list` / `create_panel` / `get_panel` / `set_panel` / `delete_panel` / `set_panel_target` | 指令面板管理；`get_panel_list` 必传 `scope`（如 `c2c`、`group` 等） |
| `get_media_image_list` / `upload_media_image` / `delete_media_image` | Markdown 图片素材分页查询、上传（支持 HTTP(S) URL、`base64://`、`file://`）与删除 |

### 2.3 动作后缀

- `_async`：入队后立即返回 `status = "async"`、`retcode = 1`、`data = null`，由后台并发执行（并发上限 16）。
- `_rate_limited`：入队后立即返回 `status = "async"`、`retcode = 1`、`data = null`，由单个任务按 `limits.rate_limit_ms` 间隔串行执行。
- 两者均使用有界队列（容量由 `limits.queue_capacity` 控制），队满返回 `QUEUE_FULL`（retcode 102）。

### 2.4 发送参数

| 参数 | 说明 |
| --- | --- |
| `message` | CQ 码字符串、消息段数组或单个消息段对象 |
| `auto_escape` | 为真时将字符串整体作为纯文本发送，不解析 CQ 码 |
| `echo` | 任意 JSON 值，原样回传（显式传入 `null` 时同样返回 `"echo": null`） |
| `active` | 扩展参数；为真时省略被动回复上下文，按主动消息发送 |

### 2.5 资料响应字段

- `get_stranger_info`：返回 `user_id`、`nickname`、`sex`、`age`。未知昵称为 `""`，`sex` 固定为 `"unknown"`，`age` 固定为 `0`。
- `get_friend_list`：每项包含 `user_id`、`nickname`、`remark`。无未过期昵称时返回 `""`，`remark` 固定为 `""`。
- `get_group_member_info` / `get_group_member_list`：每项包含 15 个标准字段：`group_id` 与 `user_id` 取当前生效编号；`nickname`、`card`、`area`、`level`、`title` 未知时为 `""`；`role` 默认 `"member"`；`sex` 固定 `"unknown"`；`age`、`join_time`、`last_sent_time`、`title_expire_time` 未知时为 `0`；`unfriendly` 与 `card_changeable` 固定 `false`。时间字段为 int32 Unix 秒，越界时返回 `0`。

上述四个资料动作无论缓存命中、查询 QQ 还是失败回退，均返回统一的响应结构。

## 3. 消息段

| 段 | 发送支持 | 说明 |
| --- | --- | --- |
| `text` | 支持 | 多个文本段顺序拼接 |
| `at` | 仅群聊 | 指定成员时，整条群消息自动转为 Markdown（`msg_type=2`），使用 `<qqbot-at-user id="member_openid" />`。`qq=all` 使用 `<qqbot-at-everyone />`，单独或仅配文本时发 `msg_type=0`，与成员提及或图片同发时发 `msg_type=2`。`@全体` 要求机器人为群管理员，每群每日限 1 次。单聊使用 `at` 返回 `UNSUPPORTED_SEGMENT` |
| `image` | 支持多张 | 支持 HTTP(S) URL、`base64://`、`file://`。纯单图和首图带配文使用富媒体（`msg_type=7`）；文字在图前、多图或群聊 `at` 配图使用 Markdown（`msg_type=2`） |
| `record` | 单个 | 支持 HTTP(S) URL、`base64://`、`file://`；使用富媒体（`msg_type=7`，QQ 文件类型 3=语音） |
| `video` | 单个 | 支持 HTTP(S) URL、`base64://`、`file://`；使用富媒体（`msg_type=7`，QQ 文件类型 2=视频） |
| `file` | 单个 | 支持 HTTP(S) URL、`base64://`、`file://`；使用富媒体（`msg_type=7`，QQ 文件类型 4=文件），`name` 可覆盖文件名 |
| `card` | 单个 | 图文卡片（`msg_type=8`，群聊与单聊均支持）；需传 `pic`（或 `pic_url`）和 `url` |
| `ark` | 单个 | Ark 模板卡片（`msg_type=3`）；需传正整数 `template_id` 与可选 `kv` 数组（支持 JSON 字符串） |
| `input_notify` | 单个（仅单聊） | 单聊输入状态（`msg_type=6`）；`type` 默认 `1`，`second` 默认 `60`；不写入消息缓存，成功返回 `message_id=0` |
| `active` | 修饰段 | 主动发送标记（等价于动作参数 `active=true`），省略被动回复上下文 |
| `wakeup` | 修饰段（仅单聊） | 单聊互动召回；设置 `is_wakeup=true`，仅允许用于单聊 |
| `stream` | 单个（仅单聊） | 单聊流式消息 `type=start/mid/finish`，按用户串行发送；`start` 自动消耗被动回复上下文（无可用上下文时报错，不降级主动发送），`mid`/`finish` 复用同一 `msg_id`/`msg_seq` 和 `stream_msg_id` 并刷新本地缓存全文；空闲超过 `cache.stream_ttl_secs` 后自动过期清理 |
| `avatar` | 内容展开 | 按 `user_id` 展开为 QQ 头像直链 |
| `group_info` | 内容展开（仅群聊） | 按 `group_id` 展开群信息；`field` 支持 `group_name`（默认）、`group_brief`、`member_count`、`json` |
| `member` | 动作标记 | 群成员事件回复标记；发送前移除，不进入正文 |
| `set_group` | 动作码 | `action` 支持 `ban`、`kick`、`add_request`、`blacklist_add`、`blacklist_del`、`strategy_execute`、`strategy_delete`。先完成校验和消息准备，再按顺序执行动作并从正文移除这些段；若后续 QQ 调用失败，已执行的动作不回滚 |
| `reply` | 支持 | 引用入站消息时使用 `msg_idx`，引用机器人消息时使用发送响应的 `ext_info.ref_idx` |
| `markdown` | 支持 | 传入正文 `content` 或模板 `custom_template_id` + `params` |
| `keyboard` | 支持 | 传入模板 `id` 或自定义 `content`；必须搭配 `markdown`；最多 5 行、每行最多 5 个按钮；`permission.specify_user_ids` 中的本地数字 ID 会自动转为 OpenID |
| `node` | 支持 | 纯 `node` 消息或合并转发扩展动作，统一渲染为一条 Markdown |
| `face` | 文本回退 | 存在非空 `raw.faceText` 时作为普通文本发送并合并相邻文本；无可用文本时丢弃该表情、继续发送其余内容并记录 WARN。若过滤后正文为空则返回 `UNSUPPORTED_SEGMENT`（仅剩合法 `set_group` 动作时仍执行动作） |
| `tts` / `share` / `music` / `xml` / `json` | 不支持 | 返回 `UNSUPPORTED_SEGMENT`；QQ 官方无对应通用消息类型，不用文本伪造 |

### 组合与体积规则

- **Markdown 图文**：群聊和单聊的自动 Markdown 图文按段顺序渲染，支持 `reply`。公网外链保留原 URL（探测到宽高时附带尺寸，否则省略）；回环地址、私网 IP、`localhost`、`[image_download].force_upload_domains` 匹配的域名以及本地图片上传为 `qqbot-media://` 素材（每张上限 10 MB）。待上传的远程图片超限时原位替换为 `[图片过大]`（后续仍有正文时换行）。`image` 段的 `base64://` 输入上限为 5 MiB。
- **单媒体限制**：`record`、`video`、`file` 每条消息只能包含一个，可附普通文本；与 `at`、图片或其他媒体段混排返回 `UNSUPPORTED_MESSAGE_COMBINATION`。
- **群成员提及开关**：`[qq].group_member_mentions` 默认开启。关闭后，发送含指定成员 `at` 段的群消息（含 `at_sender=true` 的群快速回复）返回 `UNSUPPORTED_SEGMENT`；`qq=all` 不受影响。
- **群快速回复与表情过滤**：群快速回复会在自动添加发送者 `@` 之前判断过滤无文字表情后的正文是否可发；若回复仅含无可用文字的表情，返回 `UNSUPPORTED_SEGMENT`。
- **自动 Markdown 转义**：自动转为 Markdown 时会合并相邻 `text` 段，将连续可见 ASCII 中带协议的 HTTP(S) 网址转为链接，并转义与 Markdown 语法冲突的特殊字符以保持纯文本语义。
- **显式 Markdown**：显式 `markdown` 正文中的 HTTP(S) 图片沿用同一套外链、素材上传与超限替换规则；普通超链接、代码和已有 `qqbot-media://` 引用原样保留。显式 `markdown` 段不可与独立的 `text` 或媒体段混排（返回 `UNSUPPORTED_MESSAGE_COMBINATION`）。
- **互斥规则**：`keyboard` 必须与 `markdown` 同时出现；`reply` 不能与 `active=true`、`wakeup` 或 `stream` 同时使用。
- **富媒体上传**：富媒体消息先上传（`srv_send_msg=false`），成功后再预留被动回复上下文并发送，上传失败不消耗被动序号。远程整图下载上限 20 MB；本地媒体上限 200 MiB，不超过 5 MiB 走 Base64 直传，超出部分走 QQ 分片上传（按平台返回并发度分片，遇到网络错误、429、5xx 等临时错误时退避重试）。富媒体远程图片超限时，纯单图返回 `1400 / BAD_PARAMETER`，首图带配文改为发送带 `[图片过大]` 的普通文本。
- **媒体段选项**：忽略 `cache`、`proxy`、`timeout`；`type=flash`、`magic=true` 等改变展示语义的选项返回 `UNSUPPORTED_SEGMENT_OPTION`。

## 4. 被动回复与引用

| 场景 | 行为 |
| --- | --- |
| 普通发送 | 从同会话未过期且有剩余额度的入站消息池按最早优先（FIFO）取 `d.id` 和下一个 `msg_seq`；群聊先轮转消耗各消息的前 5 次，再按最早顺序使用第 6–50 次 |
| `reply.id` 指向入站消息 | 优先使用该消息的被动上下文（有 `msg_idx` 时附加原生引用）；若该消息已过期或额满，则从同会话池中借用最早一条可用消息作被动上下文 |
| `reply.id` 指向机器人消息 | 引用索引使用缓存中的 `ext_info.ref_idx`，被动上下文从入站消息池按 FIFO 取最早一条 |
| `reply.id` 指向引用快照还原的消息 | 返回 `111 QUOTE_REFERENCE_UNAVAILABLE` |
| `active=true` | 省略 `msg_id`/`msg_seq`，不占用被动序号 |
| 无可用入站上下文或被动回复被 QQ 拒绝 | 普通消息记录 WARN 后自动切换至池中下一条可用入站消息（最多尝试 3 条）或降级为主动消息发送（省略 `msg_id`/`msg_seq` 与引用）；单聊流式消息不降级，直接返回 `REPLY_CONTEXT_UNAVAILABLE` / `REPLY_LIMIT_EXCEEDED`（111） |

- **被动窗口与额度**：群聊和单聊被动窗口均为 3600 秒（60 分钟）；群聊普通群每条入站消息最多 5 次、机器人开发者为该群群主或管理员时最多 50 次；单聊每条最多 4 次。
- **失败处理**：预留序号后若发送失败不回收序号；仅在 QQ 明确返回被动回复失效/超限类 4xx 时将该条消息标记为耗尽，并切换至下一条可用入站消息或降级为主动消息；发送结果未知时不自动重试。入站消息缺少 `msg_idx` 时仅使用被动上下文，不保证原生引用展示，并记录 WARN。

## 5. 合并转发

`send_private_forward_msg`、`send_group_forward_msg`、`send_forward_msg` 以及普通发送中的纯 `node` 消息，均渲染为一条 QQ 自定义 Markdown。

- 节点正文按原顺序展开，相邻节点间以独占一行的 `-----` 分隔；缓存引用节点读取原消息正文，嵌套节点沿用相同格式。
- 渲染时忽略节点正文内的 `reply` 段，并跳过因此变空的节点；整份转发无有效内容时返回参数错误。普通 `send_msg` 中与 `node` 并列的 `reply` 可为整条转发附加引用。
- 自定义、嵌套和缓存引用节点均遵循 `face` 的文本回退规则；因表情过滤变空的节点会从转发正文与出站缓存中移除，整份转发因此为空时返回 `UNSUPPORTED_SEGMENT`。
- 节点文本使用与自动 Markdown 相同的转义与网址识别规则。
- 节点中的 `at` 渲染为纯文本（`at(all)` 显示为 `@全体成员`）。引用节点按原消息会话查资料，自定义节点按发送目标查资料，嵌套节点沿用当前会话；群聊依次取本地群名片、昵称、ID，私聊依次取本地昵称、ID（允许读取仍存留在库中的过期资料，缺失时直接使用 ID）。
- 自定义节点接受 OB11 作者字段 `user_id`/`uin` 与 `nickname`/`name`，但发送时静默忽略，`get_msg` 回读时亦不包含。
- 支持自定义节点、本地缓存引用节点、嵌套节点，以及 HTTP(S) URL、本地文件和 Base64 图片（沿用 Markdown 外链与素材规则，单条转发内相同 URL 共享解析结果）。
- 缓存引用节点中的图片仅支持远程 HTTP(S) URL 或已有 QQ 素材引用，否则返回 `UNSUPPORTED_FORWARD_MEDIA`；节点内语音、视频等不支持的段返回 `UNSUPPORTED_SEGMENT`。
- QQ 未提供强制客户端折叠接口，是否折叠由客户端自行决定。

## 6. 事件

| QQ 事件 | OB11 事件 |
| --- | --- |
| `C2C_MESSAGE_CREATE` | `message` / `message_type=private` |
| `GROUP_AT_MESSAGE_CREATE`、`GROUP_MESSAGE_CREATE` | `message` / `message_type=group` |
| `FRIEND_ADD`、`FRIEND_DEL` | `notice` / `friend_add`、`friend_decrease` |
| `GROUP_ADD_ROBOT`、`GROUP_DEL_ROBOT` | `notice` / `group_increase`（`invite`）、`group_decrease`（`kick_me`） |
| `GROUP_MSG_RECEIVE`、`GROUP_MSG_REJECT` | `notice` / `group_receive`、`group_reject` |
| `GROUP_MEMBER_ADD` | `notice` / `group_increase`（`approve`） |
| `GROUP_MEMBER_REMOVE` | `notice` / `group_decrease`（载荷无操作者时为 `leave`，带 `op_member_openid` 时为 `kick`） |
| `GROUP_JOIN_REQUEST` | `request` / `group`（`sub_type=add`） |
| `C2C_MSG_RECEIVE`、`C2C_MSG_REJECT` | `notice` / `c2c_msg_receive`、`c2c_msg_reject` |
| `INTERACTION_CREATE` | `notice` / `interaction`（`sub_type=button`） |

### 入站转换与缓存规则

- **附件**：按 MIME 类型转为 `image`、`record`、`video`；其余类型转为 `qq_attachment` 扩展段。
- **表情**：非零 `faceId` 的 QQ 表情转为 `face` 段，`id` 为原始数字串，`raw` 包含整数 `faceIndex`、字符串 `faceText`（QQ 表情名称加 `/` 前缀，无法解析时为 `""` 并记录 WARN）和整数 `faceType`。`CQ:face` 的 `raw` 参数为按 CQ 规则转义的紧凑 JSON，解析失败时忽略并记录 WARN。类型 `6` 的占位标签会被移除，自定义表情按图片附件处理；空或全零 ID 的其他表情取 `ext` 的非空 `text` 作为纯文本合并，解析失败时记录 WARN 并保留原标签。实时事件、`get_msg` 与引用快照使用同一解析规则。
- **引用还原**：入站消息含非空 `ref_msg_idx` 时，移除 QQ 在引用正文前额外添加的一个半角空格，优先匹配同会话内未过期的真实消息（同索引多条时取本地 ID 最大者），其次复用同索引的有效还原消息，并在消息段首位生成 `reply`。本地缓存无匹配时，从 `qq.data.msg_elements` 取首个 `msg_idx` 精确匹配且可还原内容的元素，按顺序提取带 URL 的图片与非空文本创建还原消息（`get_msg` 回读时亦可补建）。`get_msg` 读取还原消息时，`time` 为快照创建时间，`user_id` 与 `sender.user_id` 均为 `0`；其中的图片可通过 `get_image` 查询，合并转发可通过 `node.id` 展开；撤回返回 `113 MESSAGE_NOT_OWNED`，用作快速操作上下文返回 `111 REPLY_CONTEXT_UNAVAILABLE`。
- **提及与 `to_me`**：入站消息附带 `to_me` 布尔字段。私聊和 `GROUP_AT_MESSAGE_CREATE` 恒为 `true`，`GROUP_MESSAGE_CREATE` 在正文提及机器人时为 `true`。群消息将 `<qqbot-at-user id="member_openid" />`、`<qqbot-at-everyone />`、`<@openid>`、`<@!openid>` 转为 OB11 `at` 段（提及机器人自身映射为 `self_id`）。开启 `[qq].prepend_self_mention_on_group_at` 后，`GROUP_AT_MESSAGE_CREATE` 会在正文前补 `at(self_id)` 和一个半角空格（有 `reply` 时补在其后）。
- **资料更新**：私聊消息更新用户资料缓存；群消息按群与成员 OpenID 更新群成员资料缓存（`member_nickname` 对应群名片 `card`，消息时间更新为最近发言时间）；携带资料的提及仅更新被提及对象自身。成员退群时移除其群资料，机器人离群时清理该群全部成员资料。
- **`qq` 扩展字段**：保留官方消息 ID、作者、`message_scene` 及事件数据。本地缓存保留原始事件中的 `is_you` 以便识别对机器人的提及，对外事件省略该字段。
- **群成员与入群申请**：需订阅 Gateway intent `group_member`（`1<<24`）。入群申请 `flag` 格式为 `qq_group:{group_id}:{user_id}:{join_request_id}`，可直接回传 `set_group_add_request`。官方 `GROUP_MEMBER_ADD`/`GROUP_MEMBER_REMOVE` 事件载荷默认不含操作者，此时 `operator_id` 为 `null` 且退出子类型为 `leave`；仅当平台额外携带 `op_member_openid` 时才映射操作者及 `kick`。
- **缓存隔离**：本地分别缓存入站消息（原始 QQ 事件体）、机器人发送消息（OneBot 消息段）与引用快照还原消息（OneBot 消息段）。被动回复池仅使用入站消息；合并转发引用节点与 `get_msg` 共用回读逻辑。

### 事件源可靠性

- **错误处理**：无效事件记录 WARN 后跳过；数据库访问失败时按 100 / 200 / 400 / 800 ms 退避重试（不重发内置指令回复），仍失败则停止服务且不确认该事件及后续事件。
- **Gateway**：启动时优先请求 `/gateway/bot` 获取地址、推荐分片数与并发限额（不可用时回退 `/gateway`），支持 `qq.shards` 配置为 `"auto"`、总分片数 `N` 或单分片 `[id, count]`。各分片独立持久化连续处理完成的 Resume 检查点；普通消息与待投递记录在同一 SQLite 事务中写入，重启后即使 Resume 重放触发消息去重，仍会补投未完成的待投递记录。
- **Webhook**：先验签再解析正文，签名时间允许比服务器时间早 5 分钟或晚 30 秒。新事件写入 SQLite 后即返回 HTTP `200` 与 `{"op":12}`；写入失败或待处理事件数达到 `limits.queue_capacity` 时返回 `503`。按非空事件 ID 去重至处理完成后 330 秒；确认接收不代表已完成下游上报，重启后会继续处理未完成事件。

## 7. 传输

| 传输 | 行为 |
| --- | --- |
| HTTP API | `/{action}` 与 `/{action}/`；参数支持 query、JSON 或表单；业务失败仍返回 HTTP 200 |
| 正向 WebSocket | `/`（通用）、`/api`（仅动作）、`/event`（仅事件）；建连时发送 lifecycle `connect` |
| 反向 WebSocket | 携带 `X-Self-ID`、`X-Client-Role`（配置 `access_token` 时附 `Authorization: Bearer`）；建连时发送 lifecycle `connect`，断线按 `reconnect_ms` 重连 |
| HTTP POST | 每个目标地址独立发送；失败最多重试 3 次（间隔 1s、2s、4s） |
| 心跳 | `heartbeat_ms > 0` 时按间隔广播 `meta_event` heartbeat |

四种下游传输默认全部禁用，可按需启用任意组合。仅启用反向 WebSocket 或 HTTP POST 时，无需开启 HTTP API 或正向 WebSocket 监听。

### HTTP 状态码

| 状态码 | 场景 |
| --- | --- |
| 200 | 动作成功或业务失败 |
| 400 | JSON 解析失败、POST JSON 请求体不是对象、请求体读取异常或 WebSocket 升级请求无效 |
| 401 | 配置了 `access_token` 但请求未提供 |
| 403 | `access_token` 不匹配 |
| 404 | 未知路径 |
| 405 | HTTP 方法不允许 |
| 406 | POST 的 `Content-Type` 既不是 `application/json` 也不是 `application/x-www-form-urlencoded` |
| 408 | 15 秒内未读完已鉴权的 POST 请求体 |
| 413 | 请求体超过 `limits.max_body_bytes` |

### WebSocket 与 HTTP POST 投递细节

WebSocket 请求格式：

```json
{"action": "send_group_msg", "params": {"group_id": 1, "message": "hi"}, "echo": 1}
```

- 单条 WebSocket 连接最多并发执行 64 个动作请求；事件广播消费落后时断开该连接并记录原因。有订阅者时，消息写入广播队列即视为已投递，不代表客户端已处理完毕。
- HTTP POST 上报 JSON，请求头含 `X-Self-ID`，配置 `secret` 时附带 `X-Signature: sha1=<hex>`；仅在收到 `2xx` 后执行响应体中的快速操作（消息回复与群成员操作绑定原始入站消息的 OpenID）。超时重试或进程在记录投递结果前退出时可能重复上报。
- HTTP POST 按目标地址持久化普通消息的上报进度，收到 `2xx`、重试耗尽或消息过期后停止发送。每批最多读取 8 条消息，每上报 2 条消息或间隔 2 秒穿插处理 1 条内存队列中的通知或心跳，并分批刷盘确认进度；两类事件不保证严格顺序，进程退出时内存队列中的通知/心跳可能丢失。

### HTTP POST 上报状态

`get_status` 的 `event_delivery.http_post` 汇总各目标的上报状态，`targets` 按配置顺序列出明细（`index` 从 `0` 开始，不含 URL 与密钥）：

| 字段 | 含义 |
| --- | --- |
| `queued` | 内存队列中等待发送的事件数（不含发送中） |
| `persistent_pending` | SQLite 中未过期的待上报消息数（含发送中，按地址分别计数） |
| `oldest_wait_secs` | 待上报消息的最长等待秒数，无积压时为 `0` |
| `queue_rejected` | 本次启动以来内存队列拒收事件的次数 |
| `retry_exhausted` | 本次启动以来重试耗尽仍失败的次数 |

数据库统计不可用时，`persistent_pending` 与 `oldest_wait_secs` 返回 `null`。

## 8. 错误码

| retcode | reason |
| --- | --- |
| 1400 | `BAD_PARAMETER` |
| 1404 | `UNKNOWN_ACTION` |
| 100 | `UNSUPPORTED_ACTION`、`UNSUPPORTED_SEGMENT`、`UNSUPPORTED_MESSAGE_COMBINATION`、`UNSUPPORTED_SEGMENT_OPTION`、`UNSUPPORTED_FORWARD_MEDIA` |
| 101 | `MESSAGE_NOT_CACHED`、`MEDIA_NOT_FOUND`、`UNKNOWN_TARGET` |
| 102 | `QUEUE_FULL` |
| 103 | `SHUTTING_DOWN` |
| 106 | `MESSAGE_ID_EXHAUSTED` |
| 110 | `STORAGE_ERROR` |
| 111 | `REPLY_CONTEXT_UNAVAILABLE`、`REPLY_LIMIT_EXCEEDED`、`QUOTE_REFERENCE_UNAVAILABLE` |
| 112 | `SEND_OUTCOME_UNKNOWN` |
| 113 | `MESSAGE_NOT_OWNED` |
| 120 | `QQ_API_ERROR` |
| 121 | `QQ_AUTH_ERROR` |
| 122 | `QQ_NETWORK_ERROR` |
| 123 | `QQ_DECODE_ERROR` |
| 124 | `QQ_IO_ERROR` |

`QQ_API_ERROR` 与 `QQ_AUTH_ERROR` 的 `message` 原样透传 QQ 返回的 HTTP 状态、错误码、错误信息及链路追踪 `trace_id`（响应体 `trace_id` 或响应头 `X-Tps-trace-ID`）。`SEND_OUTCOME_UNKNOWN` 表示 QQ 可能已接受消息但本地缓存失败，不应盲目重试。

## 9. 未实现动作

以下 16 个 OneBot v11 标准动作会返回 `UNSUPPORTED_ACTION`（retcode 100）：

- `get_forward_msg`
- `send_like`
- `set_group_anonymous_ban`
- `set_group_whole_ban`
- `set_group_admin`
- `set_group_anonymous`
- `set_group_card`
- `set_group_name`
- `set_group_leave`
- `set_group_special_title`
- `set_friend_add_request`
- `get_group_honor_info`
- `get_cookies`
- `get_csrf_token`
- `get_credentials`
- `get_record`

常见扩展动作 `get_online_clients` 同样返回 `UNSUPPORTED_ACTION`（QQ 官方机器人 API 无法查询在线客户端）。

## 10. 明确不支持

- 频道（Guild）与讨论组场景（含频道事件）。
- 入站消息的匿名身份。
- `get_record` 语音转码。
- `get_group_list` 仅返回本地已有记录的群，不会主动发现机器人新加入但尚未产生事件的群。
- 进程级重启（`set_restart` 仅在进程内重启桥接服务）。
