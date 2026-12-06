pub mod file;
pub mod lease;
pub mod process;

use ember_proto::Reason;

/// 单源求值报告。explicit_end 仅 lease 源可为 true（显式 Released）；
/// process/file 源恒 false（类型上无结束语义，R2）。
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

impl SourceReport {
    pub fn unknown(source_id: &str) -> Self {
        SourceReport { source_id: source_id.into(), working: false, explicit_end: false, reasons: vec![], warnings: vec![], agents: vec![] }
    }
}

pub trait EvidenceSource {
    fn evaluate(&mut self, now: chrono::DateTime<chrono::Utc>) -> SourceReport;
}