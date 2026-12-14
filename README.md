# QBridge

**QQ 官方机器人 ↔ OneBot v11 的 Rust 协议桥。**

QQ 官方机器人使用 OpenID、官方消息 ID 和专用富媒体接口，而大量机器人框架和插件仍基于 OneBot v11。QBridge 负责在两者之间完成协议转换、ID 映射、消息缓存和事件分发，让现有 OneBot v11 客户端直接接入 QQ 官方机器人，无需逆向 QQ 协议。

```mermaid
flowchart LR
    subgraph QQ["QQ 官方平台"]
        GW["Gateway WebSocket"]
        WH["Webhook"]
    end

    subgraph QB["QBridge 协议桥"]
        API["qbridge-qq<br/>API v2 / Gateway / Webhook"]
        BRIDGE["qbridge<br/>身份映射 / 消息缓存 / CQ 转换"]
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
    BRIDGE <--> HTTP
    BRIDGE <--> FWS
    BRIDGE <--> RWS
    BRIDGE --> POST
    HTTP <--> CLIENT
    FWS <--> CLIENT
    RWS <--> CLIENT
    POST --> CLIENT
```

完整接口参数、消息段、事件与错误码见 [API_MAPPING.md](API_MAPPING.md)。当前支持**群聊**与**单聊（C2C）**，不支持频道与讨论组。

## 为什么使用 QBridge

如果你已有基于 OneBot v11 的机器人框架或插件，希望从非官方协议端迁移到 QQ 官方机器人而不重写业务代码，直接将协议端替换为 QBridge 即可：

- **上游使用官方接口**：直接对接 QQ 官方机器人 API v2，降低风控与协议失效带来的维护成本。
- **下游保持 OneBot v11**：现有框架与插件只需改连 QBridge，无需重新适配 QQ 官方接口。
- **单二进制部署**：独立运行，不依赖桌面 QQ 客户端或复杂运行时环境。

## 环境要求

- Rust 1.88 或更新版本（仅源码构建需要）
- 已开通 QQ 官方机器人 API 的应用
- 按需在 QQ 开放平台开通 Markdown、群管理、素材上传、群成员等接口权限（缺少授权时常见报错为 `11253 应用无接口访问权限`）

## 快速开始

### 方式一：直接启动（Web 初始化）

从 Releases 下载预编译包，或从源码构建后不准备 `qbridge.toml` 直接运行：

```sh
# 源码构建（预编译包直接运行 ./qbridge）
cargo build --release --locked
target/release/qbridge
```

找不到配置文件时，QBridge 会自动启动初始化面板（默认监听 `127.0.0.1:5780`）并在终端打印随机初始密码。打开浏览器后：

1. 使用初始密码登录并修改密码。
2. 填写 QQ 官方机器人的 `AppID` 与 `AppSecret`，保存后生成 `qbridge.toml` 并启动服务。
3. 四种 OneBot 接入方式默认关闭，按需在「OneBot 接入」页面中开启。

远程访问初始化面板时可指定监听地址：

```sh
QBRIDGE_WEB_BIND=0.0.0.0:5780 target/release/qbridge
```

### 方式二：手动编写配置文件

复制示例配置并按需修改 `app_id`、密钥及下游传输，校验通过后启动：

```sh
cp qbridge.example.toml qbridge.toml
# 编辑 qbridge.toml（或导出其中引用的环境变量）
target/release/qbridge --check
target/release/qbridge
```

### 环境变量

QBridge 的环境变量分为两类：

**1. 程序直接读取的运行环境变量**

| 环境变量 | 说明 | 默认值 |
| --- | --- | --- |
| `QBRIDGE_WEB_ENABLED` | 省略 `[web]` 段时是否启用 Web 面板（`true`/`false`） | `false`（Docker 镜像为 `true`；无配置文件时总是启用） |
| `QBRIDGE_WEB_BIND` | Web 面板监听地址（未在 `[web].bind` 中指定时生效） | `127.0.0.1:5780`（Docker 镜像为 `0.0.0.0:5780`） |
| `QBRIDGE_WEB_TOKEN` | 未配置 `[web].token` 时的面板密码或初始密码 | 未设置时随机生成并打印到标准输出 |

**2. 通过 `{ env = "NAME" }` 引用的密钥变量**

为避免明文写入 `qbridge.toml`，密钥字段支持写成 `{ env = "NAME" }`（在 Web 面板中对 QQ `AppSecret`、OB11 `access_token` 和图片下载代理点击「改用环境变量」时，会自动填入下方对应默认变量名）。注意：配置中写成 `{ env = "NAME" }` 时，该环境变量必须已定义，否则启动或 `--check` 会报错。

