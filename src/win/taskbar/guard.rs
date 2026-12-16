//! 守护进程：主进程一没，不管是怎么没的，就把任务栏恢复。和主进程是同一个 exe，靠命令行参数区分，不加载界面。
//!
//! 要防着有人把它和主进程一起杀掉，那样就没人恢复了：
//! - 不能是主进程的子进程，否则“结束进程树”会带上它。所以主进程先起一个中间进程，由它起真正的守护进程，再用
//!   退出码把进程号带回来。
//! - 不能和主进程同名，否则按名字结束程序会带上它。见 [`alias`]。

use std::{
    os::windows::{io::AsRawHandle as _, process::CommandExt as _},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail, ensure};
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, FILETIME, HANDLE, HWND, LPARAM, LRESULT, WAIT_ABANDONED, WAIT_OBJECT_0,
            WAIT_TIMEOUT, WPARAM,
        },
        System::Threading::{
            CREATE_BREAKAWAY_FROM_JOB, CreateMutexW, DETACHED_PROCESS, GetCurrentProcess,
            GetProcessTimes, INFINITE, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            PROCESS_SYNCHRONIZE, ReleaseMutex, SetProcessShutdownParameters, WaitForSingleObject,
        },
        UI::WindowsAndMessaging::{DefWindowProcW, WM_ENDSESSION},
    },
    core::w,
};

use super::native::{self, Record};
use crate::win::{self, listen, peek, shell};

/// 中间进程和守护进程的第一个参数，后面都跟着主进程的进程号和创建时间
const LAUNCH: &str = "--guard-launch";
const GUARD: &str = "--guard";

/// 守护进程活不过这么久，说明有东西拦着它，重起也没用
const TOO_SHORT: Duration = Duration::from_secs(3);
/// 这么久之内没了超过 [`TOO_OFTEN`] 次，说明有东西一直在杀它。再重起，任务栏就会反复露出来又藏回去
const WINDOW: Duration = Duration::from_secs(60);
const TOO_OFTEN: usize = 3;
/// 守护进程平时几十毫秒就起来，值得等一下：dock 一出来就能按新的工作区摆放。再慢就不陪它了
const PATIENCE: Duration = Duration::from_secs(2);

/// 给守护进程用的名字。前一个占着删不掉时（比如旧版的守护进程还在跑）用后一个
const ALIASES: [&str; 2] = ["mini-dock-guard.exe", "mini-dock-guard-2.exe"];

/// 主进程手里的守护进程。
pub struct Guard {
    /// 守护进程从头到尾占着，用来等上一个实例的忙完
    lock: HANDLE,
    state: State,
    /// 最近 [`WINDOW`] 之内没了几次，各在什么时候
    lost: Vec<Instant>,
}

enum State {
    Absent,
    /// 上一个实例的守护进程还在，正在恢复任务栏
    Previous,
    /// 中间进程还没把进程号带回来
    Launching(Child),
    Running(HANDLE, Instant),
}

impl Guard {
    pub fn new() -> Result<Self> {
        Ok(Self {
            lock: lock()?,
            state: State::Absent,
            lost: Vec::new(),
        })
    }

    /// 没有守护进程就起一个。上一个实例的还没忙完，或者新的迟迟没起来时返回假，等 [`Self::handle`] 有动静再来。
    /// 途中会派发消息。
    pub fn ensure(&mut self) -> Result<bool> {
        if let State::Absent = self.state {
            // SAFETY: 句柄一直有效
            match unsafe { WaitForSingleObject(self.lock, 0) } {
                WAIT_TIMEOUT => self.state = State::Previous,
                WAIT_OBJECT_0 | WAIT_ABANDONED => {
                    self.release();
                    self.state = State::Launching(launch()?);
                    if self.signals_soon() {
                        self.signaled()?;
                    } else {
                        log::warn!("守护进程迟迟没有起来，等它起来再藏任务栏");
                    }
                }
                _ => return Err(windows::core::Error::from_thread().into()),
            }
        }
        Ok(matches!(self.state, State::Running(..)))
    }

