//! 正在放音乐或视频的程序：放着还是停着，能不能换上一首、下一首。
//!
//! 用的是系统的媒体会话，按键盘上的播放键时控制的也是它，所以只认接入了它的程序。任务栏预览上那排按钮是另一套：由程序
//! 自己发给任务栏，晚启动的收不到。
//!
//! 全部由系统通知驱动，没有轮询。查询要跨进程，所以单独放在一个线程。

use std::path::Path;

use anyhow::Result;
use flume::{Receiver, Sender};
use windows::{
    Foundation::TypedEventHandler,
    Media::Control::{
        GlobalSystemMediaTransportControlsSession as Session,
        GlobalSystemMediaTransportControlsSessionManager as Manager,
        GlobalSystemMediaTransportControlsSessionPlaybackStatus as PlaybackStatus,
    },
    Win32::{
        Foundation::HWND,
        System::Com::{COINIT_MULTITHREADED, CoInitializeEx},
    },
};

use super::shell::{self, App, Event};

/// 一个程序的播放状态。
#[derive(Debug, Clone, PartialEq)]
pub struct Media {
    /// 程序报的名字，可能是 AUMID，也可能是 exe 的文件名
    source: String,
    pub playing: bool,
    /// 现在能按的
    pub enabled: Vec<Control>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Previous,
    /// 播放或暂停
    Toggle,
    Next,
}

impl Control {
    pub const ALL: [Self; 3] = [Self::Previous, Self::Toggle, Self::Next];
}

impl Media {
    /// `all` 里属于 `app` 的那个。同一个程序报了几个的话，正在放的优先。
    pub fn of<'a>(app: &App, all: &'a [Self]) -> Option<&'a Self> {
        if all.is_empty() {
            return None;
        }
        // 有的程序给窗口起的名字和报给系统的不一样，再拿 exe 的名字试试
        let program = app
            .windows
            .first()
            .and_then(|window| shell::program(HWND(*window as *mut _)));
        let names = [Some(app.id.clone()), program];
        let names: Vec<String> = names.iter().flatten().map(|id| name(id)).collect();
        let theirs = all
            .iter()
            .filter(|media| names.contains(&name(&media.source)));
        theirs.max_by_key(|media| media.playing)
    }
}

/// AUMID 原样，exe 的路径只留文件名，去掉扩展名，不分大小写。
fn name(id: &str) -> String {
    let id = id.to_lowercase();
    match id.strip_suffix(".exe") {
        Some(path) => {
            let file = Path::new(path).file_name();
            file.map_or_else(
                || path.to_owned(),
                |file| file.to_string_lossy().into_owned(),
            )
        }
        None => id,
    }
}

enum Request {
    /// 有程序开始或不再报播放状态了
    Sessions,
    /// 其中一个变了
    Playback,
    Press(String, Control),
}

/// 给媒体线程发指令的句柄。
pub struct Player(Sender<Request>);

impl Player {
    pub fn start(events: Sender<Event>) -> Result<Self> {
        let (requests, inbox) = flume::unbounded();
        let notify = requests.clone();
        std::thread::Builder::new()
            .name("media".into())
            .spawn(move || {
                if let Err(error) = run(&inbox, notify, &events) {
                    log::warn!("取不到各程序的播放状态，窗口预览上没有播放按钮：{error}");
                }
            })?;
        Ok(Self(requests))
    }

    pub fn press(&self, media: &Media, control: Control) {
        // 线程没起来的话没人收，忽略
        let _ = self.0.send(Request::Press(media.source.clone(), control));
    }
}

fn run(
    inbox: &Receiver<Request>,
    notify: Sender<Request>,
    events: &Sender<Event>,
) -> windows::core::Result<()> {
    // SAFETY: 本线程自己的 COM 初始化，持续到进程退出
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()?;
    let manager = Manager::RequestAsync()?.join()?;
    let changed = notify.clone();
    manager.SessionsChanged(&TypedEventHandler::new(move |_, _| {
        let _ = changed.send(Request::Sessions);
        Ok(())
    }))?;

    let mut watched = watch(&manager, &notify)?;
    let mut last = Vec::new();
    loop {
        let media: Vec<Media> = watched.iter().filter_map(Watched::read).collect();
        if media != last {
            log::debug!("播放状态 {media:?}");
            last.clone_from(&media);
            if events.send(Event::Media(media)).is_err() {
                return Ok(());
            }
        }
        match inbox.recv() {
            Ok(Request::Sessions) => watched = watch(&manager, &notify)?,
            Ok(Request::Playback) => {}
            Ok(Request::Press(source, control)) => press(&watched, &source, control),
            Err(_) => return Ok(()),
        }
    }
}

