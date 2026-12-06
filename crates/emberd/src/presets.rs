//! 内置 agent 预设注册表：开箱即用，默认启用，自动填充 file 源（transcript 新鲜度）。
//! Antigravity 的路径取自官方 Hooks 文档的 transcriptPath，并经桌面端用户核对。
//! 可拓展：用户 TOML file_rules/process_rules 照旧 additive；disabled_presets 关个别预设。
use crate::config::FileRule;

pub struct Preset {
    pub id: &'static str,
    pub label: &'static str,
    pub globs: &'static [&'static str],
}

/// 内置预设。transcript 新鲜度是通用硬信号：agent 工作时持续写会话记录，
/// 零 CPU 网络等待也能证明在工作（keepresso 验证思路）。桌面/IDE 宿主只用 file，不用进程存在。
pub const PRESETS: &[Preset] = &[
    // 本机实测 ✓
    Preset { id: "claude", label: "Claude Code", globs: &["~/.claude/projects/**/*.jsonl"] },
    Preset { id: "codex", label: "Codex", globs: &["~/.codex/sessions/**/*.jsonl"] },
    Preset { id: "qoder", label: "Qoder", globs: &["~/.qoder/projects/**/*.jsonl"] },
    Preset { id: "qwenwork", label: "千问办公 QwenWork", globs: &["~/Library/Application Support/QwenWorkCN/logs/**/qodercli/*.log"] },
    Preset { id: "antigravity", label: "Antigravity", globs: &[
        "~/.gemini/antigravity/brain/*/.system_generated/logs/transcript.jsonl",
        "~/.gemini/antigravity-cli/brain/*/.system_generated/logs/transcript.jsonl",
        "~/.gemini/antigravity-ide/brain/*/.system_generated/logs/transcript.jsonl",
    ] },
    // 官方文档确认（.codebuddy 目录结构：projects/ 会话 .jsonl）；仅 CLI，桌面端无据。
    Preset { id: "workbuddy", label: "WorkBuddy (腾讯 CodeBuddy)", globs: &["~/.codebuddy/projects/**/*.jsonl"] },
];

/// 生成内置 file 规则（排除 disabled）。window 为新鲜度窗口秒数。
pub fn builtin_file_rules(disabled: &[String], window: u64) -> Vec<FileRule> {
    PRESETS.iter()
        .filter(|p| !disabled.iter().any(|d| d == p.id))
        .flat_map(|p| p.globs.iter().map(move |g| FileRule { glob: g.to_string(), freshness_window_secs: window }))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_presets_enabled_by_default() {
        let rules = builtin_file_rules(&[], 180);
        assert_eq!(rules.len(), PRESETS.iter().map(|preset| preset.globs.len()).sum::<usize>());
        assert!(rules.iter().any(|r| r.glob.contains(".claude/projects")));
        assert!(rules.iter().any(|r| r.glob.contains(".codex/sessions")));
        assert!(rules.iter().any(|r| r.glob.contains(".qoder/projects")));
        assert!(rules.iter().any(|r| r.glob.contains(".codebuddy/projects")));
        assert!(rules.iter().any(|r| r.glob.contains("QwenWorkCN")));
        assert!(rules.iter().any(|r| r.glob.contains("antigravity/brain")));
        assert!(rules.iter().all(|r| r.freshness_window_secs == 180));
    }
    #[test]
    fn disabled_presets_filtered() {
        let rules = builtin_file_rules(&["claude".into(), "workbuddy".into()], 180);
        assert!(!rules.iter().any(|r| r.glob.contains(".claude")));
        assert!(!rules.iter().any(|r| r.glob.contains(".codebuddy")));
        assert!(rules.iter().any(|r| r.glob.contains(".qoder")));
    }
    #[test]
    fn preset_ids_unique() {
        let mut ids: Vec<&str> = PRESETS.iter().map(|p| p.id).collect();
        ids.sort();
        let n = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), n);
    }
}
