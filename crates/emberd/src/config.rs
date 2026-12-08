use crate::ui_language;
use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

/// IDE 宿主进程名单（R5 配置期守卫）。匹配 basename，大小写敏感按 macOS 实际进程名。
// shortcut: 名单硬编码, 需要扩展时加 config extra_ide_hosts 项
pub const IDE_HOSTS: &[&str] = &["Qoder", "Cursor", "Code", "Antigravity", "Windsurf", "Trae", "Zed", "ChatGPT", "QwenWorkCN", "WorkBuddy"];

fn d_tick() -> u64 { 2 }
fn d_grace() -> u64 { 60 }
fn d_threshold() -> u8 { 20 }
fn d_hyst() -> u8 { 5 }
fn d_ttl() -> u32 { 300 }
fn d_max() -> u32 { 86400 }
fn d_true() -> bool { true }
fn d_fresh() -> u64 { 120 }
fn d_preset_fresh() -> u64 { 180 }
fn d_closed_battery_stall() -> u32 { 300 }
fn d_notify() -> bool { true }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Mode { #[default] Presence, Cpu }

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessRule {
    #[serde(rename = "match")]
    pub match_: String,
    #[serde(default)]
    pub mode: Mode,
    pub threshold_percent: Option<f64>,
    #[serde(default = "d_true")]
    pub subtree: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FileRule {
    pub glob: String,
    #[serde(default = "d_fresh")]
    pub freshness_window_secs: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "d_tick")] pub tick_secs: u64,
    #[serde(default = "d_grace")] pub grace_secs: u64,
    /// Additional progress window on closed battery. Zero leaves source-specific expiry in effect.
    #[serde(default = "d_closed_battery_stall")] pub closed_battery_stall_secs: u32,
    #[serde(default = "d_threshold")] pub battery_threshold: u8,
    #[serde(default = "d_hyst")] pub battery_hysteresis: u8,
    #[serde(default = "d_true")] pub keep_awake_on_battery: bool,
    #[serde(default = "d_true")] pub keep_awake_with_lid_closed: bool,
    #[serde(default)] pub process_rules: Vec<ProcessRule>,
    #[serde(default)] pub file_rules: Vec<FileRule>,
    #[serde(default = "d_ttl")] pub lease_default_ttl_secs: u32,
    #[serde(default = "d_max")] pub lease_max_lifetime_secs: u32,
    /// 内置 agent 预设新鲜度窗口（秒）；transcript 写入间隔容忍。
    #[serde(default = "d_preset_fresh")] pub preset_freshness_secs: u64,
    /// 关闭个别内置预设（id 见 presets::PRESETS，如 "claude"/"workbuddy"）。
    #[serde(default)] pub disabled_presets: Vec<String>,
    /// 低电放手时是否弹系统通知。
    #[serde(default = "d_notify")] pub notify: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            tick_secs: d_tick(), grace_secs: d_grace(), battery_threshold: d_threshold(),
            closed_battery_stall_secs: d_closed_battery_stall(),
            battery_hysteresis: d_hyst(), process_rules: vec![], file_rules: vec![],
            keep_awake_on_battery: true, keep_awake_with_lid_closed: true,
            lease_default_ttl_secs: d_ttl(), lease_max_lifetime_secs: d_max(),
            preset_freshness_secs: d_preset_fresh(), disabled_presets: vec![], notify: d_notify(),
        }
    }
}

fn basename(s: &str) -> &str {
    // shortcut: 仅精确 basename 匹配（无 regex 依赖）, 需要 regex 时加 crate
    s.rsplit('/').next().unwrap_or(s)
}

