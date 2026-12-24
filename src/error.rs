//! 业务错误类型：桥接层统一转成 `{"__error": "..."}` 返回给界面。

use std::fmt;

#[derive(Debug, Clone)]
pub struct AppError {
    pub detail: String,
}

impl AppError {
    pub fn new(detail: impl Into<String>) -> Self {
        Self { detail: detail.into() }
    }

    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for AppError {}

impl From<String> for AppError {
    fn from(value: String) -> Self {
        Self { detail: value }
    }
}

impl From<&str> for AppError {
    fn from(value: &str) -> Self {
        Self { detail: value.to_string() }
    }
}

pub type AppResult<T> = Result<T, AppError>;
