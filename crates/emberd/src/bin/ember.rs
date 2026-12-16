//! ember CLI：薄命令层（求值全在 engine）。协议知识只在 proto/Rust 一处。
use emberd::ui_language;
use chrono::Utc;
use ember_proto::{codec, lease_io, paths, LeaseRecord, LeaseState, Request, Response};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

fn fail(message: impl std::fmt::Display) -> ! {
    eprintln!("{message}");
    std::process::exit(1)
}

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

fn cmd_status(args: &[String]) {
    if args.iter().any(|arg| arg != "--json" && arg != "--live") {
        fail("用法：ember status [--live] [--json]");
    }
    let json = args.iter().any(|arg| arg == "--json");
    if let Some(Response::State(s)) = rpc(&Request::Status) {
        if json {
            println!("{}", serde_json::to_string(&s).unwrap());
        } else {
            let level = match (s.battery.present, s.battery.percent) {
                (Some(false), _) => "无电池".into(),
                (_, Some(n)) => format!("{n}%"),
                _ => "未知".into(),
            };
            let source = match s.battery.charging {
                Some(true) => "外接电源", Some(false) => "电池供电", None => "供电方式未知",
            };
            println!("状态: {:?}  hold={}  电量: {level} ({source}){}", s.status, s.hold,
                if s.battery.stale { "，当前读数不可用" } else { "" });
            println!("合盖保护: desired={} helper_connected={} actual={:?}", s.desired_disablesleep, s.helper.connected, s.helper.actual);
            for r in &s.reasons { println!("  证据: [{}] {} {}", r.source, r.tool, r.task); }
            for w in &s.warnings { println!("  警告: {w}"); }
        }
        return;
    }
    if args.iter().any(|arg| arg == "--live") {
        fail(ui_language::text("Live status is unavailable. Check that the Ember background service is running.", "无法获取实时状态，请确认 Ember 后台服务正在运行。"));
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
            let cfg = emberd::config::load(&paths::config_path()).unwrap_or_else(|e| fail(e));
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
    let mut warnings = vec![];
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
            // Only the same profile's live CLI check can replace a cached service warning.
            let local = emberd::integrations::codex_hooks_path();
            for warning in d.warnings {
                if warning.starts_with(emberd::integrations::CODEX_WARNING_PREFIX)
                    && let Some(path) = &d.codex_hooks_path
                {
                    if Some(path) != local.as_ref() {
                        warnings.push(format!("{path} — {warning}"));
                    }
                } else {
                    warnings.push(warning);
                }
            }
        }
        _ => println!("{}", ui_language::text("The Ember daemon is unavailable.", "daemon 未运行，无法 doctor")),
    }
    println!("{}", ui_language::text("Task event integrations:", "官方任务事件接入："));
    warnings.extend(integration_status(false));
    print_warnings(&warnings);
}

fn cmd_presets() {
    let cfg = emberd::config::load(&paths::config_path()).unwrap_or_else(|e| fail(e));
    println!("内置 agent 预设（默认启用，检测会话日志及已接入的官方任务事件）：");
    for p in emberd::presets::PRESETS {
        let off = cfg.disabled_presets.iter().any(|d| d == p.id);
        println!("  [{}] {} ({})", if off { "关" } else { "开" }, p.label, p.id);
        for g in p.globs { println!("        {g}"); }
    }
    println!("在 config.toml 中用 disabled_presets = [\"id\"] 关闭工具预设。关闭后会停用该工具的内置日志规则，并忽略其官方任务事件（Hook）。自定义 [[file_rules]]、[[process_rules]] 和租约仍然生效。");
}

fn cmd_config(args: &[String]) {
    let path = paths::config_path();
    match args {
        [sub] if sub == "get" => {
            let cfg = emberd::config::load(&path).unwrap_or_else(|e| fail(e));
            println!("{}", serde_json::to_string(&cfg).unwrap());
        }
        [sub, flag, json] if sub == "set" && flag == "--json" => {
            let patch = serde_json::from_str(json)
                .unwrap_or_else(|e| fail(format!("设置需要有效的 JSON 对象：{e}")));
            emberd::config::apply_patch(&path, &patch).unwrap_or_else(|e| fail(e));
            println!("已保存");
        }
        _ => fail("用法：ember config get | set --json '<部分配置>'"),
    }
}

fn cmd_mode(args: &[String]) {
    let (req, message) = match args {
        [cmd] if cmd == "on" => (Request::On, "已切换为手动保持唤醒，持续到切换模式。"),
        [cmd, flag, duration] if cmd == "on" && flag == "--for" && duration == "1h" =>
            (Request::OnForHour, "已切换为手动保持唤醒，1 小时后恢复自动。"),
        [cmd] if cmd == "off" => (Request::Off, "已暂停保持唤醒。运行 ember auto 可恢复自动模式。"),
        [cmd] if cmd == "auto" => (Request::Auto, "已恢复自动模式。"),
        _ => fail("用法：ember on [--for 1h] | off | auto"),
    };
    match rpc(&req) {
        Some(Response::Ok) => println!("{message}"),
        Some(Response::Err { code, message }) if ui_language::english_ui() => match code.as_str() {
            "timeout" => fail("The background service timed out."),
            "bad_request" => fail("The background service could not read the request."),
            _ => fail(message),
        },
        Some(Response::Err { message, .. }) => fail(message),
        _ => fail(ui_language::text("The background service did not confirm the mode change. Check that it is running.", "模式切换未获确认，请检查 Ember 后台服务。")),
    }
}

