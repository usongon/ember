//! Root helper. Clear the system-wide setting before accepting a session and
//! on every disconnect. A successful write requires a matching OS read-back.
use ember_proto::{codec, sleep_disabled, HelperMsg};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

trait SleepExec {
    fn set(&self, disabled: bool) -> Result<(), String>;
    fn current(&self) -> Option<bool>;
}

struct PmsetExec;
impl SleepExec for PmsetExec {
    fn set(&self, disabled: bool) -> Result<(), String> {
        let out = ember_proto::pmset::output(&["-a", "disablesleep", if disabled { "1" } else { "0" }]).map_err(|e| e.to_string())?;
        if out.status.success() { Ok(()) } else {
            Err(format!("pmset {}: {}", out.status, String::from_utf8_lossy(&out.stderr).trim()))
        }
    }
    fn current(&self) -> Option<bool> {
        let out = ember_proto::pmset::output(&["-g"]).ok()?;
        if !out.status.success() { return None; }
        sleep_disabled(&String::from_utf8_lossy(&out.stdout))
    }
}

fn apply(exec: &dyn SleepExec, disabled: bool) -> HelperMsg {
    let write = exec.set(disabled);
    let actual = exec.current();
    let error = write.err().or_else(|| {
        (actual != Some(disabled)).then(|| format!("SleepDisabled 读回值 {actual:?}，期望 {disabled}"))
    });
    HelperMsg::Ack { actual, error }
}

fn session(mut stream: UnixStream, exec: &dyn SleepExec) -> std::io::Result<()> {
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let hello = HelperMsg::Hello { version: env!("CARGO_PKG_VERSION").to_string() };
    stream.write_all(codec::encode_line(&hello).as_bytes())?;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 { return Ok(()); }
        if let Ok(HelperMsg::SetSleep { disabled }) = codec::decode_line::<HelperMsg>(&line) {
            let ack = apply(exec, disabled);
            stream.write_all(codec::encode_line(&ack).as_bytes())?;
        }
    }
}

fn restore_sleep(exec: &dyn SleepExec, wait: impl Fn()) {
    loop {
        match apply(exec, false) {
            HelperMsg::Ack { error: None, .. } => return,
            HelperMsg::Ack { error: Some(e), .. } => eprintln!("[helper] 恢复休眠失败，将重试：{e}"),
            _ => unreachable!(),
        }
        wait();
    }
}

fn run(sock: &str, exec: &dyn SleepExec) {
    let backoff = || std::thread::sleep(Duration::from_secs(2));
    restore_sleep(exec, backoff);
    loop {
        if let Ok(stream) = UnixStream::connect(sock) {
            if let Err(e) = session(stream, exec) {
                eprintln!("[helper] 会话结束：{e}");
            }
            restore_sleep(exec, backoff);
        }
        backoff();
    }
}

fn main() {
    let sock = std::env::args().nth(1).expect("用法：ember-helper <socket_path>");
    run(&sock, &PmsetExec);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    struct Mock {
        readbacks: RefCell<VecDeque<Option<bool>>>,
        writes: RefCell<Vec<bool>>,
    }
    impl Mock {
        fn new(samples: impl IntoIterator<Item=Option<bool>>) -> Self {
            Self { readbacks: RefCell::new(samples.into_iter().collect()), writes: RefCell::new(vec![]) }
        }
    }
    impl SleepExec for Mock {
        fn set(&self, disabled: bool) -> Result<(), String> {
            self.writes.borrow_mut().push(disabled);
            Ok(())
        }
        fn current(&self) -> Option<bool> {
            self.readbacks.borrow_mut().pop_front().expect("readback fixture")
        }
    }
    #[test]
    fn reads_exact_system_wide_setting() {
        assert_eq!(sleep_disabled("System-wide power settings:\n SleepDisabled\t1\n"), Some(true));
        assert_eq!(sleep_disabled(" disablesleep  0\n"), Some(false));
        for unknown in ["", " other 0", " SleepDisabled true", " SleepDisabledOther 1"] {
            assert_eq!(sleep_disabled(unknown), None);
        }
    }
    #[test]
    fn successful_write_alone_does_not_ack_applied() {
        let exec = Mock::new([None, Some(false)]);
        assert!(matches!(apply(&exec, true), HelperMsg::Ack { actual: None, error: Some(_) }));
        assert!(matches!(apply(&exec, true), HelperMsg::Ack { actual: Some(false), error: Some(_) }));
    }
    #[test]
    fn eof_restoration_retries_until_readback_clears() {
        let (client, mut daemon) = UnixStream::pair().unwrap();
        let peer = std::thread::spawn(move || {
            let mut lines = BufReader::new(daemon.try_clone().unwrap()).lines();
            assert!(matches!(codec::decode_line::<HelperMsg>(&lines.next().unwrap().unwrap()), Ok(HelperMsg::Hello { .. })));
            daemon.write_all(codec::encode_line(&HelperMsg::SetSleep { disabled: true }).as_bytes()).unwrap();
            assert_eq!(codec::decode_line::<HelperMsg>(&lines.next().unwrap().unwrap()).unwrap(), HelperMsg::Ack { actual: Some(true), error: None });
        });
        let exec = Mock::new([Some(false), Some(true), None, Some(true), Some(false)]);
        restore_sleep(&exec, || {});
        session(client, &exec).unwrap();
        restore_sleep(&exec, || {});
        peer.join().unwrap();
        assert_eq!(*exec.writes.borrow(), [false, true, false, false, false]);
    }
}
