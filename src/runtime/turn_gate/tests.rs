use super::*;

fn gate() -> TurnGate {
    let mut gate = TurnGate::new("test".into());
    gate.observe_client(&json!({"method":"initialized"}));
    gate
}

fn event(gate: &mut TurnGate, thread: &str, turn: &str, status: &str) {
    gate.observe_server(
        &json!({"method":if status == "inProgress" { "turn/started" } else { "turn/completed" },
        "params":{"threadId":thread,"turn":{"id":turn,"status":status}}}),
        Instant::now(),
    );
}

fn status(gate: &mut TurnGate, thread: &str, state: &str) {
    gate.observe_server(
        &json!({"method":"thread/status/changed","params":{
        "threadId":thread,"status":{"type":state,"activeFlags":["waitingOnApproval"]}}}),
        Instant::now(),
    );
}

fn reply(gate: &mut TurnGate, query: Value, result: Value) {
    assert!(gate.observe_server(&json!({"id":query["id"],"result":result}), Instant::now()));
}

fn verify_empty(gate: &mut TurnGate, now: Instant) {
    let query = gate.next_query(now).expect("idle discovery");
    assert_eq!(query["method"], "thread/loaded/list");
    reply(gate, query, json!({"data":[],"nextCursor":null}));
    assert!(gate.next_query(now).is_none());
    assert!(gate.ready());
}

#[test]
fn every_terminal_status_releases_only_after_fresh_discovery() {
    for terminal in ["completed", "failed", "interrupted"] {
        let mut gate = gate();
        event(&mut gate, "root", "turn", "inProgress");
        assert!(gate.next_query(Instant::now()).is_none());
        event(&mut gate, "root", "turn", terminal);
        assert!(!gate.ready());
        verify_empty(&mut gate, Instant::now());
    }
}

#[test]
fn other_threads_and_approval_waits_still_block_switching() {
    let mut gate = gate();
    event(&mut gate, "root", "one", "inProgress");
    status(&mut gate, "child", "active");
    event(&mut gate, "root", "one", "completed");
    assert!(gate.next_query(Instant::now()).is_none());
    status(&mut gate, "child", "idle");
    verify_empty(&mut gate, Instant::now());
}

#[test]
fn submitted_start_and_early_reply_reserve_activity() {
    let mut gate = gate();
    gate.observe_client(&json!({"id":1,"method":"turn/start","params":{"threadId":"root"}}));
    assert!(gate.next_query(Instant::now()).is_none());
    gate.observe_server(
        &json!({"id":1,"result":{"turn":{"id":"turn","status":"inProgress"}}}),
        Instant::now(),
    );
    assert!(gate.next_query(Instant::now()).is_none());
    event(&mut gate, "root", "turn", "completed");
    verify_empty(&mut gate, Instant::now());
}

#[test]
fn rejected_start_releases_reservation() {
    let mut gate = gate();
    gate.observe_client(&json!({"id":"one","method":"turn/start","params":{"threadId":"root"}}));
    gate.observe_server(
        &json!({"id":"one","error":{"code":-1,"message":"rejected"}}),
        Instant::now(),
    );
    verify_empty(&mut gate, Instant::now());
}

#[test]
fn late_start_reply_does_not_resurrect_completed_turn() {
    let mut gate = gate();
    gate.observe_client(&json!({"id":1,"method":"turn/start","params":{"threadId":"root"}}));
    event(&mut gate, "root", "turn", "inProgress");
    event(&mut gate, "root", "turn", "completed");
    gate.observe_server(
        &json!({"id":1,"result":{"turn":{"id":"turn","status":"inProgress"}}}),
        Instant::now(),
    );
    verify_empty(&mut gate, Instant::now());
}

#[test]
fn global_idle_releases_unsubscribed_turn_events() {
    let mut gate = gate();
    event(&mut gate, "other", "turn", "inProgress");
    status(&mut gate, "other", "idle");
    verify_empty(&mut gate, Instant::now());
}

