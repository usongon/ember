//! ember CLI：薄命令层（求值全在 engine）。协议知识只在 proto/Rust 一处。
use chrono::Utc;
use ember_proto::{codec, lease_io, paths, LeaseRecord, LeaseState, Request, Response};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

fn rpc(req: &Request) -> Option<Response> {
    let mut stream = UnixStream::connect(paths::socket_path()).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    stream.write_all(codec::encode_line(req).as_bytes()).ok()?;
    stream.flush().ok()?;
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    codec::decode_line::<Response>(&line).ok()
}

fn kick() {
    // best-effort 门铃（R7）：daemon 不在也不报错。
    let _ = rpc(&Request::Kick);
}

fn lease_path(id: &str) -> std::path::PathBuf {
    paths::leases_dir().join(format!("{id}.json"))
}

fn cmd_status(json: bool) {
    if let Some(Response::State(s)) = rpc(&Request::Status) {
        if json {
            println!("{}", serde_json::to_string(&s).unwrap());
        } else {
            println!("状态: {:?}  hold={}  电量: {}% ({})", s.status, s.hold, s.battery.percent,
                if s.battery.charging { "充电/AC" } else { "电池" });
            println!("合盖保护: desired={} helper_connected={} actual={:?}", s.desired_disablesleep, s.helper.connected, s.helper.actual);
            for r in &s.reasons { println!("  证据: [{}] {} {}", r.source, r.tool, r.task); }
            for w in &s.warnings { println!("  警告: {w}"); }
        }
        return;
    }
    // daemon 不在：回退读快照（标 stale）
    match std::fs::read_to_string(paths::state_path()) {
        Ok(text) => {
            if json { println!("{text}"); }
            else {
                let s: ember_proto::StateSnapshot = serde_json::from_str(&text).unwrap();
                println!("[stale] daemon 未运行，读快照：状态 {:?} hold={}", s.status, s.hold);
            }
        }
        Err(_) => println!("daemon 未运行且无快照"),
    }
}

fn cmd_lease(args: &[String]) {
    let sub = args.first().map(|s| s.as_str()).unwrap_or("");
    let get = |flag: &str| -> Option<String> {
        args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).cloned()
    };
    match sub {
        "acquire" => {
            let id = get("--id").unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let tool = get("--tool").unwrap_or_else(|| "unknown".into());
            let task = get("--task").unwrap_or_default();
            let ttl: u32 = get("--ttl").and_then(|s| s.parse().ok()).unwrap_or(300);
            let now = Utc::now();
            // 幂等：同 id 原地续租，保留 created_at
            let created = lease_io::read_all(&paths::leases_dir()).iter()
                .find(|r| r.id == id).map(|r| r.created_at).unwrap_or(now);
            let rec = LeaseRecord {
                id: id.clone(), tool, task, created_at: created, updated_at: now,
                ttl_seconds: ttl, max_lifetime_seconds: 86400, state: LeaseState::Active,
            };
            std::fs::create_dir_all(paths::leases_dir()).unwrap();
            lease_io::write_atomic(&lease_path(&id), &rec).unwrap();
            kick();
            println!("lease acquired: {id}");
        }
        "heartbeat" => {
            let id = get("--id").expect("--id 必填");
            let p = lease_path(&id);
            if let Ok(mut rec) = serde_json::from_slice::<LeaseRecord>(&std::fs::read(&p).unwrap()) {
                rec.updated_at = Utc::now();
                lease_io::write_atomic(&p, &rec).unwrap();
                kick();
                println!("lease heartbeat: {id}");
            } else { eprintln!("lease 不存在: {id}"); }
        }
        "release" => {
            let id = get("--id").expect("--id 必填");
            let p = lease_path(&id);
            if let Ok(mut rec) = serde_json::from_slice::<LeaseRecord>(&std::fs::read(&p).unwrap()) {
                rec.state = LeaseState::Released;
                rec.updated_at = Utc::now();
                lease_io::write_atomic(&p, &rec).unwrap();
                kick();
                println!("lease released: {id}");
            } else { eprintln!("lease 不存在: {id}"); }
        }
        "list" => {
            for r in lease_io::read_all(&paths::leases_dir()) {
                println!("{}  {}  {}  {:?}", r.id, r.tool, r.task, r.state);
            }
        }
        _ => eprintln!("用法：ember lease acquire|heartbeat|release|list"),
    }
}

fn cmd_doctor() {
    match rpc(&Request::Doctor) {
        Some(Response::Doctor(d)) => {
            println!("helper: connected={} actual={:?} err={:?}", d.helper.connected, d.helper.actual, d.helper.last_error);
            println!("desired_disablesleep={} config_valid={}", d.desired_disablesleep, d.config_valid);
            println!("assertions:"); for a in &d.assertions { println!("  {a}"); }
            println!("leases: {}", d.leases.len());
            println!("warnings:"); for w in &d.warnings { println!("  {w}"); }
        }
        _ => println!("daemon 未运行，无法 doctor"),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(|s| s.as_str()) {
        Some("status") => cmd_status(args.iter().any(|a| a == "--json")),
        Some("on") => { println!("{:?}", rpc(&Request::On)); }
        Some("off") => { println!("{:?}", rpc(&Request::Off)); }
        Some("auto") => { println!("{:?}", rpc(&Request::Auto)); }
        Some("lease") => cmd_lease(&args[1..]),
        Some("doctor") => cmd_doctor(),
        _ => eprintln!("用法：ember status [--json] | on | off | auto | lease <acquire|heartbeat|release|list> | doctor"),
    }
}