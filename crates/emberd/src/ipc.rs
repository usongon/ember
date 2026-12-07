//! 单 socket 枢纽（R4/C2）：CLI 请求/应答 + helper root 客户端。
//! 唯一 deliberate unsafe 例外：libc::getpeereid 逐连接认证（信任边界，ponytail Never cut）。
use crate::error::{Error, Result};
use ember_proto::{codec, HelperMsg, Request, Response};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::mpsc::Sender;

pub enum EngineMsg {
    PowerChanged,
    FilesChanged,
    FilesChecked,
    Request { req: Request, reply: Sender<Response> },
    HelperHello { generation: u64, version: String, build: Option<u32>, writer: UnixStream },
    HelperAck { generation: u64, actual: Option<bool>, error: Option<String> },
    HelperEof { generation: u64 },
}

/// libc getpeereid：std peer_cred 为 unstable（真机核实 issue #42839）。
fn peer_uid(stream: &UnixStream) -> Result<u32> {
    let mut uid: u32 = 0;
    let mut gid: u32 = 0;
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    if rc == 0 { Ok(uid) } else { Err(Error::Helper(format!("getpeereid 失败：{}", std::io::Error::last_os_error()))) }
}

pub fn serve(listener: UnixListener, tx: Sender<EngineMsg>) {
    let mut generation: u64 = 0;
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => stream,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::Interrupted {
                    eprintln!("[ipc] accept: {e}");
                    std::thread::sleep(std::time::Duration::from_secs(1));
                }
                continue;
            }
        };
        let Ok(uid) = peer_uid(&stream) else { continue };
        let tx = tx.clone();
        if uid == 0 {
            generation += 1;
            std::thread::spawn(move || helper_loop(stream, tx, generation));
        } else {
            // 0700 目录保证非 root 连接者即属主（CLI）。
            std::thread::spawn(move || cli_loop(stream, tx));
        }
    }
}

fn cli_loop(stream: UnixStream, tx: Sender<EngineMsg>) {
    let mut reader = BufReader::new(match stream.try_clone() { Ok(s) => s, Err(_) => return });
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 { return; }
    let Ok(req) = codec::decode_line::<Request>(&line) else {
        let _ = write_resp(&stream, &Response::Err { code: "bad_request".into(), message: "无法解析请求".into() });
        return;
    };
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    if tx.send(EngineMsg::Request { req, reply: reply_tx }).is_err() { return; }
    match reply_rx.recv_timeout(std::time::Duration::from_secs(5)) {
        Ok(resp) => { let _ = write_resp(&stream, &resp); }
        Err(_) => { let _ = write_resp(&stream, &Response::Err { code: "timeout".into(), message: "引擎应答超时".into() }); }
    }
}

fn write_resp(stream: &UnixStream, resp: &Response) -> std::io::Result<()> {
    let mut s = stream.try_clone()?;
    s.write_all(codec::encode_line(resp).as_bytes())?;
    s.flush()
}

fn helper_loop(stream: UnixStream, tx: Sender<EngineMsg>, generation: u64) {
    let Ok(writer) = stream.try_clone() else { return };
    if writer.set_write_timeout(Some(std::time::Duration::from_secs(1))).is_err() { return; }
    let mut lines = BufReader::new(stream).lines();
    let Some(Ok(line)) = lines.next() else { return };
    let Ok(HelperMsg::Hello { version, build }) = codec::decode_line(&line) else { return };
    if tx.send(EngineMsg::HelperHello { generation, version, build, writer }).is_err() { return; }
    for line in lines {
        let Ok(line) = line else { break };
        let Ok(HelperMsg::Ack { actual, error }) = codec::decode_line(&line) else { continue };
        if tx.send(EngineMsg::HelperAck { generation, actual, error }).is_err() { break; }
    }
    let _ = tx.send(EngineMsg::HelperEof { generation });
}

#[cfg(test)]
mod tests {
    use super::*;
    use ember_proto::{codec, Request, Response};

    #[test]
    fn cli_request_response_roundtrip_over_socket() {
        let d = std::env::temp_dir().join(format!("ember-ipc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        let sock = d.join("t.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        // serve 线程阻塞在 incoming()，detach（不 join，否则挂起）；测试进程退出即回收。
        std::thread::spawn(move || serve(listener, tx));
        // 模拟引擎应答
        let engine = std::thread::spawn(move || {
            if let Ok(EngineMsg::Request { req, reply }) = rx.recv_timeout(std::time::Duration::from_secs(3)) {
                assert_eq!(req, Request::Status);
                let _ = reply.send(Response::Ok);
            }
        });
        let mut client = UnixStream::connect(&sock).unwrap();
        client.write_all(codec::encode_line(&Request::Status).as_bytes()).unwrap();
        client.flush().unwrap();
        let mut reader = BufReader::new(client.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(codec::decode_line::<Response>(&line).unwrap(), Response::Ok);
        engine.join().unwrap();
        drop(client);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
