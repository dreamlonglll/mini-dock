//! 没守住最前面的一段时间。程序的消息这时直接进了 Explorer，漏了什么只能从别的迹象猜。

use std::collections::{HashMap, HashSet};

use windows::Win32::{
    Foundation::{CloseHandle, HWND},
    System::{
        Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
        WindowsProgramming::QueryProcessCycleTime,
    },
};

use super::front;
use crate::win::taskbar;

pub struct Lapse {
    /// 开始时已有的顶层窗口
    windows: HashSet<isize>,
    /// 开始时，有图标的各个进程用过多少 CPU 周期
    cycles: HashMap<u32, u64>,
}

impl Lapse {
    /// `owners` 是各个图标的主人。
    pub fn begin(owners: impl Iterator<Item = HWND>) -> Self {
        let windows = front::windows().into_iter();
        let processes: HashSet<u32> = owners.map(taskbar::process).collect();
        let processes = processes.into_iter();
        Self {
            windows: windows.map(|window| window.0 as isize).collect(),
            cycles: processes
                .filter_map(|process| Some((process, cycles(process)?)))
                .collect(),
        }
    }

    /// 窗口是不是开始之后才有的。
    pub fn is_new(&self, window: HWND) -> bool {
        !self.windows.contains(&(window.0 as isize))
    }

    /// 窗口所属的进程从开始到现在用了多少 CPU 周期，不知道时为空。
    pub fn spent(&self, window: HWND) -> Option<u64> {
        let process = taskbar::process(window);
        let before = self.cycles.get(&process)?;
        Some(cycles(process)?.saturating_sub(*before))
    }
}

/// 进程一共用过多少 CPU 周期。更新一次图标只要几十微秒，按毫秒记的那种看不出来。
fn cycles(process: u32) -> Option<u64> {
    let mut cycles = 0;
    // SAFETY: 只读查询，句柄用完即关
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process).ok()?;
        let answered = QueryProcessCycleTime(handle, &mut cycles);
        let _ = CloseHandle(handle);
        answered.ok()?;
    }
    Some(cycles)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 干过活就看得出来() {
        let before = cycles(std::process::id()).unwrap();
        let sum: u64 = (0..10_000u64).map(std::hint::black_box).sum();
        assert_eq!(sum, 49_995_000);
        assert!(cycles(std::process::id()).unwrap() > before);
        // 进程不存在就不知道
        assert_eq!(cycles(u32::MAX), None);
    }
}
