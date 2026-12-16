//! 隐藏原生任务栏，退出时恢复。
//!
//! 光把窗口藏起来，它占的地方还空着，所以同时打开系统的“自动隐藏任务栏”，让 Explorer 把地方让出来。这个
//! 开关会写进注册表，重启后还在，因此动手之前先把用户原来的设置存到文件里，并确认守护进程已经就位；
//! 缺了哪样都不藏。
//!
//! 活都在自己的线程上做：Explorer 卡住时不能连累界面。

pub mod guard;
mod native;

use std::cell::{Cell, RefCell};

use anyhow::{Context as _, Result};
use flume::Sender;
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::Threading::INFINITE,
        UI::{
            Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
            WindowsAndMessaging::*,
        },
    },
    core::w,
};

use super::listen;
use guard::Guard;
use native::Record;

pub use native::{explorer, is_taskbar, process, responds};

/// 要不要藏，wParam 是真假
const SET_HIDDEN: u32 = WM_APP + 1;

/// 管着原生任务栏的显隐。丢弃时恢复成接手之前的样子。
pub struct Taskbar {
    window: HWND,
    /// 上次要求的，还没要求过时为空
    hidden: Option<bool>,
}

impl Taskbar {
    pub fn new() -> Result<Self> {
        let (ready, started) = flume::bounded(1);
        std::thread::Builder::new()
            .name("taskbar".into())
            .spawn(move || run(&ready))?;
        let window = started.recv().context("任务栏线程启动失败")??;
        Ok(Self {
            window: HWND(window as _),
            hidden: None,
        })
    }

    pub fn set_hidden(&mut self, hidden: bool) {
        let Some(before) = self.hidden.replace(hidden) else {
            // 第一次等它做完，dock 一出来就能按新的工作区摆放
            return self.send(hidden, 2000);
        };
        if before != hidden {
            // SAFETY: 只是投递消息
            let posted = unsafe {
                PostMessageW(
                    Some(self.window),
                    SET_HIDDEN,
                    WPARAM(hidden as usize),
                    LPARAM(0),
                )
            };
            if let Err(error) = posted {
                log::error!("任务栏线程没有响应：{error}");
            }
        }
    }

    /// 等到做完，最多等 `patience` 毫秒。等待期间照样处理别的线程发来的消息：Explorer 改工作区时要挨个通知
    /// 各个窗口，其中就有我们的，不处理就互相卡住了。
    fn send(&self, hidden: bool, patience: u32) {
        // SAFETY: 消息不带指针
        let done = unsafe {
            SendMessageTimeoutW(
                self.window,
                SET_HIDDEN,
                WPARAM(hidden as usize),
                LPARAM(0),
                SMTO_NORMAL,
                patience,
                None,
            )
        };
        if done.0 == 0 {
            log::warn!("任务栏还没处理完，先不等了");
        }
    }
}

impl Drop for Taskbar {
    fn drop(&mut self) {
        // 没等到也不要紧，守护进程会接着做
        self.send(false, 3000);
    }
}

thread_local! {
    static HIDDEN: Cell<bool> = const { Cell::new(false) };
    /// 正在注销或关机
    static LEAVING: Cell<bool> = const { Cell::new(false) };
    /// [`Keeper::settle`] 进行途中又有了变化，做完要再来一遍
    static AGAIN: Cell<bool> = const { Cell::new(false) };
    static RETRY: Cell<usize> = const { Cell::new(0) };
    static KEEPER: RefCell<Option<Keeper>> = const { RefCell::new(None) };
}

struct Keeper {
    record: Record,
    /// 用户原来有没有开自动隐藏，和 `record` 里存的一致。还没接手时为空
    original: Option<bool>,
    guard: Guard,
    /// 盯着 Explorer 有没有把窗口显示出来
    hook: HWINEVENTHOOK,
    /// 钩子盯着的 Explorer 进程
    explorer: u32,
    /// 打不开自动隐藏，可能是组织策略不许改
    refused: bool,
}

fn run(ready: &Sender<Result<isize>>) {
    if let Err(error) = start(ready) {
        let _ = ready.send(Err(error));
        return;
    }
    loop {
        let guard = KEEPER.with_borrow(|keeper| keeper.as_ref().and_then(|k| k.guard.handle()));
        if listen::wait(guard, INFINITE) {
            KEEPER.with_borrow_mut(|keeper| {
                if let Some(keeper) = keeper
                    && let Err(error) = keeper.on_guard()
                {
                    give_up(&error);
                }
            });
            settle();
        }
    }
}

fn start(ready: &Sender<Result<isize>>) -> Result<()> {
    KEEPER.set(Some(Keeper {
        record: Record::open()?,
        original: None,
        guard: Guard::new()?,
        hook: HWINEVENTHOOK::default(),
        explorer: 0,
        refused: false,
    }));
    let window = listen::window(w!("MiniDockTaskbar"), Some(window_proc))?;
    let _ = ready.send(Ok(window.0 as isize));
    Ok(())
}

/// 没有守护进程就不能藏：我们要是被强杀，用户就没有任务栏了。
fn give_up(error: &anyhow::Error) {
    log::error!("不隐藏任务栏了：{error:#}");
    HIDDEN.set(false);
}