| 推荐 / 默认变量名 | 对应配置项 |
| --- | --- |
| `QBRIDGE_QQ_SECRET` | `[qq].secret`（QQ `AppSecret`，面板默认填入） |
| `QBRIDGE_TOKEN` | 顶层 `access_token`（OB11 鉴权密钥，面板默认填入） |
| `QBRIDGE_IMAGE_DOWNLOAD_PROXY` | `[image_download].proxy`（图片下载代理地址，面板默认填入） |
| `QBRIDGE_POST_SECRET` | `[[http_post]].secret`（HTTP POST 签名密钥，示例配置使用） |

### 常用命令

下表用 `qbridge` 代表可执行文件（源码构建为 `target/release/qbridge`，预编译包为 `./qbridge`）：

| 用途 | 命令 | 说明 |
| --- | --- | --- |
| 启动 | `qbridge` | 读取当前目录的 `qbridge.toml`；文件不存在时进入 Web 初始化 |
| 指定配置启动 | `qbridge --config ./bot.toml` | 使用指定的配置文件 |
| 检查配置 | `qbridge --check` | 校验配置文件、引用的环境变量及 `mappings.toml`，不连接 QQ |
| 检查指定配置 | `qbridge --check --config ./bot.toml` | 校验指定配置文件及其关联资源 |
| 健康检查 | `qbridge --healthcheck [--config PATH]` | 探测本地运行中的 QBridge 实例（供容器 `HEALTHCHECK` 使用） |
| 查看版本 | `qbridge --version` 或 `qbridge -V` | 输出版本号，不读取配置 |
| 查看帮助 | `qbridge --help` 或 `qbridge -h` | 显示命令用法，不读取配置 |

发布包的版本来自 Git tag（如 `v0.1.0` 显示 `qbridge 0.1.0`）；本地构建默认显示 `qbridge 0.0.0-dev`。

### Docker 部署

