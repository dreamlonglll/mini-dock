//! 电量。

use windows::Win32::{
    Foundation::{HANDLE, HWND},
    System::{
        Power::{GetSystemPowerStatus, RegisterPowerSettingNotification, SYSTEM_POWER_STATUS},
        SystemServices::{GUID_ACDC_POWER_SOURCE, GUID_BATTERY_PERCENTAGE_REMAINING},
    },
    UI::WindowsAndMessaging::DEVICE_NOTIFY_WINDOW_HANDLE,
};

use super::Battery;

/// 以下都是 `SYSTEM_POWER_STATUS` 的取值
const CHARGING: u8 = 8;
const NO_BATTERY: u8 = 128;
const UNKNOWN: u8 = 255;

/// 电量每变 1%、插拔电源时，让 `window` 收到 `WM_POWERBROADCAST`。
pub fn watch(window: HWND) {
    for setting in [GUID_ACDC_POWER_SOURCE, GUID_BATTERY_PERCENTAGE_REMAINING] {
        // SAFETY: 窗口和进程一样长命
        let registered = unsafe {
            RegisterPowerSettingNotification(
                HANDLE(window.0),
                &setting,
                DEVICE_NOTIFY_WINDOW_HANDLE,
            )
        };
        if let Err(error) = registered {
            log::error!("收不到电源变化的通知：{error}");
        }
    }
}

pub fn read() -> Option<Battery> {
    let mut status = SYSTEM_POWER_STATUS::default();
    // SAFETY: 输出指针有效
    unsafe { GetSystemPowerStatus(&mut status) }.ok()?;
    parse(status)
}

fn parse(status: SYSTEM_POWER_STATUS) -> Option<Battery> {
    let flag = status.BatteryFlag;
    let known = flag != UNKNOWN && flag & NO_BATTERY == 0 && status.BatteryLifePercent <= 100;
    known.then_some(Battery {
        percent: status.BatteryLifePercent,
        charging: flag & CHARGING != 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 有没有电池() {
        let parse = |flag, percent| {
            parse(SYSTEM_POWER_STATUS {
                ACLineStatus: 1,
                BatteryFlag: flag,
                BatteryLifePercent: percent,
                ..Default::default()
            })
            .map(|battery| (battery.percent, battery.charging))
        };
        assert_eq!(parse(128, 255), None);
        assert_eq!(parse(255, 255), None);
        assert_eq!(parse(0, 255), None);
        assert_eq!(parse(0, 60), Some((60, false)));
        // 高电量、正在充电
        assert_eq!(parse(1 | 8, 80), Some((80, true)));
        // 插着电但已经充满
        assert_eq!(parse(1, 100), Some((100, false)));
    }
}
