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
}
