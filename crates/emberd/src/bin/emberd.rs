//! emberd：用户级守护主循环。2 线程 + std mpsc（R6）：socket 线程即时转发，
//! 本线程 recv_timeout 驱动 tick + 收消息立即求值（Kick/R7）。
use chrono::{DateTime, TimeZone, Utc};
use ember_proto::*;
use emberd::config::{self, Config};
use emberd::engine::{self, Inputs, Memory, Params};
use emberd::evidence::{file::FileSource, lease::LeaseSource, process::ProcessSource, EvidenceSource};
use emberd::ipc::{self, EngineMsg};
use emberd::power::{battery, caffeinate::CaffeinateGuard, helper_link};
use emberd::snapshot;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

fn build_sources(cfg: &Config, leases_dir: &Path) -> Vec<Box<dyn EvidenceSource>> {
    // 内置预设（默认启用）+ 用户自定义 file 规则 additive 合并
    let mut file_rules = emberd::presets::builtin_file_rules(&cfg.disabled_presets, cfg.preset_freshness_secs);
    file_rules.extend(cfg.file_rules.clone());
    vec![
        Box::new(ProcessSource::new(cfg.process_rules.clone())),
        Box::new(FileSource::new(file_rules)),
        Box::new(LeaseSource::new(leases_dir.to_path_buf())),
    ]
}
fn rules_sig(cfg: &Config) -> String {
    format!("{:?}|{:?}|{:?}|{}", cfg.process_rules, cfg.file_rules, cfg.disabled_presets, cfg.preset_freshness_secs)
}
fn notify(msg: &str) {
    let _ = std::process::Command::new("/usr/bin/osascript")
        .args(["-e", &format!("display notification \"{msg}\" with title \"ember\"")])
        .spawn();
}
fn idle_snapshot() -> StateSnapshot {
    StateSnapshot {
        tick_at: Utc::now(), status: Status::Idle, hold: false, reasons: vec![], agents: vec![],
        manual: ManualMode::Auto, battery: BatteryStatus { percent: 100, charging: true, veto: false },
        grace_until: None, desired_disablesleep: false,
        helper: HelperStatus { connected: false, actual: None, last_error: None }, warnings: vec![],
    }
}
fn assertions_list() -> Vec<String> {
    std::process::Command::new("/usr/bin/pmset").args(["-g", "assertions"]).output()
        .map(|o| String::from_utf8_lossy(&o.stdout).lines()
            .filter(|l| l.contains("caffeinate") || l.contains("ember"))
            .map(|l| l.trim().to_string()).collect())
        .unwrap_or_default()
}

