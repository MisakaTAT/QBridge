//! QQ 官方机器人 API v2 平台限制与业务错误码常量。
//!
//! 仅存放 QQ 官方文档定义的硬性约束与错误码，作为全工作区的唯一真源；
//! QBridge 自身的运行参数（如 HTTP/WS 体积上限、缓存 TTL、队列容量）保留在 `qbridge::config`。

/// 群聊被动回复有效期（秒，官方文档：60 分钟）。
pub const GROUP_PASSIVE_WINDOW_SECS: i64 = 3600;
/// 单聊被动回复有效期（秒，官方文档：60 分钟）。
pub const PRIVATE_PASSIVE_WINDOW_SECS: i64 = 3600;

/// 群聊普通群每条入站消息的被动回复次数上限。
pub const GROUP_STANDARD_REPLY_LIMIT: i64 = 5;
/// 群聊在机器人开发者为该群群主或管理员时的被动回复次数上限。
pub const GROUP_ADMIN_REPLY_LIMIT: i64 = 50;
/// 单聊每条入站消息的被动回复次数上限。
pub const PRIVATE_REPLY_LIMIT: i64 = 4;

/// 富媒体整文件直传（Base64 / `file_data`）体积上限（5 MiB）。
pub const DIRECT_MEDIA_MAX_BYTES: usize = 5 * 1024 * 1024;
/// 富媒体分片上传体积上限（200 MiB）。
pub const CHUNKED_MEDIA_MAX_BYTES: usize = 200 * 1024 * 1024;
/// 分片上传 `upload_prepare` 要求的前 10M 头部哈希长度（字节）。
pub const MD5_10M_BYTES: usize = 10_002_432;

/// QQ API v2 常见业务错误码分类。
pub mod codes {
    /// 应用无接口访问权限。
    pub const PERMISSION_DENIED: &[i64] = &[11253, 11254];

    /// 分片上传可退避重试的平台临时错误码。
    pub const CHUNK_UPLOAD_RETRYABLE: &[i64] = &[40093001, 850027];

    /// 被动回复失效、过期、次数超限或 `msg_id + msg_seq` 去重错误码。
    pub const PASSIVE_REPLY_REJECTED: &[i64] = &[
        40034005, // 被动回复次数超限 / msg_id 失效
        40034128, // msg_id 已过期
        304103,   // 被动回复失效
        304026,   // 被动回复失效
        304027,   // 被动回复失效
        40054005, // msg_id + msg_seq 去重
    ];
}
