//! 在后台线程上通过无障碍接口读任务栏各个按钮的位置。
//!
//! 资源管理器忙的时候读一次会等很久，所以不能放在界面线程上。平时隔两秒看一眼；有窗口开关等动静时
//! （[`Scanner::nudge`]）密集地看一会儿，跟上任务栏自己的动画。

use std::{
    sync::{
        Arc, Mutex,
        mpsc::{self, RecvTimeoutError, Sender},
    },
    time::{Duration, Instant},
};

use windows::{
    Win32::{
        Foundation::{HWND, RECT},
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        },
        UI::Accessibility::*,
    },
    core::{Interface as _, Result},
};

use crate::{
    bars,
    layout::{Button, Role},
};

const IDLE: Duration = Duration::from_secs(2);
const BUSY: Duration = Duration::from_millis(50);
/// 有动静之后密集地看多久
const WINDOW: Duration = Duration::from_millis(500);
/// 资源管理器这么久不答复就放弃这一次（毫秒）
const PATIENCE: u32 = 800;

#[derive(Debug, Clone, PartialEq)]
pub struct Scan {
    pub bar: isize,
    pub rect: RECT,
    pub scale: f32,
    pub buttons: Vec<Button>,
}

pub struct Scanner {
    nudge: Sender<()>,
    latest: Arc<Mutex<Vec<Scan>>>,
}

impl Scanner {
    /// 有变化时调用 `changed`（在后台线程上）。
    pub fn start(changed: impl Fn() + Send + 'static) -> Self {
        let (nudge, inbox) = mpsc::channel();
        let latest = Arc::new(Mutex::new(Vec::new()));
        let shared = latest.clone();
        std::thread::spawn(move || {
            // SAFETY: 本线程只初始化一次，和进程一样长命
            let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            let mut reader = None;
            let mut busy = Instant::now() + WINDOW;
            loop {
                if reader.is_none() {
                    reader = Reader::new()
                        .inspect_err(|error| crate::log(format_args!("无障碍接口不可用：{error}")))
                        .ok();
                }
                let began = Instant::now();
                let scans = reader.as_mut().map(Reader::scan).unwrap_or_default();
                let took = began.elapsed();
                if *shared.lock().unwrap() != scans {
                    crate::log(format_args!("位置有变化，读了 {took:?}：{scans:?}"));
                    *shared.lock().unwrap() = scans;
                    busy = busy.max(Instant::now() + WINDOW);
                    changed();
                }
                let wait = if Instant::now() < busy { BUSY } else { IDLE };
                match inbox.recv_timeout(wait) {
                    Ok(()) => {
                        while inbox.try_recv().is_ok() {}
                        busy = Instant::now() + WINDOW;
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
        });
        Self { nudge, latest }
    }

    /// 桌面上有动静，任务栏多半要变。
    pub fn nudge(&self) {
        let _ = self.nudge.send(());
    }

    pub fn latest(&self) -> Vec<Scan> {
        self.latest.lock().unwrap().clone()
    }
}

struct Reader {
    automation: IUIAutomation,
    wanted: IUIAutomationCacheRequest,
    everything: IUIAutomationCondition,
    is_frame: IUIAutomationCondition,
    /// 各任务栏里装按钮的那一层，找起来慢，记着
    frames: Vec<(isize, IUIAutomationElement)>,
}

impl Reader {
    fn new() -> Result<Self> {
        // SAFETY: COM 已在本线程初始化，参数都有效
        unsafe {
            let automation: IUIAutomation =
                CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
            if let Ok(limits) = automation.cast::<IUIAutomation2>() {
                limits.SetConnectionTimeout(PATIENCE)?;
                limits.SetTransactionTimeout(PATIENCE)?;
            }
            let wanted = automation.CreateCacheRequest()?;
            // 装按钮的那一层不算控件，默认的视图里没有它
            wanted.SetTreeFilter(&automation.RawViewCondition()?)?;
            for property in [
                UIA_BoundingRectanglePropertyId,
                UIA_AutomationIdPropertyId,
                UIA_ClassNamePropertyId,
            ] {
                wanted.AddProperty(property)?;
            }
            Ok(Self {
                everything: automation.CreateTrueCondition()?,
                is_frame: automation.CreatePropertyCondition(
                    UIA_AutomationIdPropertyId,
                    &"TaskbarFrameRepeater".into(),
                )?,
                automation,
                wanted,
                frames: Vec::new(),
            })
        }
    }

    fn scan(&mut self) -> Vec<Scan> {
        let bars = bars::find();
        self.frames
            .retain(|(bar, _)| bars.iter().any(|b| b.0 as isize == *bar));
        let scan = |bar: HWND| {
            let rect = bars::rect(bar);
            let buttons = self.read(bar, rect).unwrap_or_else(|error| {
                crate::log(format_args!("读不到任务栏 {bar:?} 的按钮：{error}"));
                self.frames.retain(|(known, _)| *known != bar.0 as isize);
                Vec::new()
            });
            Scan {
                bar: bar.0 as isize,
                rect,
                scale: bars::scale(bar),
                buttons,
            }
        };
        bars.into_iter().map(scan).collect()
    }

    fn read(&mut self, bar: HWND, rect: RECT) -> Result<Vec<Button>> {
        let key = bar.0 as isize;
        // SAFETY: 都是本线程建的对象；窗口或元素没了会返回错误
        unsafe {
            let frame = match self.frames.iter().find(|(known, _)| *known == key) {
                Some((_, frame)) => frame.clone(),
                None => {
                    let root = self.automation.ElementFromHandle(bar)?;
                    let frame = root.FindFirstBuildCache(
                        TreeScope_Descendants,
                        &self.is_frame,
                        &self.wanted,
                    )?;
                    self.frames.push((key, frame.clone()));
                    frame
                }
            };
            let found =
                frame.FindAllBuildCache(TreeScope_Children, &self.everything, &self.wanted)?;
            let mut buttons = Vec::new();
            for index in 0..found.Length()? {
                let element = found.GetElement(index)?;
                let place = element.CachedBoundingRectangle()?;
                // 收起来的元素没有位置
                if place.right <= place.left || place.bottom <= place.top {
                    continue;
                }
                let role = if element.CachedAutomationId()? == "StartButton" {
                    Role::Start
                } else if element
                    .CachedClassName()?
                    .to_string()
                    .starts_with("SystemTray.")
                {
                    Role::Tray
                } else {
                    Role::Other
                };
                buttons.push(Button {
                    left: (place.left - rect.left).max(0),
                    right: (place.right - rect.left).min(rect.right - rect.left),
                    role,
                });
            }
            // 一个按钮都没读到时不加：那要当成读不到，不能只剩下小组件
            if !buttons.is_empty() {
                let widgets = bars::widgets(rect).into_iter();
                buttons.extend(widgets.map(|(left, right)| Button {
                    left: left - rect.left,
                    right: right - rect.left,
                    role: Role::Other,
                }));
            }
            Ok(buttons)
        }
    }
}
