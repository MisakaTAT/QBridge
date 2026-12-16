//! QQ 平台错误。桥接层把它映射为 `ActionError::Platform`。

use std::fmt;

/// QQ API v2 常见业务错误码分类。
pub mod codes {
    /// token / appid 校验失败错误码（含官方文档码与历史兼容码）。
    pub const TOKEN_INVALID: &[i64] = &[
        40014, 42001, 11241, 11242, 11243, 11244, 11245, 11251, 11261, 11275, 100007, 100016,
    ];

    /// 获取访问凭证触发限频（可稍后重试，非凭证错误）。
    pub const TOKEN_RATE_LIMITED: i64 = 100001;

    /// 应用无接口访问权限、接口或机器人被封禁、未授予管理员权限。
    pub const PERMISSION_DENIED: &[i64] = &[11253, 11254, 11265, 11282];

    /// 分片上传可退避重试的平台临时错误码。
    pub const CHUNK_UPLOAD_RETRYABLE: &[i64] = &[40093001, 850027];

    /// 被动回复失效、过期、次数超限或 `msg_id + msg_seq` 去重错误码。
    pub const PASSIVE_REPLY_REJECTED: &[i64] = &[
        50045,    // 不能回复机器人自己产生的消息
        50046,    // 非 at 机器人消息
        304026,   // 回复的消息 id 错误
        304027,   // 回复的消息过期
        304028,   // 非 At 当前用户的消息不允许回复
        304103,   // 被动回复失效
        40034005, // 回复消息 msg_id 已过期
        40034024, // 请求参数 msg_id 无效或越权
        40034128, // 被动回复时间或次数超限
        40054005, // 消息被去重（msg_id + msg_seq）
    ];

    /// 群已注销/解散或机器人已不在群内（查群列表时可忽略该群）。
    pub const GROUP_UNAVAILABLE: &[i64] = &[
        1100104,  // 该群已失效或当前群已不存在
        40011028, // 请求的资源不存在（用户/群已注销）
        40034101, // 机器人非群成员
        40054003, // 机器人不是群成员
    ];

    /// 异步操作已受理（等待平台审核，通常伴随 HTTP 201/202 返回）。
    pub const ASYNC_ACCEPTED: &[i64] = &[
        304023, // 推送消息异步调用成功，等待人工审核
        304024, // 回复消息异步调用成功，等待人工审核
    ];

