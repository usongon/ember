//! P2：pmset -g batt 解析替代 IOPSCopyPowerSourcesInfo FFI。
use crate::error::{Error, Result};
use ember_proto::BatteryStatus;
use std::process::Command;

/// 无电池行（桌面机，如 Mac mini "Now drawing from 'AC Power'"）→ AC/percent=100/veto=false。
pub fn parse(output: &str) -> BatteryStatus {
    let mut percent = 100u8;
    let mut has_battery = false;
    for line in output.lines() {
        if let Some(idx) = line.find("%;") {
            let prefix = &line[..idx];
            let digits: String = prefix
                .chars()
                .rev()
                .take_while(|c| c.is_ascii_digit())
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            if let Ok(p) = digits.parse::<u8>() {
                percent = p;
                has_battery = true;
            }
        }
    }
    let charging = output.contains("AC Power") || !has_battery;
    BatteryStatus { percent, charging, veto: false }
}

pub fn read() -> Result<BatteryStatus> {
    let out = Command::new("/usr/bin/pmset")
        .args(["-g", "batt"])
        .output()
        .map_err(|e| Error::Power(format!("pmset -g batt 失败：{e}")))?;
    if !out.status.success() {
        return Err(Error::Power(format!(
            "pmset -g batt 退出码 {:?}：{}", out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(parse(&String::from_utf8_lossy(&out.stdout)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_ac_only_no_battery() {
        // 真机样本（Mac mini 2026-12-06）
        let b = parse("Now drawing from 'AC Power'\n");
        assert!(b.charging);
        assert_eq!(b.percent, 100);
        assert!(!b.veto);
    }
    #[test]
    fn battery_discharging() {
        let b = parse("Now drawing from 'Battery Power'\n -InternalBattery-0 (id=12345)\t87%; discharging; 0:30 remaining present: true\n");
        assert!(!b.charging);
        assert_eq!(b.percent, 87);
    }
    #[test]
    fn battery_charging_on_ac() {
        let b = parse("Now drawing from 'AC Power'\n -InternalBattery-0 (id=12345)\t50%; charging; 0:45 remaining present: true\n");
        assert!(b.charging);
        assert_eq!(b.percent, 50);
    }
    #[test]
    fn low_percent_parsed() {
        let b = parse("Now drawing from 'Battery Power'\n -InternalBattery-0\t9%; discharging; 0:05 remaining present: true\n");
        assert_eq!(b.percent, 9);
        assert!(!b.charging);
    }
}