//! lease TTL 状态机（纯逻辑）+ LeaseSource。
//! 顺序硬保证：先产出全部 verdict 供引擎求值，再应用写回/删除（skip-grace 依赖 Released verdict）。
//! 两阶段过期（spec）：Active 超视距→写回 Expired（本 tick 不删）；Released/Expired→即删。
use crate::evidence::{EvidenceSource, SourceReport};
use chrono::{DateTime, Duration, Utc};
use ember_proto::{LeaseRecord, LeaseState, LeaseVerdict, Reason};
use std::collections::HashSet;
use std::path::PathBuf;

pub struct ReconcileOutput {
    pub verdicts: Vec<(String, LeaseVerdict)>,
    pub write_back: Vec<LeaseRecord>,
    pub delete: Vec<String>,
}

pub fn reconcile(records: &[LeaseRecord], now: DateTime<Utc>) -> ReconcileOutput {
    let mut verdicts = Vec::new();
    let mut write_back = Vec::new();
    let mut delete = Vec::new();
    for r in records {
        match r.state {
            LeaseState::Active => {
                let ttl_ok = now < r.updated_at + Duration::seconds(r.ttl_seconds as i64);
                let max_ok = now < r.created_at + Duration::seconds(r.max_lifetime_seconds as i64);
                if ttl_ok && max_ok {
                    verdicts.push((r.id.clone(), LeaseVerdict::Working));
                } else {
                    verdicts.push((r.id.clone(), LeaseVerdict::Expired));
                    let mut e = r.clone();
                    e.state = LeaseState::Expired;
                    write_back.push(e); // 两阶段：本 tick 写回，下 tick 以 Expired 读入再删
                }
            }
            LeaseState::Released => {
                verdicts.push((r.id.clone(), LeaseVerdict::Released));
                delete.push(r.id.clone());
            }
            LeaseState::Expired => {
                verdicts.push((r.id.clone(), LeaseVerdict::Expired));
                delete.push(r.id.clone());
            }
        }
    }
    ReconcileOutput { verdicts, write_back, delete }
}

pub struct LeaseSource {
    dir: PathBuf,
    previous_active: HashSet<String>,
    cutoff_excluded_active: bool,
}

/// id 不得含路径分隔符/穿越（daemon 侧守卫，与 CLI 一致）。
fn valid_id(id: &str) -> bool {
    !id.is_empty() && !id.contains('/') && !id.contains('\\') && !id.contains("..")
}

impl LeaseSource {
    pub fn new(dir: PathBuf) -> Self { LeaseSource { dir, previous_active: HashSet::new(), cutoff_excluded_active: false } }
    pub fn cutoff_excluded_active(&self) -> bool { self.cutoff_excluded_active }
    fn path(&self, id: &str) -> PathBuf { self.dir.join(format!("{id}.json")) }
}

impl EvidenceSource for LeaseSource {
    fn evaluate(&mut self, now: DateTime<Utc>) -> SourceReport {
        self.evaluate_with_cutoff(now, None)
    }
}