fn watch(manager: &Manager, notify: &Sender<Request>) -> windows::core::Result<Vec<Watched>> {
    let sessions = manager.GetSessions()?.into_iter();
    // 刚好在这时退出的程序会出错，跳过
    Ok(sessions
        .filter_map(|session| Watched::new(session, notify.clone()).ok())
        .collect())
}

fn press(watched: &[Watched], source: &str, control: Control) {
    let theirs = watched.iter().filter(|watched| watched.source == source);
    let target = theirs.max_by_key(|watched| watched.read().is_some_and(|media| media.playing));
    let Some(Watched { session, .. }) = target else {
        return;
    };
    log::debug!("让 {source} {control:?}");
    // 不等它做完：变了会有通知，卡住的程序也不会拖住别的
    let sent = match control {
        Control::Previous => session.TrySkipPreviousAsync(),
        Control::Toggle => session.TryTogglePlayPauseAsync(),
        Control::Next => session.TrySkipNextAsync(),
    };
    if let Err(error) = sent {
        log::warn!("{source} 没有响应 {control:?}：{error}");
    }
}

/// 丢弃时退订。
struct Watched {
    session: Session,
    source: String,
    token: i64,
}

impl Watched {
    fn new(session: Session, notify: Sender<Request>) -> windows::core::Result<Self> {
        let source = session.SourceAppUserModelId()?.to_string();
        let token = session.PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
            let _ = notify.send(Request::Playback);
            Ok(())
        }))?;
        Ok(Self {
            session,
            source,
            token,
        })
    }

    fn read(&self) -> Option<Media> {
        let read = || {
            let info = self.session.GetPlaybackInfo()?;
            let controls = info.Controls()?;
            let mut enabled = Vec::new();
            for control in Control::ALL {
                let works = match control {
                    Control::Previous => controls.IsPreviousEnabled()?,
                    Control::Toggle => {
                        controls.IsPlayPauseToggleEnabled()?
                            || controls.IsPlayEnabled()?
                            || controls.IsPauseEnabled()?
                    }
                    Control::Next => controls.IsNextEnabled()?,
                };
                if works {
                    enabled.push(control);
                }
            }
            windows::core::Result::Ok(Media {
                source: self.source.clone(),
                // 换到下一首的途中不算停，免得按钮闪一下
                playing: matches!(
                    info.PlaybackStatus()?,
                    PlaybackStatus::Playing | PlaybackStatus::Changing
                ),
                enabled,
            })
        };
        // 程序刚退出时会读不到，随后就有 `Sessions`
        read().ok()
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        let _ = self.session.RemovePlaybackInfoChanged(self.token);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn media(source: &str, playing: bool) -> Media {
        Media {
            source: source.into(),
            playing,
            enabled: Control::ALL.to_vec(),
        }
    }

    fn app(id: &str) -> App {
        App {
            id: id.into(),
            windows: Vec::new(),
            icons: Default::default(),
        }
    }

    #[test]
    fn 认得出是哪个应用在放() {
        let all = [
            media("Chrome", false),
            media("cloudmusic.exe", true),
            media("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify", false),
        ];
        let found = |id: &str| Media::of(&app(id), &all).map(|media| media.source.as_str());
        assert_eq!(found("chrome"), Some("Chrome"));
        assert_eq!(found(r"c:\program files\google\chrome.exe"), Some("Chrome"));
        assert_eq!(found(r"d:\网易\cloudmusic.exe"), Some("cloudmusic.exe"));
        let spotify = "spotifyab.spotifymusic_zpdnekdrzrea0!spotify";
        assert_eq!(found(spotify), Some(all[2].source.as_str()));
        assert_eq!(found(r"d:\music.exe"), None);
        assert_eq!(found("msedge"), None);
    }

    #[test]
    fn 同一个应用有几个时选正在放的() {
        let all = [media("a.exe", false), media("A", true), media("a", false)];
        assert_eq!(Media::of(&app("a"), &all), Some(&all[1]));
        assert_eq!(Media::of(&app("a"), &all[2..]), Some(&all[2]));
        assert_eq!(Media::of(&app("a"), &[]), None);
    }
}
