pub mod file;
mod antigravity;
mod background;
mod cli_tasks;
mod qoder_receipts;
mod qoder_shell;
mod qoder_tree;
mod history;
#[cfg(target_os = "macos")]
mod fsevents;
pub mod lease;
pub mod process;
mod transcript;

use ember_proto::Reason;

/// 单个来源在本轮识别到的任务。explicit_end 表示上轮活跃的任务均已明确结束，
/// 例如工具发来了结束事件，或调用方主动释放了租约。
#[derive(Debug, Clone)]
pub struct SourceReport {
    pub source_id: String,
    pub working: bool,
    pub explicit_end: bool,
    pub reasons: Vec<Reason>,
    pub warnings: Vec<String>,
    /// 按 agent 聚合的活跃会话数（供界面显示「N 个会话」，不暴露 source/路径）。
    pub agents: Vec<(String, usize)>,
}

pub trait EvidenceSource {
    fn evaluate(&mut self, now: chrono::DateTime<chrono::Utc>) -> SourceReport;
}