impl LeaseSource {
    pub fn evaluate_with_cutoff(&mut self, now: DateTime<Utc>, progress_since: Option<DateTime<Utc>>) -> SourceReport {
        let records = ember_proto::lease_io::read_all(&self.dir);
        let out = reconcile(&records, now);
        self.cutoff_excluded_active = false;
        // 先从 verdicts 构建报告（顺序硬保证），再应用文件动作。
        let active: Vec<_> = records.iter().zip(&out.verdicts)
            .filter(|(r, (_, verdict))| {
                if *verdict != LeaseVerdict::Working { return false; }
                let recent = progress_since.is_none_or(|since| r.updated_at >= since);
                self.cutoff_excluded_active |= !recent && self.previous_active.contains(&r.id);
                recent
            })
            .map(|(record, _)| record).collect();
        self.previous_active.clear();
        self.previous_active.extend(active.iter().map(|record| record.id.clone()));
        let working = !active.is_empty();
        // explicit_end 仅在「有 Released 且无 Expired 混入」时成立：
        // Expired 是沉默/崩溃（非显式结束），混入时必须走 grace（spec skip-grace「全部显式结束」）。
        let released = out.verdicts.iter().any(|(_, v)| *v == LeaseVerdict::Released);
        // A TTL-valid but quiet session still represents silence on closed battery.
        let explicit_end = released && out.verdicts.iter().all(|(_, v)| *v == LeaseVerdict::Released);
        let reasons: Vec<Reason> = active.iter()
            .map(|r| Reason { source: "lease".into(), tool: r.tool.clone(), task: r.task.clone(), detail: format!("lease {}", r.id) })
            .collect();
        let mut agents: Vec<(String, usize)> = vec![];
        for r in active {
            match agents.iter_mut().find(|(n, _)| *n == r.tool) {
                Some((_, c)) => *c += 1,
                None => agents.push((r.tool.clone(), 1)),
            }
        }
        // 并发安全：写回/删除前重读校验，避免吞掉并发 acquire 刚写的新 Active。
        for rec in &out.write_back {
            if !valid_id(&rec.id) { continue; }
            let p = self.path(&rec.id);
            if let Some(cur) = std::fs::read(&p).ok().and_then(|b| serde_json::from_slice::<LeaseRecord>(&b).ok()) {
                if cur.state == LeaseState::Active && cur.updated_at == rec.updated_at {
                    let _ = ember_proto::lease_io::write_atomic(&p, rec);
                }
            }
        }
        for id in &out.delete {
            if !valid_id(id) { continue; }
            let p = self.path(id);
            if let Some(cur) = std::fs::read(&p).ok().and_then(|b| serde_json::from_slice::<LeaseRecord>(&b).ok()) {
                let decided = out.verdicts.iter().find(|(i, _)| i == id).map(|(_, v)| *v);
                let still = match decided {
                    Some(LeaseVerdict::Released) => cur.state == LeaseState::Released,
                    Some(LeaseVerdict::Expired) => cur.state == LeaseState::Expired,
                    _ => false,
                };
                if still && cur.updated_at == records.iter().find(|r| &r.id == id).map(|r| r.updated_at).unwrap_or(cur.updated_at) {
                    let _ = ember_proto::lease_io::reap(&p);
                }
            }
        }
        SourceReport { source_id: "lease".into(), working, explicit_end, reasons, warnings: vec![], agents }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn rec(state: LeaseState, created: i64, updated: i64, ttl: u32, max: u32) -> LeaseRecord {
        LeaseRecord {
            id: "L".into(), tool: "qoder".into(), task: "t".into(),
            created_at: Utc.timestamp_opt(created, 0).unwrap(),
            updated_at: Utc.timestamp_opt(updated, 0).unwrap(),
            ttl_seconds: ttl, max_lifetime_seconds: max, state,
        }
    }
    fn now(ts: i64) -> DateTime<Utc> { Utc.timestamp_opt(ts, 0).unwrap() }

    #[test]
    fn active_fresh_is_working() {
        let out = reconcile(&[rec(LeaseState::Active, 1000, 1000, 300, 86400)], now(1100));
        assert_eq!(out.verdicts, vec![("L".into(), LeaseVerdict::Working)]);
        assert!(out.delete.is_empty());
    }
    #[test]
    fn active_ttl_expired_writes_back_not_delete_this_tick() {
        let out = reconcile(&[rec(LeaseState::Active, 1000, 1000, 300, 86400)], now(1400));
        assert_eq!(out.verdicts[0].1, LeaseVerdict::Expired);
        assert_eq!(out.write_back.len(), 1);
        assert_eq!(out.write_back[0].state, LeaseState::Expired);
        assert!(out.delete.is_empty(), "两阶段：本 tick 写回，下 tick 再删");
    }
    #[test]
    fn max_lifetime_ceiling_heartbeat_cannot_extend() {
        let out = reconcile(&[rec(LeaseState::Active, 1000, 90000, 300, 86400)], now(90100));
        assert_eq!(out.verdicts[0].1, LeaseVerdict::Expired);
    }
    #[test]
    fn released_verdict_then_delete_order() {
        let out = reconcile(&[rec(LeaseState::Released, 1000, 1000, 300, 86400)], now(1100));
        assert_eq!(out.verdicts, vec![("L".into(), LeaseVerdict::Released)]);
        assert_eq!(out.delete, vec!["L"]);
        assert!(out.write_back.is_empty());
    }
    #[test]
    fn expired_record_reaped() {
        let out = reconcile(&[rec(LeaseState::Expired, 1000, 1000, 300, 86400)], now(1100));
        assert_eq!(out.verdicts[0].1, LeaseVerdict::Expired);
        assert_eq!(out.delete, vec!["L"]);
    }
    #[test]
    fn quiet_long_lease_is_ignored_on_closed_battery_but_remains_renewable() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("L.json");
        let mut r = rec(LeaseState::Active, 1000, 1000, 3600, 86400);
        ember_proto::lease_io::write_atomic(&path, &r).unwrap();
        let mut source = LeaseSource::new(dir.clone());
        assert!(source.evaluate(now(1200)).working);
        assert!(!source.evaluate_with_cutoff(now(1400), Some(now(1100))).working);
        assert!(source.cutoff_excluded_active());
        assert!(!source.evaluate_with_cutoff(now(1400), Some(now(1100))).working);
        assert!(!source.cutoff_excluded_active(), "an already quiet lease cannot explain a later release");
        assert!(source.evaluate(now(1400)).working);
        assert!(!source.cutoff_excluded_active());
        r.updated_at = now(1390);
        ember_proto::lease_io::write_atomic(&path, &r).unwrap();
        assert!(source.evaluate_with_cutoff(now(1400), Some(now(1100))).working);
        assert!(!source.cutoff_excluded_active());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn lease_source_reports_released_before_reap() {
        let d = std::env::temp_dir().join(format!("ember-lease-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        let r = rec(LeaseState::Released, 1000, 1000, 300, 86400);
        ember_proto::lease_io::write_atomic(&d.join("L.json"), &r).unwrap();
        let mut src = LeaseSource::new(d.clone());
        let report = src.evaluate(now(1100));
        assert!(report.explicit_end, "Released verdict 必须在删文件前进入报告");
        assert!(!report.working);
        assert!(!d.join("L.json").exists(), "报告产出后文件已删");
        std::fs::remove_dir_all(&d).unwrap();
    }
    #[test]
    fn a_quiet_lease_still_gets_grace_when_another_lease_releases() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let a = rec(LeaseState::Active, 1000, 1000, 3600, 86400);
        let mut b = rec(LeaseState::Released, 1000, 1399, 3600, 86400);
        b.id = "B".into();
        for lease in [a, b] {
            ember_proto::lease_io::write_atomic(&dir.join(format!("{}.json", lease.id)), &lease).unwrap();
        }
        let r = LeaseSource::new(dir.clone()).evaluate_with_cutoff(now(1400), Some(now(1100)));
        assert!(!r.working && !r.explicit_end);
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn mixed_released_and_expired_not_explicit_end() {
        // Major3 修复回归锁：Released 混入 Expired（沉默）→ explicit_end=false，必须走 grace。
        let d = std::env::temp_dir().join(format!("ember-lease3-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        let mut r = rec(LeaseState::Released, 1000, 1000, 300, 86400); r.id = "R".into();
        let mut e = rec(LeaseState::Expired, 1000, 1000, 300, 86400); e.id = "E".into();
        ember_proto::lease_io::write_atomic(&d.join("R.json"), &r).unwrap();
        ember_proto::lease_io::write_atomic(&d.join("E.json"), &e).unwrap();
        let mut src = LeaseSource::new(d.clone());
        let report = src.evaluate(now(1100));
        assert!(!report.working);
        assert!(!report.explicit_end, "Expired 混入时不得声称显式结束");
        std::fs::remove_dir_all(&d).unwrap();
    }
    #[test]
    fn lease_source_working_and_startup_reap_expired() {
        let d = std::env::temp_dir().join(format!("ember-lease2-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        let mut a = rec(LeaseState::Active, 1000, 1000, 300, 86400);
        a.id = "A".into();
        let mut e = rec(LeaseState::Expired, 1000, 1000, 300, 86400);
        e.id = "E".into();
        ember_proto::lease_io::write_atomic(&d.join("A.json"), &a).unwrap();
        ember_proto::lease_io::write_atomic(&d.join("E.json"), &e).unwrap();
        let mut src = LeaseSource::new(d.clone());
        let report = src.evaluate(now(1100));
        assert!(report.working);
        assert!(!d.join("E.json").exists(), "启动 reconcile 清理残留 Expired");
        assert!(d.join("A.json").exists());
        std::fs::remove_dir_all(&d).unwrap();
    }
}