    /// 返回 QQ OpenAPI 公共错误码对应的中文说明。
    pub fn reason(code: i64) -> Option<&'static str> {
        match code {
            // 账号与基础对象
            10000 => Some("不支持的操作"),
            10001 => Some("账号或请求参数异常"),
            10002 => Some("请求头异常"),
            10003 => Some("子频道或机器人信息异常"),
            10004 => Some("频道异常或机器人不存在"),
            10044 => Some("从协议头获取 uin 失败"),
            11004 => Some("生成分享 ARK 失败，请稍后重试"),
            // 获取访问凭证
            100001 => Some("获取凭证请求过于频繁，请降低调用频率后重试"),
            100007 => Some("AppID 无效，或机器人已被封禁/删除"),
            100016 => Some("AppID 或 ClientSecret 不正确"),
            // 鉴权、AppID、权限
            11241 => Some("参数中缺少 token"),
            11242 => Some("校验 token 失败，系统错误（可重试一次）"),
            11243 => Some("校验 token 未通过，请检查 token 配置"),
            11251 | 11261 | 11275 => Some("参数中缺少或填错 appid"),
            11252 => Some("检查应用权限失败，系统错误（可重试一次）"),
            11253 => Some("应用未获得调用该接口的权限，需向平台申请"),
            11254 => Some("应用接口已被封禁"),
            11262 => Some("当前接口不支持使用机器人 Bot Token 调用"),
            11263 => Some("检查频道权限失败，系统错误（可重试一次）"),
            11264 => Some("频道权限未通过，请确认授权与 guild_id"),
            11265 => Some("机器人已被封禁"),
            11273 => Some("检查用户权限失败，不支持使用 Bearer Token 调用"),
            11274 => Some("用户 OAuth 未授予该接口权限"),
            11281 => Some("检查管理员权限失败，系统错误（可重试一次）"),
            11282 => Some("未授予管理员权限"),
            11301 | 11302 => Some("HTTP Header 无效"),
            11303 => Some("获取昵称失败"),
            11304 => Some("获取头像失败"),
            11305 => Some("获取频道 ID 失败"),
            11306 => Some("获取频道信息失败"),
            12001 => Some("替换 ID 失败"),
            12002 => Some("请求体错误"),
            12003 => Some("回包错误"),
            20028 => Some("子频道消息触发限频"),
            22006 => Some("消息类型与内容不匹配"),
            40007 => Some("已下发内容前缀不可修改"),
            // 消息格式、流式与 Markdown
            50001 => Some("服务内部错误，请稍后重试"),
            50002 => Some("频率限制，请降低调用频率"),
            50006 => Some("消息不能为空"),
            50035 => Some("form-data 内容异常"),
            50037 => Some("Markdown 消息只支持 markdown 或 keyboard 组合"),
            50038 => Some("非同频道同子频道"),
            50039 => Some("获取消息失败"),
            50040 => Some("消息模板类型错误"),
            50041 => Some("Markdown 参数有空值"),
            50042 => Some("Markdown 列表长度达上限"),
            50043 => Some("guild_id 转换失败"),
            50045 => Some("不能回复机器人自己产生的消息"),
            50046 => Some("非 @机器人 消息"),
            50047 => Some("非机器人产生的消息或 @机器人 消息"),
            50048 => Some("message_id 不能为空"),
            50049 => Some("只能修改含有 keyboard 元素的消息"),
            50050 => Some("修改消息时 keyboard 元素不能为空"),
            50051 => Some("只能修改机器人自己发送的消息"),
            50053 => Some("修改消息错误"),
            50054 => Some("Markdown 模板参数错误"),
            50055 => Some("无效的 Markdown content"),
            50056 => Some("不允许发送原生 Markdown content"),
            50057 => Some("Markdown 只支持原生语法或模板二选一"),
            50059 => Some("输入类型错误"),
            // 发送与媒体
            304003 => Some("URL 未报备"),
            304004 => Some("没有发送 Ark 消息权限"),
            304005 => Some("Embed 长度超限"),
            304006 => Some("后台配置错误"),
            304007 => Some("查询频道异常"),
            304008 => Some("查询机器人异常"),
            304009 => Some("查询子频道异常"),
            304010 => Some("图片转存错误"),
            304011 => Some("模板不存在"),
            304012 => Some("获取模板错误"),
            304014 => Some("没有模板权限"),
            304016 => Some("发消息错误"),
            304017 => Some("图片上传错误"),
            304018 => Some("机器人未连接 Gateway"),
            304019 => Some("@全体成员 次数超限"),
            304020 => Some("文件大小超限"),
            304021 => Some("下载文件错误"),
            304022 => Some("推送消息时间受限"),
            304023 => Some("推送消息异步调用成功，等待人工审核"),
            304024 => Some("回复消息异步调用成功，等待人工审核"),
            304025 => Some("消息被安全打击"),
            304026 => Some("回复的消息 ID 错误"),
            304027 => Some("回复的消息已过期"),
            304028 => Some("非 @当前用户 的消息不允许回复"),
            304029 => Some("调用语料服务错误"),
            304030 => Some("语料不匹配"),
            304031 => Some("私信已关闭"),
            304032 => Some("私信不存在"),
            304033 => Some("拉取私信错误"),
            304034 => Some("不是私信成员"),
            304035 => Some("推送消息超过子频道数量限制"),
            304036 => Some("没有 Markdown 模板权限"),
            304037 => Some("没有发送消息按钮组件的权限"),
            304038 => Some("消息按钮组件不存在"),
            304039 => Some("消息按钮组件解析错误"),
            304040 => Some("消息按钮组件内容错误"),
            304044 => Some("获取消息设置错误"),
            304045 => Some("子频道主动消息数限频"),
            304046 => Some("不允许在此子频道发主动消息"),
            304047 => Some("主动消息推送超过限制的子频道数"),
            304048 => Some("不允许在此频道发主动消息"),
            304049 => Some("私信主动消息数限频"),
            304050 => Some("私信主动消息总量限频"),
            304051 => Some("消息设置引导请求构造错误"),
            304052 => Some("发送消息设置引导超频"),
            304061 => Some("消息内容无效"),
            304062 => Some("订阅按钮数量达到上限"),
            304064 => Some("订阅消息未授权"),
            304080 => Some("文件信息无效"),
            304103 => Some("消息 ID 已过期，不能回复"),
            305007 => Some("键盘样式参数错误"),
            340067 => Some("获取机器人信息失败"),
            340069 => Some("消息类型无效"),
            // 撤回
            306001 => Some("撤回消息参数错误"),
            306002 => Some("撤回消息 ID 错误"),
            306003 => Some("获取消息失败（可重试）"),
            306004 => Some("没有撤回该消息的权限"),
            306005 => Some("消息撤回失败（可重试）"),
            306006 => Some("获取子频道失败（可重试）"),
            306009 => Some("用户 openid 无效"),
            // 互动回调
            630001 => Some("互动回调数据更新参数无效"),
            630002 => Some("互动回调数据更新获取 AppID 失败"),
            630003 => Some("互动回调数据 AppID 不匹配"),
            630004 => Some("互动回调数据更新内部存储错误"),
            630005 => Some("互动回调数据更新内部存储读取错误"),
            630006 => Some("互动回调数据更新读取请求 AppID 失败"),
            630007 => Some("互动回调数据过大"),
            // 发消息与编辑消息
            1100100 => Some("安全打击：消息被限频"),
            1100101 => Some("安全打击：内容涉及敏感，请修改后重试"),
            1100102 => Some("安全打击：暂未获得新功能体验资格"),
            1100103 => Some("安全打击"),
            1100104 => Some("安全打击：该群已失效或不存在"),
            1100300 => Some("系统内部错误"),
            1100301 => Some("调用方不是群成员"),
            1100302 => Some("获取指定频道名称失败"),
            1100303 => Some("主页频道非管理员不允许发消息"),
            1100304 => Some("@次数鉴权失败"),
            1100305 => Some("TinyId 转换 Uin 失败"),
            1100306 => Some("非私有频道成员"),
            1100307 => Some("非白名单应用子频道"),
            1100308 => Some("触发频道内限频"),
            1100499 => Some("发消息其他错误"),
            3300006 => Some("编辑消息触发安全打击"),
            // 富媒体上传
            850018 => Some("群被禁言或机器人被禁言"),
            850019 => Some("不支持的文件格式"),
            850026 => Some("下载原始文件失败"),
            850027 => Some("发送数据超时，请稍后重试"),
            850031 => Some("上传文件超过大小限制"),
            // 群管理
            40011028 => Some("请求的资源不存在（用户或群已注销/解散）"),
            40103002 => Some("群管理请求错误"),
            40103011 => Some("操作失败，机器人已关闭该操作权限"),
            40103012 => Some("操作失败，群主已关闭机器人的该操作权限"),
            // 菜单与指令面板
            40030001 => Some("菜单或面板参数错误"),
            40030006 => Some("指令面板不存在"),
            40030008 => Some("URL 格式错误（需以 https:// 开头）"),
            40030009 => Some("指令面板操作进行中，请稍后重试"),
            40030011 => Some("生效场景不合法（仅支持 c2c/group/channel/dm）"),
            40030012 => Some("生效范围不合法（仅支持 all/specific）"),
            40030013 => Some("菜单或面板项超出数量限制"),
            40030014 => Some("菜单类型不合法（仅支持 switch/send_message/link/menu）"),
            40030015 => Some("面板元素类型不合法（仅支持 command/link）"),
            40030016 => Some("必填字段缺失"),
            40030017 => Some("操作类型不合法（仅支持 add/del）"),
            40030018 => Some("当前场景不支持此操作"),
            40030020 => Some("菜单或面板内容存在安全风险，请修改后重试"),
            40030021 => Some("全局面板不支持添加指定关联对象"),
            // 图片素材库
            40035001 => {
                Some("图片格式不支持（需为 png/jpeg/gif/webp 且扩展名与 Content-Type 一致）")
            }
            40035002 => Some("图片超过大小上限（默认 10MB）"),
            40035003 => Some("上传任务不存在、已过期（超过 4 小时）或不属于当前机器人"),
            40035006 => Some("图片素材服务端内部错误，可稍后重试"),
            40035007 => Some("图片数量超过上限（100 张），请删除部分图片后重试"),
            40035008 => Some("图片不存在或已被删除"),
            40035009 => Some("图片已过期或已被删除，引用链接不再可用"),
            40035010 => Some("图片引用链接无效或不属于当前机器人"),
            // 群/单聊发消息与上传接口错误码
            40034004 => Some("富媒体信息转存失败，请重试"),
            40034005 => Some("回复消息 msg_id 已过期"),
            40034006 => Some("消息内容违规"),
            40034008 => Some("Markdown 参数有空值"),
            40034009 => Some("Markdown 参数包含换行符"),
            40034010 => Some("模板参数中不能含有 Markdown 语法"),
            40034011 => Some("无效的 Markdown 内容"),
            40034024 => Some("请求参数 msg_id 无效或越权"),
            40034025 => Some("请求参数 event_id 无效"),
            40034026 => Some("请求参数 event_id 已过期"),
            40034027 => Some("该事件不支持回复消息"),
            40034029 => Some("内联键盘行或列超限"),
            40034100 => Some("主动消息发送超过频控限制"),
            40034101 | 40054003 => Some("机器人不是群成员"),
            40034105 => Some("主动消息发送失败，无权限"),
            40034106 => Some("消息不支持该指令类型"),
            40034108 => Some("指令参数长度超限"),
            40034109 => Some("指令参数解析失败"),
            40034122 => Some("召回消息已达区间上限"),
            40034123 => Some("不支持召回消息"),
            40034124 => Some("Markdown 消息参数错误"),
            40034127 => Some("无 Markdown 模板权限"),
            40034128 => Some("被动回复时间或次数超限"),
            40054002 => Some("机器人已被禁言"),
            40054004 => Some("无好友关系"),
            40054005 => Some("消息被去重，请使用不同的 msg_seq"),
            40054006 => Some("验证好友关系失败，请重试"),
            40054007 => Some("消息长度超限"),
            40054010 => Some("不允许发送 URL"),
            40054013 => Some("用户已拒收消息"),
            40054016 => Some("机器人已下线"),
            40054018 => Some("消息过长或异常"),
            40061001 => Some("撤回请求参数无效"),
            40061002 => Some("撤回请求参数 msgid 无效"),
            40062003 => Some("无撤回操作权限"),
            40064004 => Some("已超出消息撤回时限（超过 2 分钟不可撤回）"),
            40064009 => Some("消息已被其他成员撤回"),
            40064010 => Some("消息已被本机器人撤回，无法重复操作"),
            40093001 => Some("文件上传失败（BDH 通道异常），请重试"),
            40093002 => Some("超过今日发送文件容量上限"),
            40184001 => Some("无好友关系，无法查询或发送消息"),
            50055001 | 50055002 => Some("消息发送异常，请稍后重试"),
            50055006 => Some("ARK 消息发送异常，请稍后重试"),
            50065001 => Some("消息撤回失败，请稍后重试"),
            // 频道专属及大类区间兜底
            301000..=301099 => Some("子频道权限错误"),
            302000..=302099 => Some("日程接口错误"),
            501000..=501999 => Some("频道公告或精华消息错误"),
            502000..=502099 => Some("频道禁言错误"),
            503001..=503099 => Some("论坛帖子错误"),
            504000..=504999 => Some("消息频率设置错误"),
            610000..=619999 => Some("频道权限错误"),
            620001..=629999 => Some("表情表态错误"),
            1000000..=2999999 => Some("发消息错误"),
            3000000..=3999999 => Some("编辑消息错误"),
            _ => None,
        }
    }
}

