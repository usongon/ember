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

/// 信任边界验证（ponytail Never cut）：id 不得含路径分隔符/穿越，杜绝写出租约目录。
fn valid_id(id: &str) -> bool {
    !id.is_empty() && !id.contains('/') && !id.contains('\\') && !id.contains("..")
}

/// 幂等续租记录构造：同 id 保留 created_at，刷新 updated_at。提取以便测试。
fn build_acquire_record(
    existing: Option<&LeaseRecord>, id: String, tool: String, task: String,
    ttl: u32, max: u32, now: chrono::DateTime<Utc>,
) -> LeaseRecord {
    let created = existing.map(|r| r.created_at).unwrap_or(now);
    LeaseRecord { id, tool, task, created_at: created, updated_at: now, ttl_seconds: ttl, max_lifetime_seconds: max, state: LeaseState::Active }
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
            if json {
                println!("{text}");
                eprintln!("[stale] daemon 未运行，读快照");
            } else {
                match serde_json::from_str::<ember_proto::StateSnapshot>(&text) {
                    Ok(s) => println!("[stale] daemon 未运行，读快照：状态 {:?} hold={}", s.status, s.hold),
                    Err(_) => println!("[stale] 快照存在但损坏"),
                }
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
            if !valid_id(&id) { eprintln!("非法 id（不得含 / \\ ..）: {id}"); std::process::exit(1); }
            let tool = get("--tool").unwrap_or_else(|| "unknown".into());
            let task = get("--task").unwrap_or_default();
            let cfg = emberd::config::load(&paths::config_path()).unwrap_or_default();
            let ttl: u32 = get("--ttl").and_then(|s| s.parse().ok()).unwrap_or(cfg.lease_default_ttl_secs);
            let now = Utc::now();
            // 幂等：同 id 原地续租，保留 created_at
            let existing = lease_io::read_all(&paths::leases_dir()).into_iter().find(|r| r.id == id);
            let rec = build_acquire_record(existing.as_ref(), id.clone(), tool, task, ttl, cfg.lease_max_lifetime_secs, now);
            std::fs::create_dir_all(paths::leases_dir()).unwrap();
            lease_io::write_atomic(&lease_path(&id), &rec).unwrap();
            kick();
            println!("lease acquired: {id}");
        }
        "heartbeat" => {
            let id = get("--id").expect("--id 必填");
            if !valid_id(&id) { eprintln!("非法 id: {id}"); std::process::exit(1); }
            let p = lease_path(&id);
            match std::fs::read(&p).ok().and_then(|b| serde_json::from_slice::<LeaseRecord>(&b).ok()) {
                Some(mut rec) => {
                    rec.updated_at = Utc::now();
                    let _ = lease_io::write_atomic(&p, &rec);
                    kick();
                    println!("lease heartbeat: {id}");
                }
                None => eprintln!("lease 不存在或损坏（可能已被守护收割）: {id}"),
            }
        }
        "release" => {
            let id = get("--id").expect("--id 必填");
            if !valid_id(&id) { eprintln!("非法 id: {id}"); std::process::exit(1); }
            let p = lease_path(&id);
            match std::fs::read(&p).ok().and_then(|b| serde_json::from_slice::<LeaseRecord>(&b).ok()) {
                Some(mut rec) => {
                    rec.state = LeaseState::Released;
                    rec.updated_at = Utc::now();
                    let _ = lease_io::write_atomic(&p, &rec);
                    kick();
                    println!("lease released: {id}");
                }
                None => eprintln!("lease 不存在或损坏（可能已被守护收割）: {id}"),
            }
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
            println!("file 规则（base 存在 / 有新鲜命中）：");
            for r in &d.file_rules {
                println!("  [{}{}] {}", if r.base_exists { "在" } else { "缺" }, if r.fresh { "/活" } else { "" }, r.glob);
            }
            println!("warnings:"); for w in &d.warnings { println!("  {w}"); }
        }
        _ => println!("daemon 未运行，无法 doctor"),
    }
}

