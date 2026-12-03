//! Coordinates external login with work admitted through the app-server proxy.
//! An idle snapshot is a conservative check, not an upstream global activity lock.

use std::collections::{HashMap, HashSet, VecDeque};

use anyhow::{Result, bail};
use serde_json::{Value, json};
use tokio::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::Message;

const RETRY_DELAY: Duration = Duration::from_secs(5);
const MAX_HELD_MESSAGES: usize = 32;
const MAX_HELD_BYTES: usize = 8 * 1024 * 1024;
const MAX_LOADED_THREADS: usize = 1024;

#[cfg(test)]
mod tests;

#[derive(Default)]
struct Activity {
    turns: HashSet<String>,
    busy: bool,
}

struct PendingClientRequest {
    thread: Option<String>,
    revision: u64,
}

enum Query {
    List,
    Read(String),
}

struct Probe {
    started: Instant,
    revision: u64,
    request: Option<(String, Query)>,
    threads: VecDeque<String>,
    seen_threads: HashSet<String>,
    cursors: HashSet<String>,
    cursor: Option<String>,
    listed: bool,
    busy: bool,
}

pub(super) struct TurnGate {
    prefix: String,
    next_id: u64,
    initialized: bool,
    requests: HashMap<String, PendingClientRequest>,
    activity: HashMap<String, Activity>,
    // Needed only while replies can still arrive for completed turns.
    finished: HashSet<(String, String)>,
    revision: u64,
    probe: Option<Probe>,
    verified_idle: bool,
    login: Option<(String, Instant)>,
    retry_at: Instant,
    held: VecDeque<Message>,
    held_bytes: usize,
}

impl TurnGate {
    pub(super) fn new(prefix: String) -> Self {
        Self {
            prefix: format!("{prefix}/activity/"),
            next_id: 0,
            initialized: false,
            requests: HashMap::new(),
            activity: HashMap::new(),
            finished: HashSet::new(),
            revision: 0,
            probe: None,
            verified_idle: false,
            login: None,
            retry_at: Instant::now(),
            held: VecDeque::new(),
            held_bytes: 0,
        }
    }

    pub(super) fn reset_connection(&mut self) {
        // Never carry an old connection's apparent idle state into a new one.
        *self = Self::new(self.prefix.trim_end_matches("/activity/").to_string());
    }

    fn busy(&self) -> bool {
        !self.requests.is_empty()
            || self
                .activity
                .values()
                .any(|a| a.busy || !a.turns.is_empty())
    }

    pub(super) fn observe_client(&mut self, value: &Value) {
        if value.get("method").and_then(Value::as_str) == Some("initialized") {
            self.initialized = true;
        }
        if value.get("method").is_some()
            && let Some(id) = value.get("id")
        {
            self.requests.insert(
                id.to_string(),
                PendingClientRequest {
                    thread: value
                        .pointer("/params/threadId")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    revision: self.revision,
                },
            );
        }
    }

    pub(super) fn should_hold(&self, value: &Value) -> bool {
        self.holding()
            && value.get("id").is_some()
            && value
                .get("method")
                .and_then(Value::as_str)
                .is_some_and(|m| {
                    // Responses to server requests have no method and always flow.
                    // Cancellation must remain usable even during state discovery.
                    m != "turn/interrupt" && m != "initialize"
                })
    }

    fn holding(&self) -> bool {
        self.probe.is_some() || self.verified_idle || self.login.is_some()
    }

    pub(super) fn hold(&mut self, message: Message) -> bool {
        if self.held.len() >= MAX_HELD_MESSAGES
            || self.held_bytes.saturating_add(message.len()) > MAX_HELD_BYTES
        {
            return false;
        }
        self.held_bytes += message.len();
        self.held.push_back(message);
        true
    }

    pub(super) fn pop_released(&mut self) -> Option<Message> {
        if self.holding() {
            return None;
        }
        let message = self.held.pop_front()?;
        self.held_bytes -= message.len();
        Some(message)
    }

