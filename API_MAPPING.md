# QBridge 接口与消息对照表

本文说明 QBridge 对外提供的 OneBot v11 能力，以及这些能力如何映射到 QQ 官方机器人 API v2。

## 1. 标识与状态

- 对外 `user_id`、`group_id`、`message_id` 都是本地数字 ID。事件的 `qq` 扩展字段保留 QQ OpenID 和官方消息 ID。
- `self_id` 来自顶层 `self_id` 配置。
- `user_mapping` 和 `group_mapping` 提供当前生效号码。私聊用户和群成员的 OpenID 相同时共用一个用户映射，群号与用户号各自唯一。每个数据库绑定一个 `app_id`。
- `[identity].mode` 默认为 `hash`，按应用、身份类型和 OpenID 计算编号，冲突时报错。`sequence` 从程序已分配的最大编号递增，跳过已占用的编号。两种模式均保留 `self_id` 供机器人使用。
- `mappings.toml` 中的自定义编号优先。启动或调用 `set_restart` 时加载全部映射；面板和指令仅更新指定的 OpenID，立即生效。更改编号规则需[使用新数据库](README.md#数据库)。
- Web 管理接口以十进制字符串返回 `self_id` 和映射编号，也接受 JSON 整数输入。OneBot v11 仍使用数字，JavaScript 客户端建议保留 `bits = 52`。
- 本地消息 ID 为 int32。引用、被动回复和撤回按消息所属的会话 OpenID 定位。`get_msg` 查询时按当前映射生成 OneBot 事件，包括发送者、群和提及的号码。`delete_msg` 接收本地消息 ID，由 QBridge 查出 QQ 官方消息 ID 和会话 OpenID 后发送撤回请求。

## 2. 动作

| 动作 | 支持情况 | 说明 |
| --- | --- | --- |
| `send_private_msg` | 支持 | 单聊发送；`user_id` 必填 |
| `send_group_msg` | 支持 | 群聊发送；`group_id` 必填 |
| `send_to_group` | 支持扩展 | `send_group_msg` 兼容别名 |
| `send_private_msg_wakeup` | 支持扩展 | C2C 互动召回消息（等价于 `send_private_msg` 附加 `[CQ:wakeup]`） |
| `send_msg` | 支持 | 按 `message_type` 或传入的 `user_id`/`group_id` 选择场景 |
| `send_private_forward_msg` | 支持扩展 | `messages` 为 node 数组，渲染为一条 Markdown |
| `send_group_forward_msg` | 支持扩展 | 同上 |
| `send_forward_msg` | 支持扩展 | 同上，按 `message_type` 或目标字段决定场景 |
| `delete_msg` | 支持 | 可撤回机器人消息；群聊中可撤回已缓存的群成员消息，需要机器人有对应权限 |
| `delete_group_msg` | 支持扩展 | 撤回已缓存的群聊消息（可选校验 `group_id`） |
| `get_msg` | 支持 | 从本地消息缓存还原 OneBot 事件并使用当前生效号码。过期或不存在时返回 `MESSAGE_NOT_CACHED` |
| `get_image` | 支持 | 只查询入站消息缓存中的图片 URL；不下载文件 |
| `get_group_info` | 支持 | 调用 QQ 群信息接口 |
| `get_group_member_info` | 支持 | 允许缓存时优先读本群新鲜资料。未命中或 `no_cache=true` 时查 QQ，失败后可回退至本群已有资料。没有可用缓存时返回 QQ 错误 |
| `get_group_member_list` | 支持 | 每次按 QQ `next_cursor` 翻页。完整成功按 QQ 顺序返回并校准本群名单。失败时合并已验证的前序页，按当前 `user_id` 升序返回本群缓存，包含过期资料 |
| `set_group_ban` | 支持 | `duration` 秒；0 表示解除禁言 |
| `get_group_ban` | 支持扩展 | 查询群禁言设置，并把成员 OpenID 映射为本地 `user_id` |
| `set_group_kick` | 支持 | 调用 QQ 批量移除成员接口；`reject_add_request` / `add_blacklist` 可同步加入黑名单 |
| `set_group_add_request` | 支持 | 仅支持 `sub_type=add`；`flag` 由 QBridge 生成，原样回传即可 |
| `put_interaction` | 支持扩展 | 回应互动事件：`interaction_id`、`code` |
| `get_group_join_request_list` | 支持扩展 | 拉取入群申请，返回 `flag` 可直接传给 `set_group_add_request` |
| `get_group_bot_state` | 支持扩展 | 查询机器人群内角色、推送设置和入群时间 |
| `get_group_member_blacklist` | 支持扩展 | 群黑名单列表，分页 |
| `set_group_member_blacklist` | 支持扩展 | 群黑名单增删，`op=add/del`，单次 1–20 人 |
| `get_group_list` | 支持 | 按 `group_mapping` 枚举群并有界并发查询 QQ 群名和人数。跳过 QQ 返回 HTTP 404 的群，权限错误及其他查询失败返回错误 |
| `get_friend_list` | 支持 | 按当前 `user_id` 升序返回实际收到过私聊消息的用户。昵称取未过期的个人资料，备注为空字符串 |
| `get_online_clients` | 不支持 | QQ 官方机器人 API 无法查询在线客户端，返回 `UNSUPPORTED_ACTION` |
| `get_avatar` | 支持扩展 | 根据当前用户号码解析 OpenID，返回 QQ 头像直链 |
| `get_robot_share_link` | 支持扩展 | 生成机器人资料页分享链接 |
| `join_approval_strategy_create` | 支持扩展 | 创建入群自动审批策略 |
| `join_approval_strategy_list` | 支持扩展 | 查询策略列表 |
| `join_approval_strategy_update` | 支持扩展 | 修改策略 |
| `join_approval_strategy_execute` | 支持扩展 | 执行策略 |
| `join_approval_strategy_whitelist` | 支持扩展 | 修改策略白名单 |
| `join_approval_strategy_delete` | 支持扩展 | 删除策略 |
| `get_custom_menu` / `set_custom_menu` | 支持扩展 | C2C 自定义菜单读取/覆盖设置 |
| `get_panel_list` / `create_panel` / `get_panel` / `set_panel` / `delete_panel` / `set_panel_target` | 支持扩展 | 指令面板管理；`get_panel_list` 必须传 `scope=c2c/group/channel/dm` |
| `get_media_image_list` / `upload_media_image` / `delete_media_image` | 支持扩展 | Markdown 图片素材分页查询、上传（HTTP(S) URL、`base64://` 或 `file://`）与删除释放配额 |
| `get_stranger_info` | 支持 | 优先使用有昵称且未过期的个人资料。未命中或 `no_cache=true` 时调用 `GET /v2/users/{user_openid}/info`，上游失败时返回 QQ 错误 |
| `get_login_info` | 支持 | 返回配置的 `self_id` 与机器人昵称（Gateway 来自 `READY`，Webhook 等场景首次调用按需拉取 `GET /users/@me`） |
| `get_status` | 支持 | `online`/`good` 来自 QQ 事件源连接状态。`identity` 返回号码和资料缓存、绑定、解绑及清理等计数 |
| `get_version_info` | 支持 | `app_name=qbridge`、`protocol_version=v11` |
| `can_send_image` | 支持 | 固定返回 `{"yes": true}` |
| `can_send_record` | 支持 | 固定返回 `{"yes": true}` |
| `clean_cache` | 支持 | 清理过期消息、个人资料及其他到期缓存。过期群成员资料继续用于失败回退 |
| `set_restart` | 支持 | 进程内重启；`delay` 单位为毫秒；成功返回 `async` |
| `.handle_quick_operation` | 支持 | 先展开并校验全部动作，再按展开顺序执行 |

OneBot v11 的 38 个标准动作名中，QBridge 没有实现的会返回 `UNSUPPORTED_ACTION`（retcode 100），不会返回伪造的成功结果。

### 2.1 动作后缀

- `_async`：入队后立即返回 `async / 1 / null`，后台并发执行，并发数有上限。
- `_rate_limited`：入队后立即返回 `async / 1 / null`，由单个任务按 `limits.rate_limit_ms` 间隔执行。
- 两者都是有界队列；队列满返回 `QUEUE_FULL`（102）。

### 2.2 发送参数

通用参数：

| 参数 | 说明 |
| --- | --- |
| `message` | CQ 字符串、消息段数组或单个消息段对象 |
| `auto_escape` | 为真时字符串整体作为纯文本，不解析 CQ 码 |
| `echo` | 任意 JSON，原样返回 |
| `active` | 扩展参数；为真时省略被动回复上下文，主动发送 |

`echo` 为 `null` 时也会返回 `"echo": null`。

### 2.3 资料响应字段

- `get_stranger_info` 返回 `user_id`、`nickname`、`sex`、`age`。未知昵称为 `""`，性别和年龄固定为 `"unknown"`、`0`。
- `get_friend_list` 的每项包含 `user_id`、`nickname`、`remark`。没有新鲜昵称时返回 `""`，`remark` 始终为 `""`。
- 群成员详情和列表项共用 15 个字段。`group_id`、`user_id` 取当前生效号码。`nickname`、`card`、`area`、`level`、`title` 的未知值为 `""`，`role` 默认为 `"member"`，`sex` 固定为 `"unknown"`。`age`、`join_time`、`last_sent_time`、`title_expire_time` 的未知值为 `0`。`unfriendly` 和 `card_changeable` 固定为 `false`。两个时间字段使用 int32 Unix 秒，超出范围时返回 `0`。

四个资料动作的缓存命中、QQ 成功及失败回退使用同一响应结构。原有扩展字段 `qq`、`avatar` 和 `local_cache` 已移除。

## 3. 消息段

| 段 | 发送支持 | 说明 |
| --- | --- | --- |
| `text` | 支持 | 多个文本段拼接 |
| `at` | 群聊支持 | 指定成员时，整条群文本自动转为 Markdown（`msg_type=2`），用 `<qqbot-at-user id="member_openid" />` 提及成员。`qq=all` 使用 `<qqbot-at-everyone />`，单独或仅配文本时发 `msg_type=0`，与成员提及同发时随正文发 `msg_type=2`。@全体要求机器人是群管理员，每群每个自然日限 1 次。单聊 `at` 返回 `UNSUPPORTED_SEGMENT`。 |
| `image` | 支持多张 | 支持 HTTP(S) URL、`base64://`、`file://`。纯单图和首图带配文使用富媒体（`msg_type=7`），文字在图前、多图和群聊提及配图使用 Markdown（`msg_type=2`） |
| `record` | 单个 | 同上；QQ 文件类型为语音 |
| `video` | 单个 | 同上；QQ 文件类型为视频 |
| `file` | 单个 | 同上；QQ 文件类型为文件（4），`name` 可覆盖文件名 |
| `card` | 单个 | 图文卡片（`msg_type=8`，群聊与单聊均支持）；需要 `pic` 和 `url` |
| `ark` | 单个 | Ark 模板卡片（`msg_type=3`）；需要正整数 `template_id` 与可选 `kv` 数组（支持 JSON 字符串） |
| `input_notify` | 单个 | 单聊输入状态（`msg_type=6`）；`type` 默认 1，`second` 默认 60；不产生可缓存消息，成功返回 `message_id=0` |
| `active` | 修饰段 | 主动发送标记（等价于动作参数 `active=true`），省略被动回复上下文，不能与 `reply` 同用 |
| `wakeup` | 修饰段 | C2C 互动召回；标记 `is_wakeup=true`，要求单聊目标 |
| `stream` | 单个 | 单聊流式消息 `start`/`mid`/`finish`，按用户串行化发送；`start` 必须带被动回复上下文，`mid`/`finish` 复用同一 `msg_id`/`msg_seq` 和 `stream_msg_id` 并同步刷新本地缓存全文；空闲超过 `cache.stream_ttl_secs` 后自动过期清理 |
| `avatar` | 内容展开 | 按 `user_id` 展开为 QQ 头像直链 |
| `group_info` | 内容展开 | `field=group_name/group_brief/member_count/json`，群聊可用 |
| `member` | 动作标记 | 群成员事件回复标记；发送前移除，不进入正文 |
| `set_group` | 动作码 | `action=ban/kick/add_request/blacklist_add/blacklist_del/strategy_execute/strategy_delete`。先完成动作校验和消息准备，再按顺序执行动作并从正文移除这些段。后续 QQ 调用失败时，已生效的动作会保留 |
| `reply` | 支持 | 入站消息用 `msg_idx`，机器人消息用发送响应的 `ext_info.ref_idx` |
| `markdown` | 支持 | 正文或 `custom_template_id` + `params` |
| `keyboard` | 支持 | 模板 `id` 或自定义 `content`；必须有 Markdown；最多 5 行、每行 5 键；自定义按钮 `permission.specify_user_ids` 中的本地数字 ID 自动转换为 OpenID |
| `node` | 支持 | 纯 node 消息或合并转发扩展动作，渲染为一条 Markdown |
| `face` | 文本回退 | 有非空 `raw.faceText` 时按原值发送文字并合并相邻文本。没有可用文字时丢弃表情，继续发送其余内容并记录 WARN。正文因此为空时返回 `UNSUPPORTED_SEGMENT`，只剩合法 `set_group` 动作时仍执行动作 |
| `tts` / `share` / `music` / `xml` / `json` | 不支持 | 返回 `UNSUPPORTED_SEGMENT`；QQ 官方没有对应的通用消息类型，不能用文本伪造 |

组合规则：

- 群聊和私聊的 Markdown 图文按 OB11 段顺序渲染，支持 `reply`。公网外链保留原 URL，宽高未知时省略尺寸。回环、私网 IP、配置强制转存的域名和本地图片使用 `qqbot-media://` 素材，每张上限 10 MB。待上传的远程图片超限时原位替换为 `[图片过大]`，后面还有正文时换行。`image` 段的 Base64 输入上限为 5 MiB。
- `record`、`video`、`file` 每条消息只能发送其中一个，可附普通文本。与 `at`、图片或其他媒体段混排返回 `UNSUPPORTED_MESSAGE_COMBINATION`。
- `[qq].group_member_mentions` 默认开启。关闭后，发送含指定成员 `at` 段的群消息会返回 `UNSUPPORTED_SEGMENT`，包括带 `at_sender=true` 的群快速回复。`qq=all` 仍可使用。开启后会自动转 Markdown 发送。
- 群快速回复在自动提及发送者前判断表情过滤后的正文是否可发。调用方提供的回复只有无可用文字的表情时返回 `UNSUPPORTED_SEGMENT`。
- 自动转换的 Markdown 会拼接相邻 `text` 段，在连续可见 ASCII 中识别带协议的 HTTP(S) 网址并转换为链接形式。与 Markdown 语法有关的特殊字符会被转义以保持普通文本语义。
- 显式 `markdown` 正文中的 HTTP(S) 图片沿用同一套外链、素材和超限规则。普通超链接、代码和已有 `qqbot-media://` 引用按原文发送。图文卡片的封面 `pic_url` 使用 HTTPS 地址，Markdown/Ark 模板的参数由模板定义。
- 显式 `markdown` 段的文字和图片应写进该段正文。与独立的 `text` 或媒体段混排会返回 `UNSUPPORTED_MESSAGE_COMBINATION`。
- 键盘必须与 Markdown 同时出现。
- `reply` 与 `active=true` 不能同时使用。
- 富媒体消息先上传（`srv_send_msg=false`），再预留被动回复上下文并发送。上传失败不占用被动序号。
- 富媒体图片的远程整图下载统一限制 20 MB。本地媒体最大 200 MiB，至多 5 MiB 走 Base64 直传，更大的文件使用 QQ 分片上传。分片按 `upload_config.concurrency` 并发，网络错误、429、5xx 和 `40093001` 会退避重试。远程图片超限时，纯单图返回 `1400 / BAD_PARAMETER`，首图带配文改发带 `[图片过大]` 的普通文本。
- 媒体选项 `cache`、`proxy`、`timeout` 被忽略；`type=flash`、`magic=true` 等改变展示语义的选项返回 `UNSUPPORTED_SEGMENT_OPTION`。

## 4. 被动回复与引用

| 场景 | 行为 |
| --- | --- |
| 普通发送 | 从同会话未过期且仍有额度的入站消息池按最早优先（FIFO）取 `d.id` 和下一个 `msg_seq`；群聊先轮转消耗所有消息的前 5 次，再按最早顺序使用 6~50 次 |
| `reply.id` 指向入站消息 | 优先使用该条消息的被动上下文（有 `msg_idx` 时附加原生引用）；若该条已过窗口或用尽，则从入站消息池借用最早一条可用消息作被动上下文 |
| `reply.id` 指向机器人消息 | 引用索引用缓存中的 `ext_info.ref_idx`；被动上下文从入站消息池按 FIFO 取最早一条 |
| `reply.id` 指向引用快照还原的消息 | 返回 `111 QUOTE_REFERENCE_UNAVAILABLE` |
| `active=true` | 省略 `msg_id`/`msg_seq`，不占用被动序号 |
| 无可用入站上下文 / 被动回复被 QQ 明确拒绝 | 普通消息记录 WARN 后自动换弹或降级为主动消息发送（省略 `msg_id`/`msg_seq` 与引用）；单聊流式消息仍返回 `REPLY_CONTEXT_UNAVAILABLE` / `REPLY_LIMIT_EXCEEDED`（111） |

被动窗口与次数：群聊 3600 秒（60 分钟），普通群最多 5 次、机器人开发者为该群群主或管理员时最多 50 次；单聊 3600 秒（60 分钟）、最多 4 次。预留后发送失败不回收序号；仅在 QQ 明确返回被动回复失效/超限类 4xx 时标记该条消息耗尽并换弹或降级主动消息，发送结果未知时不自动重试。入站消息缺少 `msg_idx` 时只使用被动上下文，不保证展示原生引用，并记录 WARN。

## 5. 合并转发

`send_private_forward_msg`、`send_group_forward_msg`、`send_forward_msg` 以及普通发送中的纯 node 消息，都会渲染为一条 QQ 自定义 Markdown。

- 节点正文按原顺序展开，相邻节点用独占一行的 `-----` 分隔。缓存引用节点取原消息正文，嵌套节点使用相同格式。
- 渲染时跳过节点正文中的 `reply` 段，也跳过因此变空的节点。整份转发没有可发送内容时返回参数错误。普通 `send_msg` 中与 `node` 并列的 `reply` 可为整条转发添加引用。
- 自定义、嵌套和缓存引用节点都使用 `face` 的文本回退规则。因表情过滤而变空的节点会从转发正文和出站缓存中移除，整份转发因此为空时返回 `UNSUPPORTED_SEGMENT`。
- 节点文本使用与图文混排和群成员提及相同的 Markdown 转义和网址识别规则。
- 节点中的 `at` 发给 QQ 时作为普通文字显示。`at(all)` 显示为 `@全体成员`。引用节点按原消息会话查资料，自定义节点使用发送目标，嵌套节点沿用当前会话。群聊依次使用本地群名片、昵称、ID，私聊依次使用本地昵称、ID。可读取库中仍存在的过期资料，缺失时直接使用ID。
- 自定义节点接受 OB11 作者字段 `user_id` / `uin` 和 `nickname` / `name`。发送时静默丢弃这些值，`get_msg` 读取本次发送的节点时也会省略它们。
- 支持自定义节点、本地缓存引用节点、嵌套节点、HTTP(S) URL 图片和本地/Base64 图片。图片沿用 Markdown 的外链与素材规则。同一条转发中的重复 URL 共用解析结果，超限占位的换行按各正文块判断。
- 缓存引用节点只使用远程图片或已有 QQ 素材。语音、视频等不支持的节点段返回 `UNSUPPORTED_SEGMENT`。
- QQ 没有提供强制客户端折叠的接口，折叠行为由客户端决定。

## 6. 事件

| QQ 事件 | OB11 事件 |
| --- | --- |
| `C2C_MESSAGE_CREATE` | `message` / `message_type=private` |
| `GROUP_AT_MESSAGE_CREATE`、`GROUP_MESSAGE_CREATE` | `message` / `message_type=group` |
| `FRIEND_ADD`、`FRIEND_DEL` | `notice` / `friend_add`、`friend_decrease` |
| `GROUP_ADD_ROBOT`、`GROUP_DEL_ROBOT` | `notice` / `group_increase`、`group_decrease` |
| `GROUP_MSG_RECEIVE`、`GROUP_MSG_REJECT` | `notice` / `group_receive`、`group_reject` |
| `GROUP_MEMBER_ADD` | `notice` / `group_increase`，子类型 `approve` |
| `GROUP_MEMBER_REMOVE` | `notice` / `group_decrease`；官方载荷无操作者时子类型为 `leave`，载荷带 `op_member_openid` 时为 `kick` |
| `GROUP_JOIN_REQUEST` | `request` / `group`、子类型 `add` |
| `C2C_MSG_RECEIVE`、`C2C_MSG_REJECT` | `notice` / `c2c_msg_receive`、`c2c_msg_reject` |
| `INTERACTION_CREATE` | `notice` / `interaction`，子类型 `button` |

- 附件按 MIME 转为 `image`、`record`、`video`；其他类型转为 `qq_attachment` 扩展段。
- 入站有非零 `faceId` 的 QQ 表情转为 `face` 段，`id` 为原始数字串。`raw` 对象包含整数 `faceIndex`、字符串 `faceText` 和整数 `faceType`。`faceText` 使用 QQ 表情名称并加 `/` 前缀，名称无法解析时写入空字符串并记录 WARN。`CQ:face` 的 `raw` 参数使用按 CQ 规则转义的紧凑 JSON，反向解析失败时忽略该字段并记录 WARN。
- 类型 `6` 的正文占位标签会移除，自定义表情按图片附件处理。空或全零 ID 的其他表情使用 `ext` 的非空 `text` 作为字面文本并合并相邻文本，解析失败时记录 WARN 并保留原标签。实时事件、`get_msg` 和新建引用快照使用相同的表情解析规则。
- 入站消息有非空 `ref_msg_idx` 时去掉正文开头的一个半角空格（给官方bug擦屁股），优先匹配同会话内未过期的真实消息。真实消息重号时取本地 ID 最大的一条，其次复用同索引的有效还原消息。匹配成功后在首位生成 `reply`。
- 表中无匹配时，从 `qq.data.msg_elements` 取首个 `msg_idx` 精确匹配且能还原内容的元素，按顺序保存有 URL 的图片和非空文本。图片的 `file` 和 `url` 使用原始 URL。存在可用内容时创建还原消息，用其本地 ID 生成 `reply`。`get_msg` 回读时也可补建。
- `get_msg` 返回还原消息时使用创建时刻，`user_id` 和 `sender.user_id` 都为 `0`。图片可通过 `get_image` 查询，合并转发可通过 `node.id` 展开其正文。撤回返回 `113 MESSAGE_NOT_OWNED`，用作快速操作上下文返回 `111 REPLY_CONTEXT_UNAVAILABLE`。
- 入站消息附加 `to_me` 布尔字段。私聊与 `GROUP_AT_MESSAGE_CREATE` 为 `true`，`GROUP_MESSAGE_CREATE` 在正文提及机器人时为 `true`。群消息保留以上规则处理后的正文空白，将 `<qqbot-at-user id="member_openid" />`、`<qqbot-at-everyone />`、`<@openid>` 和 `<@!openid>` 转为 OB11 `at` 段。对机器人自身的提及使用 `self_id`。
- 开启 `[qq].prepend_self_mention_on_group_at` 后，会在正文前补一个 `at(self_id)` 和一个半角空格，有 `reply` 时补在其后。
- 私聊消息更新 `private_profile_cache`。群消息按群和用户 OpenID 更新 `group_profile_cache`，其中 `member_nickname` 对应群名片，消息时间用于记录最近发言。携带资料的提及只更新提及对象自身的资料。明确退群时移除该成员的群资料，机器人离群时清理该群全部成员资料。
- `qq` 扩展字段保留官方消息 ID、作者、`message_scene` 和事件数据。入站缓存保留 QQ 原始事件体里的 `is_you`，转换时用它识别对机器人的提及，对外事件省略该字段。
- 群成员和入群申请事件需要 Gateway intent `group_member`（1<<24）；入群申请的 `flag` 格式为 `qq_group:{group_id}:{user_id}:{join_request_id}`，`set_group_add_request` 会解析它。
- 官方 `GROUP_MEMBER_ADD`/`GROUP_MEMBER_REMOVE` 事件体只有 `timestamp`、`group_openid`、`member_openid`（退出事件另有 `user_openid`），**不包含操作者**。因此 `operator_id` 为 `null`，无法仅凭事件判断是群主/管理员操作还是成员主动退出；只有部分平台版本额外携带 `op_member_openid` 时才能映射操作者和 `kick`。
- 入站缓存（`source_type=0`）原样保存 QQ 事件体 `d`。机器人消息（`source_type=1`）和引用快照还原消息（`source_type=2`）通过 `onebot_content` 保存 OneBot 消息段。被动回复池只使用入站消息。按 ID 引用的合并转发节点和 `get_msg` 共用回读逻辑。
- 无效事件记录警告后跳过。数据库访问失败时，依次等待 100、200、400、800 毫秒后重试，不重发指令回复。若仍失败，服务停止，该事件及后续事件不标记为已处理。
- Gateway 启动时优先调用 `/gateway/bot` 获取地址、推荐分片数与并发限额（不可用时回退 `/gateway`），可通过 `qq.shards` 配置 `"auto"`、总分片数 `N` 或单分片 `[id, count]`。各分片独立保存连续处理完成的 Resume 检查点。同一进程内重连使用最近接收的序号，已排队事件继续处理。普通消息与待投递记录在同一 SQLite 事务写入，重启后即使 Resume 重放触发消息去重，也会继续处理待投递记录。
- Webhook 先验签再解析正文。签名时间最多可比服务器时间早 5 分钟或晚 30 秒。新事件写入 SQLite 后返回 HTTP `200` 和 `{"op":12}`；写入失败或待处理事件数达到 `limits.queue_capacity` 时返回 `503`。
- Webhook 按非空事件 ID 去重，直至处理完成后 330 秒。确认接收不代表已上报。重启后会继续处理未完成的事件，外部操作可能重复执行。

## 7. 传输

| 传输 | 行为 |
| --- | --- |
| HTTP API | `/{action}` 与 `/{action}/`；参数来自 query、JSON 或表单；业务失败仍返回 HTTP 200 |
| 正向 WebSocket | `/` 为通用角色，`/api` 仅 API，`/event` 仅事件；连接时发送 lifecycle `connect` |
| 反向 WebSocket | 发送 `X-Self-ID`、`X-Client-Role`；断线按 `reconnect_ms` 重连 |
| HTTP POST | 每个目标一个有界队列；失败最多重试 3 次（1s、2s、4s） |
| 心跳 | `heartbeat_ms > 0` 时广播 `meta_event` heartbeat |

至少配置一种下游传输。只启用反向 WebSocket 或 HTTP POST 时，QBridge 无需开启下游 HTTP API 或正向 WebSocket 监听。

HTTP 状态码：

| 状态 | 场景 |
| --- | --- |
| 200 | 动作成功或业务失败 |
| 400 | JSON/表单解析失败 |
| 401 | 需要 token 但未提供 |
| 403 | token 不匹配 |
| 404 | 未知路径 |
| 405 | 方法不允许 |
| 406 | POST 的 Content-Type 既不是 JSON 也不是表单 |
| 408 | 15 秒内未读完已鉴权的 POST 请求体 |
| 413 | 请求体超过配置的体积上限 |
| 503 | HTTP 动作请求达到 256 个并发上限 |

WebSocket 请求格式：

```json
{"action": "send_group_msg", "params": {"group_id": 1, "message": "hi"}, "echo": 1}
```

同一条连接最多同时执行 64 个请求；广播事件落后时断开该连接并记录原因。

HTTP POST 上报 JSON。请求头包含 `X-Self-ID`，配置了 `secret` 时还包含 `X-Signature: sha1=<hex>`。收到 2xx 后才执行响应体中的快速操作。消息回复和群成员操作使用原始入站消息的 OpenID。超时重试或进程在记录投递结果前退出时，可能重复投递。

- HTTP POST 按地址记录消息上报进度，收到 `2xx`、重试耗尽或消息过期后停止发送。每批最多上报 8 条消息，再处理一条内存队列中的通知或心跳。两类事件不保证顺序，进程退出时内存队列中的事件可能丢失。
- WebSocket 有订阅者时，消息写入广播队列即视为已投递，不代表客户端已处理。

### HTTP POST 上报状态

`get_status` 的 `event_delivery.http_post` 汇总各地址的上报状态。`targets` 按配置顺序列出明细，`index` 从 `0` 开始，不含 URL 和密钥。

| 字段 | 含义 |
| --- | --- |
| `queued` | 内存队列中等待发送的事件数，不含发送中的事件 |
| `persistent_pending` | SQLite 中未过期的待上报消息数，含发送中的消息，按地址分别计数 |
| `oldest_wait_secs` | 待上报消息的最长等待秒数，无积压时为 `0` |
| `queue_rejected` | 本次启动以来内存队列拒收事件的次数 |
| `retry_exhausted` | 本次启动以来重试后仍失败的上报次数 |

数据库统计不可用时，`persistent_pending` 和 `oldest_wait_secs` 返回 `null`。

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

`QQ_API_ERROR` 与 `QQ_AUTH_ERROR` 的 `message` 原样透传 QQ 返回的 HTTP 状态、错误码、错误信息及链路追踪 `trace_id`（响应体 `trace_id` 或响应头 `X-Tps-trace-ID`）。`SEND_OUTCOME_UNKNOWN` 表示 QQ 可能已经接受消息但本地缓存失败，不应盲目重试。

## 9. 未实现的标准动作

以下 OneBot v11 标准动作会返回 `UNSUPPORTED_ACTION`（retcode 100）：

- `get_online_clients`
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

## 10. 明确不支持

- 频道（Guild）场景。
- `get_group_list` 只能列出本地已见过的群，不会主动发现机器人新加入但尚未产生事件的群。
- `get_record` 的语音转码。
- `get_known_conversations`、实例租约和进程级重启（`set_restart` 仅重启桥接服务）。
- 入站消息的匿名身份和频道事件。
