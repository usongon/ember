use super::*;

#[test]
fn unattributed_failure_requires_new_parent_assistant_work() {
    let f = Fixture::new();
    let failure = f.stopped_at();
    let event: HookState = serde_json::from_value(json!({"tool":"qoder","session_id":SESSION,
        "observed_at":failure,"active":false,"qoder_failure_at":failure}))
    .unwrap();
    let rows = f.launched(&[AGENT]);
    let mut ongoing = rows[..rows.len() - 1].to_vec();
    write_rows(&f.parent(), &ongoing, f.now);
    let mut source = f.source();
    assert!(source.evaluate_with_events(f.now, &[]).working);
    write_rows(&f.child(AGENT), &f.working_child(), f.now);
    let work = json!({"type":"assistant","sessionId":SESSION,"timestamp":failure+Duration::seconds(1),
        "message":{"content":[{"type":"tool_use","id":"next","name":"Bash"}],"stop_reason":"tool_use"}});
    let late_result = json!({"type":"user","sessionId":SESSION,"timestamp":f.now,
        "message":{"content":[{"type":"tool_result","tool_use_id":"old"}]}});
    let mut synthetic = work.clone();
    synthetic["isApiErrorMessage"] = true.into();
    let mut model_error = work.clone();
    model_error["message"]["model"] = "<synthetic>".into();
    ongoing.extend([late_result, synthetic, model_error]);
    write_rows(&f.parent(), &ongoing, f.now);
    let quiet = source.evaluate_with_events(f.now, std::slice::from_ref(&event));
    assert!(!quiet.working && quiet.explicit_end);

    ongoing.push(work);
    write_rows(&f.parent(), &ongoing, f.now);
    assert!(
        source
            .evaluate_with_events(f.now, std::slice::from_ref(&event))
            .working,
        "real progress in the parent after the failure"
    );
    // The root log ages out; the surviving sibling still has fresh progress.
    write_rows(&f.parent(), &ongoing, failure);
    let mut restarted = f.source();
    assert_eq!(
        restarted
            .evaluate_with_events(f.now, std::slice::from_ref(&event))
            .agents,
        [("Qoder".to_owned(), 1)]
    );
    let hard = serde_json::from_value(json!({"tool":"qoder","session_id":SESSION,"observed_at":failure,
        "qoder_hard_stop_at":failure-Duration::seconds(1),"qoder_failure_at":failure,"active":false})).unwrap();
    assert!(
        !f.source().evaluate_with_events(f.now, &[hard]).working,
        "a later recoverable failure cannot erase a real interrupt or SessionEnd"
    );
}

#[test]
fn failed_child_error_rows_cannot_supply_new_work() {
    let f = Fixture::new();
    write_rows(&f.parent(), &f.launched(&[AGENT]), f.stopped_at());
    let mut rows = f.working_child();
    for row in &mut rows {
        row["timestamp"] = json!(f.stopped_at());
    }
    let failure = f.now - Duration::seconds(2);
    rows.push(json!({"type":"assistant","isSidechain":true,"sessionId":SESSION,"isApiErrorMessage":true,
        "timestamp":failure,"message":{"model":"<synthetic>","content":[{"type":"text","text":"504"}],"stop_reason":null}}));
    let mut delayed_call = f.working_child()[1].clone();
    delayed_call["timestamp"] = json!(failure - Duration::seconds(1));
    rows.push(delayed_call);
    rows.push(
        json!({"type":"user","isSidechain":true,"sessionId":SESSION,"timestamp":f.now,
        "message":{"content":[{"type":"tool_result","tool_use_id":"old"}]}}),
    );
    write_rows(&f.child(AGENT), &rows, f.now);
    assert!(
        !f.source()
            .evaluate_with_cutoff(f.now, &[f.stop()], Some(f.now - Duration::seconds(30)))
            .working
    );
    rows.push(f.working_child()[1].clone());
    write_rows(&f.child(AGENT), &rows, f.now);
    assert!(
        f.source()
            .evaluate_with_cutoff(f.now, &[f.stop()], Some(f.now - Duration::seconds(30)))
            .working,
        "a real assistant retry can resume a child whose failure was never finalized by its owner"
    );
}

#[test]
fn sibling_failure_receipt_and_new_sibling_work_restore_only_that_worker() {
    let f = Fixture::new();
    let sibling = "a2222222222222222";
    let failure = f.stopped_at();
    let event: HookState = serde_json::from_value(json!({"tool":"qoder","session_id":SESSION,
        "observed_at":failure,"active":false,"qoder_failure_at":failure}))
    .unwrap();
    let mut root = f.launched(&[AGENT, sibling]);
    root.pop();
    let mut healthy = f.working_child();
    healthy[1]["timestamp"] = json!(failure - Duration::seconds(1));
    write_rows(&f.child(sibling), &healthy, f.now);
    let mut notification = json!({"type":"attachment","sessionId":SESSION,"timestamp":failure+Duration::seconds(3),
       "attachment":{"type":"queued_command","commandMode":"task-notification",
         "prompt":format!("<task-notification><agent-id>{AGENT}</agent-id><status>failed</status><summary>Failed</summary>")}});
    root.push(notification.clone());
    write_rows(&f.parent(), &root, failure);
    assert!(
        !f.source()
            .evaluate_with_events(f.now, std::slice::from_ref(&event))
            .working,
        "a late tool result alone is not proof that the surviving sibling continued"
    );
    healthy[1]["timestamp"] = json!(f.now);
    write_rows(&f.child(sibling), &healthy, f.now);
    assert!(
        f.source()
            .evaluate_with_events(f.now, std::slice::from_ref(&event))
            .working,
        "the known failed child and later sibling assistant call identify surviving work"
    );
    notification["attachment"]["prompt"] = json!(
        "<task-notification><agent-id>unknown</agent-id><status>failed</status></task-notification>"
    );
    root.pop();
    root.push(notification);
    write_rows(&f.parent(), &root, failure);
    assert!(
        !f.source().evaluate_with_events(f.now, &[event]).working,
        "unknown or quoted failures cannot grant a sibling ownership"
    );
}

#[test]
fn proven_parent_recovery_survives_a_later_real_turn_and_restart() {
    let f = Fixture::new();
    let failure = f.stopped_at();
    let event: HookState = serde_json::from_value(json!({"tool":"qoder","session_id":SESSION,
        "observed_at":f.now-Duration::seconds(5),"active":false,"qoder_turn_stop":true,
        "qoder_failure_at":failure}))
    .unwrap();
    let mut root = f.launched(&[AGENT]);
    root.pop();
    let work = json!({"type":"assistant","sessionId":SESSION,"timestamp":failure+Duration::seconds(2),
         "message":{"content":[{"type":"tool_use","id":"after_error","name":"Bash"}],"stop_reason":"tool_use"}});
    root.extend([
        work,
        json!({"type":"user","sessionId":SESSION,"timestamp":failure+Duration::seconds(12),
        "message":{"role":"user","content":"ask another question"}}),
        json!({"type":"assistant","sessionId":SESSION,
        "timestamp":failure+Duration::seconds(15),"message":{"stop_reason":"end_turn"}}),
    ]);
    write_rows(&f.parent(), &root, failure);
    write_rows(&f.child(AGENT), &f.working_child(), f.now);
    assert!(
        f.source().evaluate_with_events(f.now, &[event]).working,
        "another prompt cannot retroactively turn the recovered API failure into an old session termination"
    );
}