/// QQ OpenAPI HTTP 状态码分类。
pub mod http_status {
    pub const OK: u16 = 200;
    pub const CREATED: u16 = 201;
    pub const ACCEPTED: u16 = 202;
    pub const NO_CONTENT: u16 = 204;
    pub const UNAUTHORIZED: u16 = 401;
    pub const NOT_FOUND: u16 = 404;
    pub const METHOD_NOT_ALLOWED: u16 = 405;
    pub const TOO_MANY_REQUESTS: u16 = 429;
    pub const INTERNAL_SERVER_ERROR: u16 = 500;
    pub const GATEWAY_TIMEOUT: u16 = 504;

    /// 是否为异步操作已受理状态码（`201`、`202`，响应体可能携带 error body）。
    pub fn is_async_accepted(status: u16) -> bool {
        matches!(status, CREATED | ACCEPTED)
    }

    /// 返回官方 OpenAPI HTTP 状态码对应的原因说明。
    pub fn reason(status: u16) -> Option<&'static str> {
        match status {
            OK => Some("成功"),
            CREATED | ACCEPTED => Some("异步操作成功，响应体包含审核或错误详情"),
            NO_CONTENT => Some("成功，无响应体"),
            UNAUTHORIZED => Some("认证失败"),
            NOT_FOUND => Some("未找到 API"),
            METHOD_NOT_ALLOWED => Some("HTTP 方法不允许"),
            TOO_MANY_REQUESTS => Some("频率限制"),
            INTERNAL_SERVER_ERROR | GATEWAY_TIMEOUT => Some("服务端处理失败"),
            _ => None,
        }
    }
}