fn main() {
    let dir = paths::runtime_dir();
    std::fs::create_dir_all(&dir).expect("创建运行目录失败");
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    let leases_dir = paths::leases_dir();
    std::fs::create_dir_all(&leases_dir).expect("创建 leases 目录失败");
    lease_io::sweep_tmp(&leases_dir);
    lease_io::sweep_tmp(&dir);

    let cfg_path = paths::config_path();
    if !cfg_path.exists() {
        let _ = std::fs::write(&cfg_path, "# ember 配置（详见 README）\ntick_secs = 2\ngrace_secs = 60\nbattery_threshold = 20\nbattery_hysteresis = 5\n");
    }
    let mut cfg = config::load(&cfg_path).unwrap_or_else(|e| {
        eprintln!("[config] 加载失败，用默认配置：{e}");
        Config::default()
    });
    let mut cfg_mtime: Option<SystemTime> = None;

    let sock_path = paths::socket_path();
    let _ = std::fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).expect("绑定 socket 失败");
    let (tx, rx) = mpsc::channel::<EngineMsg>();
    let hw = helper_link::new_shared_writer();
    {
        let hw = hw.clone();
        std::thread::spawn(move || ipc::serve(listener, tx, hw));
    }

    let mut sources = build_sources(&cfg, &leases_dir);
    let mut sig = rules_sig(&cfg);
    let mut mem = Memory::default();
    let mut manual = ManualMode::Auto;
    let mut caf = CaffeinateGuard::new();
    let mut helper_status = HelperStatus { connected: false, actual: None, last_error: None };
    let mut last_desired: Option<bool> = None;
    let mut current_snap = idle_snapshot();
    let mut last_snap_json = String::new();
    let snap_path = paths::state_path();
    let mut persistent_warnings: Vec<String> = vec![];
    let mut prev_blocked = false;
    let mut cached_bat = BatteryStatus { percent: 100, charging: true, veto: false };
    let mut last_bat_at: Option<DateTime<Utc>> = None;
    let self_pid = std::process::id();

    eprintln!("emberd 启动：dir={} pid={self_pid}", dir.display());

    loop {
        let tick = Duration::from_secs(cfg.tick_secs.max(1));
        let msg = rx.recv_timeout(tick);
        match msg {
            Ok(EngineMsg::Request { req, reply }) => {
                let resp = match &req {
                    Request::Status => Response::State(current_snap.clone()),
                    Request::On => { manual = ManualMode::On; Response::Ok }
                    Request::Off => { manual = ManualMode::Off; Response::Ok }
                    Request::Auto => { manual = ManualMode::Auto; Response::Ok }
                    Request::Kick => Response::Ok,
                    Request::Doctor => {
                        let mut rules = emberd::presets::builtin_file_rules(&cfg.disabled_presets, cfg.preset_freshness_secs);
                        rules.extend(cfg.file_rules.clone());
                        Response::Doctor(Diagnostics {
                            helper: helper_status.clone(),
                            desired_disablesleep: current_snap.desired_disablesleep,
                            assertions: assertions_list(),
                            config_valid: config::load(&cfg_path).is_ok(),
                            warnings: current_snap.warnings.clone(),
                            leases: lease_io::read_all(&leases_dir),
                            file_rules: emberd::evidence::file::rule_status(&rules, Utc::now()),
                        })
                    }
                };
                let _ = reply.send(resp);
            }
            Ok(EngineMsg::HelperHello { version }) => {
                helper_status.connected = true;
                helper_status.last_error = None;
                persistent_warnings.retain(|w| !w.contains("[helper]"));
                last_desired = None; // 重连后重新同步 desired
                eprintln!("[helper] 已连接 v{version}");
            }
            Ok(EngineMsg::HelperAck { actual, error }) => {
                helper_status.actual = Some(actual);
                helper_status.last_error = error.clone();
                if let Some(e) = error {
                    let w = format!("[helper] pmset 执行失败：{e}");
                    if !persistent_warnings.contains(&w) { persistent_warnings.push(w); }
                }
            }
            Ok(EngineMsg::HelperEof { generation }) => {
                // 代际守卫：仅当 EOF 来自当前连接才置 disconnected（防重连竞态误报）
                let cur = hw.lock().unwrap().as_ref().map(|(g, _)| *g);
                if cur == Some(generation) || cur.is_none() {
                    helper_status.connected = false;
                    helper_status.actual = None;
                    let w = "[helper] 合盖保护失效（闲置保护仍在）".to_string();
                    eprintln!("{w}");
                    if !persistent_warnings.contains(&w) { persistent_warnings.push(w); }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        // 热重载配置；规则/预设配置变化才重建源
        let mut reload_warnings = vec![];
        config::reload_if_changed(&cfg_path, &mut cfg, &mut cfg_mtime, &mut reload_warnings);
        for w in reload_warnings {
            if !persistent_warnings.contains(&w) { persistent_warnings.push(w); }
        }
        let new_sig = rules_sig(&cfg);
        if new_sig != sig {
            sources = build_sources(&cfg, &leases_dir);
            sig = new_sig;
        }

        // 三源求值
        let now: DateTime<Utc> = Utc::now();
        let reports: Vec<_> = sources.iter_mut().map(|s| s.evaluate(now)).collect();
        // 电池降频 10s（变化慢，省每 tick spawn pmset）
        let need_bat = last_bat_at.map(|t| (now - t).num_seconds() >= 10).unwrap_or(true);
        if need_bat {
            cached_bat = match battery::read() {
                Ok(b) => {
                    persistent_warnings.retain(|w| !w.contains("电量读取失败"));
                    b
                }
                Err(e) => {
                    let w = format!("[power] 电量读取失败，电池守卫暂不可用：{e}");
                    if !persistent_warnings.contains(&w) { persistent_warnings.push(w); }
                    BatteryStatus { percent: 100, charging: true, veto: false }
                }
            };
            last_bat_at = Some(now);
        }
        let bat = cached_bat;
        let inputs = Inputs { evidence: reports, manual, battery: bat };
        let params = Params {
            grace: Duration::from_secs(cfg.grace_secs),
            battery_threshold: cfg.battery_threshold,
            battery_hysteresis: cfg.battery_hysteresis,
        };
        let decision = engine::evaluate(&inputs, &mut mem, Instant::now(), &params);

        // 低电通知（边沿触发一次）
        let blocked = decision.status == Status::Blocked;
        if blocked && !prev_blocked && cfg.notify {
            notify("电量低于阈值，已释放保持并恢复休眠");
        }
        prev_blocked = blocked;

        // 应用电源控制
        if decision.hold {
            if let Err(e) = caf.spawn(self_pid) {
                let w = format!("[power] {e}");
                if !persistent_warnings.contains(&w) { persistent_warnings.push(w); }
            }
        } else {
            caf.kill();
        }
        let desired = decision.desired_disablesleep;
        if last_desired != Some(desired) {
            match helper_link::send_setsleep(&hw, desired) {
                Ok(true) => { last_desired = Some(desired); }
                Ok(false) => {
                    if desired {
                        let w = "[helper] 未连接，合盖保护暂缺（闲置保护仍生效）".to_string();
                        if !persistent_warnings.contains(&w) { persistent_warnings.push(w); }
                    }
                }
                Err(e) => {
                    let w = format!("[helper] {e}");
                    if !persistent_warnings.contains(&w) { persistent_warnings.push(w); }
                }
            }
        }

        // 构建快照（grace_until 截断到秒，防毫秒抖动每 tick 写盘）
        let grace_until = decision.grace_until.map(|g| {
            let remaining = g.saturating_duration_since(Instant::now());
            let dt = Utc::now() + chrono::Duration::from_std(remaining).unwrap_or_default();
            Utc.timestamp_opt(dt.timestamp(), 0).unwrap()
        });
        let mut warnings = decision.warnings.clone();
        for w in &persistent_warnings {
            if !warnings.contains(w) { warnings.push(w.clone()); }
        }
        // 按 agent 聚合会话数（file + lease），界面只显示「N 个会话」
        let mut agents: Vec<AgentActivity> = vec![];
        for rep in &inputs.evidence {
            for (name, n) in &rep.agents {
                match agents.iter_mut().find(|a| &a.name == name) {
                    Some(a) => a.sessions += n,
                    None => agents.push(AgentActivity { name: name.clone(), sessions: *n }),
                }
            }
        }
        current_snap = StateSnapshot {
            tick_at: Utc::now(), status: decision.status, hold: decision.hold,
            reasons: decision.reasons, agents, manual, battery: bat, grace_until,
            desired_disablesleep: desired, helper: helper_status.clone(), warnings,
        };
        let _ = snapshot::write_if_changed(&snap_path, &current_snap, &mut last_snap_json);
    }

    // 正常退出：显式释放（平台兜底：caffeinate -w 随进程退出释放，helper EOF 还原）
    caf.kill();
    let _ = helper_link::send_setsleep(&hw, false);
    let _ = std::fs::remove_file(&sock_path);
}