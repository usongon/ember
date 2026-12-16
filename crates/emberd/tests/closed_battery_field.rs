use chrono::{Duration as WallTime, Utc};
use ember_proto::{BatteryStatus, ManualMode, Status};
use emberd::config::FileRule;
use emberd::engine::{Inputs, Memory, Params, evaluate};
use emberd::evidence::file::FileSource;
use emberd::hooks::HookState;
use std::fs;
use std::time::{Duration, Instant};

#[test]
fn periodic_task_output_keeps_lid_protection_until_the_task_stalls() {
    let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let brain = root.join(".gemini/antigravity-cli/brain");
    let session = brain.join("chat/.system_generated");
    fs::create_dir_all(session.join("logs")).unwrap();
    fs::create_dir(session.join("tasks")).unwrap();
    let primary = session.join("logs/transcript.jsonl");
    let output = session.join("tasks/task-1461.log");
    let start = Utc::now() - WallTime::hours(1);
    fs::write(&primary, concat!(
        r#"{"type":"GENERIC","source":"MODEL","status":"RUNNING","content":"Tool is running as a background task with task id: chat/task-1461"}"#,
        "\n",
        r#"{"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE"}"#,
        "\n",
    )).unwrap();
    fs::File::open(primary)
        .unwrap()
        .set_modified(start.into())
        .unwrap();
    let hook = HookState {
        codex_boundary_at: None, guard_only: false,
        qoder_turn_stop: false,
        qoder_hard_stop_at: None,
        qoder_failure_at: None,
        tool: "antigravity".into(),
        session_id: "chat".into(),
        turn_id: None,
        active: true,
        observed_at: start,
    };
    let mut files = FileSource::new(vec![FileRule {
        glob: brain
            .join("*/.system_generated/logs/transcript.jsonl")
            .display()
            .to_string(),
        freshness_window_secs: 180,
    }]);
    let params = Params {
        grace: Duration::from_secs(180),
        battery_threshold: 20,
        battery_hysteresis: 5,
        keep_awake_on_battery: true,
        keep_awake_with_lid_closed: true,
        config_usable: true,
    };
    let battery = BatteryStatus {
        present: Some(true),
        charging: Some(false),
        discharging: Some(true),
        percent: Some(91),
        stale: false,
        veto: false,
    };
    let monotonic_start = Instant::now();
    let mut memory = Memory::default();
    let mut tick = |elapsed: u32| {
        let now = start + WallTime::seconds(elapsed.into());
        let evidence = files.evaluate_with_cutoff(
            now,
            std::slice::from_ref(&hook),
            Some(now - WallTime::minutes(5)),
        );
        let input = Inputs {
            evidence: vec![evidence],
            manual: ManualMode::Auto,
            battery,
            lid_closed: Some(true),
            hot: false,
        };
        evaluate(
            &input,
            &mut memory,
            monotonic_start + Duration::from_secs(elapsed.into()),
            &params,
        )
    };
    for seconds in (0..=420u32).step_by(21) {
        fs::write(&output, format!("RUNNING {seconds}s\n")).unwrap();
        fs::File::open(&output)
            .unwrap()
            .set_modified((start + WallTime::seconds(seconds.into())).into())
            .unwrap();
        assert!(
            tick(seconds).desired_disablesleep,
            "lost protection after {seconds} seconds"
        );
    }
    assert_eq!(tick(721).status, Status::Grace);
    assert!(tick(780).desired_disablesleep);
    assert!(!tick(781).desired_disablesleep);
    fs::remove_dir_all(root).unwrap();
}
