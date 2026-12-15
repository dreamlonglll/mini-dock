//! 通知区域里有哪些图标。

use std::{
    mem,
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::RenderImage;
use image::{Frame, RgbaImage};
use windows::{
    Win32::{
        Foundation::{HWND, RECT},
        UI::{
            Shell::{NIM_ADD, NOTIFYICON_VERSION_4},
            WindowsAndMessaging::HICON,
        },
    },
    core::GUID,
};

use super::{
    TrayIcon,
    mouse::Contact,
    settings::{self, Settings},
    wire::{Name, Notify},
};
use crate::win::shell;

/// 是不是系统自己的图标：音量、网络、电源、位置、麦克风等。dock 另外画了，Explorer 的通知区域也不收它们。
/// 同一系列里的其他图标，比如安全删除硬件，照常显示。
pub fn is_built_in(name: &Name) -> bool {
    const FAMILY: u128 = 0x7820ae00_23e3_4229_82c1_e41cb67d5b9c;
    const MEMBERS: [u128; 8] = [0x73, 0x74, 0x75, 0x76, 0x77, 0x79, 0x80, 0x82];
    name.guid.is_some_and(|guid| {
        let mut members = MEMBERS.iter().map(|member| FAMILY | member << 96);
        members.any(|member| guid == GUID::from_u128(member))
    })
}

/// 刚登记的这段时间里，程序常常还要补上提示、换成合适的图，不算变化
const SETTLING: Duration = Duration::from_secs(2);
/// 请程序重新登记，它删掉图标之后，最多等这么久加回来
const GRACE: Duration = Duration::from_secs(1);

/// 程序登记图标时说的话，我们听全了没有。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Record {
    #[default]
    Complete,
    /// 没听全，比如不知道它的回调消息，点了也没反应。要请程序重新登记一次
    Partial,
    /// 什么时候请过了，它还没有重新登记，也许永远不会
    Asked(Instant),
}

/// 图标的一项内容，程序说过些什么。
#[derive(Debug, Clone, Copy, Default)]
struct Told {
    /// 上次说的时刻
    at: Option<Instant>,
    /// 登记之后变过
    varied: bool,
}

impl Told {
    fn hear(&mut self, changed: bool) {
        self.at = Some(Instant::now());
        self.varied |= changed;
    }

    /// 从 `since` 起没再说过。
    fn is_silent(&self, since: Instant) -> bool {
        self.at.is_none_or(|at| at < since)
    }
}

#[derive(Default)]
struct Icon {
    id: u32,
    name: Name,
    exe: String,
    /// 不知道时为空：添加那一次漏掉了，后来又没再提
    callback: Option<u32>,
    version: u32,
    image: Option<Arc<RenderImage>>,
    /// `image` 是从哪个句柄来的，别的图标可能说要借用它
    handle: HICON,
    tip: String,
    show_tip: bool,
    hidden: bool,
    anchor: Option<RECT>,
    /// 程序删掉了它，过了这个时刻就在下次 [`Area::list`] 时拿走。很多程序更新图标是删掉再加回来，加回来时还是同一个
    removed: Option<Instant>,
    record: Record,
    /// 第一次添加、最近一次添加的时刻
    born: Option<Instant>,
    added: Option<Instant>,
    /// 图和显隐
    looks: Told,
    /// 提示
    words: Told,
    /// 没守住最前面的时候，主人最忙的一次用了多少 CPU 周期
    busiest: u64,
    /// 收下了它的 Explorer 的任务栏窗口。Explorer 重启后窗口就换了，不会再认识它
    holder: HWND,
    /// 它确实还在 `holder` 那里。没守住的时候程序可能把它删了，要重新问
    verified: bool,
}

impl Icon {
    /// 版本 4 的程序默认自己画提示，除非声明了要标准提示。
    fn draws_tip(&self) -> bool {
        self.version >= NOTIFYICON_VERSION_4 && !self.show_tip
    }
}

#[derive(Default)]
pub struct Area {
    /// 按先来后到
    icons: Vec<Icon>,
    last_id: u32,
}

impl Area {
    /// 没被删掉的。
    fn present(&self) -> impl Iterator<Item = &Icon> {
        self.icons.iter().filter(|icon| icon.removed.is_none())
    }