fn print_warnings(warnings: &[String]) {
    println!("warnings:");
    for warning in warnings { println!("  {warning}"); }
}

fn integration_status(json: bool) -> Vec<String> {
    use emberd::integrations;
    let cfg = emberd::config::load(&paths::config_path());
    let ttl = cfg.as_ref().map(|cfg| cfg.lease_default_ttl_secs).unwrap_or_default();
    let events = emberd::hooks::read_valid(&paths::runtime_dir(), Utc::now(), ttl);
    let mut all = serde_json::Map::new();
    let mut warnings = vec![];
    if let Err(error) = &cfg { warnings.push(error.to_string()); }
    for tool in ["antigravity", "codex", "qoder"] {
        let last = events.iter().filter(|e| e.tool == tool).map(|e| e.observed_at).max();
        let enabled = cfg.as_ref().ok().map(|cfg| !cfg.disabled_presets.iter().any(|id| id == tool));
        let registration = integrations::status(tool);
        if enabled == Some(false) && (registration.as_ref().is_ok_and(|r| r.found > 0) || last.is_some()) {
            warnings.push(if ui_language::english_ui() {
                format!("{tool} is disabled by disabled_presets. Ember ignores its hook events.")
            } else { format!("{tool} 已被 disabled_presets 禁用。Ember 会忽略该工具的官方任务事件（Hook）。") });
        } else if let Ok(r) = &registration && let Some(warning) = &r.warning {
            warnings.push(warning.clone());
        }
        if json {
            let mut status = match registration {
                Ok(registration) => {
                    let mut row = serde_json::json!({"installed": registration.installed(), "last_event_at": last});
                    if tool == "codex" { row["actions"] = serde_json::json!(registration.actions()); }
                    if registration.update_available() { row["update_available"] = true.into(); }
                    if let Some(w) = registration.warning { row["warning"] = w.into(); }
                    row
                }
                Err(error) => serde_json::json!({"error": error}),
            };
            status["preset_enabled"] = serde_json::json!(enabled);
            all.insert(tool.into(), status);
        } else {
            println!("{}", registration.map(|r| r.message(tool)).unwrap_or_else(|e| e));
            if let Some(at) = last {
                println!("  {} {at}", ui_language::text("Last event received:", "最近一次收到事件："));
            }
        }
    }
    if json { println!("{}", serde_json::Value::Object(all)); }
    warnings
}

fn cmd_integrate(args: &[String]) {
    use emberd::integrations;
    if matches!(args, [s] if s == "status") || matches!(args, [s, j] if s == "status" && j == "--json") {
        let json = args.len() == 2;
        let warnings = integration_status(json);
        if !json && !warnings.is_empty() { print_warnings(&warnings); }
        return;
    }
    let (tool, action) = match args {
        [tool] => (tool, "install"),
        [tool, flag] if flag == "--remove" => (tool, "remove"),
        _ => fail("用法：ember integrate <antigravity|codex|qoder> [--remove] 或 ember integrate status [--json]"),
    };
    let registration = integrations::configure_status(tool, action).unwrap_or_else(|e| fail(e));
    if action == "remove" {
        emberd::hooks::clear_tool(&paths::runtime_dir(), tool).unwrap_or_else(|e| fail(e));
        println!("{}", ui_language::text("Integration removed.", "已移除接入。"));
        if let Some(warning) = registration.warning { println!("{warning}"); }
    } else {
        println!("{}", ui_language::text("Integration settings saved.", "接入设置已保存。"));
        if registration.update_available() {
            println!("{}", ui_language::text(
                "Using shared hooks.json. Update Codex CLI to install the isolated Ember plugin.",
                "当前使用共享 hooks.json。更新 Codex CLI 后可安装独立的 Ember 插件。"));
        }
        if let Some(w) = registration.warning {
            println!("{w}");
        } else if tool != "codex" {
            println!("{}", integrations::guidance(tool));
        }
    }
    kick();
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(|s| s.as_str()) {
        Some("status") => cmd_status(&args[1..]),
        Some("on" | "off" | "auto") => cmd_mode(&args),
        Some("lease") => cmd_lease(&args[1..]),
        Some("hook") => {
            if let [_, tool] = args.as_slice() { emberd::hooks::run(tool); }
        }
        Some("integrate") => cmd_integrate(&args[1..]),
        Some("presets") => cmd_presets(),
        Some("config") => cmd_config(&args[1..]),
        Some("doctor") => cmd_doctor(),
        _ => fail("用法：ember status [--live] [--json] | on [--for 1h] | off | auto | integrate <工具|status> | config get | config set --json '<部分配置>' | lease <acquire|heartbeat|release|list> | presets | doctor"),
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
