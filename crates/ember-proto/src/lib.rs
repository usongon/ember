//! ember 共享内核：schema 真源 + lease 文件 IO + NDJSON 编解码。零平台依赖。
pub mod pmset;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::Path;

/// Backend revision shared with the app bundle and both installers.
pub const BACKEND_BUILD: u32 = include!("../BACKEND_BUILD");

/// R2 类型约束：process 源类型上无 Idle（进程消失≠任务完成）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProcessVerdict { Working, Unknown }
/// R2 类型约束：file 源类型上无 Idle（无写入≠空闲）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileVerdict { Working, Unknown }
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LeaseVerdict { Working, Released, Expired }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseState { Active, Released, Expired }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LeaseRecord {
    pub id: String,
    pub tool: String,
    pub task: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub ttl_seconds: u32,
    pub max_lifetime_seconds: u32,
    pub state: LeaseState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status { Idle, Holding, Grace, Blocked }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reason { pub source: String, pub tool: String, pub task: String, pub detail: String }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManualMode { Auto, On, Off }

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BatteryStatus {
    pub percent: Option<u8>,
    /// Whether the power source is AC (including a full battery).
    pub charging: Option<bool>,
    /// Direction of measured internal battery current, independent of AC attachment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discharging: Option<bool>,
    pub present: Option<bool>,
    #[serde(default)] pub stale: bool,
    pub veto: bool,
}

impl BatteryStatus {
    pub fn unknown() -> Self {
        Self { percent: None, charging: None, discharging: None, present: None, stale: true, veto: false }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockedReason { LowBattery, BatteryPolicy, BatteryUnknown, InvalidConfig, Thermal }

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HelperStatus {
    pub connected: bool,
    pub version: Option<String>,
    pub build: Option<u32>,
    pub actual: Option<bool>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentActivity {
    pub name: String,
    pub sessions: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StateSnapshot {
    pub tick_at: DateTime<Utc>,
    #[serde(default)] pub daemon_version: String,
    pub daemon_build: Option<u32>,
    pub idle_protected: Option<bool>,
    pub blocked_reason: Option<BlockedReason>,
    pub battery_threshold: Option<u8>,
    pub manual_until: Option<DateTime<Utc>>,
    pub status: Status,
    pub hold: bool,
    pub reasons: Vec<Reason>,
    pub agents: Vec<AgentActivity>,
    pub manual: ManualMode,
    pub battery: BatteryStatus,
    pub grace_until: Option<DateTime<Utc>>,
    pub desired_disablesleep: bool,
    pub helper: HelperStatus,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request { Status, On, OnForHour, Off, Auto, Kick, Doctor }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuleStatus {
    pub glob: String,
    pub base_exists: bool,
    pub fresh: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Diagnostics {
    /// Profile used by the service for its Codex hook diagnostics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_hooks_path: Option<String>,
    pub helper: HelperStatus,
    pub desired_disablesleep: bool,
    pub assertions: Vec<String>,
    pub config_valid: bool,
    pub warnings: Vec<String>,
    pub leases: Vec<LeaseRecord>,
    pub file_rules: Vec<RuleStatus>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    State(StateSnapshot),
    Ok,
    Doctor(Diagnostics),
    Err { code: String, message: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HelperMsg {
    Hello { version: String, build: Option<u32> },
    SetSleep { disabled: bool },
    Ack { actual: Option<bool>, error: Option<String> },
}

/// Read the system-wide setting printed by `pmset -g`. A missing or malformed
/// key gives no confirmation that a write took effect.
pub fn sleep_disabled(output: &str) -> Option<bool> {
    for line in output.lines() {
        let mut fields = line.split_whitespace();
        if matches!(fields.next(), Some("SleepDisabled" | "disablesleep")) {
            return match (fields.next(), fields.next()) {
                (Some("0"), None) => Some(false),
                (Some("1"), None) => Some(true),
                _ => None,
            };
        }
    }
    None
}

pub mod codec {
    use serde::{Deserialize, Serialize};
    pub fn encode_line<T: Serialize>(v: &T) -> String {
        let mut s = serde_json::to_string(v).expect("serialize");
        s.push('\n');
        s
    }
    pub fn decode_line<T: for<'de> Deserialize<'de>>(line: &str) -> Result<T, serde_json::Error> {
        serde_json::from_str(line.trim())
    }
}

pub mod lease_io {
    use super::*;
    pub fn write_atomic(path: &Path, rec: &LeaseRecord) -> io::Result<()> {
        // 唯一 tmp 名（pid+nanos）避免同 id 并发 acquire 共享 tmp 路径竞态。
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let tmp = path.with_extension(format!("json.{}.{}.tmp", std::process::id(), nanos));
        fs::write(&tmp, serde_json::to_vec(rec).map_err(io::Error::other)?)?;
        fs::rename(&tmp, path)?;
        Ok(())
    }
    pub fn read_all(dir: &Path) -> Vec<LeaseRecord> {
        let mut out = Vec::new();
        let Ok(entries) = fs::read_dir(dir) else { return out };
        for e in entries.flatten() {
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()) == Some("json") {
                if let Ok(bytes) = fs::read(&p) {
                    if let Ok(rec) = serde_json::from_slice::<LeaseRecord>(&bytes) {
                        out.push(rec);
                    }
                }
            }
        }
        out
    }
    pub fn reap(path: &Path) -> io::Result<()> { fs::remove_file(path) }
    /// 启动清扫原子写残留的 *.tmp 孤儿。
    pub fn sweep_tmp(dir: &Path) {
        if let Ok(entries) = fs::read_dir(dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.extension().and_then(|s| s.to_str()) == Some("tmp") {
                    let _ = fs::remove_file(p);
                }
            }
        }
    }
}

pub mod paths {
    use std::path::PathBuf;
    /// 全部运行时文件 + 配置统一目录（0700，属主即信任边界）。
    pub fn runtime_dir() -> PathBuf {
        let home = std::env::var("HOME").expect("HOME 未设置");
        PathBuf::from(home).join("Library/Application Support/ember")
    }
    pub fn leases_dir() -> PathBuf { runtime_dir().join("leases") }
    pub fn socket_path() -> PathBuf { runtime_dir().join("ember.sock") }
    pub fn state_path() -> PathBuf { runtime_dir().join("state.json") }
    pub fn config_path() -> PathBuf { runtime_dir().join("config.toml") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn sample_lease() -> LeaseRecord {
        LeaseRecord {
            id: "test-id".into(), tool: "qoder".into(), task: "demo".into(),
            created_at: Utc.timestamp_opt(1000, 0).unwrap(),
            updated_at: Utc.timestamp_opt(1000, 0).unwrap(),
            ttl_seconds: 300, max_lifetime_seconds: 86400, state: LeaseState::Active,
        }
    }
    fn tmpdir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("ember-proto-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn process_and_file_verdicts_have_no_idle() {
        // 真编译期锁：无通配符穷尽 match，新增变体（如 Idle）会编译失败。
        fn exhaustive(v: ProcessVerdict) -> bool {
            match v { ProcessVerdict::Working => true, ProcessVerdict::Unknown => true }
        }
        fn exhaustive_f(v: FileVerdict) -> bool {
            match v { FileVerdict::Working => true, FileVerdict::Unknown => true }
        }
        assert!(exhaustive(ProcessVerdict::Working));
        assert!(exhaustive_f(FileVerdict::Unknown));
    }

    #[test]
    fn lease_roundtrip() {
        let r = sample_lease();
        let j = serde_json::to_string(&r).unwrap();
        assert_eq!(serde_json::from_str::<LeaseRecord>(&j).unwrap(), r);
    }

    #[test]
    fn atomic_write_no_tmp_residue_and_read_all() {
        let d = tmpdir();
        let p = d.join("a.json");
        lease_io::write_atomic(&p, &sample_lease()).unwrap();
        assert!(!d.join("a.json.tmp").exists());
        let all = lease_io::read_all(&d);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0], sample_lease());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn reap_deletes_and_sweep_tmp() {
        let d = tmpdir();
        let p = d.join("a.json");
        lease_io::write_atomic(&p, &sample_lease()).unwrap();
        fs::write(d.join("orphan.json.tmp"), b"x").unwrap();
        lease_io::sweep_tmp(&d);
        assert!(!d.join("orphan.json.tmp").exists());
        lease_io::reap(&p).unwrap();
        assert!(!p.exists());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn codec_roundtrip_all_messages() {
        for req in [Request::Status, Request::On, Request::OnForHour, Request::Off, Request::Auto, Request::Kick, Request::Doctor] {
            let line = codec::encode_line(&req);
            assert!(line.ends_with('\n'));
            assert_eq!(codec::decode_line::<Request>(&line).unwrap(), req);
        }
        let resp = Response::Err { code: "x".into(), message: "y".into() };
        assert_eq!(codec::decode_line::<Response>(&codec::encode_line(&resp)).unwrap(), resp);
        for m in [
            HelperMsg::Hello { version: "0.0.2".into(), build: Some(BACKEND_BUILD) },
            HelperMsg::SetSleep { disabled: true },
            HelperMsg::Ack { actual: Some(false), error: Some("e".into()) },
        ] {
            assert_eq!(codec::decode_line::<HelperMsg>(&codec::encode_line(&m)).unwrap(), m);
        }
        assert_eq!(codec::decode_line::<HelperMsg>(r#"{"type":"hello","version":"0.0.2"}"#).unwrap(),
                   HelperMsg::Hello { version: "0.0.2".into(), build: None });
    }
}