    fn present_mut(&mut self) -> impl Iterator<Item = &mut Icon> {
        let icons = self.icons.iter_mut();
        icons.filter(|icon| icon.removed.is_none())
    }

    fn find(&self, name: &Name) -> Option<&Icon> {
        self.present().find(|icon| name.refers_to(&icon.name))
    }

    pub fn contains(&self, name: &Name) -> bool {
        self.find(name).is_some()
    }

    /// 有这个图标，而且程序登记的内容都收到了。
    pub fn is_complete(&self, name: &Name) -> bool {
        let icon = self.find(name);
        icon.is_some_and(|icon| icon.record == Record::Complete)
    }

    /// 图标在屏幕上的位置，没被操作过就不知道。
    pub fn anchor(&self, name: &Name) -> Option<RECT> {
        self.find(name)?.anchor
    }

    /// 放进一个新图标，`image` 是从 `notify.icon` 转出来的。之前有同名的就接着用它的编号。`notify` 不是添加的话，
    /// 说明添加那一次漏掉了。
    pub fn add(&mut self, notify: &Notify, image: Option<RgbaImage>) {
        let old = self
            .icons
            .iter()
            .position(|icon| notify.name.refers_to(&icon.name));
        let index = old.unwrap_or_else(|| {
            self.last_id += 1;
            self.icons.push(Icon {
                id: self.last_id,
                ..Default::default()
            });
            self.icons.len() - 1
        });
        let now = Some(Instant::now());
        let complete = notify.action == NIM_ADD;
        let old = mem::take(&mut self.icons[index]);
        self.icons[index] = Icon {
            id: old.id,
            name: notify.name,
            exe: if notify.exe.is_empty() {
                shell::program(notify.name.owner).unwrap_or_default()
            } else {
                settings::expand(notify.exe.clone())
            },
            callback: complete.then_some(0),
            anchor: old.anchor,
            record: if complete {
                Record::Complete
            } else {
                Record::Partial
            },
            born: old.born.or(now),
            added: now,
            looks: old.looks,
            words: old.words,
            busiest: old.busiest,
            // 没给的项从头算。给了的先留着旧的，好知道变没变，像素没变的话图也还用原来那张
            image: old.image.filter(|_| notify.icon.is_some()),
            hidden: old.hidden && notify.hidden.is_some(),
            tip: notify.tip.as_ref().map(|_| old.tip).unwrap_or_default(),
            ..Default::default()
        };
        self.modify(notify, image);
    }

    /// 更新图标，没给的项维持原样。返回有没有这个图标。
    pub fn modify(&mut self, notify: &Notify, image: Option<RgbaImage>) -> bool {
        let borrowed = notify.icon.filter(|_| notify.shared).and_then(|handle| {
            let mut icons = self.present();
            icons.find(|icon| icon.handle == handle)?.image.clone()
        });
        let mut icons = self.present_mut();
        let Some(icon) = icons.find(|icon| notify.name.refers_to(&icon.name)) else {
            return false;
        };
        let settled = icon.born.is_some_and(|born| born.elapsed() > SETTLING);
        let before = (icon.image.clone(), icon.hidden);
        if let Some(handle) = notify.icon {
            if handle.is_invalid() {
                icon.image = None;
            } else if let Some(image) = image {
                icon.handle = handle;
                icon.image = Some(renew(icon.image.take(), image));
            } else if borrowed.is_some() {
                icon.handle = handle;
                icon.image = borrowed;
            }
        }
        icon.hidden = notify.hidden.unwrap_or(icon.hidden);
        if notify.icon.is_some() || notify.hidden.is_some() {
            let changed = before != (icon.image.clone(), icon.hidden);
            icon.looks.hear(settled && changed);
        }
        if let Some(tip) = &notify.tip {
            let tip = tip.replace("\r\n", "\n").replace('\r', "\n");
            let tip = tip.trim();
            icon.words.hear(settled && icon.tip != tip);
            icon.tip = tip.into();
        }
        icon.callback = notify.callback.or(icon.callback);
        // 这一项每次都算数，没带就是不要
        icon.show_tip = notify.show_tip;
        true
    }

    pub fn set_version(&mut self, name: &Name, version: u32) -> bool {
        self.update(name, |icon| icon.version = version)
    }

