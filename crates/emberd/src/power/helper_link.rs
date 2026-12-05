//! helper 链路：daemon 经共享 writer 向 root helper 发 SetSleep（非阻塞）。
//! 代际守卫：旧连接 EOF 不得清掉新连接的 writer（重连竞态）。
use crate::error::{Error, Result};
use ember_proto::{codec, HelperMsg};
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};

/// (generation, stream)：generation 单调递增，EOF 时仅当匹配才清除。
pub type SharedHelperWriter = Arc<Mutex<Option<(u64, UnixStream)>>>;

pub fn new_shared_writer() -> SharedHelperWriter { Arc::new(Mutex::new(None)) }

pub fn send_setsleep(writer: &SharedHelperWriter, disabled: bool) -> Result<bool> {
    let mut guard = writer.lock().unwrap();
    match guard.as_mut() {
        Some((_, s)) => {
            let line = codec::encode_line(&HelperMsg::SetSleep { disabled });
            s.write_all(line.as_bytes()).map_err(|e| Error::Helper(format!("写 SetSleep 失败：{e}")))?;
            s.flush().map_err(|e| Error::Helper(format!("flush 失败：{e}")))?;
            Ok(true)
        }
        None => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ember_proto::{codec, HelperMsg};
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;

    #[test]
    fn send_setsleep_roundtrip_and_none() {
        let w = new_shared_writer();
        // 未连接 → false
        assert!(!send_setsleep(&w, true).unwrap());
        let d = std::env::temp_dir().join(format!("ember-hl-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let sock = d.join("hl.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            codec::decode_line::<HelperMsg>(&line).unwrap()
        });
        let client = UnixStream::connect(&sock).unwrap();
        *w.lock().unwrap() = Some((1, client));
        assert!(send_setsleep(&w, true).unwrap());
        assert_eq!(server.join().unwrap(), HelperMsg::SetSleep { disabled: true });
        std::fs::remove_dir_all(&d).unwrap();
    }
}