pub fn validate(cfg: &Config) -> Result<()> {
    if cfg.tick_secs < 1 { return Err(Error::Config(ui_language::text("tick_secs must be at least 1", "tick_secs 必须 >= 1").into())); }
    if !(1..=99).contains(&cfg.battery_threshold) {
        return Err(Error::Config(ui_language::text("battery_threshold must be between 1 and 99", "battery_threshold 必须在 1..=99").into()));
    }
    if cfg.battery_hysteresis > 50 {
        return Err(Error::Config(ui_language::text("battery_hysteresis must be between 0 and 50", "battery_hysteresis 必须在 0..=50").into()));
    }
    if cfg.preset_freshness_secs < 1 {
        return Err(Error::Config(ui_language::text("preset_freshness_secs must be at least 1 to enable preset detection", "preset_freshness_secs 必须 >= 1（设 0 会废掉全部内置预设）").into()));
    }
    if cfg.lease_default_ttl_secs < 1 || cfg.lease_max_lifetime_secs < 1 {
        return Err(Error::Config(ui_language::text("lease_default_ttl_secs and lease_max_lifetime_secs must each be at least 1", "lease_default_ttl_secs / lease_max_lifetime_secs 必须 >= 1").into()));
    }
    for d in &cfg.disabled_presets {
        if !crate::presets::PRESETS.iter().any(|p| p.id == d) {
            return Err(Error::Config(ui_language::message!("Unknown preset ID in disabled_presets: {d}", "disabled_presets 含未知预设 id：{d}")));
        }
    }
    for r in &cfg.process_rules {
        // regex 前缀未实现（P4 shortcut）：加载期拒绝，杜绝静默 no-op 与 IDE 守卫绕过。
        if r.match_.starts_with("regex:") {
            return Err(Error::Config(ui_language::message!("Regex matching is unavailable. Use an exact process name: {}", "regex 匹配未实现，请用精确进程名：{}", r.match_)));
        }
        let name = basename(&r.match_);
        if IDE_HOSTS.contains(&name) {
            return Err(Error::Config(ui_language::message!("The IDE host process {name} cannot identify active tasks. Use a lease or file rule.", "IDE 宿主 {name} 的进程证据是误导证据（keepresso 实测裁定），请用 lease/file 源"
            )));
        }
        if r.mode == Mode::Cpu {
            match r.threshold_percent {
                Some(t) if t > 0.0 => {}
                _ => return Err(Error::Config(ui_language::message!("CPU rule {name} requires a positive threshold_percent", "cpu 模式规则 {name} 缺 threshold_percent（须 > 0）"))),
            }
        }
    }
    for r in &cfg.file_rules {
        if r.freshness_window_secs < 1 {
            return Err(Error::Config(ui_language::text("file freshness_window_secs must be at least 1", "file freshness_window_secs 必须 >= 1").into()));
        }
    }
    Ok(())
}

fn parse(text: &str) -> Result<Config> {
    let cfg: Config = toml::from_str(text)
        .map_err(|e| Error::Config(ui_language::message!("Could not parse TOML: {e}", "TOML 解析失败：{e}")))?;
    validate(&cfg)?;
    Ok(cfg)
}

fn read_source(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound && !path.is_symlink() => Ok(None),
        Err(e) => Err(Error::Config(ui_language::message!("Could not read {}: {e}", "读取 {} 失败：{e}", path.display()))),
    }
}

pub fn load(path: &Path) -> Result<Config> {
    match read_source(path)? {
        Some(text) => parse(&text),
        None => Ok(Config::default()),
    }
}

fn patched_text(text: &str, patch: &serde_json::Map<String, serde_json::Value>) -> Result<String> {
    let current = serde_json::to_value(parse(text)?)?;
    let mut document: toml_edit::DocumentMut = text.parse()
        .map_err(|e| Error::Config(ui_language::message!("Could not parse TOML: {e}", "TOML 解析失败：{e}")))?;
    // 使用配置类型转换 JSON，例如 presence 规则的 threshold_percent 可以为 null。
    let typed: Config = serde_json::from_value(serde_json::Value::Object(patch.clone()))
        .map_err(|e| Error::Config(ui_language::message!("Invalid configuration: {e}", "配置无效：{e}")))?;
    let normalized = serde_json::to_value(&typed)?;
    let changes = toml_edit::ser::to_document(&typed)
        .map_err(|e| Error::Config(ui_language::message!("Invalid configuration: {e}", "配置无效：{e}")))?;
    let mut changed = false;
    for (key, mut value) in changes.into_table() {
        let key = key.as_str();
        if !patch.contains_key(key) { continue; }
        if document.contains_key(key) && current[key] == normalized[key] { continue; }
        let old = document.get(key).and_then(toml_edit::Item::as_value);
        if let (Some(old), Some(new)) = (old, value.as_value_mut()) {
            *new.decor_mut() = old.decor().clone();
        }
        document[key] = value;
        changed = true;
    }
    if !changed { return Ok(text.to_owned()); }
    let updated = document.to_string();
    parse(&updated)?;
    Ok(updated)
}

