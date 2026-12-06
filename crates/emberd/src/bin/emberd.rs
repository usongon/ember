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
use std::time::{Duration, Instant};

struct Sources {
    process: ProcessSource,
    files: FileSource,
    leases: LeaseSource,
}

impl Sources {
    fn evaluate(&mut self, cfg: &Config, runtime: &Path, now: DateTime<Utc>) -> Vec<emberd::evidence::SourceReport> {
        let mut events = emberd::hooks::read_valid(runtime, now, cfg.lease_default_ttl_secs);
        events.retain(|e| !cfg.disabled_presets.contains(&e.tool));
        vec![self.process.evaluate(now), self.files.evaluate_with_events(now, &events), self.leases.evaluate(now)]
    }
}

fn build_sources(cfg: &Config, leases_dir: &Path) -> Sources {
    // 内置预设（默认启用）+ 用户自定义 file 规则 additive 合并
    let mut file_rules = emberd::presets::builtin_file_rules(&cfg.disabled_presets, cfg.preset_freshness_secs);
    file_rules.extend(cfg.file_rules.clone());
    Sources {
        process: ProcessSource::new(cfg.process_rules.clone()),
        files: FileSource::new(file_rules),
        leases: LeaseSource::new(leases_dir.to_path_buf()),
    }
}
fn rules_sig(cfg: &Config) -> String {
    format!("{:?}|{:?}|{:?}|{}", cfg.process_rules, cfg.file_rules, cfg.disabled_presets, cfg.preset_freshness_secs)
}
fn notify(msg: &str) {
    let _ = std::process::Command::new("/usr/bin/osascript")
        .args(["-e", &format!("display notification \"{msg}\" with title \"Ember\"")])
        .spawn();
}
fn idle_snapshot() -> StateSnapshot {
    StateSnapshot {
        tick_at: Utc::now(), status: Status::Idle, hold: false, reasons: vec![], agents: vec![],
        daemon_version: env!("CARGO_PKG_VERSION").into(), idle_protected: None, blocked_reason: None, battery_threshold: None,
        manual: ManualMode::Auto, manual_until: None, battery: BatteryStatus::unknown(),
        grace_until: None, desired_disablesleep: false,
        helper: HelperStatus::default(), warnings: vec![],
    }
}
fn assertions_list() -> Vec<String> {
    pmset::output(&["-g", "assertions"])
        .map(|o| String::from_utf8_lossy(&o.stdout).lines()
            .filter(|l| l.contains("caffeinate") || l.contains("ember"))
            .map(|l| l.trim().to_string()).collect())
        .unwrap_or_default()
}

fn system_sleep_disabled() -> Option<bool> {
    let out = pmset::output(&["-g"]).ok()?;
    if !out.status.success() { return None; }
    sleep_disabled(&String::from_utf8_lossy(&out.stdout))
}

struct ManualControl {
    mode: ManualMode,
    until: Option<DateTime<Utc>>,
}
impl ManualControl {
    fn set(&mut self, req: &Request, now: DateTime<Utc>) {
        self.mode = match req {
            Request::On | Request::OnForHour => ManualMode::On,
            Request::Off => ManualMode::Off,
            Request::Auto => ManualMode::Auto,
            _ => return,
        };
        self.until = (*req == Request::OnForHour).then(|| now + chrono::Duration::hours(1));
    }
    fn expire(&mut self, now: DateTime<Utc>) {
        if self.until.is_some_and(|until| until <= now) {
            self.mode = ManualMode::Auto;
            self.until = None;
        }
    }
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
    let (mut cfg, mut config_warning) = match config::load(&cfg_path) {
        Ok(cfg) => (cfg, None),
        Err(e) => (Config::default(), Some(format!("[config] 无法加载配置：{e}"))),
    };
    let mut config_usable = config_warning.is_none();
    let mut cfg_mtime = None;

