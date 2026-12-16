//! emberd：用户级守护主循环。2 线程 + std mpsc（R6）：socket 线程即时转发，
//! 本线程 recv_timeout 驱动 tick + 收消息立即求值（Kick/R7）。
use chrono::{DateTime, TimeZone, Utc};
use ember_proto::*;
use emberd::config::{self, Config};
use emberd::engine::{self, Inputs, Memory, Params};
use emberd::evidence::{SourceReport, file::FileSource, lease::LeaseSource, process::ProcessSource};
use emberd::ipc::{self, EngineMsg};
use emberd::power::{battery, helper_link, idle::IdleAssertion, native};
use emberd::snapshot;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::{Arc, mpsc, atomic::{AtomicBool, Ordering}};
use std::time::{Duration, Instant};

struct Sources {
    process: ProcessSource,
    process_report: Option<SourceReport>,
    files: FileSource,
    leases: LeaseSource,
}

impl Sources {
    fn evaluate(&mut self, cfg: &Config, runtime: &Path, now: DateTime<Utc>, closed_battery: bool, refresh_process: bool) -> Vec<SourceReport> {
        let events = emberd::hooks::read_for_activity(runtime, now, cfg.lease_default_ttl_secs, &cfg.disabled_presets,
            |stop| self.files.pending_background_stop(now, stop));
        let cutoff = closed_battery_cutoff(cfg, now, closed_battery);
        if refresh_process { self.process_report = None; }
        let process = self.process_report.get_or_insert_with(|| self.process.evaluate_rules(closed_battery));
        vec![process.clone(), self.files.evaluate_live_with_cutoff(now, &events, cutoff, closed_battery),
             self.leases.evaluate_with_cutoff(now, cutoff)]
    }
}

fn closed_battery_cutoff(cfg: &Config, now: DateTime<Utc>, closed_battery: bool) -> Option<DateTime<Utc>> {
    (closed_battery && cfg.closed_battery_stall_secs > 0)
        .then(|| now - chrono::Duration::seconds(i64::from(cfg.closed_battery_stall_secs)))
}

fn build_sources(cfg: &Config, leases_dir: &Path, changed: Arc<dyn Fn(bool) + Send + Sync>) -> Sources {
    // 内置预设（默认启用）+ 用户自定义 file 规则 additive 合并
    let mut file_rules = emberd::presets::builtin_file_rules(&cfg.disabled_presets, cfg.preset_freshness_secs);
    file_rules.extend(cfg.file_rules.clone());
    Sources {
        process: ProcessSource::new(cfg.process_rules.clone()),
        process_report: None,
        files: FileSource::watching_with_callback(file_rules, move |checked| changed(checked)),
        leases: LeaseSource::new(leases_dir.to_path_buf()),
    }
}
fn rules_sig(cfg: &Config) -> String {
    format!("{:?}|{:?}|{:?}|{}", cfg.process_rules, cfg.file_rules, cfg.disabled_presets, cfg.preset_freshness_secs)
}
fn low_battery_message(threshold: u8, simplified_chinese: bool) -> String {
    if simplified_chinese {
        format!("电量低于 {threshold}%，Ember 将允许 Mac 休眠。")
    } else {
        format!("Battery below {threshold}%. Ember will let your Mac sleep.")
    }
}

fn notify_low_battery(threshold: u8) {
    let message = low_battery_message(threshold, native::prefers_simplified_chinese());
    let script = "on run argv\n display notification (item 1 of argv) with title \"Ember\"\nend run";
    let _ = std::process::Command::new("/usr/bin/osascript")
        .args(["-e", script, &message])
        .spawn();
}
fn idle_snapshot() -> StateSnapshot {
    StateSnapshot {
        tick_at: Utc::now(), status: Status::Idle, hold: false, reasons: vec![], agents: vec![],
        daemon_version: env!("CARGO_PKG_VERSION").into(), daemon_build: Some(ember_proto::BACKEND_BUILD),
        idle_protected: None, blocked_reason: None, battery_threshold: None,
        manual: ManualMode::Auto, manual_until: None, battery: BatteryStatus::unknown(),
        grace_until: None, desired_disablesleep: false,
        helper: HelperStatus::default(), warnings: vec![],
    }
}
fn assertions_list() -> Vec<String> {
    pmset::output(&["-g", "assertions"])
        .map(|o| String::from_utf8_lossy(&o.stdout).lines()
            .filter(|l| l.contains("emberd") || l.contains("Ember"))
            .map(|l| l.trim().to_string()).collect())
        .unwrap_or_default()
}