/// QQ Gateway WebSocket 关闭码分类。
pub mod ws_codes {
    pub const INVALID_OPCODE: u16 = 4001;
    pub const INVALID_PAYLOAD: u16 = 4002;
    pub const AUTH_FAILED: u16 = 4004;
    pub const INVALID_SESSION: u16 = 4006;
    pub const INVALID_SEQ: u16 = 4007;
    pub const RATE_LIMITED: u16 = 4008;
    pub const SESSION_EXPIRED: u16 = 4009;
    pub const INVALID_SHARD: u16 = 4010;
    pub const SHARDING_REQUIRED: u16 = 4011;
    pub const INVALID_VERSION: u16 = 4012;
    pub const INVALID_INTENT: u16 = 4013;
    pub const DISALLOWED_INTENT: u16 = 4014;
    pub const INTERNAL_ERROR_START: u16 = 4900;
    pub const INTERNAL_ERROR_END: u16 = 4913;
    pub const BOT_OFFLINE_SANDBOX_ONLY: u16 = 4914;
    pub const BOT_BANNED: u16 = 4915;

    /// 不可重连（既不能 RESUME 也不能 IDENTIFY）的关闭码。
    pub fn is_fatal(code: u16) -> bool {
        matches!(
            code,
            INVALID_OPCODE
                | INVALID_PAYLOAD
                | AUTH_FAILED
                | INVALID_SHARD
                | SHARDING_REQUIRED
                | INVALID_VERSION
                | INVALID_INTENT
                | DISALLOWED_INTENT
                | BOT_OFFLINE_SANDBOX_ONLY
                | BOT_BANNED
        )
    }