    /// 程序删掉了图标。刚请它重新登记的话，多半是要删掉再加回来，先留一会儿，免得界面上闪一下。
    pub fn remove(&mut self, name: &Name) -> bool {
        self.update(name, |icon| {
            let asked = matches!(icon.record, Record::Asked(at) if at.elapsed() < GRACE);
            let patience = if asked { GRACE } else { Duration::ZERO };
            icon.removed = Some(Instant::now() + patience);
        })
    }

    /// 删掉之后还留着的图标，最早的一个还要留多久。
    pub fn lingering(&self) -> Option<Duration> {
        let due = self.icons.iter().filter_map(|icon| icon.removed).min()?;
        Some(due.saturating_duration_since(Instant::now()))
    }

    /// 关于这个图标的消息有漏掉的。
    pub fn doubt(&mut self, name: &Name) {
        self.update(name, |icon| icon.record = Record::Partial);
    }

    /// 程序总是添加之后紧接着设版本。刚添加不久、还没有版本的，可能正好漏掉了后一半。
    pub fn doubt_recent(&mut self, age: Duration) {
        for icon in &mut self.icons {
            if icon.version == 0 && icon.added.is_some_and(|added| added.elapsed() < age) {
                icon.record = Record::Partial;
            }
        }
    }

    /// 没守住的时候，早就登记好的图标可能换了图或提示，那次更新没传到这里。哪些换了没处问，只能挑可疑的请程序重新
    /// 登记：从 `since` 起没再说过，而且主人在那期间干过活。`spent` 查主人用了多少 CPU 周期，不知道时为空。
    ///
    /// 变过的图标，多半又变了。从没变过的也可能正好是第一次变，比如刚连上 VPN；可是它们绝大多数一直都不会变，有的程序
    /// 还会当成 Explorer 重启了，把壁纸之类的也重新摆一遍。所以只在主人比以往都忙得多的时候请，请过几次就不会再请了。
    pub fn doubt_missed(&mut self, since: Instant, spent: impl Fn(HWND) -> Option<u64>) {
        for icon in self.present_mut() {
            let spent = spent(icon.name.owner);
            let told = [icon.looks, icon.words];
            let missed = if told.iter().any(|told| told.varied) {
                spent != Some(0) && told.iter().any(|told| told.varied && told.is_silent(since))
            } else {
                spent.is_some_and(|spent| spent / 4 > icon.busiest)
                    && told.iter().all(|told| told.is_silent(since))
            };
            if missed && icon.record == Record::Complete {
                icon.record = Record::Partial;
            }
            icon.busiest = icon.busiest.max(spent.unwrap_or_default());
        }
    }

    pub fn is_doubtful(&self) -> bool {
        self.present().any(|icon| icon.record == Record::Partial)
    }

    /// 内容没收全的图标的主人，不重复。每个图标只给一次：不理会的程序，再请也没有用。
    pub fn take_doubtful(&mut self) -> Vec<HWND> {
        let mut owners = Vec::new();
        let icons = self.present_mut();
        for icon in icons.filter(|icon| icon.record == Record::Partial) {
            icon.record = Record::Asked(Instant::now());
            if !owners.contains(&icon.name.owner) {
                owners.push(icon.name.owner);
            }
        }
        owners
    }

    /// 图标确实在这个 Explorer 那里。
    pub fn hold(&mut self, name: &Name, holder: HWND) {
        self.update(name, |icon| {
            icon.holder = holder;
            icon.verified = true;
        });
    }

    /// 图标本来在这个 Explorer 那里的话，返回它要不要标准提示。
    pub fn held(&self, name: &Name, holder: HWND) -> Option<bool> {
        let icon = self.find(name).filter(|icon| icon.holder == holder);
        icon.map(|icon| icon.show_tip)
    }

    /// 没守住最前面，程序可能删掉了图标，都要重新确认。
    pub fn unverify(&mut self) {
        for icon in &mut self.icons {
            icon.verified = false;
        }
    }

    /// 下一个要确认的：本来在这个 Explorer 那里的图标，以及它要不要标准提示。
    pub fn unverified(&self, holder: HWND) -> Option<(Name, bool)> {
        let mut icons = self.present().filter(|icon| icon.holder == holder);
        let icon = icons.find(|icon| !icon.verified)?;
        Some((icon.name, icon.show_tip))
    }

