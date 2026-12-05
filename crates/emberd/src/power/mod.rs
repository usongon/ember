pub mod battery;
pub mod caffeinate;
pub mod helper_link;

use crate::error::Result;
use ember_proto::{BatteryStatus, HelperStatus};

/// R8：trait 为 mock 可测试性，非跨平台投机抽象。
pub trait PowerControl {
    fn hold(&mut self, reason: &str) -> Result<()>;
    fn release(&mut self) -> Result<()>;
    fn request_disablesleep(&mut self, on: bool) -> Result<()>;
    fn helper_status(&self) -> HelperStatus;
    fn battery(&self) -> Result<BatteryStatus>;
}