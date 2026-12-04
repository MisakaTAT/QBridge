//! QQ 官方机器人 API v2 平台限制常量。
//!
//! 仅存放 QQ 官方文档定义的硬性数值限制；
//! QQ 业务错误码在 `crate::error`，QBridge 自身的运行参数保留在 `qbridge::config`。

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
/// Markdown 图片素材上传体积上限（10 MB）。
pub const MARKDOWN_IMAGE_MAX_BYTES: usize = 10_000_000;
/// 远程图片整图下载上限（20 MB）
pub const IMAGE_DOWNLOAD_MAX_BYTES: usize = 20_000_000;
/// 富媒体分片上传体积上限（200 MiB）。
pub const CHUNKED_MEDIA_MAX_BYTES: usize = 200 * 1024 * 1024;
/// 分片上传 `upload_prepare` 要求的前 10M 头部哈希长度（字节）。
pub const MD5_10M_BYTES: usize = 10_002_432;
