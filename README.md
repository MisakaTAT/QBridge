# QBridge

**QQ 官方机器人 ↔ OneBot v11 的 Rust 协议桥。**

QQ 官方机器人使用 OpenID、官方消息 ID 和专用富媒体接口，而大量 QQ 机器人插件仍然基于 OneBot v11。QBridge 负责在两者之间完成协议转换、ID 映射、消息缓存和事件分发，让现有 OneBot v11 客户端可以直接连接 QQ 官方机器人，而不需要 reverse QQ 协议。

```mermaid
flowchart LR
    subgraph QQ["QQ 官方平台"]
        GW["Gateway WebSocket"]
        WH["Webhook"]
    end

    subgraph QB["QBridge 协议桥"]
        API["qbridge-qq<br/>API v2 / Gateway / Webhook"]
        BRIDGE["qbridge<br/>身份图 / 消息缓存 / CQ 转换"]
        DB[("SQLite")]
        HTTP["HTTP API"]
        FWS["正向 WebSocket"]
        RWS["反向 WebSocket"]
        POST["HTTP POST"]
    end

    CLIENT["OneBot v11 客户端"]

    GW <--> API
    WH --> API
    API <--> BRIDGE
    BRIDGE <--> DB
    BRIDGE --> HTTP
    BRIDGE --> FWS
    BRIDGE --> RWS
    BRIDGE --> POST
    HTTP <--> CLIENT
    FWS <--> CLIENT
    RWS <--> CLIENT
    POST --> CLIENT
```

接口级参数、事件和错误码见 [API_MAPPING.md](API_MAPPING.md)。

当前支持群聊和单聊（C2C），不包含频道和讨论组。

## 为什么使用 QBridge

如果你已经有基于 OneBot v11 的机器人框架或插件，想从 NapCat、Lagrange 等非官方协议端迁移到 QQ 官方机器人，又不想重写整套业务代码，直接用 QBridge 替换原来的 OneBot v11 协议端即可：

- **上游切换为 QQ 官方机器人**：不依赖非官方逆向协议端，降低风控和协议失效带来的维护成本。
- **下游保持 OneBot v11 接入**：现有框架和插件只需改连 QBridge，无需重新适配 QQ 官方接口。
- **开箱替代原有协议端**：独立二进制运行，无需挂载桌面 QQ 客户端或复杂运行环境。

## 环境要求

- Rust 1.88 或更新版本（仅源码构建需要）
- 一个已开通 QQ 官方机器人 API 的应用
- 按需开通 Markdown、群管理、素材上传、群成员等平台权限

部分群成员接口需要 QQ 开放平台额外授权，常见权限错误是 `11253 应用无接口访问权限`。

## 快速开始

### 直接启动（Web 初始化）

从 Releases 下载预编译包，或从源码构建后不准备 `qbridge.toml` 直接运行：

```sh
# 源码构建方式（预编译包直接运行 ./qbridge）
cargo build --release --locked
target/release/qbridge
```

找不到配置文件时，QBridge 会启动初始化面板（默认监听 `127.0.0.1:5780`），并在终端打印随机初始密码。打开浏览器后：

1. 使用初始密码登录，先修改密码。
2. 填写 QQ 官方机器人的 `AppID` 与 `AppSecret`，保存后写入 `qbridge.toml` 并启动服务。
3. 四种 OneBot 接入方式默认关闭，需要时在主页面的「OneBot 接入」中开启。

远程访问初始化面板时指定监听地址：

```sh
QBRIDGE_WEB_BIND=0.0.0.0:5780 target/release/qbridge
```

### 通过环境变量提供密钥

不想把明文密钥写进 `qbridge.toml` 时，可以在启动前设置环境变量：

```sh
export QBRIDGE_QQ_SECRET="your-qq-secret"
export QBRIDGE_TOKEN="your-ob11-token"
export QBRIDGE_WEB_BIND="0.0.0.0:5780"
export QBRIDGE_WEB_TOKEN="your-init-password"

target/release/qbridge
```

在初始化页或主页面把密钥切到「环境变量」模式时，会自动填入对应的默认变量名（`QBRIDGE_QQ_SECRET`、`QBRIDGE_TOKEN`），配置文件中只记录 `{ env = "..." }`。

