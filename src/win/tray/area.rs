//! 通知区域里有哪些图标。

use std::{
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

/// 程序登记图标时说的话，我们听全了没有。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Record {
    #[default]
    Complete,
    /// 没听全，比如不知道它的回调消息，点了也没反应。要请程序重新登记一次
    Partial,
    /// 请过了，它还没有重新登记，也许永远不会
    Asked,
}

#[derive(Default)]
struct Icon {
    id: u32,
    name: Name,
    exe: String,
    callback: u32,
    version: u32,
    image: Option<Arc<RenderImage>>,
    /// `image` 是从哪个句柄来的，别的图标可能说要借用它
    handle: HICON,
    tip: String,
    show_tip: bool,
    hidden: bool,
    anchor: Option<RECT>,
    /// 程序删掉了它。很多程序更新图标是删掉再加回来，先留到下次 [`Area::list`]，加回来时还是同一个
    removed: bool,
    record: Record,
    added: Option<Instant>,
    /// 收下了它的 Explorer 的任务栏窗口。Explorer 重启后窗口就换了，不会再认识它
    holder: HWND,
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
    fn find(&self, name: &Name) -> Option<&Icon> {
        let mut icons = self.icons.iter().filter(|icon| !icon.removed);
        icons.find(|icon| name.refers_to(&icon.name))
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
        let icon = &mut self.icons[index];
        *icon = Icon {
            id: icon.id,
            name: notify.name,
            exe: if notify.exe.is_empty() {
                shell::program(notify.name.owner).unwrap_or_default()
            } else {
                settings::expand(notify.exe.clone())
            },
            anchor: icon.anchor,
            // 像素没变的话还用原来那张
            image: icon.image.take().filter(|_| notify.icon.is_some()),
            record: if notify.action == NIM_ADD {
                Record::Complete
            } else {
                Record::Partial
            },
            added: Some(Instant::now()),
            ..Default::default()
        };
        self.modify(notify, image);
    }

    /// 更新图标，没给的项维持原样。返回有没有这个图标。
    pub fn modify(&mut self, notify: &Notify, image: Option<RgbaImage>) -> bool {
        let borrowed = notify.icon.filter(|_| notify.shared).and_then(|handle| {
            let mut icons = self.icons.iter().filter(|icon| !icon.removed);
            icons.find(|icon| icon.handle == handle)?.image.clone()
        });
        let mut icons = self.icons.iter_mut().filter(|icon| !icon.removed);
        let Some(icon) = icons.find(|icon| notify.name.refers_to(&icon.name)) else {
            return false;
        };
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
        if let Some(tip) = &notify.tip {
            icon.tip = tip.replace("\r\n", "\n").replace('\r', "\n").trim().into();
        }
        icon.callback = notify.callback.unwrap_or(icon.callback);
        icon.hidden = notify.hidden.unwrap_or(icon.hidden);
        // 这一项每次都算数，没带就是不要
        icon.show_tip = notify.show_tip;
        true
    }

    pub fn set_version(&mut self, name: &Name, version: u32) -> bool {
        self.update(name, |icon| icon.version = version)
    }

    pub fn remove(&mut self, name: &Name) -> bool {
        self.update(name, |icon| icon.removed = true)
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

    pub fn is_doubtful(&self) -> bool {
        let mut icons = self.icons.iter().filter(|icon| !icon.removed);
        icons.any(|icon| icon.record == Record::Partial)
    }

    /// 内容没收全的图标的主人，不重复。每个图标只给一次：不理会的程序，再请也没有用。
    pub fn take_doubtful(&mut self) -> Vec<HWND> {
        let mut owners = Vec::new();
        let icons = self.icons.iter_mut().filter(|icon| !icon.removed);
        for icon in icons.filter(|icon| icon.record == Record::Partial) {
            icon.record = Record::Asked;
            if !owners.contains(&icon.name.owner) {
                owners.push(icon.name.owner);
            }
        }
        owners
    }

    /// 记下图标在哪个 Explorer 那里，空的表示不知道。
    pub fn hold(&mut self, name: &Name, holder: HWND) {
        self.update(name, |icon| icon.holder = holder);
    }

    /// 在这个 Explorer 那里的图标，以及它们要不要标准提示。
    pub fn held_by(&self, holder: HWND) -> Vec<(Name, bool)> {
        let icons = self.icons.iter().filter(|icon| !icon.removed);
        let held = icons.filter(|icon| icon.holder == holder);
        held.map(|icon| (icon.name, icon.show_tip)).collect()
    }

    /// 删掉不知道还在不在 Explorer 那里的图标。返回删没删。
    pub fn remove_unheld(&mut self, name: &Name) -> bool {
        let is_unheld = |icon: &Icon| icon.holder.is_invalid();
        self.find(name).is_some_and(is_unheld) && self.remove(name)
    }

    /// 各个图标的主人，可能有重复的。
    pub fn owners(&self) -> impl Iterator<Item = HWND> {
        self.icons.iter().map(|icon| icon.name.owner)
    }

    fn update(&mut self, name: &Name, f: impl FnOnce(&mut Icon)) -> bool {
        let mut icons = self.icons.iter_mut().filter(|icon| !icon.removed);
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
        self.icons.retain(|icon| !icon.removed);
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
        assert_eq!(area.touch(1, RECT::default()).unwrap().callback, 0x8001);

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
        let held = |area: &Area, holder| -> Vec<u32> {
            let held = area.held_by(holder).into_iter();
            held.map(|(name, _)| name.uid).collect()
        };
        assert_eq!(held(&area, old), [1]);
        assert_eq!(held(&area, new), [2]);
        assert!(!area.remove_unheld(&request(1).name));
        // 问之前先当作不知道，问的途中又加了回来就不能删
        area.hold(&request(2).name, HWND::default());
        assert!(area.remove_unheld(&request(2).name));
        assert_eq!(ids(&mut area), [1, 3]);
        // 重新添加后要重新确认
        area.add(&request(1), None);
        assert!(held(&area, old).is_empty());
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
