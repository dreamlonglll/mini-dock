//! 原生任务栏本身：查和改自动隐藏、显隐、恢复，以及原始状态的落盘。主进程和守护进程共用。

use std::{
    io::{Error, ErrorKind},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::Result;
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        System::Threading::{GetCurrentProcess, GetCurrentProcessId},
        UI::{
            Shell::{ABM_GETSTATE, ABM_SETSTATE, ABS_AUTOHIDE, APPBARDATA, SHAppBarMessage},
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

use crate::{config, win::shell};

const PRIMARY: PCWSTR = w!("Shell_TrayWnd");
/// 副屏上的任务栏，每块屏幕一个
const SECONDARY: PCWSTR = w!("Shell_SecondaryTrayWnd");

/// 没做成的事一次最多试多久：30 次，每次间隔 [`PAUSE`]
const TRIES: u32 = 30;
const PAUSE: Duration = Duration::from_millis(30);
/// Explorer 有空时，几毫秒就答复。托盘线程替我们转话时最少等它 1 秒，所以这么快回来的一定不是没等到
const PROMPT: Duration = Duration::from_millis(500);

/// Explorer 的主任务栏窗口。托盘线程会建一个同名的窗口冒充它，别的桌面美化工具也可能这么做。
pub fn explorer() -> Option<HWND> {
    // SAFETY: 只读查询
    let (ours, shell) = unsafe { (GetCurrentProcessId(), process(GetShellWindow())) };
    windows(PRIMARY).find(|&window| {
        let owner = process(window);
        // 桌面和任务栏同属一个 Explorer。它刚起来时还没有桌面，这时只要不是自己人就认
        owner != ours && (owner == shell || shell == 0 && !is_stand_in(window))
    })
}

/// 是不是托盘线程的替身。从守护进程看过去，它是别的进程的窗口。
fn is_stand_in(window: HWND) -> bool {
    shell::program(window).is_some_and(|program| is_ours(&program))
}

/// 主进程和守护进程的 exe 名字不同，但在同一个目录里。
///
/// 自己的路径也要问系统，不能用 `current_exe`：它照搬启动时的写法，大小写不同、经过目录联接都会对不上。
pub fn is_ours(program: &str) -> bool {
    // SAFETY: 当前进程的伪句柄一直有效
    let ours = shell::program_path(unsafe { GetCurrentProcess() });
    ours.is_some_and(|ours| Path::new(program).parent() == Path::new(&ours).parent())
}

/// Explorer 在各块屏幕上的任务栏。
pub fn all() -> Vec<HWND> {
    let Some(primary) = explorer() else {
        return Vec::new();
    };
    let secondary = windows(SECONDARY).filter(|&window| process(window) == process(primary));
    [primary].into_iter().chain(secondary).collect()
}

fn windows(class: PCWSTR) -> impl Iterator<Item = HWND> {
    let mut previous = None;
    // 找的途中窗口换了上下顺序的话可能绕回去，所以限个数
    let next = move || {
        // SAFETY: 只读查询；previous 失效时返回错误，循环结束
        previous = unsafe { FindWindowExW(None, previous, class, None) }.ok();
        previous
    };
    std::iter::from_fn(next).take(32)
}

/// 窗口属于哪个进程，窗口无效时是 0。
pub fn process(window: HWND) -> u32 {
    let mut process = 0;
    // SAFETY: 只读查询
    unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
    process
}

/// 是不是任务栏。只看类名，托盘线程的替身也算，不过它从不显示。
pub fn is_taskbar(window: HWND) -> bool {
    let class = shell::class_name(window);
    class == "Shell_TrayWnd" || class == "Shell_SecondaryTrayWnd"
}

/// Explorer 现在有没有空理我们。参数是它的窗口。
pub fn responds(window: HWND) -> bool {
    // SAFETY: WM_NULL 没有任何作用
    let answered = unsafe {
        SendMessageTimeoutW(
            window,
            WM_NULL,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            1000,
            None,
        )
    };
    answered.0 != 0
}

/// 任务栏现在是不是自动隐藏。没得到答复时为空。
///
/// 没开时答复可能是 0，可没得到答复也是 0：Explorer 卡住了、正在重启，或者替我们转话的托盘线程正好在收摊。所以
/// 查到 0 时，要问之前它有空、答得够快、问完它还在，并且隔一会儿再问仍然这样，才算真的没开。
pub fn auto_hide(taskbar: HWND) -> Option<bool> {
    for pause in [Duration::ZERO, PAUSE] {
        std::thread::sleep(pause);
        if !responds(taskbar) {
            return None;
        }
        let asked = Instant::now();
        let state = send(ABM_GETSTATE, 0);
        if state != 0 {
            return Some(state & ABS_AUTOHIDE != 0);
        }
        if asked.elapsed() > PROMPT || explorer() != Some(taskbar) {
            return None;
        }
    }
    Some(false)
}

/// Explorer 收没收到不好说，要用 [`auto_hide`] 核对。
pub fn set_auto_hide(enabled: bool) {
    send(ABM_SETSTATE, if enabled { ABS_AUTOHIDE } else { 0 });
}

/// 任务栏没有别的公开接口能改自动隐藏。托盘接管之后，这条消息先到我们的替身，由它原样转给 Explorer。
fn send(message: u32, state: u32) -> u32 {
    let mut data = APPBARDATA {
        cbSize: size_of::<APPBARDATA>() as u32,
        hWnd: explorer().unwrap_or_default(),
        lParam: LPARAM(state as isize),
        ..Default::default()
    };
    // SAFETY: data.cbSize 已设好
    unsafe { SHAppBarMessage(message, &mut data) as u32 }
}

pub fn hide(window: HWND) {
    set_visible(window, false);
}

fn set_visible(window: HWND, visible: bool) {
    // SAFETY: 异步版本，Explorer 卡住也不会拖住我们
    unsafe {
        if IsWindowVisible(window).as_bool() != visible {
            let _ = ShowWindowAsync(window, if visible { SW_SHOWNA } else { SW_HIDE });
        }
    }
}

/// 让任务栏露出来，并把自动隐藏改回 `original`。返回是不是确实恢复了；Explorer 不在或者没答复时返回假。
pub fn restore(original: bool) -> bool {
    for _ in 0..TRIES {
        let Some(taskbar) = explorer() else {
            return false;
        };
        for window in all() {
            set_visible(window, true);
        }
        if !responds(taskbar) {
            return false;
        }
        // 不先查再决定改不改：本来就是这样的话，Explorer 什么都不会做
        set_auto_hide(original);
        let Some(current) = auto_hide(taskbar) else {
            return false;
        };
        // 副屏的任务栏尽力就好：Explorer 可能自己留着不显示的，不能一直跟它较劲
        // SAFETY: 只读查询
        if current == original && unsafe { IsWindowVisible(taskbar) }.as_bool() {
            return true;
        }
        std::thread::sleep(PAUSE);
    }
    false
}

/// 接手之前任务栏是不是自动隐藏，存在配置目录里。文件在，就说明任务栏现在归我们管、还没恢复。
pub struct Record {
    path: PathBuf,
}

const AUTO_HIDE: &str = "auto-hide";
const ALWAYS_SHOWN: &str = "always-shown";

impl Record {
    pub fn open() -> Result<Self> {
        Ok(Self {
            path: config::dir()?.join("taskbar.txt"),
        })
    }

    /// 没有这个文件时为空。读不出来或者内容坏了，按没有自动隐藏处理：恢复错了最多是任务栏多露出来，不会找不到。
    pub fn load(&self) -> Option<bool> {
        match patiently(|| std::fs::read(&self.path)) {
            Ok(text) => Some(text.trim_ascii() == AUTO_HIDE.as_bytes()),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => {
                log::error!("读取 {} 失败：{error}", self.path.display());
                Some(false)
            }
        }
    }

    pub fn save(&self, original: bool) -> Result<()> {
        config::write(&self.path, if original { AUTO_HIDE } else { ALWAYS_SHOWN })
    }

    pub fn clear(&self) {
        if let Err(error) = patiently(|| std::fs::remove_file(&self.path))
            && error.kind() != ErrorKind::NotFound
        {
            log::error!("删除 {} 失败：{error}", self.path.display());
        }
    }
}

/// 杀毒软件扫描时会把文件占住一小会儿，所以读写失败要多试几次。
fn patiently<T>(attempt: impl Fn() -> Result<T, Error>) -> Result<T, Error> {
    for _ in 1..TRIES {
        match attempt() {
            Err(error) if error.kind() != ErrorKind::NotFound => std::thread::sleep(PAUSE),
            done => return done,
        }
    }
    attempt()
}

/// 用户自己要不要自动隐藏。`recorded` 是之前记下的，`current` 是现在的状态。
///
/// 我们只会打开自动隐藏，所以现在没开的话，一定是用户的意思；开着就分不清，以记下的为准。
pub fn original(recorded: Option<bool>, current: bool) -> bool {
    current && recorded.unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use std::os::windows::fs::OpenOptionsExt as _;

    use super::*;

    #[test]
    fn 认出用户自己的设置() {
        // 第一次接手，现在是什么样就记什么样
        assert!(!original(None, false));
        assert!(original(None, true));
        // 上次没来得及恢复：自动隐藏是我们打开的，不能当成用户的
        assert!(!original(Some(false), true));
        assert!(original(Some(true), true));
        // 没恢复的这段时间里，用户自己把它关了
        assert!(!original(Some(true), false));
        assert!(!original(Some(false), false));
    }

    #[test]
    fn 原始状态存取() {
        let name = format!("mini-dock-taskbar-{}.txt", std::process::id());
        let record = Record {
            path: std::env::temp_dir().join(name),
        };
        assert_eq!(record.load(), None);
        for auto_hide in [true, false] {
            record.save(auto_hide).unwrap();
            assert_eq!(record.load(), Some(auto_hide));
        }
        // 断电可能留下空文件
        std::fs::write(&record.path, "").unwrap();
        assert_eq!(record.load(), Some(false));
        record.clear();
        assert_eq!(record.load(), None);
        record.clear();
    }

    #[test]
    fn 原始状态的文件被占着() {
        let name = format!("mini-dock-taskbar-locked-{}.txt", std::process::id());
        let record = Record {
            path: std::env::temp_dir().join(name),
        };
        record.save(true).unwrap();
        let lock = || {
            let mut options = std::fs::File::options();
            options.read(true).share_mode(0).open(&record.path).unwrap()
        };
        // 一会儿就放开：等得到
        let held = lock();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(PAUSE * 4);
                drop(held);
            });
            assert_eq!(record.load(), Some(true));
        });
        // 一直占着：文件在，就不能当成没有
        let held = lock();
        assert_eq!(record.load(), Some(false));
        drop(held);
        record.clear();
        assert_eq!(record.load(), None);
    }
}