fn system_sleep_disabled() -> Option<bool> {
    native::system_sleep_disabled().or_else(|| {
        // The native settings dictionary is optional on older macOS releases.
        let out = pmset::output(&["-g"]).ok()?;
        out.status.success().then(|| sleep_disabled(&String::from_utf8_lossy(&out.stdout))).flatten()
    })
}

fn closed_on_battery_now() -> bool {
    battery::read().is_ok_and(|b| !b.stale && b.present == Some(true) && b.charging == Some(false))
        && native::lid_closed() == Some(true)
}

fn can_release_without_activity(manual: ManualMode, blocked: Option<BlockedReason>) -> bool {
    manual == ManualMode::Off || matches!(blocked,
        Some(BlockedReason::Thermal | BlockedReason::LowBattery | BlockedReason::BatteryPolicy))
}

fn automatic_sleep_allowed(blocked: Option<BlockedReason>, working: bool) -> bool {
    blocked.is_none() && !working
}

fn sleep_reason(blocked: Option<BlockedReason>, manual: ManualMode, previous_manual: ManualMode,
               cutoff_excluded: bool, explicit_end: bool) -> &'static str {
    match (blocked, manual) {
        (Some(BlockedReason::Thermal), _) => "thermal",
        (Some(BlockedReason::LowBattery), _) => "low_battery",
        (Some(BlockedReason::BatteryPolicy), _) => "battery_policy",
        (_, ManualMode::Off) => "manual_off",
        _ if previous_manual == ManualMode::On => "manual_hold_ended",
        _ if explicit_end => "task_ended",
        _ if cutoff_excluded => "closed_battery_cutoff",
        _ => "no_recent_activity",
    }
}

/// The release ACK is asynchronous. Drain queued control events before acting on it.
#[derive(Default, PartialEq, Eq)]
enum LidSleep {
    #[default]
    Idle,
    WaitingForRelease(u64),
    Confirmed { wake: u64, check_at: Option<Instant> },
}
impl LidSleep {
    fn update(&mut self, wake: Option<u64>, ending: bool, released: bool, now: Instant) {
        let Some(wake) = wake else { *self = Self::Idle; return };
        if ending { *self = Self::WaitingForRelease(wake); }
        match *self {
            Self::WaitingForRelease(previous) | Self::Confirmed { wake: previous, .. } if previous != wake => {
                *self = Self::Idle; // macOS already slept and woke during this handoff.
            }
            Self::WaitingForRelease(_) if released => {
                *self = Self::Confirmed { wake, check_at: Some(now) };
            }
            _ => {}
        }
    }

    fn check_at(&self) -> Option<Instant> {
        match self { Self::Confirmed { check_at, .. } => *check_at, _ => None }
    }

    fn recheck_now(&mut self, now: Instant) {
        if let Self::Confirmed { check_at, .. } = self { *check_at = Some(now); }
    }

    fn finish_check(&mut self, verified: bool) -> bool {
        let Self::Confirmed { check_at, .. } = self else { return false };
        if verified {
            *self = Self::Idle;
            true
        } else {
            // Wait for the worker's completion or a new control/power event.
            // A slow, still-valid scan must not lose the one release opportunity.
            *check_at = None;
            false
        }
    }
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
    let files_queued = Arc::new(AtomicBool::new(false));
    let files_changed: Arc<dyn Fn(bool) + Send + Sync> = {
        let tx = tx.clone();
        let flag = Arc::clone(&files_queued);
        Arc::new(move |checked| {
            if checked {
                let _ = tx.send(EngineMsg::FilesChecked);
            } else if !flag.swap(true, Ordering::AcqRel) {
                let _ = tx.send(EngineMsg::FilesChanged);
            }
        })
    };
    let power_tx = tx.clone();
    let power_watch = native::watch_changes(move || { let _ = power_tx.send(EngineMsg::PowerChanged); });
    if let Err(e) = &power_watch { eprintln!("[power] 电源通知不可用，使用定时读取：{e}"); }
    std::thread::spawn(move || ipc::serve(listener, tx));