    /// Explorer 说没有这个图标，删掉它。问的途中又确认过的不删。返回删没删。
    pub fn remove_unverified(&mut self, name: &Name) -> bool {
        self.find(name).is_some_and(|icon| !icon.verified) && self.remove(name)
    }

    /// 各个图标的主人，可能有重复的。
    pub fn owners(&self) -> impl Iterator<Item = HWND> {
        self.icons.iter().map(|icon| icon.name.owner)
    }

    fn update(&mut self, name: &Name, f: impl FnOnce(&mut Icon)) -> bool {
        let mut icons = self.present_mut();
        let icon = icons.find(|icon| name.refers_to(&icon.name));
        icon.map(f).is_some()
    }

    /// 窗口没了，它的图标也就没了。返回有没有变化。
    pub fn retain_owners(&mut self, exists: impl Fn(HWND) -> bool) -> bool {
        let before = self.icons.len();
        self.icons.retain(|icon| exists(icon.name.owner));
        self.icons.len() != before
    }

    /// 图标被操作了：记下它的位置，返回怎么联系它的主人。
    pub fn touch(&mut self, id: u32, anchor: RECT) -> Option<Contact> {
        let icon = self.icons.iter_mut().find(|icon| icon.id == id)?;
        icon.anchor = Some(anchor);
        Some(Contact {
            owner: icon.name.owner,
            uid: icon.name.uid,
            callback: icon.callback,
            version: icon.version,
            anchor,
            draws_tip: icon.draws_tip(),
        })
    }

    /// 要显示的图标，按用户在任务栏上排的顺序；任务栏还没记下的按先来后到排在后面。
    pub fn list(&mut self, settings: &Settings) -> Vec<TrayIcon> {
        let now = Instant::now();
        let is_gone = |icon: &Icon| icon.removed.is_some_and(|due| due <= now);
        self.icons.retain(|icon| !is_gone(icon));
        let visible = self.icons.iter().filter(|icon| {
            // 从没给过图和提示的，显示出来也是一片空白
            !icon.hidden && (icon.image.is_some() || !icon.tip.is_empty())
        });
        let mut list: Vec<_> = visible
            .map(|icon| {
                let found = settings.find(&icon.name, &icon.exe);
                let (rank, pinned) = found.unwrap_or((usize::MAX, false));
                let tip = if icon.draws_tip() { "" } else { &icon.tip };
                let icon = TrayIcon {
                    id: icon.id,
                    image: icon.image.clone(),
                    tip: tip.into(),
                    pinned,
                };
                (rank, icon)
            })
            .collect();
        list.sort_by_key(|(rank, _)| *rank);
        list.into_iter().map(|(_, icon)| icon).collect()
    }
}

