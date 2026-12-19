//! Skydive `computer.commands` streaming protocol accumulator & NTP result builder.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

pub const NTP_UNIX_OFFSET_MS: i64 = 2_208_988_800_000;

pub fn now_ntp_ms() -> i64 {
    let unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    unix_ms + NTP_UNIX_OFFSET_MS
}

#[derive(Clone, Debug)]
pub struct ReadyCommand {
    pub batch_seq: i64,
    pub command_id: String,
    pub command: Value,
}

#[derive(Debug)]
pub struct ExecOutcome {
    pub status: &'static str, // "succeeded" | "failed" | "skipped" | "interrupted"
    pub summary: String,
    pub finish: bool,
    pub ui_note: Option<String>,
}

/// Reassembles streamed `computer.commands` updates (`begin` -> `delta` -> `ready` | `cancelled`).
#[derive(Default)]
pub struct CommandAccumulator {
    drafts: HashMap<String, Value>,
}

impl CommandAccumulator {
    pub fn ingest(&mut self, msg: &Value) -> Vec<ReadyCommand> {
        let batch_seq = msg.get("batch_seq").and_then(|v| v.as_i64()).unwrap_or(0);
        let mut out = Vec::new();
        let Some(updates) = msg.get("updates").and_then(|u| u.as_array()) else {
            return out;
        };
        for u in updates {
            let op = u.get("op").and_then(|v| v.as_str()).unwrap_or("");
            let Some(cid) = u
                .get("command_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
            else {
                continue;
            };
            match op {
                "begin" => {
                    if let Some(cmd) = u.get("command") {
                        self.drafts.insert(cid, cmd.clone());
                    }
                }
                "delta" => {
                    if let Some(draft) = self.drafts.get_mut(&cid) {
                        if let (Some(field), Some(append)) = (
                            u.get("field").and_then(|v| v.as_str()),
                            u.get("append").and_then(|v| v.as_str()),
                        ) {
                            if let Some(obj) = draft.as_object_mut() {
                                let entry = obj
                                    .entry(field.to_string())
                                    .or_insert_with(|| Value::String(String::new()));
                                if let Some(s) = entry.as_str() {
                                    let mut merged = s.to_string();
                                    merged.push_str(append);
                                    *entry = Value::String(merged);
                                }
                            }
                        }
                    }
                }
                "cancelled" => {
                    self.drafts.remove(&cid);
                }
                "ready" => {
                    let cmd_opt = u
                        .get("command")
                        .cloned()
                        .or_else(|| self.drafts.remove(&cid));
                    if let Some(command) = cmd_opt {
                        self.drafts.remove(&cid);
                        out.push(ReadyCommand {
                            batch_seq,
                            command_id: cid,
                            command,
                        });
                    }
                }
                _ => {}
            }
        }
        out
    }
}

pub fn build_command_results_json(results: &[(String, &'static str, i64)]) -> String {
    let items: Vec<Value> = results
        .iter()
        .map(|(cid, status, ts)| {
            json!({
                "command_id": cid,
                "status": status,
                "timestamp": ts,
            })
        })
        .collect();
    json!({
        "type": "computer.command.results",
        "event_id": format!("evt_{}", &Uuid::new_v4().simple().to_string()[..12]),
        "results": items,
    })
    .to_string()
}

pub fn resolve_coord(v: Option<&Value>, current: i32) -> i32 {
    match v {
        Some(Value::Object(map)) => {
            if let Some(abs) = map.get("absolute").and_then(|x| x.as_f64()) {
                abs.round() as i32
            } else if let Some(rel) = map.get("relative").and_then(|x| x.as_f64()) {
                current + rel.round() as i32
            } else {
                current
            }
        }
        Some(x) => x.as_f64().map(|f| f.round() as i32).unwrap_or(current),
        None => current,
    }
}

pub fn parse_point(v: &Value) -> Option<(i32, i32)> {
    if let Some(s) = v.as_str() {
        let mut it = s.split(',');
        let x = it.next()?.trim().parse::<f64>().ok()?.round() as i32;
        let y = it.next()?.trim().parse::<f64>().ok()?.round() as i32;
        return Some((x, y));
    }
    if let Some(obj) = v.as_object() {
        let x = resolve_coord(obj.get("x"), 0);
        let y = resolve_coord(obj.get("y"), 0);
        return Some((x, y));
    }
    None
}

pub fn read_i32_any(cmd: &Value, keys: &[&str]) -> Option<i32> {
    for k in keys {
        if let Some(n) = cmd.get(*k).and_then(|v| v.as_f64()) {
            return Some(n.round() as i32);
        }
    }
    None
}

pub fn extract_str_list(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|x| x.as_str().map(|s| s.to_string()))
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_command_accumulator_stream_and_cancel() {
        let mut acc = CommandAccumulator::default();
        let begin = json!({
            "batch_seq": 7,
            "updates": [
                {"op": "begin", "command_id": "c1", "command": {"type": "computer.text", "text": "SKY-"}},
                {"op": "begin", "command_id": "c2", "command": {"type": "computer.click"}}
            ]
        });
        assert!(acc.ingest(&begin).is_empty());

        let delta = json!({
            "batch_seq": 7,
            "updates": [
                {"op": "delta", "command_id": "c1", "field": "text", "append": "3628"},
                {"op": "cancelled", "command_id": "c2"}
            ]
        });
        assert!(acc.ingest(&delta).is_empty());

        let ready = json!({
            "batch_seq": 7,
            "updates": [
                {"op": "ready", "command_id": "c1"},
                {"op": "ready", "command_id": "c2"}
            ]
        });
        let out = acc.ingest(&ready);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].command_id, "c1");
        assert_eq!(out[0].command["text"], "SKY-3628");
    }

    #[test]
    fn test_results_json_shape() {
        let s = build_command_results_json(&[("cmd_1".to_string(), "succeeded", 4006638604968)]);
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["type"], "computer.command.results");
        assert_eq!(v["results"][0]["command_id"], "cmd_1");
        assert_eq!(v["results"][0]["status"], "succeeded");
        assert_eq!(v["results"][0]["timestamp"], 4006638604968i64);
    }
}