| 环境变量              | 说明                                                        | 默认值                                                |
| --------------------- | ----------------------------------------------------------- | ----------------------------------------------------- |
| `QBRIDGE_WEB_ENABLED` | 配置中省略 `[web]` 段时是否启用面板（`true`/`false`）       | `false`（Docker 镜像为 `true`；无配置文件时总是启用） |
| `QBRIDGE_WEB_BIND`    | Web 面板监听地址                                            | `127.0.0.1:5780`（Docker 镜像为 `0.0.0.0:5780`）      |
| `QBRIDGE_WEB_TOKEN`   | 未配置 `[web].token` 时的面板密码或初始密码                 | 未设置时随机生成并打印到标准输出                      |
| `QBRIDGE_QQ_SECRET`   | `qbridge.example.toml` 和面板默认引用的 QQ `AppSecret`      | 无                                                    |
| `QBRIDGE_TOKEN`       | `qbridge.example.toml` 和面板默认引用的 OB11 `access_token` | 无                                                    |
| `QBRIDGE_POST_SECRET` | `qbridge.example.toml` 默认引用的 HTTP POST 签名密钥        | 无                                                    |

### 手动编写配置文件

参照 `qbridge.example.toml` 编写 `qbridge.toml`（其中四种 OB11 传输默认注释），检查通过后启动：

```sh
cp qbridge.example.toml qbridge.toml
target/release/qbridge --check
target/release/qbridge
```

### 常用命令

下表用 `qbridge` 代表可执行文件。源码构建后用 `target/release/qbridge`；在发布包解压目录中用 `./qbridge`。

| 用途         | 命令                                  | 说明                                                       |
| ------------ | ------------------------------------- | ---------------------------------------------------------- |
| 启动         | `qbridge`                             | 读取当前目录的 `qbridge.toml`；文件不存在时进入 Web 初始化 |
| 指定配置启动 | `qbridge --config ./bot.toml`         | 使用指定的配置文件                                         |
| 检查配置     | `qbridge --check`                     | 校验配置和所需的环境变量，不连接 QQ，也不启动服务          |
| 检查指定配置 | `qbridge --check --config ./bot.toml` | 只校验指定的配置文件及其所需的环境变量                     |
| 健康检查     | `qbridge --healthcheck`               | 探测本地运行的 QBridge 实例（供容器 `HEALTHCHECK` 使用）   |
| 查看版本     | `qbridge --version` 或 `qbridge -V`   | 输出程序版本，不读取配置                                   |
| 查看帮助     | `qbridge --help` 或 `qbridge -h`      | 显示命令用法，不读取配置                                   |

发布包的版本来自 Git tag，例如 `v0.1.0` 显示为 `qbridge 0.1.0`；本地构建默认显示 `qbridge 0.0.0-dev`。

### Docker 部署