/// 像素没变就接着用旧的：界面按是不是同一个对象判断要不要重画和重新上传。
pub fn renew(old: Option<Arc<RenderImage>>, new: RgbaImage) -> Arc<RenderImage> {
    let same = |old: &Arc<RenderImage>| {
        let size = old.size(0);
        (size.width.0 as u32, size.height.0 as u32) == new.dimensions()
            && old.as_bytes(0) == Some(new.as_raw())
    };
    match old.filter(same) {
        Some(old) => old,
        None => Arc::new(RenderImage::new([Frame::new(new)])),
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::UI::Shell::NIM_MODIFY;

    use super::*;

    fn request(uid: u32) -> Notify {
        Notify {
            action: NIM_ADD,
            name: Name {
                owner: HWND(0x100 as _),
                uid,
                guid: None,
            },
            callback: None,
            icon: None,
            tip: Some(format!("图标 {uid}")),
            hidden: None,
            shared: false,
            show_tip: false,
            version: 0,
            exe: "C:\\app.exe".into(),
        }
    }

    fn picture(shade: u8) -> RgbaImage {
        RgbaImage::from_pixel(4, 4, image::Rgba([shade, shade, shade, 255]))
    }

    /// 给了图标句柄的请求。
    fn with_icon(uid: u32, handle: usize) -> Notify {
        Notify {
            icon: Some(HICON(handle as _)),
            ..request(uid)
        }
    }

    fn ids(area: &mut Area) -> Vec<u32> {
        let list = area.list(&Settings::default());
        list.iter().map(|icon| icon.id).collect()
    }

    fn first(area: &mut Area) -> TrayIcon {
        area.list(&Settings::default()).remove(0)
    }

    #[test]
    fn 删掉马上加回来还是同一个() {
        let mut area = Area::default();
        area.add(&request(1), None);
        area.add(&request(2), None);
        assert_eq!(ids(&mut area), [1, 2]);

        assert!(area.remove(&request(1).name));
        assert!(!area.contains(&request(1).name));
        assert!(!area.modify(&request(1), None));
        area.add(&request(1), None);
        assert_eq!(ids(&mut area), [1, 2]);

        // 界面已经看到它消失了，再来就是新的，也不会占用别人的编号
        area.remove(&request(1).name);
        assert_eq!(ids(&mut area), [2]);
        area.add(&request(1), None);
        assert_eq!(ids(&mut area), [2, 3]);
        assert!(!area.remove(&request(9).name));
    }

    #[test]
    fn 只改给了的项() {
        let mut area = Area::default();
        let mut notify = with_icon(7, 1);
        notify.callback = Some(0x8001);
        area.add(&notify, Some(picture(1)));
        let before = first(&mut area);

        notify = request(7);
        notify.tip = None;
        assert!(area.modify(&notify, None));
        assert_eq!(first(&mut area), before);
        let callback = area.touch(1, RECT::default()).unwrap().callback;
        assert_eq!(callback, Some(0x8001));

        notify.tip = Some("第一行\r\n第二行\r第三行\r\n".into());
        area.modify(&notify, None);
        assert_eq!(first(&mut area).tip, "第一行\n第二行\n第三行");
        assert_eq!(first(&mut area).image, before.image);
    }

    #[test]
    fn 像素没变就不换图() {
        let mut area = Area::default();
        area.add(&with_icon(1, 1), Some(picture(1)));
        let before = first(&mut area);
        area.modify(&with_icon(1, 2), Some(picture(1)));
        assert_eq!(first(&mut area), before);
        // 删掉再加也一样
        area.remove(&request(1).name);
        area.add(&with_icon(1, 3), Some(picture(1)));
        assert_eq!(first(&mut area), before);
        area.modify(&with_icon(1, 4), Some(picture(2)));
        assert_ne!(first(&mut area), before);
    }

    #[test]
    fn 转不出来的图标() {
        let mut area = Area::default();
        area.add(&with_icon(1, 1), Some(picture(1)));
        let before = first(&mut area);
        // 句柄失效时保留旧图，空句柄表示去掉
        area.modify(&with_icon(1, 2), None);
        assert_eq!(first(&mut area), before);
        area.modify(&with_icon(1, 0), None);
        assert_eq!(first(&mut area).image, None);
        // 声明了借用，就用另一个图标的
        area.add(&with_icon(2, 5), Some(picture(9)));
        let mut notify = with_icon(1, 5);
        area.modify(&notify, None);
        assert_eq!(first(&mut area).image, None);
        notify.shared = true;
        area.modify(&notify, None);
        let list = area.list(&Settings::default());
        assert!(list[0].image.is_some() && list[0].image == list[1].image);
    }

    #[test]
    fn 藏起来的和空白的不显示() {
        let mut area = Area::default();
        let mut notify = request(1);
        notify.hidden = Some(true);
        area.add(&notify, None);
        notify = request(2);
        notify.tip = None;
        area.add(&notify, None);
        assert!(ids(&mut area).is_empty());
        assert!(area.contains(&notify.name));

        notify = request(1);
        notify.hidden = Some(false);
        area.modify(&notify, None);
        area.modify(&with_icon(2, 1), Some(picture(1)));
        assert_eq!(ids(&mut area), [1, 2]);
    }

    #[test]
    fn 程序自己画提示时不给提示() {
        let mut area = Area::default();
        area.add(&request(1), None);
        assert_eq!(first(&mut area).tip, "图标 1");
        assert!(area.set_version(&request(1).name, 4));
        // 没有图也没有提示，就不显示了，给它一张图
        area.modify(&with_icon(1, 1), Some(picture(1)));
        assert_eq!(first(&mut area).tip, "");
        assert!(area.touch(1, RECT::default()).unwrap().draws_tip);

        let mut notify = request(1);
        notify.show_tip = true;
        area.modify(&notify, None);
        assert_eq!(first(&mut area).tip, "图标 1");
        assert!(!area.touch(1, RECT::default()).unwrap().draws_tip);
        area.modify(&request(1), None);
        assert_eq!(first(&mut area).tip, "");
        // 重新添加后版本从头算
        area.add(&request(1), None);
        assert_eq!(first(&mut area).tip, "图标 1");
    }

    #[test]
    fn 记住图标的位置() {
        let mut area = Area::default();
        area.add(&request(1), None);
        assert_eq!(area.anchor(&request(1).name), None);
        let anchor = RECT {
            left: -20,
            top: 5,
            right: 4,
            bottom: 29,
        };
        assert_eq!(area.touch(1, anchor).unwrap().anchor, anchor);
        assert_eq!(area.touch(2, anchor), None);
        area.add(&request(1), None);
        assert_eq!(area.anchor(&request(1).name), Some(anchor));
    }

    #[test]
    fn 主人没了图标也没了() {
        let mut area = Area::default();
        area.add(&request(1), None);
        let mut other = request(1);
        other.name.owner = HWND(0x200 as _);
        area.add(&other, None);
        assert!(!area.retain_owners(|owner| owner != HWND(0x300 as _)));
        assert!(area.retain_owners(|owner| owner != HWND(0x100 as _)));
        assert_eq!(ids(&mut area), [2]);
    }

    #[test]
    fn 没收全的只请一次() {
        let mut area = Area::default();
        area.add(&request(1), None);
        assert!(area.is_complete(&request(1).name) && !area.is_doubtful());
        // 第一次见到它就是在更新，说明漏了添加
        let mut late = request(2);
        late.action = NIM_MODIFY;
        area.add(&late, None);
        assert!(area.contains(&late.name) && !area.is_complete(&late.name));
        assert!(area.is_doubtful());
        assert_eq!(area.take_doubtful(), [late.name.owner]);
        area.modify(&late, None);
        assert!(!area.is_doubtful() && !area.is_complete(&late.name));
        // 重新登记了
        area.add(&request(2), None);
        assert!(area.is_complete(&late.name));
        // 又漏了，可以再请一次。一个窗口有几个图标，说一声就够了
        area.doubt(&late.name);
        area.doubt(&request(1).name);
        assert_eq!(area.take_doubtful(), [late.name.owner]);
        // 删掉的不用请
        area.doubt(&late.name);
        area.remove(&late.name);
        assert!(!area.is_doubtful() && area.take_doubtful().is_empty());
    }

    #[test]
    fn 刚添加就失守可能漏了版本() {
        let mut area = Area::default();
        area.add(&request(1), None);
        area.add(&request(2), None);
        area.set_version(&request(2).name, 4);
        area.doubt_recent(Duration::ZERO);
        assert!(!area.is_doubtful());
        area.doubt_recent(Duration::from_secs(60));
        assert!(!area.is_complete(&request(1).name));
        assert!(area.is_complete(&request(2).name));
    }

    #[test]
    fn 只删确实不在了的() {
        let (old, new) = (HWND(0x10 as _), HWND(0x20 as _));
        let mut area = Area::default();
        for uid in [1, 2, 3] {
            area.add(&request(uid), None);
        }
        area.hold(&request(1).name, old);
        area.hold(&request(2).name, new);
        assert_eq!(area.held(&request(1).name, old), Some(false));
        assert_eq!(area.held(&request(1).name, new), None);
        assert_eq!(area.held(&request(3).name, old), None);
        // 刚确认过的不用再问
        let next = |area: &Area, holder| area.unverified(holder).map(|(name, _)| name.uid);
        assert_eq!(next(&area, old), None);
        area.unverify();
        assert_eq!((next(&area, old), next(&area, new)), (Some(1), Some(2)));
        // 问的途中程序又来更新，说明还在
        area.hold(&request(1).name, old);
        assert!(!area.remove_unverified(&request(1).name));
        assert!(area.remove_unverified(&request(2).name));
        assert_eq!(next(&area, new), None);
        assert_eq!(ids(&mut area), [1, 3]);
        // 重新添加后，收下它的不一定还是原来那个 Explorer
        area.add(&request(1), None);
        assert_eq!(area.held(&request(1).name, old), None);
    }

    /// 让图标都像是很早以前登记的。
    fn age(area: &mut Area) {
        for icon in &mut area.icons {
            icon.born = Instant::now().checked_sub(SETTLING * 2);
        }
    }

    fn doubtful(area: &mut Area) -> Vec<u32> {
        let doubtful = area.present().filter(|icon| icon.record == Record::Partial);
        let uids = doubtful.map(|icon| icon.name.uid).collect();
        for icon in area.present_mut() {
            icon.record = Record::Complete;
        }
        uids
    }

    #[test]
    fn 变过又没动静的才请() {
        let mut area = Area::default();
        for uid in 1..=4 {
            area.add(&request(uid), None);
        }
        let mut notify = request(1);
        notify.tip = Some("刚登记时的变化不算".into());
        area.modify(&notify, None);
        age(&mut area);
        area.modify(&request(2), None);
        for uid in [3, 4] {
            notify = request(uid);
            notify.tip = Some("变了".into());
            area.modify(&notify, None);
        }
        // 没变过的不请。变过的也要主人干过活；查不到就当作干过
        area.doubt_missed(Instant::now(), |_| Some(0));
        assert!(doubtful(&mut area).is_empty());
        area.doubt_missed(Instant::now(), |_| None);
        assert_eq!(doubtful(&mut area), [3, 4]);
        // 后来又说过的不用请，只说了别的不算
        let since = Instant::now();
        area.modify(&request(3), None);
        notify = with_icon(4, 1);
        notify.tip = None;
        area.modify(&notify, Some(picture(1)));
        area.doubt_missed(since, |_| None);
        assert_eq!(doubtful(&mut area), [4]);
        // 删掉再加回来，也记得以前变过
        area.add(&request(3), None);
        area.doubt_missed(Instant::now(), |_| None);
        assert_eq!(doubtful(&mut area), [3, 4]);
    }

    #[test]
    fn 从没变过的只在特别忙时请() {
        let mut area = Area::default();
        area.add(&request(1), None);
        let mut ask = |spent| {
            area.doubt_missed(Instant::now(), |_| spent);
            !doubtful(&mut area).is_empty()
        };
        assert!(!ask(Some(0)) && !ask(None));
        assert!(ask(Some(1_000_000)));
        // 一直差不多忙的，请过一次就不再请
        for spent in [1_000_000, 3_000_000, 500_000, 9_000_000] {
            assert!(!ask(Some(spent)));
        }
        assert!(ask(Some(40_000_000)));
    }

    #[test]
    fn 刚请过的删掉后先留一会儿() {
        let mut area = Area::default();
        for uid in [1, 2] {
            area.add(&request(uid), None);
        }
        area.doubt(&request(1).name);
        area.take_doubtful();
        for uid in [1, 2] {
            assert!(area.remove(&request(uid).name));
        }
        assert_eq!(ids(&mut area), [1]);
        assert!(area.lingering().is_some_and(|wait| wait > GRACE / 2));
        // 它其实已经删掉了，更新不了，要重新添加
        assert!(!area.contains(&request(1).name) && !area.modify(&request(1), None));
        area.add(&request(1), None);
        assert_eq!((ids(&mut area), area.lingering()), (vec![1], None));
        // 重新登记过了，再删就马上拿走
        area.remove(&request(1).name);
        assert!(ids(&mut area).is_empty());
    }

    #[test]
    fn 系统自己的图标() {
        let is = |guid: u128| {
            let mut name = request(1).name;
            name.guid = Some(GUID::from_u128(guid));
            is_built_in(&name)
        };
        // 音量、网络、电源
        assert!(is(0x7820ae73_23e3_4229_82c1_e41cb67d5b9c));
        assert!(is(0x7820ae74_23e3_4229_82c1_e41cb67d5b9c));
        assert!(is(0x7820ae75_23e3_4229_82c1_e41cb67d5b9c));
        // 安全删除硬件、别人的图标
        assert!(!is(0x7820ae78_23e3_4229_82c1_e41cb67d5b9c));
        assert!(!is(0x7820ae73_23e3_4229_82c1_000000000000));
        assert!(!is_built_in(&request(1).name));
    }
}
