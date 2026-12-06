//! 反应式纯函数求值（R1：非状态机）。时序记忆仅三量：grace 截止、守卫 latch、prev_working。
use crate::evidence::SourceReport;
use ember_proto::{BatteryStatus, ManualMode, Reason, Status};
use std::time::{Duration, Instant};

pub struct Params {
    pub grace: Duration,
    pub battery_threshold: u8,
    pub battery_hysteresis: u8,
}

pub struct Inputs {
    pub evidence: Vec<SourceReport>,
    pub manual: ManualMode,
    pub battery: BatteryStatus,
}

#[derive(Default)]
pub struct Memory {
    pub grace_until: Option<Instant>,
    pub guard_latched: bool,
    pub prev_working: Vec<String>,
}

pub struct Decision {
    pub hold: bool,
    pub status: Status,
    pub reasons: Vec<Reason>,
    pub desired_disablesleep: bool,
    pub warnings: Vec<String>,
    pub grace_until: Option<Instant>,
    pub guard_latched: bool,
}

fn idle(warnings: Vec<String>) -> Decision {
    Decision { hold: false, status: Status::Idle, reasons: vec![], desired_disablesleep: false, warnings, grace_until: None, guard_latched: false }
}

/// 优先级：电池 veto > 手动覆盖 > 证据 OR > grace。
pub fn evaluate(inputs: &Inputs, mem: &mut Memory, now: Instant, p: &Params) -> Decision {
    let mut warnings: Vec<String> = inputs.evidence.iter().flat_map(|r| r.warnings.clone()).collect();

    // 1 电池 veto（回差 latch）
    let was_latched = mem.guard_latched;
    if !inputs.battery.charging && inputs.battery.percent < p.battery_threshold {
        mem.guard_latched = true;
    }
    if mem.guard_latched
        && (inputs.battery.charging
            || inputs.battery.percent >= p.battery_threshold.saturating_add(p.battery_hysteresis))
    {
        mem.guard_latched = false;
    }
    if mem.guard_latched {
        if !was_latched {
            warnings.push("[battery] 电量低于阈值，释放保持并恢复休眠".into());
        }
        mem.grace_until = None;
        mem.prev_working.clear();
        return Decision { hold: false, status: Status::Blocked, reasons: vec![], desired_disablesleep: false, warnings, grace_until: None, guard_latched: true };
    }

    // 2 手动覆盖
    match inputs.manual {
        ManualMode::On => {
            mem.grace_until = None;
            mem.prev_working.clear();
            return Decision {
                hold: true, status: Status::Holding,
                reasons: vec![Reason { source: "manual".into(), tool: "ember".into(), task: "手动保持".into(), detail: String::new() }],
                desired_disablesleep: true, warnings, grace_until: None, guard_latched: false,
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
        return Decision { hold: true, status: Status::Holding, reasons, desired_disablesleep: true, warnings, grace_until: None, guard_latched: false };
    }

    // 4 无 Working：显式结束跳过 grace，沉默走 grace
    if !mem.prev_working.is_empty() {
        let all_explicit = mem.prev_working.iter().all(|id| {
            inputs.evidence.iter().find(|r| &r.source_id == id).map(|r| r.explicit_end).unwrap_or(false)
        });
        if all_explicit {
            mem.prev_working.clear();
            mem.grace_until = None;
            return idle(warnings);
        }
        let until = *mem.grace_until.get_or_insert(now + p.grace);
        if now >= until {
            mem.prev_working.clear();
            mem.grace_until = None;
            return idle(warnings);
        }
        return Decision { hold: true, status: Status::Grace, reasons: vec![], desired_disablesleep: true, warnings, grace_until: Some(until), guard_latched: false };
    }
    idle(warnings)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> Params { Params { grace: Duration::from_secs(60), battery_threshold: 20, battery_hysteresis: 5 } }
    fn bat(percent: u8, charging: bool) -> BatteryStatus { BatteryStatus { percent, charging, veto: false } }
    fn report(id: &str, working: bool, explicit_end: bool) -> SourceReport {
        SourceReport { source_id: id.into(), working, explicit_end, reasons: if working { vec![Reason { source: id.into(), tool: "t".into(), task: "k".into(), detail: String::new() }] } else { vec![] }, warnings: vec![], agents: vec![] }
    }
    fn inputs(evidence: Vec<SourceReport>, manual: ManualMode, battery: BatteryStatus) -> Inputs {
        Inputs { evidence, manual, battery }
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
    fn never_working_stays_idle() {
        let mut m = Memory::default();
        let d = evaluate(&inputs(vec![report("file", false, false)], ManualMode::Auto, bat(80, true)), &mut m, Instant::now(), &params());
        assert!(!d.hold); assert_eq!(d.status, Status::Idle);
    }
}