    /// 等一会儿，看 [`Self::handle`] 有没有动静。等的时候照样处理消息：关机询问、Explorer 的广播都在等我们答复。
    fn signals_soon(&self) -> bool {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if listen::wait(self.handle(), left.as_millis() as u32) {
                return true;
            }
            if left.is_zero() {
                return false;
            }
        }
    }

    /// 消息循环要等的句柄。
    pub fn handle(&self) -> Option<HANDLE> {
        match &self.state {
            State::Absent => None,
            State::Previous => Some(self.lock),
            State::Launching(launcher) => Some(HANDLE(launcher.as_raw_handle())),
            State::Running(process, _) => Some(*process),
        }
    }

    /// [`Self::handle`] 有动静了。守护进程没起来，或者刚起来就没了时返回错误。
    pub fn signaled(&mut self) -> Result<()> {
        match std::mem::replace(&mut self.state, State::Absent) {
            State::Absent => {}
            // 等到了就归我们占着，让出来给新的守护进程
            State::Previous => self.release(),
            State::Launching(mut launcher) => {
                let code = launcher.wait()?.code().unwrap_or_default();
                self.state = State::Running(find(code as u32)?, Instant::now());
            }
            State::Running(process, since) => {
                // SAFETY: 是自己打开的，之后不再用
                let _ = unsafe { CloseHandle(process) };
                log::warn!("守护进程没了");
                ensure!(since.elapsed() > TOO_SHORT, "守护进程刚起来就没了");
                self.lost.retain(|at| at.elapsed() < WINDOW);
                self.lost.push(Instant::now());
                ensure!(self.lost.len() <= TOO_OFTEN, "守护进程总是没了");
            }
        }
        Ok(())
    }

    fn release(&self) {
        // SAFETY: 本线程刚等到它
        let _ = unsafe { ReleaseMutex(self.lock) };
    }
}

fn lock() -> windows::core::Result<HANDLE> {
    // SAFETY: 名字在调用期间有效
    unsafe { CreateMutexW(None, false, &win::instance_name("mini-dock-guard")) }
}

/// 让中间进程去起一个守着本进程的守护进程。
fn launch() -> Result<Child> {
    // SAFETY: 当前进程的伪句柄一直有效
    let born = born(unsafe { GetCurrentProcess() }).context("查不到自己的创建时间")?;
    let target = [std::process::id().to_string(), born.to_string()];
    Ok(detached(&std::env::current_exe()?, LAUNCH, &target)?)
}

/// 中间进程结束了，按它的退出码找到守护进程。
fn find(code: u32) -> Result<HANDLE> {
    let access = PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
    // SAFETY: 句柄由 Guard 收着，不是守护进程就当场关掉
    unsafe {
        let process = OpenProcess(access, false, code);
        let process = process.with_context(|| format!("守护进程没有起来（{code:#x}）"))?;
        // 中间进程自己出错时，退出码可能碰巧是别人的进程号
        if !shell::program_path(process).is_some_and(|path| native::is_ours(&path)) {
            let _ = CloseHandle(process);
            bail!("守护进程没有起来（{code:#x} 是别的程序）");
        }
        log::info!("守护进程是 {code}");
        Ok(process)
    }
}

/// 给自己的 exe 另起一个名字。用硬链接而不是拷贝，版本不会对不上；建不了（比如目录不让写）就还用原来的名字。
fn alias() -> std::io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    // 用户也可能直接运行了留在那里的别名，不能把正在用的名字删了
    let is_own = |name: &&str| {
        exe.file_name()
            .is_some_and(|own| own.eq_ignore_ascii_case(name))
    };
    let aliases = ALIASES.iter().filter(|name| !is_own(name));
    let aliases: Vec<PathBuf> = aliases.map(|name| exe.with_file_name(name)).collect();
    for alias in &aliases {
        // 上次留下的可能是旧版本
        let _ = std::fs::remove_file(alias);
    }
    let linked = aliases
        .into_iter()
        .find(|alias| std::fs::hard_link(&exe, alias).is_ok());
    Ok(linked.unwrap_or_else(|| {
        log::warn!("建不了硬链接，守护进程只能和主进程同名");
        exe
    }))
}

