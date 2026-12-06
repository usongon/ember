//! Battery and source from pmset -g batt. Only the exact AC-only response
//! identifies a desktop. An incomplete laptop sample must preserve its veto.
use crate::error::{Error, Result};
use ember_proto::BatteryStatus;

pub fn parse(output: &str) -> Result<BatteryStatus> {
    let invalid = || Error::Power("pmset -g batt 返回的电源信息不完整".into());
    let mut lines = output.lines().map(str::trim).filter(|l| !l.is_empty());
    let ac = match lines.next() {
        Some("Now drawing from 'AC Power'") => true,
        Some("Now drawing from 'Battery Power'") => false,
        _ => return Err(invalid()),
    };
    let mut lines = lines.peekable();
    if ac && lines.peek().is_none() {
        return Ok(BatteryStatus { percent: None, charging: Some(true), present: Some(false), stale: false, veto: false });
    }
    for line in lines {
        if !line.starts_with("-InternalBattery-") { continue; }
        let (prefix, _) = line.split_once("%;").ok_or_else(invalid)?;
        let percent: u8 = prefix.split_whitespace().last()
            .and_then(|word| word.parse().ok()).filter(|p| *p <= 100).ok_or_else(invalid)?;
        return Ok(BatteryStatus { percent: Some(percent), charging: Some(ac), present: Some(true), stale: false, veto: false });
    }
    Err(invalid())
}

/// Keep the last measurement for display. A previously observed internal
/// battery cannot disappear from the same running Mac just by changing source.
pub fn update(cached: &mut BatteryStatus, reading: Result<BatteryStatus>) -> Result<()> {
    let reading = reading.and_then(|sample| {
        if cached.present == Some(true) && sample.present == Some(false) {
            return Err(Error::Power("pmset 未返回先前检测到的内置电池".into()));
        }
        Ok(sample)
    });
    match reading {
        Ok(sample) => { *cached = sample; Ok(()) }
        Err(e) => { cached.stale = true; Err(e) }
    }
}

pub fn read() -> Result<BatteryStatus> {
    let out = ember_proto::pmset::output(&["-g", "batt"])
        .map_err(|e| Error::Power(format!("pmset -g batt 失败：{e}")))?;
    if !out.status.success() {
        return Err(Error::Power(format!("pmset -g batt 退出码 {:?}：{}", out.status.code(), String::from_utf8_lossy(&out.stderr).trim())));
    }
    parse(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn desktop_has_ac_and_no_percent() {
        let b = parse("Now drawing from 'AC Power'\n").unwrap();
        assert_eq!((b.present, b.charging, b.percent), (Some(false), Some(true), None));
    }
    #[test]
    fn laptop_readings_keep_source_and_percent() {
        for (source, ac) in [("AC Power", true), ("Battery Power", false)] {
            let b = parse(&format!("Now drawing from '{source}'\n -InternalBattery-0 (id=12345)\t9%; discharging; 0:30 remaining present: true\n")).unwrap();
            assert_eq!((b.present, b.charging, b.percent), (Some(true), Some(ac), Some(9)));
        }
    }
    #[test]
    fn transient_ac_only_output_cannot_turn_a_known_laptop_into_a_desktop() {
        let mut cached = parse("Now drawing from 'Battery Power'\n -InternalBattery-0\t9%; discharging").unwrap();
        cached.veto = true;
        assert!(update(&mut cached, parse("Now drawing from 'AC Power'")).is_err());
        assert!(cached.stale && cached.veto);
        assert_eq!((cached.present, cached.charging, cached.percent), (Some(true), Some(false), Some(9)));
        update(&mut cached, parse("Now drawing from 'AC Power'\n -InternalBattery-0\t10%; charging")).unwrap();
        assert_eq!((cached.stale, cached.charging), (false, Some(true)));
    }
    #[test]
    fn unrecognized_partial_and_out_of_range_are_unknown() {
        for bad in ["", "unrecognized", "Now drawing from 'Battery Power'",
            "Now drawing from 'AC Power'\n -InternalBattery-0\t???",
            "Now drawing from 'Battery Power'\n -InternalBattery-0\t101%; discharging"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}
