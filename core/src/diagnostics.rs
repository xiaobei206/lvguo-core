use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_EVENTS: usize = 20_000;
const CATEGORIES: &[(&str, &str)] = &[
    ("system", "运行环境"), ("lifecycle", "播放链路"), ("request", "请求与响应"),
    ("identity", "设备与身份配置"), ("model", "播放模型解析"),
    ("protected_media", "受保护媒体元数据"), ("cenc", "MP4/CENC 索引"),
    ("media_proxy", "本地媒体代理"), ("player", "播放器与首帧"),
    ("cache", "缓存与预热"), ("error", "异常与回退"),
];

struct State {
    enabled: bool,
    session_id: String,
    categories: BTreeMap<String, bool>,
    next_seq: u64,
    events: VecDeque<Value>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            enabled: true,
            session_id: String::new(),
            categories: CATEGORIES.iter().map(|(k, _)| ((*k).to_string(), true)).collect(),
            next_seq: 1,
            events: VecDeque::with_capacity(MAX_EVENTS),
        }
    }
}
static STATE: OnceLock<Mutex<State>> = OnceLock::new();
fn state() -> &'static Mutex<State> { STATE.get_or_init(|| Mutex::new(State::default())) }
fn now_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis()
}
pub fn fingerprint_bytes(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}
pub fn fingerprint_text(value: &str) -> String { fingerprint_bytes(value.as_bytes()) }

pub fn record(category: &str, stage: &str, level: &str, message: &str, details: Value) -> u64 {
    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    if !guard.enabled || !guard.categories.get(category).copied().unwrap_or(true) { return 0; }
    let seq = guard.next_seq;
    guard.next_seq = guard.next_seq.saturating_add(1);
    let event = json!({
        "seq": seq, "timestampMs": now_ms(), "sessionId": guard.session_id,
        "category": category, "level": level, "stage": stage, "message": message, "details": details
    });
    if guard.events.len() >= MAX_EVENTS { guard.events.pop_front(); }
    guard.events.push_back(event);
    seq
}
fn categories_json(s: &State) -> Value {
    let mut items = serde_json::Map::new();
    for (key, label) in CATEGORIES {
        items.insert((*key).to_string(), json!({
            "label": label, "enabled": s.categories.get(*key).copied().unwrap_or(true)
        }));
    }
    Value::Object(items)
}
fn snapshot(params: &Value) -> Value {
    let guard = state().lock().unwrap_or_else(|e| e.into_inner());
    let after = params.get("after").and_then(Value::as_u64).unwrap_or(0);
    let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(2000).clamp(1, MAX_EVENTS as u64) as usize;
    let category = params.get("category").and_then(Value::as_str).unwrap_or("");
    let mut rows: Vec<Value> = guard.events.iter()
        .filter(|e| e["seq"].as_u64().unwrap_or(0) > after)
        .filter(|e| category.is_empty() || e["category"].as_str() == Some(category))
        .cloned().collect();
    if after == 0 && rows.len() > limit { rows = rows.split_off(rows.len() - limit); }
    else if rows.len() > limit { rows.truncate(limit); }
    let latest_seq = guard.events.back().and_then(|e| e["seq"].as_u64()).unwrap_or(0);
    let oldest_seq = guard.events.front().and_then(|e| e["seq"].as_u64()).unwrap_or(0);
    json!({
        "enabled": guard.enabled, "sessionId": guard.session_id, "categories": categories_json(&guard),
        "count": guard.events.len(), "oldestSeq": oldest_seq, "latestSeq": latest_seq, "events": rows
    })
}
fn configure(params: &Value) -> Value {
    let enabled = params.get("enabled").and_then(Value::as_bool);
    let session_id = params.get("sessionId").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let updates = params.get("categories").and_then(Value::as_object).cloned().unwrap_or_default();
    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(value) = enabled { guard.enabled = value; }
    if !session_id.is_empty() { guard.session_id = session_id; }
    for (key, value) in updates {
        if CATEGORIES.iter().any(|(known, _)| *known == key) {
            if let Some(flag) = value.as_bool() { guard.categories.insert(key, flag); }
        }
    }
    json!({
        "enabled": guard.enabled, "sessionId": guard.session_id, "categories": categories_json(&guard), "count": guard.events.len(),
        "latestSeq": guard.events.back().and_then(|e| e["seq"].as_u64()).unwrap_or(0)
    })
}
fn clear() -> Value {
    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    guard.events.clear();
    json!({ "ok": true, "count": 0, "latestSeq": guard.next_seq.saturating_sub(1) })
}
pub fn dispatch(action: &str, params: &Value) -> Option<Result<Value, String>> {
    let result = match action {
        "diagnostics.snapshot" => snapshot(params),
        "diagnostics.summary" => {
            let p = json!({ "after": u64::MAX, "limit": 1 });
            snapshot(&p)
        }
        "diagnostics.configure" => configure(params),
        "diagnostics.clear" => clear(),
        "diagnostics.push" => {
            let category = params.get("category").and_then(Value::as_str).unwrap_or("system");
            let stage = params.get("stage").and_then(Value::as_str).unwrap_or("client.event");
            let level = params.get("level").and_then(Value::as_str).unwrap_or("info");
            let message = params.get("message").and_then(Value::as_str).unwrap_or("");
            let details = params.get("details").cloned().unwrap_or_else(|| json!({}));
            let seq = record(category, stage, level, message, details);
            json!({ "ok": true, "seq": seq })
        }
        _ => return None,
    };
    Some(Ok(result))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn categories_are_known_and_fingerprints_are_stable() {
        assert!(CATEGORIES.iter().any(|(key, _)| *key == "protected_media"));
        assert_eq!(fingerprint_text("abc"), fingerprint_text("abc"));
        assert_ne!(fingerprint_text("abc"), fingerprint_text("abd"));
    }
}