//! Native power-source readings preserve incomplete laptop samples as unknown.
use super::native::{BatteryReading, ember_battery, ember_instant_battery_current, optional_bool};
use crate::error::{Error, Result};
use ember_proto::BatteryStatus;

fn discharging(raw_ma: i64) -> Option<bool> {
    // AppleSmartBattery publishes a signed Smart Battery current (mA), which
    // can arrive as a zero-extended 32-bit registry word. -1 is unavailable.
    let ma = if let Ok(signed) = i32::try_from(raw_ma) {
        signed
    } else {
        u32::try_from(raw_ma).ok()? as i32
    };
    let ma = i16::try_from(ma).ok()?;
    (ma != -1).then_some(ma < 0)
}

fn status(reading: BatteryReading, instant_current: impl FnOnce() -> i64) -> Result<BatteryStatus> {
    let ac = optional_bool(reading.ac);
    let present = optional_bool(reading.present);
    let percent = match (present, ac) {
        (Some(false), Some(true)) => None,
        (Some(true), Some(_)) if reading.maximum > 0 && (0..=reading.maximum).contains(&reading.capacity) => {
            Some((i64::from(reading.capacity) * 100 / i64::from(reading.maximum)) as u8)
        }
        _ => return Err(Error::Power("IOKit 电源信息不完整".into())),
    };
    let mut drain = discharging(reading.current_ma);
    if drain.is_none() && present == Some(true) && ac == Some(true) {
        drain = discharging(instant_current());
    }
    Ok(BatteryStatus { percent, charging: ac, discharging: drain, present, stale: false, veto: false })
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
    status(unsafe { ember_battery() }, || unsafe { ember_instant_battery_current() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(ac: i32, present: i32, capacity: i32, maximum: i32) -> Result<BatteryStatus> {
        status(BatteryReading { ac, present, capacity, maximum, current_ma: i64::MIN }, || i64::MIN)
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
    fn dock_reading_preserves_ac_and_signed_internal_battery_current() {
        for (raw_ma, expected) in [
            (-2830, Some(true)), (i64::from((-3540_i32) as u32), Some(true)),
            (0, Some(false)), (3200, Some(false)), (-1, None), (i64::from(u32::MAX), None),
            (i64::MIN, None), (1_000_000, None),
        ] {
            let b = status(BatteryReading { ac: 1, present: 1, capacity: 49, maximum: 100, current_ma: raw_ma }, || i64::MIN).unwrap();
            assert_eq!((b.charging, b.discharging, b.percent), (Some(true), expected, Some(49)));
        }
    }

    #[test]
    fn unusable_ac_current_uses_registry_and_a_valid_zero_skips_it() {
        for sentinel in [-1, i64::from(u32::MAX), 1_000_000, i64::MIN] {
            let sample = BatteryReading { ac: 1, present: 1, capacity: 19, maximum: 100, current_ma: sentinel };
            assert_eq!(status(sample, || -2830).unwrap().discharging, Some(true));
        }
        let paused = BatteryReading { ac: 1, present: 1, capacity: 80, maximum: 100, current_ma: 0 };
        assert_eq!(status(paused, || panic!("valid current needs no registry read")).unwrap().discharging, Some(false));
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
