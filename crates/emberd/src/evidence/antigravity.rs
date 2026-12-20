//! Pair only native timer receipts with the preceding planner's schedules.
use serde::Deserialize;
use serde_json::value::RawValue;
use std::time::Duration;

#[derive(Deserialize)]
struct Call<'a> {
    name: &'a str,
    #[serde(borrow)]
    args: Option<&'a RawValue>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Schedule<'a> {
    #[serde(borrow)]
    duration_seconds: &'a RawValue,
    #[serde(default, deserialize_with = "present")]
    cron_expression: bool,
    #[serde(borrow)]
    is_daemon: Option<&'a RawValue>,
}

fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    serde::de::IgnoredAny::deserialize(d).map(|_| true)
}

impl Schedule<'_> {
    fn duration(&self) -> Option<Duration> {
        if self.cron_expression
            || !matches!(
                self.is_daemon.map(RawValue::get),
                None | Some("false" | r#""false""#)
            )
        {
            return None;
        }
        let raw = self.duration_seconds.get();
        let seconds = raw
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(raw);
        let seconds = seconds.parse::<u64>().ok()?;
        (seconds > 0).then(|| Duration::from_secs(seconds))
    }
}

pub(super) enum Action<'a> {
    // Even an ineligible schedule occupies a slot in the batch.
    Schedule(Option<Duration>),
    Kill(&'a str),
}

pub(super) fn action(raw: &RawValue) -> Option<Action<'_>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Manage<'a> {
        action: &'a str,
        task_id: &'a str,
    }
    let call = serde_json::from_str::<Call>(raw.get()).ok()?;
    match call.name {
        "schedule" => Some(Action::Schedule(
            call.args
                .and_then(|args| serde_json::from_str::<Schedule>(args.get()).ok())
                .and_then(|schedule| schedule.duration()),
        )),
        "manage_task" => {
            let args = serde_json::from_str::<Manage>(call.args?.get()).ok()?;
            (args.action == "kill").then_some(Action::Kill(args.task_id))
        }
        _ => None,
    }
}

// A command may be quoted before its receipt. A timer description must
// belong to that receipt, not to some other line in the command or prompt.
pub(super) fn receipt(content: &str) -> Option<(&str, bool)> {
    let mut next = "";
    for line in content.lines().rev() {
        if let Some(id) = line
            .trim()
            .strip_prefix("Tool is running as a background task with task id: ")
        {
            return Some((
                id.split_ascii_whitespace().next()?,
                next.starts_with("Task Description: Timer: "),
            ));
        }
        next = line.trim();
    }
    None
}