    /// 不可 RESUME、必须清空会话后重新 IDENTIFY 的关闭码。
    pub fn should_reset_session(code: u16) -> bool {
        matches!(
            code,
            INVALID_SESSION | INVALID_SEQ | INTERNAL_ERROR_START..=INTERNAL_ERROR_END
        )
    }

    /// 可保留会话尝试 RESUME 重连的关闭码（如 `4008`、`4009`）。
    pub fn is_resumable(code: u16) -> bool {
        matches!(code, RATE_LIMITED | SESSION_EXPIRED)
    }

    /// 返回官方 WebSocket 关闭码对应的原因说明。
    pub fn reason(code: u16) -> Option<&'static str> {
        match code {
            INVALID_OPCODE => Some("无效的 opcode"),
            INVALID_PAYLOAD => Some("无效的 payload"),
            AUTH_FAILED => Some("鉴权失败"),
            INVALID_SESSION => Some("无效的 session id，无法继续 resume，需重新 identify"),
            INVALID_SEQ => Some("seq 错误"),
            RATE_LIMITED => Some("发送 payload 过快，请重连并遵守频控限制"),
            SESSION_EXPIRED => Some("连接已过期，请重连并执行 resume"),
            INVALID_SHARD => Some("无效的 shard"),
            SHARDING_REQUIRED => Some("需处理的 guild 过多，请合理分片"),
            INVALID_VERSION => Some("无效的 version"),
            INVALID_INTENT => Some("无效的 intent"),
            DISALLOWED_INTENT => Some("intent 无权限"),
            INTERNAL_ERROR_START..=INTERNAL_ERROR_END => Some("内部错误，请重连"),
            BOT_OFFLINE_SANDBOX_ONLY => {
                Some("机器人已下架，仅允许连接沙箱环境，请断开并检查连接环境")
            }
            BOT_BANNED => Some("机器人已封禁，不允许连接，请断开并申请解封后再连接"),
            _ => None,
        }
    }
}

