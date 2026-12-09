//! diskseek 索引库：配置、扫描、索引、平台采集与常驻服务。
//!
//! CLI 与桌面界面共用同一套模块；各分组通过重导出保持原有引用路径。
//!
//! # Examples
//!
//! ```text
//! cargo run -- build --root C:/
//! cargo run -- search --text readme
//! ```
pub mod core;
pub mod config;
pub mod scan;
pub use core::{error, event, ipc, json, progress, regex};
pub use config::data;
pub use scan::{changes, collector, reconcile};
pub mod index;
pub mod platform;
pub mod serve;