    pub(super) fn start_login(&mut self, id: String, now: Instant) {
        self.verified_idle = false;
        self.login = Some((id, now));
    }

    pub(super) fn ready(&self) -> bool {
        self.verified_idle && !self.busy()
    }

    pub(super) fn cancel_probe(&mut self) {
        self.probe = None;
        self.verified_idle = false;
    }

    fn defer_probe(&mut self, now: Instant) {
        self.cancel_probe();
        self.retry_at = now + RETRY_DELAY;
    }

    pub(super) fn tick(&mut self, now: Instant, timeout: Duration) -> Result<()> {
        if self
            .login
            .as_ref()
            .is_some_and(|(_, start)| now.duration_since(*start) >= timeout)
        {
            bail!(
                "Codex account login outcome is unknown after timeout; closing the proxy before admitting new work"
            );
        }
        if self
            .probe
            .as_ref()
            .is_some_and(|p| now.duration_since(p.started) >= timeout)
        {
            tracing::warn!("runtime account switch deferred: thread-state query timed out");
            self.defer_probe(now);
        }
        Ok(())
    }

    pub(super) fn next_query(&mut self, now: Instant) -> Option<Value> {
        if !self.initialized || self.login.is_some() || self.verified_idle {
            return None;
        }
        if self.probe.is_none() {
            if self.busy() || now < self.retry_at {
                return None;
            }
            self.probe = Some(Probe {
                started: now,
                revision: self.revision,
                request: None,
                threads: VecDeque::new(),
                seen_threads: HashSet::new(),
                cursors: HashSet::new(),
                cursor: None,
                listed: false,
                busy: false,
            });
        }
        let probe = self.probe.as_mut()?;
        if probe.request.is_some() {
            return None;
        }
        let (query, method, params) = if !probe.listed {
            (
                Query::List,
                "thread/loaded/list",
                json!({"cursor":probe.cursor,"limit":100}),
            )
        } else if let Some(thread) = probe.threads.pop_front() {
            let params = json!({"threadId":thread,"includeTurns":false});
            (Query::Read(thread), "thread/read", params)
        } else {
            let idle = !probe.busy && probe.revision == self.revision && !self.busy();
            self.defer_probe(now);
            self.verified_idle = idle;
            return None;
        };
        let id = format!("{}{}", self.prefix, self.next_id);
        self.next_id += 1;
        probe.request = Some((id.clone(), query));
        Some(json!({"id":id,"method":method,"params":params}))
    }

    /// Returns true only for our private metadata responses.
    pub(super) fn observe_server(&mut self, value: &Value, now: Instant) -> bool {
        if value.get("method").is_none()
            && let Some(id) = value.get("id")
        {
            if let Some(id) = id.as_str() {
                if id.starts_with(&self.prefix) {
                    self.probe_response(id, value, now);
                    return true;
                }
                if self
                    .login
                    .as_ref()
                    .is_some_and(|(login_id, _)| login_id == id)
                {
                    self.login = None;
                    self.retry_at = now;
                }
            }
            if let Some(request) = self.requests.remove(&id.to_string()) {
                let fresh = request.revision == self.revision;
                let thread = value
                    .pointer("/result/reviewThreadId")
                    .and_then(Value::as_str)
                    .or(request.thread.as_deref());
                if let Some(thread) = thread
                    && let Some(turn) = value.pointer("/result/turn")
                {
                    self.observe_snapshot_turn(thread, turn, fresh);
                }
                self.observe_result(value.get("result"), fresh);
                if self.requests.is_empty() {
                    self.finished.clear();
                }
            }
        }
        let Some(params) = value.get("params") else {
            return false;
        };
        let method = value
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(thread) = params.get("threadId").and_then(Value::as_str) else {
            if method == "thread/started" {
                self.observe_result(Some(params), true);
            }
            return false;
        };
        match method {
            "turn/started" | "turn/completed" => {
                if let Some(turn) = params.get("turn") {
                    self.observe_turn(thread, turn);
                }
            }
            "thread/status/changed" => {
                self.revision += 1;
                let status = params.pointer("/status/type").and_then(Value::as_str);
                if matches!(status, Some("notLoaded" | "idle")) {
                    // Global status still arrives when the TUI unsubscribes from
                    // turn events. A fresh probe follows before any login.
                    self.activity.remove(thread);
                } else {
                    self.activity.entry(thread.to_string()).or_default().busy = true;
                }
            }
            "thread/closed" => {
                self.revision += 1;
                self.activity.remove(thread);
            }
            _ => {}
        }
        false
    }

