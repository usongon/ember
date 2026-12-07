//! Root helper. Clear the system-wide setting before accepting a session and
//! on every disconnect. A successful write requires a matching OS read-back.
use ember_proto::{codec, sleep_disabled, HelperMsg};
use std::ffi::{c_char, CString};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::time::Duration;

unsafe extern "C" {
    fn ember_verify_peer(fd: i32, uid: u32, cdhash: *const c_char) -> i32;
}

struct PeerIdentity {
    uid: u32,
    cdhash: CString,
}

impl PeerIdentity {
    fn new(uid: &str, cdhash: &str) -> Result<Self, &'static str> {
        let uid = uid.parse::<u32>().ok().filter(|&uid| uid != 0).ok_or("无效的登录 UID")?;
        if cdhash.len() != 40 || !cdhash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err("无效的守护进程 CDHash");
        }
        Ok(Self { uid, cdhash: CString::new(cdhash).unwrap() })
    }

    fn verify(&self, stream: &UnixStream) -> Result<(), i32> {
        // Both inputs remain live for the duration of the Security.framework call.
        let status = unsafe { ember_verify_peer(stream.as_raw_fd(), self.uid, self.cdhash.as_ptr()) };
        if status == 0 { Ok(()) } else { Err(status) }
    }
}

struct Backoff(Duration);

impl Default for Backoff {
    fn default() -> Self { Self(Duration::from_secs(1)) }
}

impl Backoff {
    fn next_delay(&mut self) -> Duration {
        let delay = self.0;
        self.0 = (delay * 2).min(Duration::from_secs(60));
        delay
    }
}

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
    let hello = HelperMsg::Hello { version: env!("CARGO_PKG_VERSION").to_string(), build: Some(ember_proto::BACKEND_BUILD) };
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

fn wait_for_restoration_retry() { std::thread::sleep(Duration::from_secs(2)); }

fn run(sock: &str, identity: &PeerIdentity, exec: &dyn SleepExec) -> ! {
    let mut retry = Backoff::default();
    loop {
        if let Ok(stream) = UnixStream::connect(sock) {
            match identity.verify(&stream) {
                Ok(()) => {
                    if let Err(e) = session(stream, exec) {
                        eprintln!("[helper] 会话结束：{e}");
                    }
                    restore_sleep(exec, wait_for_restoration_retry);
                    retry = Backoff::default();
                }
                Err(status) => eprintln!("[helper] 无法验证守护进程身份：{status}"),
            }
        }
        std::thread::sleep(retry.next_delay());
    }
}

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("用法：ember-helper <socket_path> <login_uid> <daemon_cdhash>");
        return;
    }
    restore_sleep(&PmsetExec, wait_for_restoration_retry);
    if let [sock, uid, cdhash] = args.as_slice() {
        if let Ok(identity) = PeerIdentity::new(uid, cdhash) {
            run(sock, &identity, &PmsetExec);
        }
    }
    // An old LaunchDaemon plist can briefly start this binary during an upgrade.
    // Sleep is restored. Wait for launchd to replace the job with its pinned configuration.
    eprintln!("[helper] 缺少有效的守护进程身份配置，请在 Ember 中更新后台服务。");
    loop { std::thread::park(); }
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
            assert!(matches!(codec::decode_line::<HelperMsg>(&lines.next().unwrap().unwrap()),
                Ok(HelperMsg::Hello { build: Some(ember_proto::BACKEND_BUILD), .. })));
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
    #[test]
    fn retry_delay_grows_and_is_bounded() {
        let mut retry = Backoff::default();
        for seconds in [1, 2, 4, 8, 16, 32, 60, 60, 60] {
            assert_eq!(retry.next_delay(), Duration::from_secs(seconds));
        }
    }

    #[test]
    fn socket_peer_fixture() {
        use std::io::Read;
        let Some(path) = std::env::var_os("EMBER_TEST_PEER_SOCKET") else { return };
        let listener = std::os::unix::net::UnixListener::bind(path).unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut byte = [0];
        assert_eq!(stream.read(&mut byte).unwrap(), 0);
    }

    #[test]
    fn authenticates_live_socket_peer_uid_and_adhoc_code() {
        use std::os::unix::fs::MetadataExt;
        use std::process::{Command, Stdio};
        use std::time::Instant;
        let temp = Command::new("/usr/bin/mktemp").args(["-d", "/tmp/ember-peer.XXXXXXXX"]).output().unwrap();
        assert!(temp.status.success());
        let dir = std::path::PathBuf::from(String::from_utf8(temp.stdout).unwrap().trim());
        let executable = dir.join("emberd");
        let socket = dir.join("socket");
        let uid = std::fs::metadata(&dir).unwrap().uid();
        std::fs::copy(std::env::current_exe().unwrap(), &executable).unwrap();
        let signed = Command::new("/usr/bin/codesign").args(["--force", "--sign", "-", "--options", "runtime"])
            .arg(&executable).output().unwrap();
        assert!(signed.status.success(), "{}", String::from_utf8_lossy(&signed.stderr));
        let info = Command::new("/usr/bin/codesign").args(["-d", "--verbose=4"]).arg(&executable).output().unwrap();
        assert!(info.status.success());
        let info = String::from_utf8(info.stderr).unwrap();
        let hash = info.lines().find_map(|l| l.strip_prefix("CDHash=")).unwrap();
        let mut fixture = Command::new(&executable).args(["--exact", "tests::socket_peer_fixture"])
            .env("EMBER_TEST_PEER_SOCKET", &socket).stdout(Stdio::null()).spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let peer = loop {
            match UnixStream::connect(&socket) {
                Ok(peer) => break peer,
                Err(e) => {
                    assert!(fixture.try_wait().unwrap().is_none() && Instant::now() < deadline, "{e}");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        };
        let legit = PeerIdentity::new(&uid.to_string(), hash).unwrap();
        let verified = legit.verify(&peer);
        let wrong_uid = PeerIdentity::new(&(uid + 1).to_string(), hash).unwrap().verify(&peer);
        let other_build = PeerIdentity::new(&uid.to_string(), &"0".repeat(40)).unwrap().verify(&peer);
        drop(peer);
        assert!(fixture.wait().unwrap().success());
        std::fs::remove_dir_all(dir).unwrap();
        assert!(verified.is_ok(), "{verified:?}");
        assert!(wrong_uid.is_err());
        assert!(other_build.is_err());
        assert!(PeerIdentity::new("0", hash).is_err());
        assert!(PeerIdentity::new(&uid.to_string(), "invalid").is_err());
    }
}
