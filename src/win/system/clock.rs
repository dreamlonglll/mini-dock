//! 时钟：按用户的区域格式写时间和日期，到整分才醒一次。

use windows::{
    Win32::{
        Foundation::{HANDLE, SYSTEMTIME},
        Globalization::{
            DATE_SHORTDATE, GetDateFormatEx, GetLocaleInfoEx, GetTimeFormatEx, LOCALE_SSHORTTIME,
            TIME_FORMAT_FLAGS, TIME_NOSECONDS,
        },
        System::{
            SystemInformation::{GetLocalTime, GetSystemTimeAsFileTime},
            Threading::{CreateWaitableTimerW, SetWaitableTimer},
        },
    },
    core::{HSTRING, PCWSTR},
};

/// 一分钟有多少个 100 纳秒，系统时间的单位
const MINUTE: i64 = 60 * 10_000_000;
/// 当前用户的区域设置，包括用户自己改过的格式
const USER: PCWSTR = PCWSTR::null();

pub struct Clock {
    timer: HANDLE,
}

impl Clock {
    pub fn new() -> windows::core::Result<Self> {
        Ok(Self {
            // SAFETY: 没有名字，也不继承
            timer: unsafe { CreateWaitableTimerW(None, false, None) }?,
        })
    }

    /// 到整分时有动静的句柄。
    pub fn timer(&self) -> HANDLE {
        self.timer
    }

    /// 现在的时间和日期，并约好下一个整分。
    pub fn read(&self) -> (String, String) {
        // SAFETY: 只读查询；定时器是自己的
        let local = unsafe {
            let now = GetSystemTimeAsFileTime();
            let now = i64::from(now.dwHighDateTime) << 32 | i64::from(now.dwLowDateTime);
            // 约的是钟点而不是时长，所以睡眠唤醒、调快时间都会马上到点
            let due = next_minute(now);
            if let Err(error) = SetWaitableTimer(self.timer, &due, 0, None, None, false) {
                log::error!("约不到下一个整分：{error}");
            }
            GetLocalTime()
        };
        (time(&local), date(&local))
    }
}

/// 现在所在的这一分钟的末尾。各个时区都差整分钟，不用换算。
fn next_minute(now: i64) -> i64 {
    (now / MINUTE + 1) * MINUTE
}

fn time(at: &SYSTEMTIME) -> String {
    // SAFETY: 缓冲区长度由切片带过去
    let pattern = text(|buffer| unsafe { GetLocaleInfoEx(USER, LOCALE_SSHORTTIME, buffer) });
    if pattern.is_empty() || pattern.contains('s') {
        // 用户把短时间设成带秒的，但我们一分钟才走一次，改用去掉秒的长时间
        // SAFETY: 同上
        return text(|buffer| unsafe {
            GetTimeFormatEx(USER, TIME_NOSECONDS, Some(at), None, buffer)
        });
    }
    let pattern = HSTRING::from(pattern);
    // SAFETY: 同上
    text(|buffer| unsafe {
        GetTimeFormatEx(USER, TIME_FORMAT_FLAGS(0), Some(at), &pattern, buffer)
    })
}

fn date(at: &SYSTEMTIME) -> String {
    // SAFETY: 缓冲区长度由切片带过去
    text(|buffer| unsafe { GetDateFormatEx(USER, DATE_SHORTDATE, Some(at), None, buffer, None) })
}

/// 取一段文字，系统返回的长度包括结尾的 0，失败时是 0。
fn text(read: impl FnOnce(Option<&mut [u16]>) -> i32) -> String {
    let mut buffer = [0u16; 128];
    let length = read(Some(&mut buffer));
    String::from_utf16_lossy(&buffer[..(length.max(1) - 1) as usize])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 对齐到整分() {
        assert_eq!(next_minute(0), MINUTE);
        assert_eq!(next_minute(1), MINUTE);
        assert_eq!(next_minute(MINUTE - 1), MINUTE);
        // 正好整分时醒来，约的是下一分钟，不会原地打转
        assert_eq!(next_minute(MINUTE), 2 * MINUTE);
        let now = 134_000_000_123_456_789;
        assert!((1..=MINUTE).contains(&(next_minute(now) - now)));
        assert_eq!(next_minute(now) % MINUTE, 0);
    }

    #[test]
    fn 按区域格式写() {
        let at = SYSTEMTIME {
            wYear: 2026,
            wMonth: 12,
            wDay: 16,
            wHour: 13,
            wMinute: 7,
            wSecond: 59,
            ..Default::default()
        };
        let (time, date) = (time(&at), date(&at));
        assert!(time.contains("07") && !time.contains("59"), "{time}");
        assert!(date.contains("16") && date.contains("26"), "{date}");
    }
}
