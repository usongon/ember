//! helper 链路：daemon 经共享 writer 向 root helper 发 SetSleep（非阻塞）。
use crate::error::{Error, Result};
use ember_proto::{codec, HelperMsg};
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};

pub type SharedHelperWriter = Arc<Mutex<Option<UnixStream>>>;

pub fn new_shared_writer() -> SharedHelperWriter { Arc::new(Mutex::new(None)) }

/// 发送 SetSleep；返回是否实际发出（helper 未连接=false）。
pub fn send_setsleep(writer: &SharedHelperWriter, disabled: bool) -> Result<bool> {
    let mut guard = writer.lock().unwrap();
    match guard.as_mut() {
        Some(s) => {
            let line = codec::encode_line(&HelperMsg::SetSleep { disabled });
            s.write_all(line.as_bytes()).map_err(|e| Error::Helper(format!("写 SetSleep 失败：{e}")))?;
            s.flush().map_err(|e| Error::Helper(format!("flush 失败：{e}")))?;
            Ok(true)
        }
        None => Ok(false),
    }
}