/// QQ 官方 API、鉴权、网络和响应解析错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// 鉴权失败：凭证无效、token 被拒绝或权限不足。
    Auth(String),
    /// 平台返回了非 0 的业务错误码。
    Api {
        http_status: u16,
        code: Option<i64>,
        message: String,
        /// QQ 平台链路追踪 ID（响应体 `trace_id` 或响应头 `X-Tps-trace-ID`）。
        trace_id: Option<String>,
    },
    /// 连接失败、超时或响应读取失败。
    Network(String),
    /// 响应无法解析或缺少必需字段。
    Decode(String),
    /// 调用参数或客户端配置不合法。
    InvalidInput(String),
    /// 本地文件读写或后台计算任务失败。
    Io(String),
}

impl Error {
    pub fn is_auth(&self) -> bool {
        matches!(self, Self::Auth(_))
    }

    pub fn auth(message: impl Into<String>) -> Self {
        Self::Auth(message.into())
    }

    /// 日志保留原始错误说明，只截断长 Base64 载荷。
    pub fn log_detail(&self) -> String {
        crate::redact::text(&self.to_string())
    }

    pub fn network(message: impl Into<String>) -> Self {
        Self::Network(message.into())
    }

    pub fn decode(message: impl Into<String>) -> Self {
        Self::Decode(message.into())
    }

    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::InvalidInput(message.into())
    }

    pub fn io(message: impl Into<String>) -> Self {
        Self::Io(message.into())
    }

    /// 返回 HTTP 状态码（如果存在）。
    pub fn http_status(&self) -> Option<u16> {
        match self {
            Self::Api { http_status, .. } => Some(*http_status),
            _ => None,
        }
    }

    /// 返回平台业务错误码（如果存在）。
    pub fn code(&self) -> Option<i64> {
        match self {
            Self::Api { code, .. } => *code,
            _ => None,
        }
    }

    /// 返回平台业务错误码对应的内置说明（如果已收录）。
    pub fn code_reason(&self) -> Option<&'static str> {
        self.code().and_then(codes::reason)
    }

    /// 返回平台链路追踪 ID（如果存在）。
    pub fn trace_id(&self) -> Option<&str> {
        match self {
            Self::Api { trace_id, .. } => trace_id.as_deref().filter(|id| !id.is_empty()),
            _ => None,
        }
    }

    /// 是否属于 QQ 平台 token 失效错误码。
    pub fn is_token_invalid_code(code: i64) -> bool {
        codes::TOKEN_INVALID.contains(&code)
    }

    /// 是否属于平台异步受理（HTTP `201`/`202` 或 `304023`/`304024` 等待人工审核）。
    pub fn is_async_accepted(&self) -> bool {
        self.http_status()
            .is_some_and(http_status::is_async_accepted)
            || self
                .code()
                .is_some_and(|code| codes::ASYNC_ACCEPTED.contains(&code))
    }

    /// 是否触发 HTTP `429` 频率限制。
    pub fn is_rate_limited(&self) -> bool {
        self.http_status() == Some(http_status::TOO_MANY_REQUESTS)
    }

    /// 是否表示远端图片素材已确认不存在或已被删除（`40035008` 或无业务错误码的 HTTP `404`）。
    pub fn is_media_image_missing(&self) -> bool {
        matches!(self.code(), Some(40035008))
            || (self.http_status() == Some(http_status::NOT_FOUND) && self.code().is_none())
    }

    /// 是否属于 QQ 平台权限不足错误码（如 `11253`、`11254`）。
    pub fn is_permission_denied(&self) -> bool {
        self.code()
            .is_some_and(|code| codes::PERMISSION_DENIED.contains(&code))
    }

    /// 是否表示目标群已注销/解散或机器人已不在群内（且非权限错误）。
    pub fn is_group_unavailable(&self) -> bool {
        if self.is_permission_denied() {
            return false;
        }
        self.http_status() == Some(http_status::NOT_FOUND)
            || self
                .code()
                .is_some_and(|code| codes::GROUP_UNAVAILABLE.contains(&code))
    }

    /// 是否属于分片上传可退避重试的错误（网络错误、429、5xx 或平台临时码）。
    pub fn is_chunk_retryable(&self) -> bool {
        match self {
            Self::Network(_) => true,
            Self::Api {
                http_status, code, ..
            } => {
                *http_status == http_status::TOO_MANY_REQUESTS
                    || *http_status >= 500
                    || code.is_some_and(|code| codes::CHUNK_UPLOAD_RETRYABLE.contains(&code))
            }
            _ => false,
        }
    }

    /// 是否属于 QQ 明确拒绝被动回复（`msg_id` 过期、次数超限或 `msg_seq` 去重）的 4xx 错误。
    pub fn is_passive_reply_rejected(&self) -> bool {
        let Self::Api {
            http_status,
            code,
            message,
            ..
        } = self
        else {
            return false;
        };
        if !(400..500).contains(http_status) {
            return false;
        }
        if matches!(code, Some(304080 | 40035009 | 40035010)) {
            return false;
        }
        if code.is_some_and(|code| codes::PASSIVE_REPLY_REJECTED.contains(&code)) {
            return true;
        }
        let lower = message.to_ascii_lowercase();
        lower.contains("msg_id") || lower.contains("msg_seq") || message.contains("被动")
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auth(message) => write!(formatter, "QQ authentication failed: {message}"),
            Self::Api {
                http_status,
                code,
                message,
                trace_id,
            } => {
                let trace = trace_id.as_deref().filter(|id| !id.is_empty());
                let detail = if !message.is_empty() {
                    message.as_str()
                } else {
                    code.and_then(codes::reason)
                        .or_else(|| http_status::reason(*http_status))
                        .unwrap_or("")
                };
                match (code, trace) {
                    (Some(code), Some(trace)) => write!(
                        formatter,
                        "QQ API error (HTTP {http_status}, code {code}, trace_id {trace}): {detail}"
                    ),
                    (Some(code), None) => write!(
                        formatter,
                        "QQ API error (HTTP {http_status}, code {code}): {detail}"
                    ),
                    (None, Some(trace)) => write!(
                        formatter,
                        "QQ API error (HTTP {http_status}, code none, trace_id {trace}): {detail}"
                    ),
                    (None, None) => write!(
                        formatter,
                        "QQ API error (HTTP {http_status}, code none): {detail}"
                    ),
                }
            }
            Self::Network(message) => write!(formatter, "QQ network error: {message}"),
            Self::Decode(message) => write!(formatter, "QQ response decode error: {message}"),
            Self::InvalidInput(message) => write!(formatter, "QQ invalid input: {message}"),
            Self::Io(message) => write!(formatter, "QQ local I/O error: {message}"),
        }
    }
}

impl std::error::Error for Error {}
