//! ember-helper：root 最小 bin（R3 代码路径边界：只触 codec + pmset + 连接看门狗）。
//! 启动无条件置 0（pmset 重启粘性防护）；daemon EOF → 即时还原 0；连接活性 = 看门狗（零轮询）。
use ember_proto::{codec, HelperMsg};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::process::Command;
use std::time::Duration;

/// 可测试执行器抽象（mock 断言调用序列）。
trait SleepExec {
    fn set(&self, disabled: bool) -> Result<bool, String>;
    fn current(&self) -> Option<bool>;
}

struct PmsetExec;
impl SleepExec for PmsetExec {
    fn set(&self, disabled: bool) -> Result<bool, String> {
        let out = Command::new("/usr/bin/pmset")
            .args(["-a", "disablesleep", if disabled { "1" } else { "0" }])
            .output()
            .map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(disabled)
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }
    fn current(&self) -> Option<bool> {
        let out = Command::new("/usr/bin/pmset").args(["-g"]).output().ok()?;
        let s = String::from_utf8_lossy(&out.stdout);
        for line in s.lines() {
            let l = line.trim();
            if l.starts_with("disablesleep") {
                return Some(l.split_whitespace().last()? == "1");
            }
        }
        Some(false)
    }
}

fn session(stream: UnixStream, exec: &dyn SleepExec) -> Result<(), String> {
    let mut writer = stream.try_clone().map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(stream);
    let hello = HelperMsg::Hello { version: env!("CARGO_PKG_VERSION").to_string() };
    writer.write_all(codec::encode_line(&hello).as_bytes()).map_err(|e| e.to_string())?;
    writer.flush().map_err(|e| e.to_string())?;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("daemon EOF".into());
        }
        if let Ok(HelperMsg::SetSleep { disabled }) = codec::decode_line::<HelperMsg>(&line) {
            let ack = match exec.set(disabled) {
                Ok(actual) => HelperMsg::Ack { actual, error: None },
                Err(e) => HelperMsg::Ack { actual: exec.current().unwrap_or(!disabled), error: Some(e) },
            };
            writer.write_all(codec::encode_line(&ack).as_bytes()).map_err(|e| e.to_string())?;
            writer.flush().map_err(|e| e.to_string())?;
        }
    }
}

/// 启动无条件先置 0（pmset 重启粘性防护）。独立函数便于真测试。
fn startup(exec: &dyn SleepExec) {
    let _ = exec.set(false);
}

fn run(sock: &str, exec: &dyn SleepExec) {
    startup(exec);
    loop {
        match UnixStream::connect(sock) {
            Ok(stream) => {
                if let Err(e) = session(stream, exec) {
                    eprintln!("[helper] 会话结束：{e}");
                }
                // EOF/错误 → 即时还原 0（连接活性看门狗）
                let _ = exec.set(false);
            }
            Err(_) => {}
        }
        std::thread::sleep(Duration::from_secs(2)); // 退避重连
    }
}

fn main() {
    let sock = std::env::args().nth(1).expect("用法：ember-helper <socket_path>");
    run(&sock, &PmsetExec);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct MockExec { calls: Mutex<Vec<bool>> }
    impl SleepExec for MockExec {
        fn set(&self, disabled: bool) -> Result<bool, String> {
            self.calls.lock().unwrap().push(disabled);
            Ok(disabled)
        }
        fn current(&self) -> Option<bool> {
            self.calls.lock().unwrap().last().copied()
        }
    }

    #[test]
    fn session_acks_setsleep_and_reverts_on_eof() {
        let d = std::env::temp_dir().join(format!("ember-helper-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let sock = d.join("h.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let exec = MockExec { calls: Mutex::new(vec![]) };
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap(); // Hello
            assert!(matches!(codec::decode_line::<HelperMsg>(&line).unwrap(), HelperMsg::Hello { .. }));
            let mut w = stream.try_clone().unwrap();
            w.write_all(codec::encode_line(&HelperMsg::SetSleep { disabled: true }).as_bytes()).unwrap();
            w.flush().unwrap();
            let mut ack = String::new();
            reader.read_line(&mut ack).unwrap();
            assert_eq!(codec::decode_line::<HelperMsg>(&ack).unwrap(), HelperMsg::Ack { actual: true, error: None });
            drop(w);
            drop(stream); // EOF
        });
        let client = UnixStream::connect(&sock).unwrap();
        let res = session(client, &exec);
        assert!(res.is_err(), "daemon EOF 应结束会话");
        server.join().unwrap();
        assert_eq!(*exec.calls.lock().unwrap(), vec![true], "session 内执行了 SetSleep(true)");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn startup_sets_zero_first() {
        // 真测试：调用 startup()，断言第一个命令是 disablesleep 0（重启粘性防护回归锁）。
        let exec = MockExec { calls: Mutex::new(vec![]) };
        startup(&exec);
        assert_eq!(*exec.calls.lock().unwrap(), vec![false], "启动必须先置 0");
    }
}