#[test]
fn late_start_reply_cannot_resurrect_globally_settled_thread() {
    for state in ["idle", "notLoaded", "closed"] {
        let mut gate = gate();
        gate.observe_client(&json!({"id":1,"method":"turn/start","params":{"threadId":"root"}}));
        status(&mut gate, "root", "active");
        // Turn events may be absent after unsubscribe; global state still flows.
        if state == "closed" {
            gate.observe_server(
                &json!({"method":"thread/closed","params":{"threadId":"root"}}),
                Instant::now(),
            );
        } else {
            status(&mut gate, "root", state);
        }
        gate.observe_server(
            &json!({"id":1,"result":{"turn":{"id":"turn","status":"inProgress"}}}),
            Instant::now(),
        );
        verify_empty(&mut gate, Instant::now());
    }
}

#[test]
fn late_resume_snapshot_cannot_resurrect_globally_idle_thread() {
    let mut gate = gate();
    gate.observe_client(&json!({"id":1,"method":"thread/resume","params":{"threadId":"root"}}));
    status(&mut gate, "root", "active");
    status(&mut gate, "root", "idle");
    gate.observe_server(
        &json!({"id":1,"result":{"thread":{"id":"root","turns":[{
            "id":"turn","status":"inProgress"
        }]}}}),
        Instant::now(),
    );
    verify_empty(&mut gate, Instant::now());
}

#[test]
fn skipped_start_snapshot_still_requires_live_idle_verification() {
    let mut gate = gate();
    gate.observe_client(&json!({"id":1,"method":"turn/start","params":{"threadId":"root"}}));
    status(&mut gate, "unrelated", "idle");
    gate.observe_server(
        &json!({"id":1,"result":{"turn":{"id":"turn","status":"inProgress"}}}),
        Instant::now(),
    );
    let now = Instant::now();
    let query = gate.next_query(now).unwrap();
    reply(&mut gate, query, json!({"data":["root"]}));
    let query = gate.next_query(now).unwrap();
    reply(
        &mut gate,
        query,
        json!({"thread":{"id":"root","status":{"type":"active"}}}),
    );
    assert!(gate.next_query(now).is_none());
    assert!(!gate.ready());
    assert!(!gate.holding());
}

#[test]
fn discovery_checks_hidden_threads_and_all_pages() {
    let mut gate = gate();
    let now = Instant::now();
    let query = gate.next_query(now).unwrap();
    reply(
        &mut gate,
        query,
        json!({"data":["root"],"nextCursor":"page2"}),
    );
    let query = gate.next_query(now).unwrap();
    assert_eq!(query["params"]["cursor"], "page2");
    reply(
        &mut gate,
        query,
        json!({"data":["child"],"nextCursor":null}),
    );
    for (thread, state) in [("root", "idle"), ("child", "active")] {
        let query = gate.next_query(now).unwrap();
        assert_eq!(query["params"]["threadId"], thread);
        assert_eq!(query["params"]["includeTurns"], false);
        reply(
            &mut gate,
            query,
            json!({"thread":{"id":thread,"status":{"type":state}}}),
        );
    }
    assert!(gate.next_query(now).is_none());
    assert!(!gate.ready());
    assert!(!gate.holding());
    assert!(gate.next_query(now).is_none());
    verify_empty(&mut gate, now + RETRY_DELAY);
}

#[test]
fn stale_idle_probe_cannot_overwrite_new_activity() {
    let mut gate = gate();
    let now = Instant::now();
    let query = gate.next_query(now).unwrap();
    event(&mut gate, "child", "turn", "inProgress");
    reply(&mut gate, query, json!({"data":[]}));
    assert!(gate.next_query(now).is_none());
    assert!(!gate.ready());
    assert!(!gate.holding());
}

