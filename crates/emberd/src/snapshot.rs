//! 边沿触发快照：内容（除 tick_at）变化才写，空闲零写入（R4）。
use ember_proto::StateSnapshot;
use std::path::Path;

pub fn write_if_changed(path: &Path, snap: &StateSnapshot, last: &mut String) -> std::io::Result<bool> {
    let mut probe = snap.clone();
    probe.tick_at = chrono::DateTime::<chrono::Utc>::from(std::time::UNIX_EPOCH); // 归一化，排除 tick_at
    let json = serde_json::to_string(&probe).map_err(std::io::Error::other)?;
    if &json == last {
        return Ok(false);
    }
    let full = serde_json::to_string(snap).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, full)?;
    std::fs::rename(&tmp, path)?;
    *last = json;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ember_proto::*;
    use chrono::TimeZone;

    fn snap(status: Status) -> StateSnapshot {
        StateSnapshot {
            tick_at: chrono::Utc.timestamp_opt(1000, 0).unwrap(),
            daemon_version: "1".into(), daemon_build: Some(BACKEND_BUILD),
            idle_protected: Some(false), blocked_reason: None, manual_until: None, battery_threshold: Some(20),
            status, hold: matches!(status, Status::Holding | Status::Grace),
            reasons: vec![], agents: vec![], manual: ManualMode::Auto,
            battery: BatteryStatus { percent: Some(80), charging: Some(true), discharging: Some(false), present: Some(true), stale: false, veto: false },
            grace_until: None, desired_disablesleep: false,
            helper: HelperStatus::default(),
            warnings: vec![],
        }
    }
    #[test]
    fn legacy_snapshot_decodes_with_unknown_builds() {
        let mut old = serde_json::to_value(snap(Status::Idle)).unwrap();
        old.as_object_mut().unwrap().remove("daemon_build");
        old["helper"].as_object_mut().unwrap().remove("build");
        old["battery"].as_object_mut().unwrap().remove("discharging");
        let decoded: StateSnapshot = serde_json::from_value(old).unwrap();
        assert_eq!(decoded.daemon_build, None);
        assert_eq!(decoded.helper.build, None);
        assert_eq!(decoded.battery.discharging, None);
    }
    #[test]
    fn unchanged_content_no_write_even_if_tick_differs() {
        let d = std::env::temp_dir().join(format!("ember-snap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("state.json");
        let mut last = String::new();
        let mut s = snap(Status::Idle);
        assert!(write_if_changed(&p, &s, &mut last).unwrap()); // 首次写
        s.tick_at = chrono::Utc.timestamp_opt(2000, 0).unwrap(); // 仅 tick 变
        assert!(!write_if_changed(&p, &s, &mut last).unwrap(), "tick_at 变化不应触发写");
        s.status = Status::Holding; // 内容变
        assert!(write_if_changed(&p, &s, &mut last).unwrap());
        std::fs::remove_dir_all(&d).unwrap();
    }
}