Docker Hub 镜像为 [`misakatat/qbridge`](https://hub.docker.com/r/misakatat/qbridge)（支持 `linux/amd64` 与 `linux/arm64`），默认使用 `--config /app/data/qbridge.toml` 并开启 Web 面板（`0.0.0.0:5780`）。

直接启动（无需预先准备配置文件）：

```sh
docker run -d --name qbridge --restart unless-stopped \
  -p 5780:5780 -p 5700:5700 \
  -v "$(pwd)/data:/app/data" \
  misakatat/qbridge:latest

docker logs qbridge
```

从日志查看随机初始密码，访问 `http://<主机>:5780` 完成初始化；也可通过 `-e QBRIDGE_WEB_TOKEN=...` 指定初始密码，并按需传入 `QBRIDGE_QQ_SECRET`、`QBRIDGE_TOKEN` 等环境变量。

使用 Docker Compose 时可直接参考 [docker-compose.yml](docker-compose.yml)：

```sh
docker compose up -d
docker logs qbridge
```

`/app/data` 统一持久化 `qbridge.toml`、`qbridge.sqlite`、`mappings.toml` 与 `logs/`。镜像内置 `tzdata` 与 `HEALTHCHECK`。容器内启用 HTTP API、正向 WS 或 Webhook 时，请将对应 `bind` 设为 `0.0.0.0:<端口>`。如需本地构建镜像，可执行 `docker build -t qbridge .`。

## 能力

详细参数、消息段组合规则与错误码见 [API_MAPPING.md](API_MAPPING.md)。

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
- [x] 图文卡片
- [x] Ark 卡片
- [x] 单聊流式消息
- [x] 单聊输入状态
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
- [x] 单人禁言
- [x] 群禁言查询
- [x] 踢人
- [x] 踢人并拉黑
- [x] 入群申请审批
- [x] 入群申请列表
- [x] 机器人群内状态
- [x] 群黑名单查询
- [x] 群黑名单增删
- [x] 入群自动审批策略管理
- [ ] 群管理员设置
- [ ] 群名片设置
- [ ] 群名称设置
- [ ] 退群
- [ ] 群专属头衔
- [ ] 全员禁言

### 关系与平台能力

- [x] 好友列表
- [x] 陌生人信息
- [x] 头像
- [x] 机器人分享链接
- [x] C2C 自定义菜单
- [x] 指令面板
- [x] Markdown 图片素材管理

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

### 消息段（CQ 码）

标准消息段 / CQ 码：

- [x] `text`（纯文本）
- [x] `[CQ:at]`（仅群聊）
- [x] `[CQ:image]`
- [x] `[CQ:record]`
- [x] `[CQ:video]`
- [x] `[CQ:reply]`
- [x] `[CQ:node]`
- [x] `[CQ:face]` 部分支持
- [ ] `[CQ:tts]`
- [ ] `[CQ:share]`
- [ ] `[CQ:music]`
- [ ] `[CQ:xml]`
- [ ] `[CQ:json]`

扩展 CQ 码：

- [x] `[CQ:file]`
- [x] `[CQ:markdown]`
- [x] `[CQ:keyboard]`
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

### 标准动作

已实现（22 个标准动作 + `.handle_quick_operation`）：

- [x] `send_private_msg`
- [x] `send_group_msg`
- [x] `send_msg`
- [x] `delete_msg`
- [x] `get_msg`
- [x] `get_image`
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

未实现（16 个标准动作）：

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

### 扩展动作

- [x] `send_to_group`
- [x] `send_private_msg_wakeup`
- [x] `send_private_forward_msg`
- [x] `send_group_forward_msg`
- [x] `send_forward_msg`
- [x] `delete_group_msg`
- [x] `put_interaction`
- [x] `get_group_ban`
- [x] `get_group_join_request_list`
- [x] `get_group_bot_state`
- [x] `get_group_member_blacklist`
- [x] `set_group_member_blacklist`
- [x] `get_avatar`
- [x] `get_robot_share_link`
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

不支持的标准动作（及常见扩展动作 `get_online_clients`）会返回 `UNSUPPORTED_ACTION`，不支持的消息段会返回 `UNSUPPORTED_SEGMENT`，不会伪造成功响应。

## 下游接口

| 接口 | 地址 | 说明 |
| --- | --- | --- |
| HTTP API | `http://{http.bind}/{action}` | 支持 JSON、query 和表单，兼容尾斜线 |
| 正向 WebSocket | `ws://{forward_ws.bind}/`、`/api`、`/event` | `/` 通用，`/api` 仅动作，`/event` 仅事件 |
| 反向 WebSocket | `reverse_ws[].url` | 携带 `X-Self-ID`、`X-Client-Role`，配置 `access_token` 时附 `Authorization: Bearer` |
| HTTP POST | `http_post[].url` | 上报事件 JSON，配置 `secret` 时附 `X-Signature`（HMAC-SHA1） |

HTTP API 与正向 WebSocket 鉴权支持两种方式：

```text
Authorization: Bearer <token>
?access_token=<token>
```

四种下游传输默认全部禁用，可在配置文件或 Web 面板中按需启用任意组合。仅启用反向 WebSocket 或 HTTP POST 时，可省略 `[http]` 与 `[forward_ws]`；单独启用 HTTP POST 时可通过响应体快速操作触发动作。

## 关键行为与配置说明

### 被动回复与消息缓存

- 群聊和单聊被动回复窗口均为 60 分钟；单聊每条入站消息最多 4 次，群聊普通群 5 次（机器人开发者为该群群主或管理员时 50 次）。QBridge 自动维护入站消息被动池（FIFO）与 `msg_seq`；无可用被动上下文或被 QQ 拒绝时自动降级为主动消息（单聊流式消息除外）。
- 入站消息和机器人发出的消息均缓存于 SQLite，供 `get_msg`、`get_image`、引用和撤回使用；TTL 与清理周期可在 `[cache]` 中配置（与 QQ 被动回复窗口解耦）。
- 个人资料与各群成员资料分别缓存，有效期由 `[cache].profile_ttl_secs` 控制（默认 600 秒）。

### 身份映射与内置指令

- 同一用户的私聊与群成员 OpenID 共用一个本地编号；自定义群号/QQ 号映射持久化在 `[identity].mapping_file`（默认 `data/mappings.toml`），重建数据库后自动恢复。手动编辑该文件需重启 QBridge 或调用 `set_restart` 生效；通过 Web 面板或内置指令修改则即时生效。
- Web 管理面板支持按 OpenID 或编号搜索用户和群（每页 50 条），接口以字符串传输编号以避免 JS 精度损失；OneBot v11 接口仍使用数字（建议保持 `bits = 52`）。
- 可在 `[identity.commands]` 中按需开启内置指令（默认关闭，指令名可自定义）：
  - `/getopenid`：群聊查询当前群、`me` 或 `@成员` 的 OpenID；私聊查询自己的 OpenID（已绑定自定义映射时同时显示真实号码）。
  - `/registermapping`：群聊支持 `<群号>`、`me <QQ号>`、`@成员 <QQ号>` 及 `unbind [me|@成员]`；私聊支持 `<QQ号>` 与 `unbind`。
  - 权限规则：`admin_openids` 中的管理员可操作群、自己和他人；非管理员（含 `admin_openids` 为空时）默认全部拒绝，开启 `allow_self_mapping` 后允许自助查询、绑定或解绑自己。

### 图片下载与代理

- Markdown 默认保留公网图片外链并在可探测时附带宽高；回环地址、私网 IP、`localhost`、本地文件及 `[image_download].force_upload_domains` 匹配的域名会转为 QQ 素材引用（上限 10 MB）。
- 远程整图下载在内存中完成，单张上限 20 MB，相同 URL 的并发请求共享下载，总内存预算由 `[image_download].memory_budget_mib` 控制（默认 512 MiB）。URL 宽高与摘要缓存时长（默认 7 天）和素材清单刷新周期（默认 12 小时）可在 `[cache]` 中调整。
- 如需通过代理下载远程图片，可在 `[image_download].proxy` 或 Web 面板中配置（未配置时直连；回环地址、私网 IP 和 `localhost` 始终直连，重定向按每次跳转的主机选路）：

| 代理类型 | 示例 |
| --- | --- |
| HTTP | `http://127.0.0.1:7890` |
| HTTPS | `https://proxy.example.com:8443` |
| SOCKS5 | `socks5://127.0.0.1:1080` |
| SOCKS5H（由代理解析域名） | `socks5h://127.0.0.1:1080` |

代理需要认证时写成 `用户名:密码@主机:端口`（如 `socks5h://user:pass@127.0.0.1:1080`，保留字符需百分号编码，如 `@` 写为 `%40`）；也支持 `proxy = { env = "QBRIDGE_IMAGE_DOWNLOAD_PROXY" }`。

### 事件投递与恢复

- **HTTP POST**：普通入站消息的待投递记录持久化到 SQLite，进程重启后自动补投（超时重试或写状态前退出可能导致重复上报，建议下游按 `message_id` 去重）；非消息事件使用内存队列与有限重试，进程退出或队满时可能丢失。可通过 `get_status` 或 Web 面板查看各目标的[上报积压与等待时间](API_MAPPING.md#http-post-上报状态)。
- **Gateway / Webhook**：Gateway 按分片持久化 Resume 检查点并在同事务写入待投递消息；Webhook 将事件写入 SQLite 后才向 QQ 确认接收，重启后继续处理未完成事件。切换接收方式或数据库前请等待积压事件处理完毕。数据库访问失败时最多退避重试 4 次，若服务因此停止，请排除故障后重启。

## 已知限制

- 不支持频道（Guild）与讨论组。
- 主动消息不预检 QQ 平台配额与权限。
- 群聊 `@全体成员` 要求机器人为群管理员，且每群每日限用 1 次。
- QQ 的 `GROUP_MEMBER_ADD` / `GROUP_MEMBER_REMOVE` 事件默认不含操作者，无法仅凭事件区分管理员移出与成员主动退出。
- `get_msg` / `get_image` 仅查询本地缓存，不访问 QQ 历史消息；`get_record` 不支持语音转码。
- 部分群管理标准动作受 QQ 官方接口限制无法实现，调用时返回 `UNSUPPORTED_ACTION`（详见 [API_MAPPING.md](API_MAPPING.md#9-未实现动作)）。

## 数据库

默认路径：`data/qbridge.sqlite`。数据库绑定 `app_id`，保存身份映射、消息缓存、资料缓存、图片缓存、Gateway 会话、待处理 Webhook 事件及待上报消息。

- **身份规则锁定**：数据库会持久化记录 `[identity]` 中的 `mode`、`salt` 和 `bits`。此后若配置与库中记录不一致，服务将拒绝启动（升级已有数据库时也请保留原设置）。如需更改，请先备份原库并将 `[storage].path` 指向新路径（或停服删除原库重建）；新库会自动从 `mappings.toml` 导入自定义绑定，自动分配编号可能变化，历史消息与待处理事件不会迁移。
- **自动迁移**：自 `v0.1.0`（结构版本 `20261206`）起，启动时会自动将兼容旧库按版本顺序迁移至最新结构，并在跨版本迁移前于同目录生成 `.bak-<旧版本>` 备份。早于 `20261206` 的旧 Beta 数据库不支持自动迁移，需停服删除原库后重启（自定义绑定会从 `mappings.toml` 自动恢复）。若数据库版本高于当前 QBridge 支持的版本，程序会拒绝启动并提示升级，不会修改数据库。

## 开发

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

> 自动化测试使用本地模拟 QQ 服务，发版前仍需连接真实 QQ 环境验收。

发布 CI 通过编译期环境变量 `QBRIDGE_VERSION` 从 Git tag 注入版本号，本地构建也可手动指定：

```sh
QBRIDGE_VERSION=0.1.0 cargo build --release --locked
```

工作区结构：

- `qbridge-ob11`：OneBot v11 类型、CQ 编解码与事件序列化
- `qbridge-qq`：QQ 官方 API v2、Gateway 与 Webhook 客户端
- `qbridge`：SQLite 存储、协议桥接、服务端、Web 面板与程序入口
