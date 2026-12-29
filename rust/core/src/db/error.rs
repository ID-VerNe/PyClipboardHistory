//! 数据层错误类型。

use thiserror::Error;

/// 数据库操作错误。
///
/// 所有公开 API 均返回 `Result<_, DbError>`，不会因数据库异常而 panic。
#[derive(Debug, Error)]
pub enum DbError {
    /// 底层 SQLite 错误。
    #[error("SQLite 错误: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// 文件系统错误（创建数据目录等）。
    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),

    /// 无法确定用户主目录，无法计算默认数据库路径。
    #[error("无法确定用户主目录")]
    HomeDirNotFound,

    /// 目标历史记录不存在。
    #[error("未找到编号为 {0} 的历史记录")]
    NotFound(i64),

    /// 文本条目的内容不能为空或仅包含空白字符。
    #[error("文本内容不能为空")]
    EmptyContent,

    /// 编辑后的内容与已有历史记录重复，必须拒绝保存以保持去重一致。
    #[error("内容与已有历史记录重复")]
    DuplicateContent,

    /// 分组名称不能为空或仅包含空白字符。
    #[error("分组名称不能为空")]
    EmptyGroupName,

    /// 分组名称与已有分组重复（忽略大小写）。
    #[error("分组名称已存在")]
    DuplicateGroupName,

    /// 目标分组不存在。
    #[error("未找到编号为 {0} 的分组")]
    GroupNotFound(i64),
}