fn cmd_presets() {
    let cfg = emberd::config::load(&paths::config_path()).unwrap_or_default();
    println!("内置 agent 预设（默认启用，transcript 新鲜度检测）：");
    for p in emberd::presets::PRESETS {
        let off = cfg.disabled_presets.iter().any(|d| d == p.id);
        println!("  [{}] {} ({})", if off { "关" } else { "开" }, p.label, p.id);
        for g in p.globs { println!("        {g}"); }
    }
    println!("关闭个别：config.toml 加 disabled_presets = [\"id\"]；自定义 agent：加 [[file_rules]]/[[process_rules]]。");
}

fn cmd_config(args: &[String]) {
    let path = paths::config_path();
    let sub = args.first().map(|s| s.as_str()).unwrap_or("");
    match sub {
        "get" => {
            let cfg = emberd::config::load(&path).unwrap_or_default();
            println!("{}", serde_json::to_string(&cfg).unwrap());
        }
        "set" => {
            let json = args.iter().position(|a| a == "--json").and_then(|i| args.get(i + 1)).cloned();
            let Some(json) = json else { eprintln!("用法：ember config set --json '<部分配置>'"); std::process::exit(1); };
            let cfg = emberd::config::load(&path).unwrap_or_default();
            let mut base = serde_json::to_value(&cfg).unwrap();
            let patch: serde_json::Value = match serde_json::from_str(&json) { Ok(v) => v, Err(e) => { eprintln!("JSON 解析失败：{e}"); std::process::exit(1); } };
            if let (Some(b), Some(p)) = (base.as_object_mut(), patch.as_object()) {
                for (k, v) in p { b.insert(k.clone(), v.clone()); }
            }
            let new: emberd::config::Config = match serde_json::from_value(base) { Ok(c) => c, Err(e) => { eprintln!("配置无效：{e}"); std::process::exit(1); } };
            match emberd::config::save(&path, &new) {
                Ok(_) => println!("已保存"),
                Err(e) => { eprintln!("{e}"); std::process::exit(1); }
            }
        }
        _ => eprintln!("用法：ember config get | set --json '<部分配置>'"),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(|s| s.as_str()) {
        Some("status") => cmd_status(args.iter().any(|a| a == "--json")),
        Some("on") => match rpc(&Request::On) { Some(Response::Ok) => println!("已保持唤醒"), _ => { eprintln!("daemon 未运行或失败"); std::process::exit(1); } },
        Some("off") => match rpc(&Request::Off) { Some(Response::Ok) => println!("已释放"), _ => { eprintln!("daemon 未运行或失败"); std::process::exit(1); } },
        Some("auto") => match rpc(&Request::Auto) { Some(Response::Ok) => println!("已切回自动"), _ => { eprintln!("daemon 未运行或失败"); std::process::exit(1); } },
        Some("lease") => cmd_lease(&args[1..]),
        Some("presets") => cmd_presets(),
        Some("config") => cmd_config(&args[1..]),
        Some("doctor") => cmd_doctor(),
        _ => eprintln!("用法：ember status [--json] | on | off | auto | lease <acquire|heartbeat|release|list> | presets | doctor"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn acquire_idempotent_preserves_created_at() {
        let t1 = Utc.timestamp_opt(1000, 0).unwrap();
        let t2 = Utc.timestamp_opt(2000, 0).unwrap();
        let existing = LeaseRecord {
            id: "s".into(), tool: "qoder".into(), task: "old".into(),
            created_at: t1, updated_at: t1, ttl_seconds: 300, max_lifetime_seconds: 86400, state: LeaseState::Active,
        };
        // 续租：created_at 保留 t1，updated_at 刷新 t2
        let r = build_acquire_record(Some(&existing), "s".into(), "qoder".into(), "new".into(), 300, 86400, t2);
        assert_eq!(r.created_at, t1);
        assert_eq!(r.updated_at, t2);
        assert_eq!(r.task, "new");
        // 首次：created_at = now
        let r2 = build_acquire_record(None, "x".into(), "t".into(), "".into(), 300, 86400, t2);
        assert_eq!(r2.created_at, t2);
    }
}