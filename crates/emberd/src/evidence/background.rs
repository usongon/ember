//! Associate native task-output files with a configured primary transcript.
use super::history::Rule;
use super::transcript::{Format, antigravity_brain};
use crate::config::FileRule;
use std::path::{Path, PathBuf};

const ANTIGRAVITY_PRIMARY: &str = "*/.system_generated/logs/transcript.jsonl";
const ANTIGRAVITY_OUTPUT: &str = "*/.system_generated/tasks/task-*.log";

pub(super) fn is_antigravity_primary(rule: &Rule) -> bool {
    antigravity_brain(&rule.base) && rule.pattern == ANTIGRAVITY_PRIMARY
}

pub(super) fn output_rules(config: &FileRule, rule: &Rule) -> Vec<FileRule> {
    if is_antigravity_primary(rule) {
        vec![FileRule {
            glob: rule
                .base
                .join(ANTIGRAVITY_OUTPUT)
                .to_string_lossy()
                .into_owned(),
            freshness_window_secs: config.freshness_window_secs,
        }]
    } else {
        super::cli_tasks::output_rules(config)
    }
}

pub(super) fn primary_for<'a>(rule: &Rule, output: &'a Path) -> Option<(PathBuf, &'a str)> {
    if rule.format != Some(Format::Antigravity) {
        return super::cli_tasks::primary_for(rule, output);
    }
    let generated = output.parent()?.parent()?;
    let id = output.file_stem()?.to_str()?;
    Some((generated.join("logs/transcript.jsonl"), id))
}
