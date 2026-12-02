use crate::config::Config;
use crate::error::Result;
use crate::event::FsEvent;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub mod usn;
#[cfg(windows)]
pub mod mft;
#[cfg(windows)]
pub mod elevation;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
mod linux;

pub trait NativeCollector: Send {
    fn poll(&mut self) -> Result<Vec<FsEvent>>;
    fn name(&self) -> &'static str;
    fn degraded_reason(&self) -> Option<String>;
}

#[cfg(windows)]
pub fn create(cfg: &Config) -> Result<Box<dyn NativeCollector>> {
    windows::create(cfg)
}

#[cfg(target_os = "macos")]
pub fn create(cfg: &Config) -> Result<Box<dyn NativeCollector>> {
    macos::create(cfg)
}

#[cfg(target_os = "linux")]
pub fn create(cfg: &Config) -> Result<Box<dyn NativeCollector>> {
    linux::create(cfg)
}