Docker Hub 镜像为 [`misakatat/qbridge`](https://hub.docker.com/r/misakatat/qbridge)（支持 `linux/amd64` 与 `linux/arm64`），默认使用 `--config /app/data/qbridge.toml` 并开启 Web 面板（`0.0.0.0:5780`）。

直接拉取镜像启动（无需准备配置文件）：

```sh
docker run -d --name qbridge --restart unless-stopped \
  -p 5780:5780 -p 5700:5700 \
  -v "$(pwd)/data:/app/data" \
  misakatat/qbridge:latest

docker logs qbridge
```

从日志查看随机初始密码，浏览器打开 `http://<主机>:5780` 完成密码修改和 QQ 机器人配置。

通过环境变量传入初始密码与密钥：

```sh
docker run -d --name qbridge --restart unless-stopped \
  -p 5780:5780 -p 5700:5700 \
  -e QBRIDGE_WEB_TOKEN="your-init-password" \
  -e QBRIDGE_QQ_SECRET="your-qq-secret" \
  -e QBRIDGE_TOKEN="your-ob11-token" \
  -v "$(pwd)/data:/app/data" \
  misakatat/qbridge:latest
```

使用 Docker Compose 时可直接参考仓库中的 [docker-compose.yml](docker-compose.yml)（默认拉取 `misakatat/qbridge:latest`）：

```sh
docker compose up -d
docker logs qbridge
```

`/app/data` 保存 `qbridge.toml`、`qbridge.sqlite` 和 `mappings.toml`。镜像内置了 `tzdata` 与 `HEALTHCHECK`（调用 `qbridge --healthcheck`）。容器内启用 HTTP、正向 WS 或 Webhook 监听时，把对应 `bind` 设为 `0.0.0.0:<端口>`。如需本地从源码构建镜像，可执行 `docker build -t qbridge .`。

## 能力

### 传输

- [x] HTTP API
- [x] 正向 WebSocket
- [x] 反向 WebSocket
- [x] HTTP POST 上报
- [x] 心跳与 lifecycle
- [x] 异步动作队列与限速队列

### 消息

- [x] 私聊文本
- [x] 群聊文本
- [x] 图片
- [x] 语音
- [x] 视频
- [x] 文件
- [x] Markdown
- [x] 自定义键盘
- [x] 合并转发
- [x] 原生引用
- [x] 被动回复
- [x] 主动消息
- [x] 撤回机器人消息
- [x] 撤回群成员消息（需权限）
- [x] 快速操作
- [x] 本地文件分片上传
- [x] 群聊 `@成员` 和 `@全体成员`

### 群管理

- [x] 群信息
- [x] 群成员信息
- [x] 群成员列表
- [x] 群列表
- [x] 好友列表
- [x] 单人禁言
- [x] 踢人
- [x] 踢人并拉黑
- [x] 入群申请审批
- [x] 入群申请列表
- [x] 机器人群内状态
- [x] 群黑名单查询
- [x] 群黑名单增删
- [x] 入群自动审批策略管理
- [x] 头像
- [x] 机器人分享链接
- [x] C2C 自定义菜单
- [x] 指令面板
- [ ] 群管理员设置
- [ ] 群名片设置
- [ ] 群名称设置
- [ ] 退群
- [ ] 群专属头衔
- [ ] 全员禁言

### 事件

- [x] `message.private`
- [x] `message.group`
- [x] 好友增加/删除
- [x] 机器人入群/退群
- [x] 群成员加入/退出
- [x] 入群申请
- [x] 群消息推送开启/关闭
- [x] 单聊消息推送开启/关闭
- [x] 按钮互动
- [x] heartbeat
- [x] lifecycle
- [ ] `message.guild`
- [ ] 好友请求
- [ ] 群消息撤回通知

### 扩展 CQ 码

- [x] `[CQ:file]`
- [x] `[CQ:card]`
- [x] `[CQ:ark]`
- [x] `[CQ:input_notify]`
- [x] `[CQ:stream]`
- [x] `[CQ:active]`
- [x] `[CQ:wakeup]`
- [x] `[CQ:avatar]`
- [x] `[CQ:group_info]`
- [x] `[CQ:member]`
- [x] `[CQ:set_group]`
- [x] `[CQ:face]` 部分支持
- [ ] `[CQ:tts]`
- [ ] `[CQ:share]`
- [ ] `[CQ:music]`
- [ ] `[CQ:xml]`
- [ ] `[CQ:json]`

### 标准动作

已实现：

- [x] `send_private_msg`
- [x] `send_group_msg`
- [x] `send_msg`
- [x] `delete_msg`
- [x] `get_login_info`
- [x] `get_status`
- [x] `get_version_info`
- [x] `get_group_info`
- [x] `get_group_list`
- [x] `get_group_member_info`
- [x] `get_group_member_list`
- [x] `get_stranger_info`
- [x] `get_friend_list`
- [x] `set_group_ban`
- [x] `set_group_kick`
- [x] `set_group_add_request`
- [x] `can_send_image`
- [x] `can_send_record`
- [x] `clean_cache`
- [x] `set_restart`
- [x] `.handle_quick_operation`

未实现：

- [ ] `get_online_clients`
- [ ] `get_forward_msg`
- [ ] `send_like`
- [ ] `set_group_whole_ban`
- [ ] `set_group_anonymous_ban`
- [ ] `set_group_admin`
- [ ] `set_group_anonymous`
- [ ] `set_group_card`
- [ ] `set_group_name`
- [ ] `set_group_leave`
- [ ] `set_group_special_title`
- [ ] `set_friend_add_request`
- [ ] `get_group_honor_info`
- [ ] `get_cookies`
- [ ] `get_csrf_token`
- [ ] `get_credentials`
- [ ] `get_record`

扩展动作：

- [x] `send_to_group`
- [x] `send_private_msg_wakeup`
- [x] `delete_group_msg`
- [x] `get_group_ban`
- [x] `send_private_forward_msg`
- [x] `send_group_forward_msg`
- [x] `send_forward_msg`
- [x] `get_msg`
- [x] `get_image`
- [x] `put_interaction`
- [x] `get_avatar`
- [x] `get_robot_share_link`
- [x] `get_group_join_request_list`
- [x] `get_group_bot_state`
- [x] `get_group_member_blacklist`
- [x] `set_group_member_blacklist`
- [x] `join_approval_strategy_create`
- [x] `join_approval_strategy_list`
- [x] `join_approval_strategy_update`
- [x] `join_approval_strategy_execute`
- [x] `join_approval_strategy_whitelist`
- [x] `join_approval_strategy_delete`
- [x] `get_custom_menu`
- [x] `set_custom_menu`
- [x] `get_panel_list`
- [x] `create_panel`
- [x] `get_panel`
- [x] `set_panel`
- [x] `delete_panel`
- [x] `set_panel_target`
- [x] `get_media_image_list`
- [x] `upload_media_image`
- [x] `delete_media_image`

不支持的标准动作会返回 `UNSUPPORTED_ACTION`，不支持的 CQ 码会返回 `UNSUPPORTED_SEGMENT`，不会用文本伪造成功。

## 下游接口

| 接口           | 地址                                        | 说明                                                                                          |
| -------------- | ------------------------------------------- | --------------------------------------------------------------------------------------------- |
| HTTP API       | `http://{http.bind}/{action}`               | 支持 JSON、query 和表单；也接受尾斜线                                                         |
| 正向 WebSocket | `ws://{forward_ws.bind}/`、`/api`、`/event` | `/` 同时收发，`/api` 只发动作，`/event` 只收事件                                              |
| 反向 WebSocket | `reverse_ws[].url`                          | 连接时发送 `X-Self-ID`、`X-Client-Role`，配置了 `access_token` 时发送 `Authorization: Bearer` |
| HTTP POST      | `http_post[].url`                           | 支持 `X-Signature` HMAC-SHA1 签名                                                             |

HTTP 和 WebSocket 支持：

```text
Authorization: Bearer <token>
?access_token=<token>
```

HTTP API 的动作参数支持 JSON、query 和表单；HTTP POST 上报事件使用 JSON。

四种下游传输默认全部禁用，可按需在配置文件或 Web 面板中启用。仅启用反向 WebSocket 或 HTTP POST 时，可同时省略 `[http]` 与 `[forward_ws]`。HTTP POST 单独启用时，动作通过响应体的快速操作触发。

## 行为说明

- **被动回复与主动兜底**：单聊和群聊被动回复有效期均为 60 分钟；单聊每条入站消息最多 4 次，群聊普通群 5 次（机器人开发者为该群群主或管理员时为 50 次）。QBridge 将未过期的入站消息作为被动回复池按最早优先（FIFO）自动维护 `msg_seq`（群聊先轮转消耗各消息前 5 次，再按需使用 6~50 次）；当无可用被动上下文或被动回复被 QQ 明确拒绝（过期/超限）时，自动降级为主动消息兜底发送（流式消息除外）。
- **主动消息**：消息参数带 `active: true` 时跳过被动上下文。
- **消息缓存**：入站和机器人发出的消息都会写入 SQLite，供 `get_msg`、`get_image`、引用和撤回使用；TTL 与清理间隔可在 `[cache]` 中配置，入站消息缓存时长与 QQ 被动回复窗口解耦。
- **身份映射**：同一用户 OpenID 在私聊和群聊共用一个号码。支持通过独立映射文件（`[identity].mapping_file`，默认 `data/mappings.toml`）持久化自定义群号与 QQ 号映射，删库重建后会自动从映射文件恢复，手动编辑后需重启 QBridge 或调用 `set_restart` 才会生效。可在 `[identity.commands]` 中按需开启内置命令 `/getopenid`（群聊获取群、`me` 或 `@成员` OpenID，私聊获取用户 OpenID；已绑定映射时同时输出真实号码）和 `/registermapping`（群聊支持 `<群号>`、`me <QQ号>`、`@成员 <QQ号>` 及 `unbind [me|@成员]`，私聊支持 `<QQ号>` 与 `unbind`，通过命令修改即时生效），支持自定义命令名；仅 `admin_openids` 中的管理员可操作群和他人，非管理员默认全部拒绝（`admin_openids` 为空时同理），开启 `allow_self_mapping` 后允许非管理员自助查询、绑定或解绑自己。
- **资料缓存**：个人资料和各群的成员资料分别保存，`[cache].profile_ttl_secs` 默认 600 秒。好友列表从本地读取实际收到过私聊消息的用户。群成员详情优先使用新鲜资料，群成员列表每次先查 QQ，两者都可在 QQ 失败时回退到本群缓存。
- **Web 身份映射**：支持按 OpenID 或编号查找用户和群，每页 50 条。为避免精度损失，面板以字符串传递编号，OneBot v11 仍使用数字。
- **大文件**：本地媒体流式读取，按 QQ `upload_prepare`/分片流程上传。
- **URL 图片**：Markdown 默认保留公网图片外链，取得宽高时附上尺寸。回环地址、私网 IP、本地文件以及 `[image_download].force_upload_domains` 匹配的图源使用 QQ 素材引用。远程整图下载在内存中完成，每张最多 20 MB。相同 URL 的并发请求共享下载，正文总预算可用 `memory_budget_mib` 配置。
- **图片下载代理**：在 `[image_download]` 或 Web 管理页设置 `proxy`。未配置时直连，显式回环地址、私网 IP 和 `localhost` 始终直连。每次重定向按当次 URL 的主机选路。代理认证支持 URL 中的用户名和密码，也可用 `proxy = { env = "QBRIDGE_IMAGE_DOWNLOAD_PROXY" }` 读取。

  | 代理类型                  | `proxy` 地址示例                 |
  | ------------------------- | -------------------------------- |
  | HTTP                      | `http://127.0.0.1:7890`          |
  | HTTPS                     | `https://proxy.example.com:8443` |
  | SOCKS5                    | `socks5://127.0.0.1:1080`        |
  | SOCKS5H（由代理解析域名） | `socks5h://127.0.0.1:1080`       |

  代理需要认证时，将 `用户名:密码@` 写在主机地址前。例如 `http://proxy-user:proxy-password@127.0.0.1:7890` 或 `socks5h://proxy-user:proxy-password@127.0.0.1:1080`。用户名或密码中的 URL 保留字符需要百分号编码，例如密码 `p@ss` 写成 `p%40ss`。

- **群聊提及**：`[CQ:at,qq=成员ID]` 使用 `<qqbot-at-user id="member_openid" />`，整条消息用 Markdown 发送。`[CQ:at,qq=all]` 使用 `<qqbot-at-everyone />`，单独发送或仅搭配文本时使用文本消息。两种提及都可以与文本、一张或多张图片混排。QBridge 按段顺序发送一条 Markdown 消息，并支持 `reply` 引用。
- **图片消息**：群聊和私聊的纯单图、首图带配文使用富媒体。文字在图前、多图或群聊 `at` 配图使用 Markdown。富媒体纯单图下载超限时返回错误，首图带配文时用 `[图片过大]` 接上配文发送。Markdown 素材的上限为 10 MB，超限的远程图片原位替换为 `[图片过大]`，占位位于正文末尾时省略尾部换行。
- **图片缓存**：URL 对应的宽高和内容摘要默认为 7 天。群聊和单聊分别按内容复用富媒体凭据。素材清单启动时同步，默认每 12 小时刷新。时间可在 `[cache]` 中配置。
- **群成员提及开关**：`[qq].group_member_mentions` 默认为 `true`。设为 `false` 后，包含指定成员 `at` 段的群发送请求返回 `UNSUPPORTED_SEGMENT`。`@全体` 仍可使用。
- **群 @ 消息前缀**：`[qq].prepend_self_mention_on_group_at` 默认关闭。开启后，收到 `GROUP_AT_MESSAGE_CREATE` 时在正文前补一个 `at(self_id)` 和一个半角空格，有 `reply` 时补在其后。QQ 原文中的显式提及照常转换。

## 已知限制

- 不实现频道和讨论组。
- `get_record` 不做语音转码。
- 部分群管理动作仍返回 `UNSUPPORTED_ACTION`。
- 主动消息不预检 QQ 平台配额和权限。
- 群聊 @全体要求机器人是群管理员，且每个群每天只能发送一次。
- QQ 的 `GROUP_MEMBER_ADD` / `GROUP_MEMBER_REMOVE` 事件不包含操作者，无法仅凭事件区分群主操作和成员主动退出。
- `get_msg` / `get_image` 只查询本地缓存，不访问 QQ 历史消息。
- HTTP POST 对普通入站消息会将待投递记录持久化到 SQLite，进程重启后自动补投（请求超时或进程在记录投递结果前退出时可能重复上报，下游可按 `message_id` 去重）；非消息类事件使用内存队列和有限重试，队列满、重试耗尽或进程退出时可能丢失。可通过 `get_status` 查看队列积压和丢弃计数。
- Gateway 等待 QQ 回复内置指令时，同一会话的事件保持顺序，其他会话可在有限窗口内先行处理。进程重启后从连续处理完成的检查点 Resume，并补投已写入 SQLite 的待投递消息。
- 处理事件时，若访问数据库失败，QBridge 最多重试 4 次。若服务因此停止，请排除故障后重启。
- Webhook 事件写入 SQLite 后才向 QQ 确认接收。重启后继续处理未完成的事件，切换接收方式或数据库前请等待处理完毕。
- `get_status` 和 Web 面板可按地址查看 HTTP POST 的[待上报数量和最长等待时间](API_MAPPING.md#http-post-上报状态)。
- 自动测试只使用本地模拟 QQ 服务，发布前仍需真实 QQ 验收。

## 数据库

默认数据库：

```text
data/qbridge.sqlite
```

数据库绑定 `app_id`，保存 OpenID 映射、消息、用户与群成员资料、图片缓存、Gateway 会话、待处理的 Webhook 事件和待上报的消息。

**升级到结构版本 `20261212` 时，请保留 `[identity]` 中原有的 `mode`、`salt` 和 `bits`。** 数据库会记录这三项设置，此后配置不一致时服务将拒绝启动。

如需修改，请先备份原库，再将 `storage.path` 指向新数据库。新库仅从 `mappings.toml` 导入自定义编号，其他编号可能改变，原有消息和待处理事件不会迁移。

自 `v0.1.0`（结构版本 `20261206`）起，启动时会自动将兼容旧库按版本顺序迁移到最新结构，并在跨版本迁移前于同目录生成 `.bak-<旧版本>` 备份文件。

早于 `20261206` 的旧 Beta 数据库不支持自动迁移，需停止服务、手动删除 `[storage].path` 指向的 SQLite 文件后重启；独立映射文件中的自定义绑定会在启动时重新导入。若数据库版本高于当前 QBridge 支持的版本，程序会拒绝启动并提示升级，不会修改或删除数据库。

## 开发

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

发布 CI 从 Git tag 提取版本，通过编译期环境变量 `QBRIDGE_VERSION` 注入，无需手动修改 `Cargo.toml`。在支持 POSIX 语法的 shell 中，也可为本地构建指定版本：

```sh
QBRIDGE_VERSION=0.1.0 cargo build --release --locked
```

工作区：

- `qbridge-ob11`：OneBot v11 类型、CQ 编解码和事件序列化
- `qbridge-qq`：QQ 官方 API v2、Gateway 和 Webhook 客户端
- `qbridge`：存储、协议转换、服务端和程序入口