/// 所有设置客户端在同一把锁下合并最新文件。锁与目标文件分开，原子替换后仍然有效。
pub fn apply_patch(path: &Path, patch: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
    let path = if path.is_symlink() { path.canonicalize()? } else { path.to_owned() };
    let parent = path.parent().ok_or_else(|| Error::Config(ui_language::text("Invalid configuration directory", "配置目录无效").into()))?;
    fs::DirBuilder::new().recursive(true).mode(0o700).create(parent)?;
    let lock = OpenOptions::new().write(true).create(true).truncate(false).mode(0o600)
        .open(path.with_added_extension("lock"))?;
    lock.lock()?;
    let original = read_source(&path)?;
    let text = original.as_deref().unwrap_or("");
    let updated = patched_text(text, patch)?;
    if updated == text { return Ok(()); }
    let permissions = if original.is_some() {
        Some(OpenOptions::new().write(true).open(&path)?.metadata()?.permissions())
    } else { None };
    let tmp = path.with_added_extension(format!("{}.pending", uuid::Uuid::new_v4()));
    let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    let result = (|| -> Result<()> {
        file.write_all(updated.as_bytes())?;
        if let Some(mode) = permissions { file.set_permissions(mode)?; }
        file.sync_all()?;
        // 编辑器可能没有使用这把锁。检测到变化后保留其内容，由用户重试。
        if read_source(&path)? != original {
            return Err(Error::Config(ui_language::text("The configuration file changed while being saved. Try again.", "配置文件在保存期间已修改，请重试").into()));
        }
        fs::rename(&tmp, &path)?;
        Ok(())
    })();
    if result.is_err() { let _ = fs::remove_file(tmp); }
    result
}

#[derive(Copy, Clone, PartialEq, Eq)]
pub enum ConfigRevision {
    Missing,
    File { device: u64, inode: u64, changed_sec: i64, changed_nsec: i64 },
}

