use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::SystemTime;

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
    #[serde(default = "d_threshold")] pub battery_threshold: u8,
    #[serde(default = "d_hyst")] pub battery_hysteresis: u8,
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
            battery_hysteresis: d_hyst(), process_rules: vec![], file_rules: vec![],
            lease_default_ttl_secs: d_ttl(), lease_max_lifetime_secs: d_max(),
            preset_freshness_secs: d_preset_fresh(), disabled_presets: vec![], notify: d_notify(),
        }
    }
}

/// 保存配置到 TOML（设置窗口经 CLI 调用）。
pub fn save(path: &Path, cfg: &Config) -> Result<()> {
    validate(cfg)?;
    let text = toml::to_string_pretty(cfg).map_err(|e| Error::Config(format!("序列化失败：{e}")))?;
    std::fs::write(path, text).map_err(|e| Error::Config(format!("写入 {} 失败：{e}", path.display())))?;
    Ok(())
}

fn basename(s: &str) -> &str {
    // shortcut: 仅精确 basename 匹配（无 regex 依赖）, 需要 regex 时加 crate
    s.rsplit('/').next().unwrap_or(s)
}

pub fn validate(cfg: &Config) -> Result<()> {
    if cfg.tick_secs < 1 { return Err(Error::Config("tick_secs 必须 >= 1".into())); }
    if !(1..=99).contains(&cfg.battery_threshold) {
        return Err(Error::Config("battery_threshold 必须在 1..=99".into()));
    }
    if cfg.battery_hysteresis > 50 {
        return Err(Error::Config("battery_hysteresis 必须在 0..=50".into()));
    }
    if cfg.preset_freshness_secs < 1 {
        return Err(Error::Config("preset_freshness_secs 必须 >= 1（设 0 会废掉全部内置预设）".into()));
    }
    if cfg.lease_default_ttl_secs < 1 || cfg.lease_max_lifetime_secs < 1 {
        return Err(Error::Config("lease_default_ttl_secs / lease_max_lifetime_secs 必须 >= 1".into()));
    }
    for d in &cfg.disabled_presets {
        if !crate::presets::PRESETS.iter().any(|p| p.id == d) {
            return Err(Error::Config(format!("disabled_presets 含未知预设 id：{d}")));
        }
    }
    for r in &cfg.process_rules {
        // regex 前缀未实现（P4 shortcut）：加载期拒绝，杜绝静默 no-op 与 IDE 守卫绕过。
        if r.match_.starts_with("regex:") {
            return Err(Error::Config(format!("regex 匹配未实现，请用精确进程名：{}", r.match_)));
        }
        let name = basename(&r.match_);
        if IDE_HOSTS.contains(&name) {
            return Err(Error::Config(format!(
                "IDE 宿主 {name} 的进程证据是误导证据（keepresso 实测裁定），请用 lease/file 源"
            )));
        }
        if r.mode == Mode::Cpu {
            match r.threshold_percent {
                Some(t) if t > 0.0 => {}
                _ => return Err(Error::Config(format!("cpu 模式规则 {name} 缺 threshold_percent（须 > 0）"))),
            }
        }
    }
    for r in &cfg.file_rules {
        if r.freshness_window_secs < 1 {
            return Err(Error::Config("file freshness_window_secs 必须 >= 1".into()));
        }
    }
    Ok(())
}

pub fn load(path: &Path) -> Result<Config> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| Error::Config(format!("读取 {} 失败：{e}", path.display())))?;
    let cfg: Config = toml::from_str(&text)
        .map_err(|e| Error::Config(format!("TOML 解析失败：{e}")))?;
    validate(&cfg)?;
    Ok(cfg)
}

/// tick 内 mtime 检查热重载：失败保旧配置 + warning（不 crash）。
pub fn reload_if_changed(
    path: &Path, cfg: &mut Config, last: &mut Option<SystemTime>, warnings: &mut Vec<String>,
) {
    let Ok(meta) = std::fs::metadata(path) else { return };
    let Ok(m) = meta.modified() else { return };
    if *last == Some(m) { return; }
    *last = Some(m);
    match load(path) {
        Ok(c) => *cfg = c,
        Err(e) => warnings.push(format!("[config] 热重载失败，保留旧配置：{e}")),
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
}