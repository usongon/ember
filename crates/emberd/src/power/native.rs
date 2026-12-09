//! macOS queries issue no policy changes. Only an explicit request can initiate sleep.
use crate::error::{Error, Result};
use std::{ffi::c_void, ptr::NonNull};

#[repr(C)]
pub(super) struct BatteryReading {
    pub ac: i32,
    pub present: i32,
    pub capacity: i32,
    pub maximum: i32,
    pub current_ma: i64,
}

unsafe extern "C" {
    pub(super) fn ember_battery() -> BatteryReading;
    pub(super) fn ember_instant_battery_current() -> i64;
    fn ember_lid_closed() -> i32;
    fn ember_external_display() -> i32;
    fn ember_thermal_state() -> i32;
    fn ember_prefers_simplified_chinese() -> i32;
    fn ember_sleep_disabled() -> i32;
    fn ember_request_sleep() -> i32;
    pub(super) fn ember_create_idle_assertion(assertion: *mut u32) -> i32;
    pub(super) fn ember_idle_assertion_level(assertion: u32) -> i32;
    pub(super) fn IOPMAssertionRelease(assertion: u32) -> i32;
    fn ember_watch_power(context: *mut c_void, change: extern "C" fn(*mut c_void),
                         cleanup: extern "C" fn(*mut c_void)) -> *mut c_void;
    fn ember_unwatch_power(observer: *mut c_void);
}

pub(super) fn optional_bool(raw: i32) -> Option<bool> {
    match raw {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

pub(super) fn check_io(operation: &str, code: i32) -> Result<()> {
    match code {
        0 => Ok(()),
        _ => Err(Error::Power(format!("{operation} 失败 (IOReturn {code:#010x})"))),
    }
}

pub fn lid_closed() -> Option<bool> {
    optional_bool(unsafe { ember_lid_closed() })
}

pub fn external_display_connected() -> Option<bool> {
    optional_bool(unsafe { ember_external_display() })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThermalState {
    Nominal,
    Fair,
    Serious,
    Critical,
    Unknown,
}

impl ThermalState {
    fn from_raw(value: i32) -> Self {
        match value {
            0 => Self::Nominal,
            1 => Self::Fair,
            2 => Self::Serious,
            3 => Self::Critical,
            _ => Self::Unknown,
        }
    }

    pub fn is_hot(self) -> bool {
        matches!(self, Self::Serious | Self::Critical)
    }
}

pub fn prefers_simplified_chinese() -> bool {
    unsafe { ember_prefers_simplified_chinese() != 0 }
}

pub fn thermal_state() -> ThermalState {
    ThermalState::from_raw(unsafe { ember_thermal_state() })
}

pub fn system_sleep_disabled() -> Option<bool> {
    optional_bool(unsafe { ember_sleep_disabled() })
}

/// XNU sets this uptime timestamp on return from kernel sleep, before user
/// tasks resume. Zero is the valid initial value on a boot with no wakes.
pub fn last_wake() -> Option<u64> {
    let mut stamp = 0u64;
    let mut len = size_of::<u64>();
    let result = unsafe {
        libc::sysctlbyname(c"kern.wake_abs_time".as_ptr(), (&raw mut stamp).cast(),
                           &mut len, std::ptr::null_mut(), 0)
    };
    (result == 0 && len == size_of::<u64>()).then_some(stamp)
}

pub fn request_sleep() -> Result<()> {
    check_io("IOPMSleepSystem", unsafe { ember_request_sleep() })
}

pub struct PowerWatch(NonNull<c_void>);

impl Drop for PowerWatch {
    fn drop(&mut self) {
        // One retain is transferred by ember_watch_power on success.
        unsafe { ember_unwatch_power(self.0.as_ptr()) }
    }
}

pub fn watch_changes<F: Fn() + Send + Sync + 'static>(on_change: F) -> Result<PowerWatch> {
    extern "C" fn changed<F: Fn()>(raw: *mut c_void) {
        // macOS holds the observer, and thus the boxed context, during delivery.
        let callback = unsafe { &*raw.cast::<F>() };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(callback));
    }
    extern "C" fn cleanup<F>(raw: *mut c_void) {
        // The native observer owns the box and calls this once on deallocation.
        unsafe { drop(Box::from_raw(raw.cast::<F>())) }
    }
    let context = Box::into_raw(Box::new(on_change)).cast();
    let observer = unsafe { ember_watch_power(context, changed::<F>, cleanup::<F>) };
    NonNull::new(observer).map(PowerWatch)
        .ok_or_else(|| Error::Power("无法订阅 macOS 电源变化".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_serious_and_critical_states_are_hot() {
        assert!(!ThermalState::from_raw(0).is_hot());
        assert!(!ThermalState::from_raw(1).is_hot());
        assert!(ThermalState::from_raw(2).is_hot());
        assert!(ThermalState::from_raw(3).is_hot());
        assert_eq!(ThermalState::from_raw(4), ThermalState::Unknown);
    }

    #[test]
    fn unknown_boolean_readings_stay_unknown() {
        assert_eq!(optional_bool(-1), None);
        assert_eq!(optional_bool(3), None);
        assert_eq!(optional_bool(0), Some(false));
        assert_eq!(optional_bool(1), Some(true));
    }

    #[test]
    fn native_system_setting_agrees_with_pmset_readback() {
        let out = ember_proto::pmset::output(&["-g"]).unwrap();
        assert!(out.status.success());
        assert_eq!(system_sleep_disabled(), ember_proto::sleep_disabled(&String::from_utf8_lossy(&out.stdout)));
    }

    #[test]
    fn last_wake_agrees_with_the_kernel_including_before_first_sleep() {
        let before = last_wake();
        let out = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "kern.wake_abs_time"]).output().unwrap();
        if out.status.success() {
            let expected = std::str::from_utf8(&out.stdout).unwrap().trim().parse::<u64>().unwrap();
            let after = last_wake();
            // The machine can wake between the two reads.
            assert!(before.is_some_and(|v| v <= expected));
            assert!(after.is_some_and(|v| v >= expected));
        } else {
            // The test sandbox can deny access to this sysctl.
            assert_eq!(before, None);
        }
    }

    #[test]
    fn power_observer_releases_its_callback() {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let observer = watch_changes(move || { let _ = &tx; });
        // A notification in flight may retain the observer until delivery finishes.
        drop(observer);
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(2)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected));
    }
}
