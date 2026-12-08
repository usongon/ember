//! Evaluate evidence, user overrides, and latched battery/thermal protection.
use crate::evidence::SourceReport;
use ember_proto::{BatteryStatus, BlockedReason, ManualMode, Reason, Status};
use std::time::{Duration, Instant};

pub struct Params {
    pub grace: Duration,
    pub battery_threshold: u8,
    pub battery_hysteresis: u8,
    pub keep_awake_on_battery: bool,
    pub keep_awake_with_lid_closed: bool,
    pub config_usable: bool,
}

pub struct Inputs {
    pub evidence: Vec<SourceReport>,
    pub manual: ManualMode,
    pub battery: BatteryStatus,
    pub lid_closed: Option<bool>,
    pub hot: bool,
}

impl Inputs {
    pub fn on_closed_battery(&self) -> bool {
        self.lid_closed == Some(true) && !self.battery.stale
            && self.battery.present == Some(true) && self.battery.charging == Some(false)
    }
}

#[derive(Default)]
pub struct Memory {
    pub grace_until: Option<Instant>,
    pub guard_latched: bool,
    thermal_latched: bool,
    pub prev_working: Vec<String>,
}

pub struct Decision {
    pub hold: bool,
    /// All previously working sources explicitly reported the end on this evaluation.
    pub tasks_ended: bool,
    pub status: Status,
    pub reasons: Vec<Reason>,
    pub desired_disablesleep: bool,
    pub warnings: Vec<String>,
    pub grace_until: Option<Instant>,
    pub blocked_reason: Option<BlockedReason>,
}

fn idle(warnings: Vec<String>) -> Decision {
    Decision { hold: false, tasks_ended: false, status: Status::Idle, reasons: vec![], desired_disablesleep: false, warnings, grace_until: None, blocked_reason: None }
}