/// 让任务栏变成该有的样子。已经是了就什么都不做，所以有任何风吹草动都可以调。
fn settle() {
    KEEPER.with(|keeper| match keeper.try_borrow_mut() {
        Ok(mut keeper) => {
            while let Some(keeper) = keeper.as_mut() {
                AGAIN.set(false);
                if let Err(error) = keeper.settle() {
                    give_up(&error);
                    AGAIN.set(true);
                }
                if !AGAIN.get() {
                    break;
                }
            }
        }
        // 等 Explorer 答复时会收到别的消息，其中就有我们自己引起的工作区变化
        Err(_) => AGAIN.set(true),
    });
}

/// Explorer 没空理我们，过一会儿再来。
fn retry_later() {
    // SAFETY: 不带窗口的线程定时器，到点后派发给 on_retry；传入旧编号表示重新计时
    RETRY.set(unsafe { SetTimer(None, RETRY.get(), 1000, Some(on_retry)) });
}

extern "system" fn on_retry(_: HWND, _: u32, _: usize, _: u32) {
    // SAFETY: 是本线程的定时器
    let _ = unsafe { KillTimer(None, RETRY.take()) };
    settle();
}

impl Keeper {
    fn settle(&mut self) -> Result<()> {
        if !HIDDEN.get() || LEAVING.get() {
            self.restore();
            return Ok(());
        }
        // Explorer 不在就等它起来后的广播
        let Some(taskbar) = native::explorer() else {
            return Ok(());
        };
        // 等守护进程起来的时候照样收消息，可能又说不要藏了，那就从头再看
        if !self.guard.ensure()? || AGAIN.get() {
            return Ok(());
        }
        let Some(auto_hide) = native::auto_hide(taskbar) else {
            retry_later();
            return Ok(());
        };
        // 上次没来得及恢复的话，文件里是当时存下的。要等上一个守护进程走了再看：它恢复完会删掉
        let recorded = self.original.or_else(|| self.record.load());
        let original = native::original(recorded, auto_hide);
        if recorded != Some(original) {
            self.record.save(original)?;
            log::info!("用户原来的自动隐藏={original}");
        }
        self.original = Some(original);
        self.watch(native::process(taskbar));
        if !auto_hide && !self.refused {
            native::set_auto_hide(true);
            match native::auto_hide(taskbar) {
                Some(true) => {}
                Some(false) => {
                    log::error!("打不开任务栏的自动隐藏，它占的地方让不出来");
                    self.refused = true;
                }
                None => retry_later(),
            }
        }
        for window in native::all() {
            native::hide(window);
        }
        Ok(())
    }

    fn restore(&mut self) {
        self.refused = false;
        self.watch(0);
        let Some(original) = self.original.or_else(|| self.record.load()) else {
            return;
        };
        // Explorer 不在就等它起来后的广播
        if native::explorer().is_none() {
            return;
        }
        if native::restore(original) {
            self.record.clear();
            self.original = None;
            log::info!("任务栏已恢复");
        } else {
            log::warn!("任务栏还没恢复好，稍后再试");
            retry_later();
        }
    }

    /// 守护进程有动静了。
    fn on_guard(&mut self) -> Result<()> {
        if self.original.is_some() {
            // 没有守护进程的时候不能让任务栏藏着：有人按名字一起结束两个进程的话，我们随后就没了
            self.restore();
        }
        self.guard.signaled()
    }

    /// 盯住这个 Explorer，0 表示不盯。开始菜单、通知、屏幕变化都会让它把任务栏重新显示出来。
    fn watch(&mut self, explorer: u32) {
        if self.explorer == explorer {
            return;
        }
        self.explorer = explorer;
        self.refused = false;
        // SAFETY: 钩子是本线程装的；回调由本线程的消息循环派发
        unsafe {
            if !self.hook.is_invalid() {
                let _ = UnhookWinEvent(std::mem::take(&mut self.hook));
            }
            if explorer != 0 {
                self.hook = SetWinEventHook(
                    EVENT_OBJECT_SHOW,
                    EVENT_OBJECT_SHOW,
                    None,
                    Some(on_show),
                    explorer,
                    0,
                    WINEVENT_OUTOFCONTEXT,
                );
            }
        }
    }
}

extern "system" fn on_show(
    _: HWINEVENTHOOK,
    _: u32,
    window: HWND,
    object: i32,
    child: i32,
    _: u32,
    _: u32,
) {
    let is_window = object == OBJID_WINDOW.0 && child == 0;
    if is_window && HIDDEN.get() && !LEAVING.get() && native::is_taskbar(window) {
        log::debug!("Explorer 把任务栏 {window:?} 显示出来了");
        native::hide(window);
    }
}

extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        SET_HIDDEN => {
            HIDDEN.set(wparam.0 != 0);
            settle();
            return LRESULT(0);
        }
        // 界面收到 WM_ENDSESSION 就直接结束进程，所以系统一问就先恢复；又不关机了再藏回去
        WM_QUERYENDSESSION => {
            LEAVING.set(true);
            settle();
            return LRESULT(1);
        }
        WM_ENDSESSION if wparam.0 == 0 => {
            LEAVING.set(false);
            settle();
        }
        // Explorer 重启了。托盘线程启动时也会冒充它广播一次，多做一遍没有坏处
        _ if message == super::taskbar_created() => settle(),
        // 用户在系统设置里关了自动隐藏、屏幕有增减
        WM_DISPLAYCHANGE => settle(),
        WM_SETTINGCHANGE if wparam.0 as u32 == SPI_SETWORKAREA.0 => settle(),
        _ => {}
    }
    // SAFETY: 原样交给系统
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}