    fn observe_result(&mut self, result: Option<&Value>, fresh: bool) {
        let Some(result) = result else { return };
        // Do not import a response's potentially stale thread.status over a more
        // recent lifecycle notification. The final probe reads all loaded state.
        if let Some(thread) = result.get("thread")
            && let Some(id) = thread.get("id").and_then(Value::as_str)
            && let Some(turns) = thread.get("turns").and_then(Value::as_array)
        {
            for turn in turns {
                self.observe_snapshot_turn(id, turn, fresh);
            }
        }
    }

    fn observe_snapshot_turn(&mut self, thread: &str, turn: &Value, fresh: bool) {
        // A start/resume reply can contain an old inProgress snapshot after a
        // global idle/closed event, even without a subscribed turn/completed.
        // Do not resurrect it. A fresh metadata probe still checks all loaded
        // threads before login, including work omitted from a stale snapshot.
        if fresh || turn.get("status").and_then(Value::as_str) != Some("inProgress") {
            self.observe_turn(thread, turn);
        }
    }

    fn observe_turn(&mut self, thread: &str, turn: &Value) {
        let Some(id) = turn.get("id").and_then(Value::as_str) else {
            return;
        };
        self.revision += 1;
        let key = (thread.to_string(), id.to_string());
        let activity = self.activity.entry(thread.to_string()).or_default();
        match turn.get("status").and_then(Value::as_str) {
            Some("inProgress") if !self.finished.contains(&key) => {
                activity.turns.insert(id.to_string());
            }
            Some("completed" | "failed" | "interrupted") => {
                activity.turns.remove(id);
                if !self.requests.is_empty() {
                    self.finished.insert(key);
                }
            }
            _ => {}
        }
        if !activity.busy && activity.turns.is_empty() {
            self.activity.remove(thread);
        }
    }

    fn probe_response(&mut self, id: &str, value: &Value, now: Instant) {
        let Some(probe) = self.probe.as_mut() else {
            return;
        };
        if !probe
            .request
            .as_ref()
            .is_some_and(|(expected, _)| expected == id)
        {
            return;
        }
        let (_, query) = probe.request.take().expect("matched query");
        let valid = value.get("result").is_some_and(|result| match query {
            Query::List => {
                let Some(data) = result.get("data").and_then(Value::as_array) else {
                    return false;
                };
                for thread in data {
                    let Some(thread) = thread.as_str() else {
                        return false;
                    };
                    if probe.seen_threads.insert(thread.to_string()) {
                        probe.threads.push_back(thread.to_string());
                    }
                }
                if probe.seen_threads.len() > MAX_LOADED_THREADS {
                    return false;
                }
                match result.get("nextCursor") {
                    None | Some(Value::Null) => probe.listed = true,
                    Some(Value::String(cursor))
                        if !cursor.is_empty() && probe.cursors.insert(cursor.clone()) =>
                    {
                        probe.cursor = Some(cursor.clone());
                    }
                    _ => return false,
                }
                true
            }
            Query::Read(thread) => {
                if result.pointer("/thread/id").and_then(Value::as_str) != Some(&thread) {
                    return false;
                }
                match result
                    .pointer("/thread/status/type")
                    .and_then(Value::as_str)
                {
                    Some("idle" | "notLoaded") => true,
                    Some("active" | "systemError") => {
                        probe.busy = true;
                        true
                    }
                    _ => false,
                }
            }
        });
        if !valid {
            tracing::warn!(
                "runtime account switch deferred: thread state is unavailable or unsupported"
            );
            self.defer_probe(now);
        }
    }
}