/// ctime 包括权限变化，inode 可识别保留 mtime 的编辑器原子替换。
pub fn reload_if_changed(
    path: &Path, cfg: &mut Config, last: &mut Option<ConfigRevision>, warnings: &mut Vec<String>,
) -> Option<bool> {
    let revision = match fs::metadata(path) {
        Ok(m) => ConfigRevision::File {
            device: m.dev(), inode: m.ino(), changed_sec: m.ctime(), changed_nsec: m.ctime_nsec(),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound && !path.is_symlink() => ConfigRevision::Missing,
        Err(e) => {
            *last = None;
            warnings.push(format!("[config] 无法访问 {}：{e}", path.display()));
            return Some(false);
        }
    };
    if *last == Some(revision) { return None; }
    *last = Some(revision);
    match load(path) {
        Ok(c) => { *cfg = c; Some(true) }
        Err(e) => {
            warnings.push(format!("[config] 热重载失败，保留旧配置：{e}"));
            Some(false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_with_rule(toml_rule: &str) -> Result<Config> {
        let text = format!("battery_threshold = 20\n{toml_rule}");
        let cfg: Config = toml::from_str(&text).map_err(|e| Error::Config(e.to_string()))?;
        validate(&cfg)?;
        Ok(cfg)
    }

    #[test]
    fn ide_presence_rule_rejected_with_guidance() {
        let e = cfg_with_rule("[[process_rules]]\nmatch = \"Qoder\"\nmode = \"presence\"").unwrap_err();
        assert!(e.to_string().contains("lease/file"), "{e}");
    }
    #[test]
    fn ide_cpu_rule_also_rejected() {
        let e = cfg_with_rule("[[process_rules]]\nmatch = \"Cursor\"\nmode = \"cpu\"\nthreshold_percent = 5.0").unwrap_err();
        assert!(e.to_string().contains("lease/file"), "{e}");
    }
    #[test]
    fn cli_tool_names_not_guarded() {
        assert!(cfg_with_rule("[[process_rules]]\nmatch = \"claude\"\nmode = \"presence\"").is_ok());
        assert!(cfg_with_rule("[[process_rules]]\nmatch = \"ffmpeg\"\nmode = \"presence\"").is_ok());
    }
    #[test]
    fn cpu_mode_requires_threshold() {
        assert!(cfg_with_rule("[[process_rules]]\nmatch = \"ffmpeg\"\nmode = \"cpu\"").is_err());
        assert!(cfg_with_rule("[[process_rules]]\nmatch = \"ffmpeg\"\nmode = \"cpu\"\nthreshold_percent = 0.0").is_err());
        assert!(cfg_with_rule("[[process_rules]]\nmatch = \"ffmpeg\"\nmode = \"cpu\"\nthreshold_percent = 5.0").is_ok());
    }
    #[test]
    fn threshold_range_checked() {
        let bad: Result<Config> = toml::from_str("battery_threshold = 0").map_err(|e| Error::Config(e.to_string()));
        assert!(validate(&bad.unwrap()).is_err());
        let bad2: Config = toml::from_str("battery_threshold = 101").unwrap();
        assert!(validate(&bad2).is_err());
    }
    #[test]
    fn valid_config_defaults_and_roundtrip() {
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg.tick_secs, 2);
        assert_eq!(cfg.grace_secs, 60);
        assert_eq!(cfg.battery_threshold, 20);
        assert_eq!(cfg.lease_default_ttl_secs, 300);
        assert!(validate(&cfg).is_ok());
    }
    #[test]
    fn regex_prefix_rejected_at_load() {
        // Major2 修复回归锁：regex: 前缀（未实现）必须加载期拒绝，杜绝 IDE 守卫绕过与静默 no-op。
        let e = cfg_with_rule("[[process_rules]]\nmatch = \"regex:Qoder\"\nmode = \"presence\"").unwrap_err();
        assert!(e.to_string().contains("regex"), "{e}");
    }
    #[test]
    fn preset_freshness_window_validated() {
        let c: Config = toml::from_str("preset_freshness_secs = 0").unwrap();
        assert!(validate(&c).is_err(), "设 0 会废掉全部预设，须拒绝");
        let c: Config = toml::from_str("preset_freshness_secs = 180").unwrap();
        assert!(validate(&c).is_ok());
    }
    #[test]
    fn range_validations() {
        let c: Config = toml::from_str("tick_secs = 0").unwrap();
        assert!(validate(&c).is_err());
        let c: Config = toml::from_str("battery_hysteresis = 51").unwrap();
        assert!(validate(&c).is_err());
        let c: Config = toml::from_str("[[file_rules]]\nglob = \"x\"\nfreshness_window_secs = 0").unwrap();
        assert!(validate(&c).is_err());
    }
    #[test]
    fn reload_keeps_old_on_invalid_and_warns() {
        let d = std::env::temp_dir().join(format!("ember-cfg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("config.toml");
        std::fs::write(&p, "grace_secs = 30\n").unwrap();
        let mut cfg = load(&p).unwrap();
        let mut last = None;
        let mut w = vec![];
        reload_if_changed(&p, &mut cfg, &mut last, &mut w);
        assert_eq!(cfg.grace_secs, 30);
        assert!(w.is_empty());
        // 同 mtime 不重读
        reload_if_changed(&p, &mut cfg, &mut last, &mut w);
        assert!(w.is_empty());
        // 改为非法 → 保旧 + warning
        std::fs::write(&p, "battery_threshold = 0\n").unwrap();
        // 确保 mtime 变化
        std::thread::sleep(std::time::Duration::from_millis(20));
        reload_if_changed(&p, &mut cfg, &mut last, &mut w);
        assert_eq!(cfg.grace_secs, 30, "非法配置应保留旧值");
        assert_eq!(w.len(), 1);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn reload_detects_editor_replacements_with_original_mtime() {
        let dir = std::env::temp_dir().join(format!("ember-reload-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("config.toml");
        fs::write(&path, "notify = false").unwrap();
        let mut cfg = Config::default();
        let mut last = None;
        let mut warnings = Vec::new();
        assert_eq!(reload_if_changed(&path, &mut cfg, &mut last, &mut warnings), Some(true));
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        let replacement = dir.join("replacement");
        fs::write(&replacement, "notify = true").unwrap();
        fs::File::open(&replacement).unwrap().set_modified(modified).unwrap();
        fs::rename(replacement, &path).unwrap();
        let reloaded = reload_if_changed(&path, &mut cfg, &mut last, &mut warnings);
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(reloaded, Some(true));
        assert!(cfg.notify);
    }
}