#[test]
fn failed_or_malformed_discovery_never_means_idle() {
    for result in [
        json!(null),
        json!({}),
        json!({"data":[42]}),
        json!({"data":[],"nextCursor":42}),
    ] {
        let mut gate = gate();
        let now = Instant::now();
        let query = gate.next_query(now).unwrap();
        reply(&mut gate, query, result);
        assert!(!gate.holding());
        assert!(!gate.ready());
        assert!(gate.next_query(now).is_none());
    }
    let mut gate = gate();
    let query = gate.next_query(Instant::now()).unwrap();
    gate.observe_server(
        &json!({"id":query["id"],"error":{"message":"Method not found"}}),
        Instant::now(),
    );
    assert!(!gate.ready());
    assert!(!gate.holding());
}

#[test]
fn unknown_thread_status_and_pagination_loops_are_rejected() {
    let mut gate = gate();
    let now = Instant::now();
    let query = gate.next_query(now).unwrap();
    reply(&mut gate, query, json!({"data":[],"nextCursor":"repeat"}));
    let query = gate.next_query(now).unwrap();
    reply(&mut gate, query, json!({"data":[],"nextCursor":"repeat"}));
    assert!(!gate.holding());
    let retry = gate.retry_at;
    let query = gate.next_query(retry).unwrap();
    reply(&mut gate, query, json!({"data":["root"]}));
    let query = gate.next_query(retry).unwrap();
    reply(
        &mut gate,
        query,
        json!({"thread":{"id":"root","status":{"type":"unknown"}}}),
    );
    assert!(!gate.ready());
    assert!(!gate.holding());
}

#[test]
fn login_barrier_holds_starts_but_not_approvals_or_cancellation() {
    let mut gate = gate();
    let now = Instant::now();
    verify_empty(&mut gate, now);
    gate.start_login("login".into(), now);
    let start = json!({"id":1,"method":"turn/start"});
    assert!(gate.should_hold(&start));
    assert!(!gate.should_hold(&json!({"id":"approval","result":{"decision":"accept"}})));
    assert!(!gate.should_hold(&json!({"id":2,"method":"turn/interrupt"})));
    let message = Message::Text(start.to_string().into());
    assert!(gate.hold(message.clone()));
    assert!(gate.pop_released().is_none());
    gate.observe_server(&json!({"id":"login","error":{"code":-1}}), now);
    assert_eq!(gate.pop_released(), Some(message));
}

#[test]
fn held_messages_are_bounded_and_released_in_order() {
    let mut gate = gate();
    verify_empty(&mut gate, Instant::now());
    for id in 0..MAX_HELD_MESSAGES {
        assert!(gate.hold(Message::Text(id.to_string().into())));
    }
    assert!(!gate.hold(Message::Text("overflow".into())));
    gate.cancel_probe();
    for id in 0..MAX_HELD_MESSAGES {
        assert_eq!(
            gate.pop_released(),
            Some(Message::Text(id.to_string().into()))
        );
    }
    assert_eq!(gate.held_bytes, 0);
    assert!(!gate.hold(Message::Text("x".repeat(MAX_HELD_BYTES + 1).into())));
}

#[test]
fn probe_timeout_releases_work_but_login_timeout_is_ambiguous() {
    let mut gate = gate();
    let now = Instant::now();
    let timeout = Duration::from_secs(20);
    gate.next_query(now).unwrap();
    gate.tick(now + timeout, timeout).unwrap();
    assert!(!gate.holding());
    assert!(!gate.ready());
    gate.start_login("login".into(), now);
    assert!(gate.tick(now + timeout, timeout).is_err());
    assert!(gate.holding());
}

#[test]
fn reconnect_requires_initialization_and_fresh_discovery() {
    let mut gate = gate();
    verify_empty(&mut gate, Instant::now());
    gate.reset_connection();
    assert!(!gate.ready());
    assert!(gate.next_query(Instant::now()).is_none());
    gate.observe_client(&json!({"method":"initialized"}));
    verify_empty(&mut gate, Instant::now());
}
