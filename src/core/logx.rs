use std::fs::OpenOptions;
use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

static LOG_FILE: OnceLock<Mutex<Option<std::fs::File>>> = OnceLock::new();
static LOG_PATH: OnceLock<String> = OnceLock::new();

pub fn init(path: Option<&str>) {
    let resolved = path
        .map(|s| s.to_string())
        .or_else(|| {
            std::env::current_exe().ok().and_then(|p| {
                p.parent()
                    .map(|dir| dir.join("skydive-rs.log").to_string_lossy().to_string())
            })
        })
        .unwrap_or_else(|| "skydive-rs.log".to_string());

    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&resolved)
        .ok();
    let _ = LOG_PATH.set(resolved);
    let _ = LOG_FILE.set(Mutex::new(file));
}

pub fn log_path() -> &'static str {
    LOG_PATH
        .get()
        .map(|s| s.as_str())
        .unwrap_or("skydive-rs.log")
}

fn redact(msg: &str) -> String {
    if let Some(pos) = msg.find("Bearer ") {
        let end = msg[pos + 7..]
            .find(|c: char| c.is_whitespace() || c == '"' || c == '\'')
            .map(|rel| pos + 7 + rel)
            .unwrap_or(msg.len());
        let mut out = String::with_capacity(msg.len());
        out.push_str(&msg[..pos + 7]);
        out.push_str("[REDACTED]");
        out.push_str(&msg[end..]);
        return out;
    }
    msg.to_string()
}

pub fn info(tag: &str, msg: &str) {
    emit("INFO", tag, msg);
}

pub fn warn(tag: &str, msg: &str) {
    emit("WARN", tag, msg);
}

pub fn error(tag: &str, msg: &str) {
    emit("ERR ", tag, msg);
}

fn emit(level: &str, tag: &str, msg: &str) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let h = (secs / 3600) % 24;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    let clean = redact(msg);
    let line = format!(
        "[{:02}:{:02}:{:02} UTC] [{}] [{}] {}",
        h, m, s, level, tag, clean
    );
    let _ = writeln!(std::io::stdout(), "{}", line);
    if let Some(lock) = LOG_FILE.get() {
        if let Ok(mut guard) = lock.lock() {
            if let Some(f) = guard.as_mut() {
                let _ = writeln!(f, "{}", line);
                let _ = f.flush();
            }
        }
    }
}