fn detached(exe: &Path, role: &str, target: &[String]) -> std::io::Result<Child> {
    let start = |flags: u32| {
        Command::new(exe)
            .arg(role)
            .args(target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(flags)
            .spawn()
    };
    // 有的终端把子进程都圈在一个作业里，关掉时一起结束，要跳出来。作业不许跳的话会失败，只好留在里面
    start((DETACHED_PROCESS | CREATE_BREAKAWAY_FROM_JOB).0).or_else(|_| start(DETACHED_PROCESS.0))
}

/// 进程的创建时间，和进程号一起才能认准一个进程：进程号会重复使用。
fn born(process: HANDLE) -> windows::core::Result<u64> {
    let mut times = [FILETIME::default(); 4];
    let [created, exited, kernel, user] = &mut times;
    // SAFETY: 四个输出都有效
    unsafe { GetProcessTimes(process, created, exited, kernel, user) }?;
    Ok(u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime))
}

/// 命令行要的是不是守护进程。
pub struct Role {
    launch: bool,
    target: [String; 2],
}

impl Role {
    pub fn from_args() -> Option<Self> {
        let mut args = std::env::args().skip(1);
        let launch = match args.next()?.as_str() {
            LAUNCH => true,
            GUARD => false,
            _ => return None,
        };
        Some(Self {
            launch,
            target: [args.next()?, args.next()?],
        })
    }

    pub fn run(self) -> Result<()> {
        if self.launch {
            let guard = detached(&alias()?, GUARD, &self.target)?;
            std::process::exit(guard.id() as i32);
        }
        let [process, born] = &self.target;
        watch(process.parse()?, born.parse()?)
    }
}

fn watch(process: u32, created: u64) -> Result<()> {
    // SAFETY: 参数都有效；句柄留到进程结束
    let main = unsafe {
        // 注销和关机时按这个数从大到小结束进程，默认是 0x280：排在主进程后面、Explorer 前面
        SetProcessShutdownParameters(0x100, 0)?;
        WaitForSingleObject(lock()?, INFINITE);
        OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            process,
        )
    };
    listen::window(w!("MiniDockGuard"), Some(guard_proc))?;
    // 打不开，或者进程号已经归了别人，都说明主进程已经没了
    if let Ok(main) = main
        && born(main) == Ok(created)
    {
        while !listen::wait(Some(main), INFINITE) {}
    }
    recover()
}

/// 主进程没来得及恢复的话，替它恢复。
fn recover() -> Result<()> {
    // 正透视着的时候没了的话，别的窗口会一直是透明的框
    let _ = peek::stop();
    let record = Record::open()?;
    let Some(original) = record.load() else {
        return Ok(());
    };
    log::warn!("主进程没有恢复任务栏就没了，由守护进程恢复");
    let mut tries = 0;
    while !native::restore(original) {
        // Explorer 不在或者卡住的话，一直等到它回来
        tries += u32::from(native::explorer().is_some_and(native::responds));
        if tries == 60 {
            bail!("恢复不了任务栏，下次启动时再试");
        }
        listen::wait(None, 500);
    }
    record.clear();
    log::info!("任务栏已恢复");
    Ok(())
}

extern "system" fn guard_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // 返回之后随时会被结束
    if message == WM_ENDSESSION
        && wparam.0 != 0
        && let Err(error) = recover()
    {
        log::error!("{error:#}");
    }
    // SAFETY: 原样交给系统
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 退出码不是守护进程的进程号就算没起来() {
        // 中间进程出错时是 1，panic 时是 101，崩溃时是系统的错误码
        for code in [0, 1, 101, 0xC000_0005] {
            assert!(find(code).is_err(), "{code:#x}");
        }
        // 碰巧是别的程序的进程号
        let mut other = Command::new("cmd.exe")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        assert!(find(other.id()).is_err());
        other.kill().unwrap();
        other.wait().unwrap();
        // 自己和守护进程在同一个目录里
        let found = find(std::process::id()).unwrap();
        // SAFETY: 是上面刚打开的
        unsafe { CloseHandle(found) }.unwrap();
    }
}
