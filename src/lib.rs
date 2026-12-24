//! fxxkyunyundong 核心库：Rust 重写后的业务后端与桌面外壳共享同一套模块。

pub mod accounts;
pub mod activation;
pub mod error;
pub mod exporter;
pub mod faces;
pub mod license;
pub mod logging;
pub mod paths;
pub mod records;
pub mod run_options;
pub mod runner;
pub mod school;
pub mod secure_store;
pub mod services;
pub mod takeover;
pub mod track;
pub mod trackgen;
pub mod upstream;

pub use license::license;
