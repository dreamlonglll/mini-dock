//! 开始菜单有没有打开。

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use windows::Win32::{
    Graphics::Gdi::HMONITOR,
    System::Com::{CLSCTX_ALL, CoCreateInstance},
    UI::Shell::{
        AppVisibility, IAppVisibility, IAppVisibilityEvents, IAppVisibilityEvents_Impl,
        MONITOR_APP_VISIBILITY,
    },
};
use windows::core::{BOOL, Result, implement};

use super::{Change, Waker};

pub struct Launcher {
    waker: Waker,
    /// 连着 Explorer，它重启后要重新连。后一个是订阅的编号
    source: Option<(IAppVisibility, u32)>,
    /// 由系统的通知更新
    open: Arc<AtomicBool>,
}

impl Launcher {
    pub fn new(waker: Waker) -> Self {
        let mut launcher = Self {
            waker,
            source: None,
            open: Arc::default(),
        };
        launcher.reconnect();
        launcher
    }

    pub fn is_lost(&self) -> bool {
        self.source.is_none()
    }

    pub fn reconnect(&mut self) {
        if let Some((source, subscription)) = self.source.take() {
            // SAFETY: 编号是它自己给的
            let _ = unsafe { source.Unadvise(subscription) };
        }
        let connect = || -> Result<(IAppVisibility, u32)> {
            let listener: IAppVisibilityEvents = Listener(self.waker, self.open.clone()).into();
            // SAFETY: 标准的 COM 调用，本线程已初始化 COM；回调对象由系统那边持有引用
            unsafe {
                let source: IAppVisibility = CoCreateInstance(&AppVisibility, None, CLSCTX_ALL)?;
                let subscription = source.Advise(&listener)?;
                let open = source.IsLauncherVisible()?.as_bool();
                self.open.store(open, Ordering::Relaxed);
                Ok((source, subscription))
            }
        };
        self.source = connect()
            .inspect_err(|error| log::warn!("暂时不知道开始菜单有没有打开：{error}"))
            .ok();
    }

    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::Relaxed)
    }
}

/// 系统在它自己的线程上调用，只管叫醒我们。
#[implement(IAppVisibilityEvents)]
struct Listener(Waker, Arc<AtomicBool>);

impl IAppVisibilityEvents_Impl for Listener_Impl {
    fn AppVisibilityOnMonitorChanged(
        &self,
        _: HMONITOR,
        _: MONITOR_APP_VISIBILITY,
        _: MONITOR_APP_VISIBILITY,
    ) -> Result<()> {
        Ok(())
    }

    fn LauncherVisibilityChange(&self, open: BOOL) -> Result<()> {
        self.1.store(open.as_bool(), Ordering::Relaxed);
        self.0.wake(Change::StartMenu);
        Ok(())
    }
}
