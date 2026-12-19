use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};

/// Runtime throttle decision consumed by the capture loop and embed-worker scheduler.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThrottleDecision {
    Active,
    PauseCapture(String),
    PauseWorkerOnly(String),
}

impl ThrottleDecision {
    pub fn should_pause_capture(&self) -> bool {
        matches!(self, ThrottleDecision::PauseCapture(_))
    }

    pub fn should_pause_worker(&self) -> bool {
        matches!(
            self,
            ThrottleDecision::PauseCapture(_) | ThrottleDecision::PauseWorkerOnly(_)
        )
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            ThrottleDecision::Active => None,
            ThrottleDecision::PauseCapture(r) | ThrottleDecision::PauseWorkerOnly(r) => Some(r),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PowerSignals {
    pub on_battery: bool,
    pub battery_percent: Option<u8>,
    pub battery_saver_on: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SystemSignals {
    pub is_fullscreen_or_busy: bool,
    pub fullscreen_reason: Option<&'static str>,
    pub power: PowerSignals,
    pub cpu_usage_pct: f32,
}

static SIMULATE_FULLSCREEN_THROTTLE: AtomicBool = AtomicBool::new(false);

pub fn set_simulated_fullscreen_throttle(enabled: bool) {
    SIMULATE_FULLSCREEN_THROTTLE.store(enabled, Ordering::SeqCst);
}

pub fn is_simulated_fullscreen_throttle() -> bool {
    SIMULATE_FULLSCREEN_THROTTLE.load(Ordering::Relaxed)
}

/// Evaluates whether capture and/or the ephemeral embedding worker should be throttled.
pub fn evaluate_throttle_state(cpu_usage_pct: f32, auto_throttle_enabled: bool) -> ThrottleDecision {
    if !auto_throttle_enabled {
        // Still guard worker against high CPU even if smart fullscreen/battery auto-throttle is toggled off.
        if cpu_usage_pct > 40.0 {
            return ThrottleDecision::PauseWorkerOnly(format!("High CPU ({cpu_usage_pct:.0}%)"));
        }
        return ThrottleDecision::Active;
    }

    let signals = collect_system_signals(cpu_usage_pct);
    evaluate_signals(signals)
}

/// Returns recommended capture polling interval in seconds (`15` on low battery/battery saver, `5` normally).
pub fn recommended_capture_interval_secs(auto_throttle_enabled: bool) -> u64 {
    if !auto_throttle_enabled {
        return 5;
    }
    let power = query_power_signals();
    if power.is_low_battery_or_saver() {
        15
    } else {
        5
    }
}

impl PowerSignals {
    pub fn is_low_battery_or_saver(self) -> bool {
        if !self.on_battery {
            return false;
        }
        if self.battery_saver_on {
            return true;
        }
        matches!(self.battery_percent, Some(pct) if pct < 20)
    }
}

pub fn evaluate_signals(signals: SystemSignals) -> ThrottleDecision {
    if signals.is_fullscreen_or_busy {
        let reason = signals.fullscreen_reason.unwrap_or("Fullscreen");
        return ThrottleDecision::PauseCapture(reason.to_string());
    }

    if signals.power.is_low_battery_or_saver() {
        return ThrottleDecision::PauseWorkerOnly("Low Battery".to_string());
    }

    if signals.cpu_usage_pct > 40.0 {
        return ThrottleDecision::PauseWorkerOnly(format!(
            "High CPU ({:.0}%)",
            signals.cpu_usage_pct
        ));
    }

    ThrottleDecision::Active
}

pub fn collect_system_signals(cpu_usage_pct: f32) -> SystemSignals {
    let (is_fullscreen_or_busy, fullscreen_reason) = if is_simulated_fullscreen_throttle() {
        (true, Some("Fullscreen"))
    } else {
        query_fullscreen_or_busy()
    };

    SystemSignals {
        is_fullscreen_or_busy,
        fullscreen_reason,
        power: query_power_signals(),
        cpu_usage_pct,
    }
}

#[cfg(windows)]
fn query_fullscreen_or_busy() -> (bool, Option<&'static str>) {
    use windows::Win32::UI::Shell::{
        SHQueryUserNotificationState, QUNS_BUSY, QUNS_RUNNING_D3D_FULL_SCREEN,
    };

    unsafe {
        if let Ok(state) = SHQueryUserNotificationState() {
            if state == QUNS_RUNNING_D3D_FULL_SCREEN {
                return (true, Some("Fullscreen"));
            }
            if state == QUNS_BUSY {
                return (true, Some("Fullscreen"));
            }
        }
    }
    (false, None)
}

#[cfg(not(windows))]
fn query_fullscreen_or_busy() -> (bool, Option<&'static str>) {
    (false, None)
}

#[cfg(windows)]
pub fn query_power_signals() -> PowerSignals {
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};

    let mut status = SYSTEM_POWER_STATUS::default();
    let ok = unsafe { GetSystemPowerStatus(&mut status) }.is_ok();
    if !ok {
        return PowerSignals::default();
    }

    let on_battery = status.ACLineStatus == 0;
    let battery_percent = if status.BatteryLifePercent <= 100 {
        Some(status.BatteryLifePercent)
    } else {
        None
    };
    let battery_saver_on = (status.SystemStatusFlag & 1) != 0;

    PowerSignals {
        on_battery,
        battery_percent,
        battery_saver_on,
    }
}

#[cfg(not(windows))]
pub fn query_power_signals() -> PowerSignals {
    PowerSignals::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_fullscreen_battery_and_cpu_precedence() {
        let fs = evaluate_signals(SystemSignals {
            is_fullscreen_or_busy: true,
            fullscreen_reason: Some("Fullscreen"),
            power: PowerSignals {
                on_battery: true,
                battery_percent: Some(15),
                battery_saver_on: false,
            },
            cpu_usage_pct: 85.0,
        });
        assert_eq!(fs, ThrottleDecision::PauseCapture("Fullscreen".to_string()));

        let low_bat = evaluate_signals(SystemSignals {
            is_fullscreen_or_busy: false,
            fullscreen_reason: None,
            power: PowerSignals {
                on_battery: true,
                battery_percent: Some(18),
                battery_saver_on: false,
            },
            cpu_usage_pct: 12.0,
        });
        assert_eq!(
            low_bat,
            ThrottleDecision::PauseWorkerOnly("Low Battery".to_string())
        );

        let ac_low = evaluate_signals(SystemSignals {
            is_fullscreen_or_busy: false,
            fullscreen_reason: None,
            power: PowerSignals {
                on_battery: false,
                battery_percent: Some(10),
                battery_saver_on: false,
            },
            cpu_usage_pct: 10.0,
        });
        assert_eq!(ac_low, ThrottleDecision::Active);

        let high_cpu = evaluate_signals(SystemSignals {
            is_fullscreen_or_busy: false,
            fullscreen_reason: None,
            power: PowerSignals::default(),
            cpu_usage_pct: 55.0,
        });
        assert_eq!(
            high_cpu,
            ThrottleDecision::PauseWorkerOnly("High CPU (55%)".to_string())
        );
    }
}