    let mut sources = build_sources(&cfg, &leases_dir, files_changed.clone());
    let mut sig = rules_sig(&cfg);
    let mut mem = Memory::default();
    let mut manual = ManualControl { mode: ManualMode::Auto, until: None };
    let mut assertion = IdleAssertion::default();
    let mut lid_sleep = LidSleep::Idle;
    // The release ACK and the final sleep check can arrive several evaluations later.
    let mut release_reason = "no_recent_activity";
    let mut cutoff_during_grace = false;
    let mut helper = helper_link::HelperLink::default();
    let mut current_snap = idle_snapshot();
    let mut last_snap_json = String::new();
    let snap_path = paths::state_path();
    let mut inputs = Inputs { evidence: vec![], manual: manual.mode, battery: BatteryStatus::unknown(), lid_closed: None, hot: false };
    let mut bat_warning = None;
    let mut assertion_error = None;
    let mut codex_warning = emberd::integrations::CodexWarning::default();
    let mut cleanup_worker: Option<std::thread::JoinHandle<()>> = None;
    let mut next_cleanup = Instant::now();
    let mut next_assertion_attempt = Instant::now();
    let mut next_tick = Some(Instant::now());
    let mut next_battery = Instant::now();
    let mut last_probe = None;
    let self_pid = std::process::id();
    let mut buffered = None;