/// 优先级：电池 veto > 手动覆盖 > 证据 OR > grace。
pub fn evaluate(inputs: &Inputs, mem: &mut Memory, now: Instant, p: &Params) -> Decision {
    let mut warnings: Vec<String> = inputs.evidence.iter().flat_map(|r| r.warnings.clone()).collect();

    // 1 电池 veto（回差 latch）
    let was_latched = mem.guard_latched;
    let battery = inputs.battery;
    if !battery.stale {
        match (battery.charging, battery.percent) {
            (Some(true), _) => mem.guard_latched = false,
            (Some(false), Some(level)) if level < p.battery_threshold => mem.guard_latched = true,
            (Some(false), Some(level)) if level >= p.battery_threshold.saturating_add(p.battery_hysteresis).min(100) => mem.guard_latched = false,
            _ => {}
        }
    }
    if inputs.lid_closed == Some(false) || (!battery.stale && battery.charging == Some(true)) {
        mem.thermal_latched = false;
    } else if inputs.on_closed_battery() && inputs.hot {
        mem.thermal_latched = true;
    }
    let blocked = if mem.thermal_latched {
        Some(BlockedReason::Thermal)
    } else if !p.config_usable {
        Some(BlockedReason::InvalidConfig)
    } else if mem.guard_latched {
        Some(BlockedReason::LowBattery)
    } else if battery.stale || battery.charging.is_none() {
        Some(BlockedReason::BatteryUnknown)
    } else if battery.charging == Some(false) && !p.keep_awake_on_battery {
        Some(BlockedReason::BatteryPolicy)
    } else {
        None
    };
    if let Some(reason) = blocked {
        if mem.guard_latched && !was_latched {
            warnings.push("[battery] 电量低于阈值，释放保持并恢复休眠".into());
        }
        mem.grace_until = None;
        mem.prev_working.clear();
        return Decision { status: Status::Blocked, blocked_reason: Some(reason), ..idle(warnings) };
    }

    let protect_lid = p.keep_awake_with_lid_closed && battery.present == Some(true);

    // 2 手动覆盖
    match inputs.manual {
        ManualMode::On => {
            mem.grace_until = None;
            mem.prev_working.clear();
            return Decision {
                hold: true, tasks_ended: false, status: Status::Holding,
                reasons: vec![Reason { source: "manual".into(), tool: "ember".into(), task: "手动保持".into(), detail: String::new() }],
                desired_disablesleep: protect_lid, warnings, grace_until: None, blocked_reason: None,
            };
        }
        ManualMode::Off => {
            mem.grace_until = None;
            mem.prev_working.clear();
            return idle(warnings);
        }
        ManualMode::Auto => {}
    }

    // 3 证据 OR
    let working: Vec<&SourceReport> = inputs.evidence.iter().filter(|r| r.working).collect();
    if !working.is_empty() {
        mem.grace_until = None;
        mem.prev_working = working.iter().map(|r| r.source_id.clone()).collect();
        let reasons = working.iter().flat_map(|r| r.reasons.clone()).collect();
        return Decision { hold: true, tasks_ended: false, status: Status::Holding, reasons, desired_disablesleep: protect_lid, warnings, grace_until: None, blocked_reason: None };
    }

    // 4 无 Working：显式结束跳过 grace，沉默走 grace
    if !mem.prev_working.is_empty() {
        let all_explicit = mem.prev_working.iter().all(|id| {
            inputs.evidence.iter().find(|r| &r.source_id == id).map(|r| r.explicit_end).unwrap_or(false)
        });
        if all_explicit {
            mem.prev_working.clear();
            mem.grace_until = None;
            return Decision { tasks_ended: true, ..idle(warnings) };
        }
        let grace = if inputs.on_closed_battery() { p.grace.min(Duration::from_secs(60)) } else { p.grace };
        let deadline = now.checked_add(grace);
        mem.grace_until = match (mem.grace_until, deadline) {
            (Some(existing), Some(limit)) => Some(existing.min(limit)),
            (existing, limit) => existing.or(limit),
        };
        if mem.grace_until.is_some_and(|until| now >= until) {
            mem.prev_working.clear();
            mem.grace_until = None;
            return idle(warnings);
        }
        return Decision { hold: true, tasks_ended: false, status: Status::Grace, reasons: vec![], desired_disablesleep: protect_lid, warnings, grace_until: mem.grace_until, blocked_reason: None };
    }
    idle(warnings)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> Params { Params { grace: Duration::from_secs(60), battery_threshold: 20, battery_hysteresis: 5, keep_awake_on_battery: true, keep_awake_with_lid_closed: true, config_usable: true } }
    fn bat(percent: u8, charging: bool) -> BatteryStatus { BatteryStatus { percent: Some(percent), charging: Some(charging), present: Some(true), stale: false, veto: false } }
    fn report(id: &str, working: bool, explicit_end: bool) -> SourceReport {
        SourceReport { source_id: id.into(), working, explicit_end, reasons: if working { vec![Reason { source: id.into(), tool: "t".into(), task: "k".into(), detail: String::new() }] } else { vec![] }, warnings: vec![], agents: vec![] }
    }
    fn inputs(evidence: Vec<SourceReport>, manual: ManualMode, battery: BatteryStatus) -> Inputs {
        Inputs { evidence, manual, battery, lid_closed: None, hot: false }
    }

    #[test]
    fn thermal_veto_survives_unknown_samples_and_quiet_wakes() {
        let mut input = inputs(vec![report("lease", true, false)], ManualMode::On, bat(44, false));
        input.lid_closed = Some(true);
        input.hot = true;
        let mut memory = Memory::default();
        let now = Instant::now();
        for lid in [Some(true), Some(true), None] {
            input.lid_closed = lid;
            let decision = evaluate(&input, &mut memory, now, &params());
            assert_eq!(decision.blocked_reason, Some(BlockedReason::Thermal));
            assert!(!decision.hold && !decision.desired_disablesleep);
            input.hot = false;
        }
        input.lid_closed = Some(false);
        assert!(evaluate(&input, &mut memory, now, &params()).hold);
    }

    #[test]
    fn any_working_holds() {
        let mut m = Memory::default();
        let d = evaluate(&inputs(vec![report("lease", true, false)], ManualMode::Auto, bat(80, true)), &mut m, Instant::now(), &params());
        assert!(d.hold); assert_eq!(d.status, Status::Holding); assert!(d.desired_disablesleep);
    }
    #[test]
    fn silence_after_working_enters_grace() {
        let mut m = Memory::default();
        let t0 = Instant::now();
        evaluate(&inputs(vec![report("file", true, false)], ManualMode::Auto, bat(80, true)), &mut m, t0, &params());
        let d = evaluate(&inputs(vec![report("file", false, false)], ManualMode::Auto, bat(80, true)), &mut m, t0, &params());
        assert!(d.hold); assert_eq!(d.status, Status::Grace); assert!(d.grace_until.is_some());
    }
    #[test]
    fn grace_timeout_returns_idle() {
        let mut m = Memory::default();
        let t0 = Instant::now();
        evaluate(&inputs(vec![report("file", true, false)], ManualMode::Auto, bat(80, true)), &mut m, t0, &params());
        evaluate(&inputs(vec![report("file", false, false)], ManualMode::Auto, bat(80, true)), &mut m, t0, &params());
        let d = evaluate(&inputs(vec![report("file", false, false)], ManualMode::Auto, bat(80, true)), &mut m, t0 + Duration::from_secs(61), &params());
        assert!(!d.hold); assert_eq!(d.status, Status::Idle);
    }
    #[test]
    fn explicit_end_skips_grace() {
        let mut m = Memory::default();
        let t0 = Instant::now();
        evaluate(&inputs(vec![report("lease", true, false)], ManualMode::Auto, bat(80, true)), &mut m, t0, &params());
        let d = evaluate(&inputs(vec![report("lease", false, true)], ManualMode::Auto, bat(80, true)), &mut m, t0, &params());
        assert!(!d.hold); assert_eq!(d.status, Status::Idle); assert!(d.grace_until.is_none());
    }
    #[test]
    fn mixed_end_and_silence_uses_grace() {
        let mut m = Memory::default();
        let t0 = Instant::now();
        evaluate(&inputs(vec![report("lease", true, false), report("file", true, false)], ManualMode::Auto, bat(80, true)), &mut m, t0, &params());
        let d = evaluate(&inputs(vec![report("lease", false, true), report("file", false, false)], ManualMode::Auto, bat(80, true)), &mut m, t0, &params());
        assert_eq!(d.status, Status::Grace);
    }
    #[test]
    fn manual_on_holds_with_reason() {
        let mut m = Memory::default();
        let d = evaluate(&inputs(vec![], ManualMode::On, bat(80, true)), &mut m, Instant::now(), &params());
        assert!(d.hold); assert_eq!(d.status, Status::Holding);
        assert!(d.reasons.iter().any(|r| r.source == "manual"));
    }
    #[test]
    fn manual_off_idles() {
        let mut m = Memory::default();
        let d = evaluate(&inputs(vec![report("lease", true, false)], ManualMode::Off, bat(80, true)), &mut m, Instant::now(), &params());
        assert!(!d.hold); assert_eq!(d.status, Status::Idle);
    }
    #[test]
    fn battery_veto_overrides_everything() {
        let mut m = Memory::default();
        let d = evaluate(&inputs(vec![report("lease", true, false)], ManualMode::On, bat(10, false)), &mut m, Instant::now(), &params());
        assert!(!d.hold); assert_eq!(d.status, Status::Blocked); assert!(!d.desired_disablesleep);
        assert!(d.warnings.iter().any(|w| w.contains("battery")));
    }
    #[test]
    fn veto_edge_warning_only_once() {
        let mut m = Memory::default();
        let t = Instant::now();
        let d1 = evaluate(&inputs(vec![], ManualMode::Auto, bat(10, false)), &mut m, t, &params());
        assert!(d1.warnings.iter().any(|w| w.contains("battery")));
        let d2 = evaluate(&inputs(vec![], ManualMode::Auto, bat(10, false)), &mut m, t, &params());
        assert!(!d2.warnings.iter().any(|w| w.contains("battery")));
    }
    #[test]
    fn hysteresis_release_and_ac_never_veto() {
        let mut m = Memory::default();
        let t = Instant::now();
        evaluate(&inputs(vec![], ManualMode::Auto, bat(10, false)), &mut m, t, &params());
        assert!(m.guard_latched);
        // 回到 22% (< 20+5=25) 仍 latch
        evaluate(&inputs(vec![], ManualMode::Auto, bat(22, false)), &mut m, t, &params());
        assert!(m.guard_latched);
        // 25% 解除
        let d = evaluate(&inputs(vec![], ManualMode::Auto, bat(25, false)), &mut m, t, &params());
        assert!(!m.guard_latched); assert_eq!(d.status, Status::Idle);
        // AC 低 percent 永不 veto
        let mut m2 = Memory::default();
        let d2 = evaluate(&inputs(vec![], ManualMode::Auto, bat(5, true)), &mut m2, t, &params());
        assert_eq!(d2.status, Status::Idle); assert!(!m2.guard_latched);
    }
    #[test]
    fn unknown_data_cannot_release_low_battery_latch() {
        let t = Instant::now();
        let mut m = Memory::default();
        let run = |battery, m: &mut Memory| evaluate(&inputs(vec![], ManualMode::On, battery), m, t, &params());
        assert_eq!(run(BatteryStatus::unknown(), &mut m).blocked_reason, Some(BlockedReason::BatteryUnknown));
        run(bat(9, false), &mut m);
        assert_eq!(run(BatteryStatus::unknown(), &mut m).blocked_reason, Some(BlockedReason::LowBattery));
        assert!(!run(bat(22, false), &mut m).hold);
        assert!(run(bat(9, true), &mut m).hold);
    }
    #[test]
    fn battery_and_lid_policies_apply_to_manual_work_and_grace() {
        let t = Instant::now();
        let mut m = Memory::default();
        let mut p = params();
        p.keep_awake_on_battery = false;
        p.keep_awake_with_lid_closed = false;
        for mode in [ManualMode::On, ManualMode::Auto] {
            let active = inputs(vec![report("lease", true, false)], mode, bat(80, false));
            let d = evaluate(&active, &mut m, t, &p);
            assert_eq!(d.blocked_reason, Some(BlockedReason::BatteryPolicy));
            assert!(!d.hold && !d.desired_disablesleep);
            let d = evaluate(&Inputs { battery: bat(80, true), ..active }, &mut m, t, &p);
            assert!(d.hold && !d.desired_disablesleep);
        }
        let d = evaluate(&inputs(vec![], ManualMode::Auto, bat(80, true)), &mut m, t, &p);
        assert_eq!(d.status, Status::Grace);
        assert!(!d.desired_disablesleep);
        p.config_usable = false;
        assert_eq!(evaluate(&inputs(vec![], ManualMode::On, bat(80, true)), &mut m, t, &p).blocked_reason, Some(BlockedReason::InvalidConfig));
    }
    #[test]
    fn desktop_hold_never_disables_system_sleep() {
        let desktop = BatteryStatus { percent: None, charging: Some(true), present: Some(false), stale: false, veto: false };
        let active = inputs(vec![report("lease", true, false)], ManualMode::Auto, desktop);
        let d = evaluate(&active, &mut Memory::default(), Instant::now(), &params());
        assert!(d.hold && !d.desired_disablesleep);
    }
    #[test]
    fn never_working_stays_idle() {
        let mut m = Memory::default();
        let d = evaluate(&inputs(vec![report("file", false, false)], ManualMode::Auto, bat(80, true)), &mut m, Instant::now(), &params());
        assert!(!d.hold); assert_eq!(d.status, Status::Idle);
    }
}