    let sock_path = paths::socket_path();
    let _ = std::fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).expect("绑定 socket 失败");
    let (tx, rx) = mpsc::channel::<EngineMsg>();
    std::thread::spawn(move || ipc::serve(listener, tx));

    let mut sources = build_sources(&cfg, &leases_dir);
    let mut sig = rules_sig(&cfg);
    let mut mem = Memory::default();
    let mut manual = ManualControl { mode: ManualMode::Auto, until: None };
    let mut caf = CaffeinateGuard::new();
    let mut helper = helper_link::HelperLink::default();
    let mut current_snap = idle_snapshot();
    let mut last_snap_json = String::new();
    let snap_path = paths::state_path();
    let mut inputs = Inputs { evidence: vec![], manual: manual.mode, battery: BatteryStatus::unknown() };
    let mut bat_warning = None;
    let mut caffeinate_error = None;
    let mut next_spawn = Instant::now();
    let mut next_tick = Some(Instant::now());
    let mut next_battery = Instant::now();
    let mut last_probe = None;
    let self_pid = std::process::id();

    eprintln!("emberd 启动：dir={} pid={self_pid}", dir.display());
    loop {
        let now = Instant::now();
        let wake = [Some(next_battery), next_tick, helper.deadline(), mem.grace_until]
            .into_iter().flatten().min().unwrap();
        let mut timeout = wake.saturating_duration_since(now);
        if let Some(until) = manual.until {
            timeout = timeout.min((until - Utc::now()).to_std().unwrap_or_default());
        }
        let mut request = None;
        let mut kick = false;
        match rx.recv_timeout(timeout) {
            Ok(EngineMsg::Request { req, reply }) => {
                manual.set(&req, Utc::now());
                kick = matches!(req, Request::Kick);
                request = Some((req, reply));
            }
            Ok(EngineMsg::HelperHello { generation, version, writer }) => helper.connect(generation, version, writer),
            Ok(EngineMsg::HelperAck { generation, actual, error }) => {
                // Older helpers acknowledged the requested value without a read-back.
                let verified = if helper.status.version.as_deref() == Some(env!("CARGO_PKG_VERSION")) {
                    actual
                } else {
                    system_sleep_disabled()
                };
                helper.ack(generation, verified, error, Instant::now());
            }
            Ok(EngineMsg::HelperEof { generation }) => helper.eof(generation),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        let now = Instant::now();
        let utc = Utc::now();
        manual.expire(utc);
        inputs.manual = manual.mode;
        let tick_due = next_tick.is_some_and(|at| now >= at);
        let sample_battery = now >= next_battery;
        if tick_due || sample_battery || kick {
            let mut warnings = vec![];
            let changed = config::reload_if_changed(&cfg_path, &mut cfg, &mut cfg_mtime, &mut warnings);
            if changed == Some(true) {
                config_usable = true;
                config_warning = None;
                kick = true;
            } else if let Some(warning) = warnings.pop() {
                config_warning = Some(warning);
            }
        }
        if tick_due || kick {
            let new_sig = rules_sig(&cfg);
            if new_sig != sig {
                sources = build_sources(&cfg, &leases_dir);
                sig = new_sig;
            }
            inputs.evidence = sources.evaluate(&cfg, &dir, utc);
            next_tick = Instant::now().checked_add(Duration::from_secs(cfg.tick_secs.max(1)));
        }
        if sample_battery {
            bat_warning = battery::update(&mut inputs.battery, battery::read()).err()
                .map(|e| format!("[power] 电源信息读取失败：{e}"));
            next_battery = Instant::now() + Duration::from_secs(10);
        }

        let params = Params {
            grace: Duration::from_secs(cfg.grace_secs),
            battery_threshold: cfg.battery_threshold,
            battery_hysteresis: cfg.battery_hysteresis,
            keep_awake_on_battery: cfg.keep_awake_on_battery,
            keep_awake_with_lid_closed: cfg.keep_awake_with_lid_closed,
            config_usable,
        };
        let decision = engine::evaluate(&inputs, &mut mem, now, &params);
        if decision.blocked_reason == Some(BlockedReason::LowBattery)
            && current_snap.blocked_reason != decision.blocked_reason && cfg.notify {
            notify(&format!("电量低于 {}%，Ember 将允许 Mac 休眠。", cfg.battery_threshold));
        }
        inputs.battery.veto = mem.guard_latched;

        let mut changed_idle = decision.hold != current_snap.hold;
        if !decision.hold {
            caf.kill();
            caffeinate_error = None;
            next_spawn = now;
        } else if !caf.is_alive() && now >= next_spawn {
            caffeinate_error = caf.spawn(self_pid).err().map(|e| format!("[power] {e}"));
            next_spawn = now + Duration::from_secs(2);
            changed_idle = true;
        }
        // Live status rechecks the owned assertion and the system setting.
        // Coalesce bursts of status requests and check for external drift on ticks.
        let live = matches!(&request, Some((Request::Status | Request::Doctor, _)));
        let probe_interval = Duration::from_secs(if live { 1 } else { 10 });
        let mut idle_protected = current_snap.idle_protected;
        if changed_idle || last_probe.is_none_or(|t| now.duration_since(t) >= probe_interval) {
            idle_protected = caf.protected();
            if helper.status.connected { helper.observe(system_sleep_disabled()); }
            last_probe = Some(now);
        }
        let desired = decision.desired_disablesleep;
        helper.sync(desired, now);

        let grace_until = decision.grace_until.and_then(|g| {
            let remaining = chrono::Duration::from_std(g.saturating_duration_since(now)).ok()?;
            let end = utc.checked_add_signed(remaining)?;
            Utc.timestamp_opt(end.timestamp(), 0).single()
        });
        let mut warnings = decision.warnings;
        warnings.extend([config_warning.clone(), bat_warning.clone(), caffeinate_error.clone()].into_iter().flatten());
        if let Some(err) = &helper.status.last_error {
            warnings.push(format!("[helper] {err}"));
        } else if desired && !helper.status.connected {
            warnings.push("[helper] 未连接，合盖保护无法确认".into());
        }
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
            tick_at: utc, status: decision.status, hold: decision.hold, idle_protected,
            daemon_version: env!("CARGO_PKG_VERSION").into(), blocked_reason: decision.blocked_reason,
            battery_threshold: Some(cfg.battery_threshold),
            reasons: decision.reasons, agents, manual: manual.mode, manual_until: manual.until,
            battery: inputs.battery, grace_until, desired_disablesleep: desired,
            helper: helper.status.clone(), warnings,
        };
        if let Err(e) = snapshot::write_if_changed(&snap_path, &current_snap, &mut last_snap_json) {
            eprintln!("[snapshot] {e}");
        }
        if let Some((req, reply)) = request {
            let response = match req {
                Request::Status => Response::State(current_snap.clone()),
                Request::Doctor => {
                    let mut rules = emberd::presets::builtin_file_rules(&cfg.disabled_presets, cfg.preset_freshness_secs);
                    rules.extend(cfg.file_rules.clone());
                    Response::Doctor(Diagnostics {
                        helper: helper.status.clone(), desired_disablesleep: desired,
                        assertions: assertions_list(), config_valid: config::load(&cfg_path).is_ok(),
                        warnings: current_snap.warnings.clone(), leases: lease_io::read_all(&leases_dir),
                        file_rules: emberd::evidence::file::rule_status(&rules, utc),
                    })
                }
                _ => Response::Ok,
            };
            let _ = reply.send(response);
        }
    }
    caf.kill();
    // Closing the writer triggers the helper's verified sleep-restoration path.
    drop(helper);
    let _ = std::fs::remove_file(&sock_path);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_hour_expires_to_auto_and_other_modes_cancel_it() {
        let now = Utc::now();
        let mut m = ManualControl { mode: ManualMode::Auto, until: None };
        m.set(&Request::OnForHour, now);
        m.expire(now + chrono::Duration::minutes(59));
        assert_eq!(m.mode, ManualMode::On);
        m.set(&Request::Status, now);
        m.expire(now + chrono::Duration::hours(1));
        assert_eq!((m.mode, m.until), (ManualMode::Auto, None));
        for mode in [Request::Off, Request::On, Request::Auto] {
            m.set(&Request::OnForHour, now);
            m.set(&mode, now);
            assert!(m.until.is_none());
        }
    }
}