    eprintln!("emberd 启动：dir={} pid={self_pid}", dir.display());
    loop {
        let now = Instant::now();
        let wake = [Some(next_battery), next_tick, helper.deadline(), mem.grace_until, lid_sleep.check_at()]
            .into_iter().flatten().min().unwrap();
        let mut timeout = wake.saturating_duration_since(now);
        if let Some(until) = manual.until {
            timeout = timeout.min((until - Utc::now()).to_std().unwrap_or_default());
        }
        let mut request = None;
        let mut kick = false;
        let mut file_event = false;
        let mut released = false;
        let mut power_changed = false;
        let mut queue_empty = false;
        let mut barrier_wake = false;
        match buffered.take().map(Ok).unwrap_or_else(|| rx.recv_timeout(timeout)) {
            Ok(EngineMsg::PowerChanged) => power_changed = true,
            Ok(EngineMsg::FilesChecked) => barrier_wake = true,
            Ok(EngineMsg::FilesChanged) => {
                files_queued.store(false, Ordering::Release);
                file_event = true;
            }
            Ok(EngineMsg::Request { req, reply }) => {
                manual.set(&req, Utc::now());
                kick = matches!(req, Request::Kick);
                request = Some((req, reply));
            }
            Ok(EngineMsg::HelperHello { generation, version, build, writer }) => {
                lid_sleep = LidSleep::Idle;
                helper.connect(generation, version, build, writer);
            }
            Ok(EngineMsg::HelperAck { generation, actual, error }) => {
                // A rebuild can have the same public version as an older helper.
                // Verify the OS value before granting ownership or acting on a release.
                let verified = actual.filter(|reported| system_sleep_disabled() == Some(*reported));
                released = helper.ack(generation, verified, error, Instant::now());
            }
            Ok(EngineMsg::HelperEof { generation }) => helper.eof(generation),
            Err(mpsc::RecvTimeoutError::Timeout) => queue_empty = true,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        let now = Instant::now();
        let utc = Utc::now();
        if power_changed || file_event || kick || matches!(&request, Some((Request::On | Request::OnForHour | Request::Off | Request::Auto, _))) {
            sources.files.reset_sleep_check();
            lid_sleep.recheck_now(now);
        }
        if barrier_wake { lid_sleep.recheck_now(now); }
        let previous_manual = inputs.manual;
        manual.expire(utc);
        inputs.manual = manual.mode;
        let tick_due = next_tick.is_some_and(|at| now >= at);
        let final_check = (queue_empty || barrier_wake) && lid_sleep.check_at().is_some_and(|at| now >= at);
        let sample_battery = power_changed || now >= next_battery || released || final_check;
        let previous_closed = inputs.on_closed_battery();
        if sample_battery {
            bat_warning = battery::update(&mut inputs.battery, battery::read()).err()
                .map(|e| format!("[power] 电源信息读取失败：{e}"));
            mem.observe_battery(&inputs.battery, now);
            inputs.lid_closed = if inputs.battery.present == Some(true) { native::lid_closed() } else { None };
            inputs.hot = inputs.on_closed_battery() && native::thermal_state().is_hot();
            next_battery = now + Duration::from_secs(10);
        }
        kick |= released || final_check || (sample_battery && inputs.on_closed_battery())
            || inputs.on_closed_battery() != previous_closed
            || inputs.manual != previous_manual;
        if tick_due || sample_battery || kick || file_event {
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
        if tick_due || kick || file_event {
            if !cfg.disabled_presets.is_empty() && now >= next_cleanup
                && cleanup_worker.as_ref().is_none_or(|worker| worker.is_finished())
            {
                let runtime = dir.clone();
                let settings = cfg.clone();
                cleanup_worker = std::thread::Builder::new().name("ember-hook-cleanup".into())
                    .spawn(move || emberd::hooks::prune_disabled(&runtime, &settings, utc)).ok();
                next_cleanup = now + Duration::from_secs(900);
            }
            let new_sig = rules_sig(&cfg);
            if new_sig != sig {
                sources = build_sources(&cfg, &leases_dir, files_changed.clone());
                sig = new_sig;
            }
            // A chatty command can publish several output updates per second.
            // Keep its file evidence current without spawning ps on every write.
            let refresh_process = tick_due || kick;
            inputs.evidence = sources.evaluate(&cfg, &dir, utc, inputs.on_closed_battery(), refresh_process);
            if refresh_process {
                next_tick = Instant::now().checked_add(Duration::from_secs(cfg.tick_secs.max(1)));
            }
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
            notify_low_battery(cfg.battery_threshold);
        }
        inputs.battery.veto = mem.guard_latched;

        let mut changed_idle = decision.hold != current_snap.hold;
        if assertion.is_held() != decision.hold && (changed_idle || now >= next_assertion_attempt) {
            let result = if decision.hold { assertion.acquire() } else { assertion.release() };
            assertion_error = result.err().map(|e| e.to_string());
            next_assertion_attempt = now + Duration::from_secs(2);
            changed_idle = true;
        }
        let live = matches!(&request, Some((Request::Status | Request::Doctor, _)));
        let probe_interval = Duration::from_secs(if live { 1 } else { 10 });
        let mut idle_protected = current_snap.idle_protected;
        if changed_idle || last_probe.is_none_or(|t| now.duration_since(t) >= probe_interval) {
            idle_protected = assertion.protected();
            if helper.status.connected { helper.observe(system_sleep_disabled()); }
            last_probe = Some(now);
        }
        let desired = decision.desired_disablesleep;
        let ending = current_snap.desired_disablesleep && !desired;
        let cutoff_excluded = sources.files.cutoff_excluded_active() || sources.leases.cutoff_excluded_active();
        if ending || (lid_sleep != LidSleep::Idle && can_release_without_activity(inputs.manual, decision.blocked_reason)) {
            release_reason = sleep_reason(decision.blocked_reason, inputs.manual, current_snap.manual,
                cutoff_during_grace || cutoff_excluded, decision.tasks_ended);
        }
        cutoff_during_grace = decision.status == Status::Grace && (cutoff_during_grace || cutoff_excluded);
        if ending || lid_sleep != LidSleep::Idle {
            // The lid or power source may have changed since the last periodic sample.
            let working = inputs.evidence.iter().any(|source| source.working);
            let clear_to_sleep = can_release_without_activity(inputs.manual, decision.blocked_reason)
                || automatic_sleep_allowed(decision.blocked_reason, working);
            let eligible = clear_to_sleep && !decision.hold && !assertion.is_held() && helper.status.connected
                && closed_on_battery_now() && (!ending || native::external_display_connected() != Some(true));
            let wake = if eligible { native::last_wake() } else { None };
            lid_sleep.update(wake, ending, released, now);
        }
        helper.sync(desired, now);
        if final_check && lid_sleep.check_at().is_some() {
            let hardware_allows = native::external_display_connected() == Some(false)
                && system_sleep_disabled() == Some(false) && closed_on_battery_now();
            if !hardware_allows || !helper.status.connected {
                lid_sleep = LidSleep::Idle;
            } else {
                // These explicit policies release even a visibly active task.
                let policy_release = can_release_without_activity(inputs.manual, decision.blocked_reason);
                let files_checked = !policy_release && sources.files.refresh_for_sleep();
                // A mode change or hook can arrive during the final evidence and hardware reads.
                buffered = rx.try_recv().ok();
                let current = buffered.is_none() && (policy_release || (files_checked && sources.files.ready()));
                // A completed check cannot be reused after deferring this release attempt.
                let incomplete = !policy_release && sources.files.sleep_check_failed();
                if lid_sleep.finish_check(current) {
                    let at = chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
                    match native::request_sleep() {
                        Ok(()) => eprintln!("[{at}] [power] reason={release_reason} 合盖保护已释放，已请求系统休眠"),
                        Err(e) => eprintln!("[{at}] [power] reason={release_reason} 系统休眠请求失败：{e}"),
                    }
                } else if incomplete {
                    lid_sleep = LidSleep::Idle;
                    eprintln!("[{}] [power] reason={release_reason} 会话目录读取不完整，已释放保护并交由 macOS 休眠",
                        chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false));
                } else if files_checked || buffered.is_some() {
                    sources.files.reset_sleep_check();
                    lid_sleep.recheck_now(Instant::now());
                }
            }
        }
        if lid_sleep == LidSleep::Idle { sources.files.reset_sleep_check(); }

        let grace_until = decision.grace_until.and_then(|g| {
            let remaining = chrono::Duration::from_std(g.saturating_duration_since(now)).ok()?;
            let end = utc.checked_add_signed(remaining)?;
            Utc.timestamp_opt(end.timestamp(), 0).single()
        });
        let mut warnings = decision.warnings;
        warnings.extend([config_warning.clone(), bat_warning.clone(), assertion_error.clone()].into_iter().flatten());
        if !cfg.disabled_presets.iter().any(|id| id == "codex") {
            warnings.extend(codex_warning.refresh());
        }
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
            daemon_version: env!("CARGO_PKG_VERSION").into(), daemon_build: Some(ember_proto::BACKEND_BUILD),
            blocked_reason: decision.blocked_reason,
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
                    let snap = current_snap.clone();
                    let (config, leases) = (cfg_path.clone(), leases_dir.clone());
                    std::thread::spawn(move || {
                        let diagnostics = Diagnostics {
                            codex_hooks_path: emberd::integrations::codex_hooks_path(),
                            helper: snap.helper, desired_disablesleep: snap.desired_disablesleep,
                            assertions: assertions_list(), config_valid: config::load(&config).is_ok(),
                            warnings: snap.warnings, leases: lease_io::read_all(&leases),
                            file_rules: emberd::evidence::file::rule_status(&rules, utc),
                        };
                        let _ = reply.send(Response::Doctor(diagnostics));
                    });
                    continue;
                }
                _ => Response::Ok,
            };
            let _ = reply.send(response);
        }
    }
    drop(assertion);
    // Closing the writer triggers the helper's verified sleep-restoration path.
    drop(helper);
    let _ = std::fs::remove_file(&sock_path);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn background_writes_reuse_the_process_sample_until_a_full_evaluation() {
        let runtime = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let mut sources = Sources {
            files: FileSource::new(vec![]), leases: LeaseSource::new(runtime.join("leases")),
            process: ProcessSource::new(vec![]),
            process_report: Some(SourceReport { source_id: "process".into(), working: true,
                explicit_end: false, reasons: vec![], warnings: vec![], agents: vec![] }),
        };
        let cfg = Config::default();
        let now = Utc::now();
        let working = |sources: &mut Sources, refresh| sources.evaluate(&cfg, &runtime, now, true, refresh)
            .into_iter().any(|report| report.source_id == "process" && report.working);
        assert!(working(&mut sources, false));
        assert!(working(&mut sources, false));
        assert!(!working(&mut sources, true));
    }
    #[test]
    fn release_diagnostics_identify_the_deciding_policy_or_evidence() {
        use ManualMode::{Auto, Off, On};
        assert_eq!(sleep_reason(Some(BlockedReason::LowBattery), Auto, Auto, true, true), "low_battery");
        assert_eq!(sleep_reason(Some(BlockedReason::Thermal), On, On, false, false), "thermal");
        assert_eq!(sleep_reason(Some(BlockedReason::BatteryPolicy), Auto, Auto, false, false), "battery_policy");
        assert_eq!(sleep_reason(None, Off, On, false, false), "manual_off");
        assert_eq!(sleep_reason(None, Auto, On, false, false), "manual_hold_ended");
        assert_eq!(sleep_reason(None, Auto, Auto, true, false), "closed_battery_cutoff");
        assert_eq!(sleep_reason(None, Auto, Auto, false, true), "task_ended");
        assert_eq!(sleep_reason(None, Auto, Auto, true, true), "task_ended");
        assert_eq!(sleep_reason(None, Auto, Auto, false, false), "no_recent_activity");
    }
    #[test]
    fn stall_window_only_adds_a_cutoff_on_closed_battery() {
        let now = Utc::now();
        let mut cfg = Config::default();
        assert_eq!(closed_battery_cutoff(&cfg, now, true), Some(now - chrono::Duration::minutes(5)));
        cfg.closed_battery_stall_secs = 720;
        assert_eq!(closed_battery_cutoff(&cfg, now, true), Some(now - chrono::Duration::minutes(12)));
        assert_eq!(closed_battery_cutoff(&cfg, now, false), None);
        cfg.closed_battery_stall_secs = 0;
        assert_eq!(closed_battery_cutoff(&cfg, now, true), None);
    }
    #[test]
    fn low_battery_notification_uses_the_configured_threshold_in_both_languages() {
        assert_eq!(low_battery_message(18, false), "Battery below 18%. Ember will let your Mac sleep.");
        assert_eq!(low_battery_message(32, true), "电量低于 32%，Ember 将允许 Mac 休眠。");
    }

    #[test]
    fn unreadable_history_does_not_delay_an_explicit_release_or_thermal_protection() {
        assert!(can_release_without_activity(ManualMode::Off, None));
        assert!(can_release_without_activity(ManualMode::On, Some(BlockedReason::Thermal)));
        assert!(can_release_without_activity(ManualMode::Auto, Some(BlockedReason::LowBattery)));
        assert!(!can_release_without_activity(ManualMode::Auto, None));
        assert!(!can_release_without_activity(ManualMode::Auto, Some(BlockedReason::BatteryUnknown)));
    }

    #[test]
    fn automatic_sleep_needs_a_known_decision_and_no_remaining_work() {
        assert!(automatic_sleep_allowed(None, false));
        assert!(!automatic_sleep_allowed(None, true));
        assert!(!automatic_sleep_allowed(Some(BlockedReason::InvalidConfig), false));
        assert!(!automatic_sleep_allowed(Some(BlockedReason::BatteryUnknown), true));
    }

    #[test]
    fn lid_sleep_requires_a_current_eligible_release_and_empty_request_queue() {
        let mut sleep = LidSleep::Idle;
        let t = Instant::now();
        sleep.update(Some(0), false, true, t); // An idle startup ACK has no ownership.
        assert!(!sleep.finish_check(true));
        sleep.update(Some(0), true, false, t);
        assert!(!sleep.finish_check(true));
        sleep.update(None, false, true, t); // Open lid, AC, unknown reading or new work.
        assert!(!sleep.finish_check(true));
        sleep.update(Some(0), true, false, t);
        sleep.update(Some(0), false, true, t);
        assert!(!sleep.finish_check(false));
        assert!(sleep.check_at().is_none()); // Worker wakes the engine when the check finishes.
        sleep.update(Some(0), false, false, t + Duration::from_secs(15));
        assert!(sleep.finish_check(true));
        assert!(!sleep.finish_check(true));
        sleep.update(Some(0), true, false, t);
        sleep.update(Some(0), false, true, t);
        sleep.update(Some(1), false, false, t); // Machine already slept and woke naturally.
        assert!(!sleep.finish_check(true));
    }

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
