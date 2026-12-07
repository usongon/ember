//! Native power-source readings preserve incomplete laptop samples as unknown.
use super::native::{BatteryReading, ember_battery, optional_bool};
use crate::error::{Error, Result};
use ember_proto::BatteryStatus;

fn status(reading: BatteryReading) -> Result<BatteryStatus> {
    let ac = optional_bool(reading.ac);
    let present = optional_bool(reading.present);
    let percent = match (present, ac) {
        (Some(false), Some(true)) => None,
        (Some(true), Some(_)) if reading.maximum > 0 && (0..=reading.maximum).contains(&reading.capacity) => {
            Some((i64::from(reading.capacity) * 100 / i64::from(reading.maximum)) as u8)
        }
        _ => return Err(Error::Power("IOKit 电源信息不完整".into())),
    };
    Ok(BatteryStatus { percent, charging: ac, present, stale: false, veto: false })
}

/// Keep the last measurement for display. A previously observed internal
/// battery cannot disappear from the same running Mac just by changing source.
pub fn update(cached: &mut BatteryStatus, reading: Result<BatteryStatus>) -> Result<()> {
    let reading = reading.and_then(|sample| {
        if cached.present == Some(true) && sample.present == Some(false) {
            return Err(Error::Power("IOKit 未返回先前检测到的内置电池".into()));
        }
        Ok(sample)
    });
    match reading {
        Ok(sample) => { *cached = sample; Ok(()) }
        Err(e) => { cached.stale = true; Err(e) }
    }
}

pub fn read() -> Result<BatteryStatus> {
    status(unsafe { ember_battery() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(ac: i32, present: i32, capacity: i32, maximum: i32) -> Result<BatteryStatus> {
        status(BatteryReading { ac, present, capacity, maximum })
    }

    #[test]
    fn confirmed_desktop_has_ac_and_no_percent() {
        let b = sample(1, 0, -1, -1).unwrap();
        assert_eq!((b.present, b.charging, b.percent), (Some(false), Some(true), None));
        assert!(sample(1, -1, -1, -1).is_err());
    }

    #[test]
    fn laptop_charge_is_relative_to_maximum_and_ac_means_power_source() {
        for ac in [0, 1] {
            let b = sample(ac, 1, 2500, 5000).unwrap();
            assert_eq!((b.present, b.charging, b.percent), (Some(true), Some(ac == 1), Some(50)));
        }
        assert_eq!(sample(1, 1, 100, 100).unwrap().charging, Some(true));
    }

    #[test]
    fn incomplete_or_impossible_readings_fail_closed() {
        for (ac, present, capacity, maximum) in [
            (-1, 1, 75, 100), (1, -1, -1, -1), (0, 0, -1, -1),
            (1, 1, -1, 100), (1, 1, 0, 0), (0, 1, 101, 100),
        ] {
            assert!(sample(ac, present, capacity, maximum).is_err());
        }
    }

    #[test]
    fn a_missing_battery_keeps_the_previous_laptop_sample_and_veto() {
        let mut cached = sample(0, 1, 9, 100).unwrap();
        cached.veto = true;
        assert!(update(&mut cached, sample(1, 0, -1, -1)).is_err());
        assert!(cached.stale && cached.veto);
        assert_eq!((cached.present, cached.charging, cached.percent), (Some(true), Some(false), Some(9)));
        update(&mut cached, sample(1, 1, 10, 100)).unwrap();
        assert_eq!((cached.stale, cached.charging), (false, Some(true)));
    }
}
