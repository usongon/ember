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
    /// First and last consecutive negative-current reads on AC.
    ac_discharge: Option<(Instant, Instant)>,
    thermal_latched: bool,
    pub prev_working: Vec<String>,
}

const CONFIRM_AC_DISCHARGE: Duration = Duration::from_secs(30);
// The daemon samples power at least every ten seconds while running.
const MAX_SAMPLE_GAP: Duration = Duration::from_secs(20);

impl Memory {
    /// Call only after a hardware read, including failed reads marked stale.
    pub fn observe_battery(&mut self, battery: &BatteryStatus, now: Instant) {
        if battery.stale || battery.present != Some(true) || battery.charging != Some(true)
            || battery.discharging != Some(true) {
            self.ac_discharge = None;
            return;
        }
        let start = self.ac_discharge.filter(|(_, last)| now.duration_since(*last) <= MAX_SAMPLE_GAP)
            .map_or(now, |(start, _)| start);
        self.ac_discharge = Some((start, now));
    }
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
    if !battery.stale && let Some(ac) = battery.charging {
        let release_at = p.battery_threshold.saturating_add(p.battery_hysteresis).min(100);
        let healthy_ac = ac && (battery.present == Some(false) || battery.discharging == Some(false));
        let draining_ac = ac && battery.discharging == Some(true)
            && mem.ac_discharge.is_some_and(|(start, last)| last.duration_since(start) >= CONFIRM_AC_DISCHARGE);
        if healthy_ac || battery.percent.is_some_and(|level| level >= release_at) {
            mem.guard_latched = false;
        } else if (!ac || draining_ac) && battery.percent.is_some_and(|level| level < p.battery_threshold) {
            mem.guard_latched = true;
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
    fn bat(percent: u8, charging: bool) -> BatteryStatus { BatteryStatus { percent: Some(percent), charging: Some(charging), discharging: Some(!charging), present: Some(true), stale: false, veto: false } }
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
    fn hysteresis_release_and_healthy_ac_never_veto() {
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
    fn low_discharging_dock_releases_manual_hold_without_enabling_closed_battery_sleep() {
        let t = Instant::now();
        let mut m = Memory::default();
        let mut input = inputs(vec![], ManualMode::On, BatteryStatus { discharging: Some(true), ..bat(19, true) });
        input.lid_closed = Some(true);
        for seconds in [0, 10, 20] {
            let now = t + Duration::from_secs(seconds);
            m.observe_battery(&input.battery, now);
            let d = evaluate(&input, &mut m, now, &params());
            assert!(d.hold);
        }
        let now = t + Duration::from_secs(30);
        assert!(evaluate(&input, &mut m, now, &params()).hold);
        m.observe_battery(&input.battery, now);
        let d = evaluate(&input, &mut m, now, &params());
        assert_eq!(d.blocked_reason, Some(BlockedReason::LowBattery));
        assert!(!d.hold && !d.desired_disablesleep);
        assert!(!input.on_closed_battery());
    }

    #[test]
    fn dock_guard_obeys_threshold_and_hysteresis_and_recovers_on_ac() {
        let t = Instant::now();
        let mut m = Memory::default();
        let mut run = |seconds, level, current, stale| {
            let sample = BatteryStatus { discharging: current, stale, ..bat(level, true) };
            let now = t + Duration::from_secs(seconds);
            m.observe_battery(&sample, now);
            let input = inputs(vec![report("file", true, false)], ManualMode::Auto, sample);
            evaluate(&input, &mut m, now, &params())
        };
        for (seconds, level) in [(0, 76), (10, 68), (20, 58), (30, 49), (40, 20)] {
            assert!(run(seconds, level, Some(true), false).hold);
        }
        assert_eq!(run(50, 19, Some(true), false).blocked_reason, Some(BlockedReason::LowBattery));
        assert_eq!(run(60, 22, None, false).blocked_reason, Some(BlockedReason::LowBattery));
        assert_eq!(run(70, 25, Some(false), true).blocked_reason, Some(BlockedReason::LowBattery));
        assert_eq!(run(80, 24, Some(true), false).blocked_reason, Some(BlockedReason::LowBattery));
        assert!(run(90, 25, Some(true), false).hold);
        assert!(run(100, 19, Some(true), false).hold);
        assert_eq!(run(110, 19, Some(true), false).blocked_reason, Some(BlockedReason::LowBattery));
        assert!(run(120, 19, Some(false), false).hold);
    }

    #[test]
    fn transient_interrupted_and_unknown_dock_samples_do_not_confirm_discharge() {
        let t = Instant::now();
        for interruption in [bat(19, true), BatteryStatus { discharging: None, ..bat(19, true) },
            BatteryStatus { stale: true, discharging: Some(true), ..bat(19, true) }] {
            let mut m = Memory::default();
            let drain = BatteryStatus { discharging: Some(true), ..bat(19, true) };
            for (seconds, sample) in [(0, drain), (10, drain), (20, interruption), (30, drain),
                (100, drain), (110, drain), (120, drain), (130, drain)] {
                let now = t + Duration::from_secs(seconds);
                m.observe_battery(&sample, now);
                let input = inputs(vec![], ManualMode::On, sample);
                let blocked = evaluate(&input, &mut m, now, &params()).blocked_reason;
                assert_eq!(blocked, if sample.stale { Some(BlockedReason::BatteryUnknown) }
                    else if seconds == 130 { Some(BlockedReason::LowBattery) } else { None });
            }
        }
    }

    #[test]
    fn full_and_optimized_charging_pauses_do_not_block_on_ac() {
        let mut p = params();
        p.battery_threshold = 90;
        let t = Instant::now();
        for level in [100, 80] {
            let mut m = Memory::default();
            let input = inputs(vec![], ManualMode::On, bat(level, true));
            for seconds in [0, 10, 20, 30, 40] {
                let now = t + Duration::from_secs(seconds);
                m.observe_battery(&input.battery, now);
                assert!(evaluate(&input, &mut m, now, &p).hold);
            }
        }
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
        let desktop = BatteryStatus { percent: None, charging: Some(true), discharging: None, present: Some(false), stale: false, veto: false };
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
