//! 守护进程：主进程一没，不管是怎么没的，就把任务栏恢复。和主进程是同一个 exe，靠命令行参数区分，不加载界面。
//!
//! 要防着有人把它和主进程一起杀掉，那样就没人恢复了：
//! - 不能是主进程的子进程，否则“结束进程树”会带上它。所以主进程先起一个中间进程，由它起真正的守护进程，再用
//!   退出码把进程号带回来。
//! - 不能和主进程同名，否则按名字结束程序会带上它。见 [`alias`]。

use std::{
    os::windows::process::CommandExt as _,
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
use crate::win::{self, listen};

/// 中间进程和守护进程的第一个参数，后面都跟着主进程的进程号和创建时间
const LAUNCH: &str = "--guard-launch";
const GUARD: &str = "--guard";

/// 守护进程活不过这么久，说明有东西拦着它，重起也没用
const TOO_SHORT: Duration = Duration::from_secs(3);

/// 主进程手里的守护进程。
pub struct Guard {
    /// 守护进程从头到尾占着，用来等上一个实例的忙完
    lock: HANDLE,
    state: State,
}

enum State {
    Absent,
    /// 上一个实例的守护进程还在，正在恢复任务栏
    Previous,
    Running(HANDLE, Instant),
}

impl Guard {
    pub fn new() -> Result<Self> {
        Ok(Self {
            lock: lock()?,
            state: State::Absent,
        })
    }

    /// 没有守护进程就起一个。上一个实例的还没忙完时返回假，等 [`Self::handle`] 有动静再来。
    pub fn ensure(&mut self) -> Result<bool> {
        if let State::Running(..) = self.state {
            return Ok(true);
        }
        // SAFETY: 句柄一直有效
        match unsafe { WaitForSingleObject(self.lock, 0) } {
            WAIT_TIMEOUT => {
                self.state = State::Previous;
                return Ok(false);
            }
            WAIT_OBJECT_0 | WAIT_ABANDONED => self.release(),
            _ => return Err(windows::core::Error::from_thread().into()),
        }
        self.state = State::Running(spawn()?, Instant::now());
        Ok(true)
    }

    /// 消息循环要等的句柄。
    pub fn handle(&self) -> Option<HANDLE> {
        match self.state {
            State::Absent => None,
            State::Previous => Some(self.lock),
            State::Running(process, _) => Some(process),
        }
    }

    /// [`Self::handle`] 有动静了。守护进程刚起来就没了时返回错误。
    pub fn signaled(&mut self) -> Result<()> {
        match std::mem::replace(&mut self.state, State::Absent) {
            State::Absent => {}
            // 等到了就归我们占着，让出来给新的守护进程
            State::Previous => self.release(),
            State::Running(process, since) => {
                // SAFETY: 是自己打开的，之后不再用
                let _ = unsafe { CloseHandle(process) };
                log::warn!("守护进程没了");
                ensure!(since.elapsed() > TOO_SHORT, "守护进程刚起来就没了");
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

/// 起一个守着本进程的守护进程。
fn spawn() -> Result<HANDLE> {
    // SAFETY: 当前进程的伪句柄一直有效
    let born = born(unsafe { GetCurrentProcess() }).context("查不到自己的创建时间")?;
    let target = [std::process::id().to_string(), born.to_string()];
    let launched = detached(&std::env::current_exe()?, LAUNCH, &target)?.wait()?;
    let process = launched.code().unwrap_or_default() as u32;
    ensure!(process != 0, "守护进程没有起来");
    // SAFETY: 句柄由 Guard 收着
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, process) };
    log::info!("守护进程是 {process}");
    handle.context("守护进程一起来就没了")
}

/// 给自己的 exe 另起一个名字。用硬链接而不是拷贝，版本不会对不上；建不了（比如目录不让写）就还用原来的名字。
fn alias() -> std::io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let alias = exe.with_file_name("mini-dock-guard.exe");
    // 上次留下的可能是旧版本
    let _ = std::fs::remove_file(&alias);
    match std::fs::hard_link(&exe, &alias) {
        Ok(()) => Ok(alias),
        Err(error) => {
            log::warn!("守护进程只能和主进程同名：{error}");
            Ok(exe)
        }
    }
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
    let record = Record::open()?;
    let Some(original) = record.load() else {
        return Ok(());
    };
    log::warn!("主进程没有恢复任务栏就没了，由守护进程恢复");
    let mut tries = 0;
    while !native::restore(original) {
        // Explorer 也不在的话一直等到它回来
        tries += u32::from(native::explorer().is_some());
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
