//! 程序调 `Shell_NotifyIcon`、`Shell_NotifyIconGetRect` 时发给任务栏窗口的数据。
//!
//! 格式没有公开文档，是抓包确认的。不管程序是 32 位还是 64 位、用哪一版结构体，shell32 发出来的都是这一种，
//! 句柄一律 32 位。数据来自别的进程，长度和内容都不能信。

use std::ffi::c_void;

use windows::{
    Win32::{
        Foundation::{HWND, LRESULT, RECT},
        UI::{
            Shell::{
                NIF_GUID, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_STATE, NIF_TIP,
                NIM_MODIFY, NIS_HIDDEN, NIS_SHAREDICON, NOTIFY_ICON_DATA_FLAGS,
                NOTIFY_ICON_MESSAGE, NOTIFY_ICON_STATE,
            },
            WindowsAndMessaging::HICON,
        },
    },
    core::GUID,
};

/// `COPYDATASTRUCT::dwData`：来自 `Shell_NotifyIcon`
pub const NOTIFY: usize = 1;
/// `COPYDATASTRUCT::dwData`：来自 `Shell_NotifyIconGetRect`
pub const LOCATE: usize = 3;

const SIGNATURE: u32 = 0x3475_3423;

/// 程序怎么称呼它的一个图标。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Name {
    pub owner: HWND,
    pub uid: u32,
    pub guid: Option<GUID>,
}

impl Name {
    /// 用 `self` 称呼的，是不是登记时叫 `icon` 的那个图标。规则和 Explorer 一样：只要有一边给了 GUID 就只看
    /// GUID，都没给才看窗口加编号。
    pub fn refers_to(&self, icon: &Name) -> bool {
        match (self.guid, icon.guid) {
            (None, None) => self.owner == icon.owner && self.uid == icon.uid,
            (ours, theirs) => ours == theirs,
        }
    }
}

/// 一次 `Shell_NotifyIcon` 调用。`Option` 的几项，`None` 表示程序这次没给，维持原样。
#[derive(Debug, Clone, PartialEq)]
pub struct Notify {
    pub action: NOTIFY_ICON_MESSAGE,
    pub name: Name,
    pub callback: Option<u32>,
    pub icon: Option<HICON>,
    pub tip: Option<String>,
    pub hidden: Option<bool>,
    /// 图标句柄借自同一程序的另一个图标
    pub shared: bool,
    /// 版本 4 的图标默认自己画提示，带上这个标志才由任务栏显示 `tip`
    pub show_tip: bool,
    pub version: u32,
    /// 程序的 exe 路径，添加图标时才有
    pub exe: String,
}

/// 这条消息要对哪个图标做什么。
pub fn subject(data: &[u8]) -> Option<(NOTIFY_ICON_MESSAGE, Name)> {
    let given = flags(data).contains(NIF_GUID);
    let data = Reader(data);
    if data.u32(0x00)? != SIGNATURE {
        return None;
    }
    let name = Name {
        owner: HWND(handle(data.u32(0x0C)?)),
        uid: data.u32(0x10)?,
        guid: data.guid(0x3B0)?.filter(|_| given),
    };
    Some((NOTIFY_ICON_MESSAGE(data.u32(0x04)?), name))
}

fn flags(data: &[u8]) -> NOTIFY_ICON_DATA_FLAGS {
    NOTIFY_ICON_DATA_FLAGS(Reader(data).u32(0x14).unwrap_or_default())
}

impl Notify {
    pub fn parse(data: &[u8]) -> Option<Self> {
        let (action, name) = subject(data)?;
        let flags = flags(data);
        let given = |flag| flags.contains(flag);
        let data = Reader(data);
        let state = data.u32(0x120)?;
        let mask = if given(NIF_STATE) {
            NOTIFY_ICON_STATE(data.u32(0x124)?)
        } else {
            NOTIFY_ICON_STATE(0)
        };
        let has_state = |bit: NOTIFY_ICON_STATE| state & bit.0 != 0;
        Some(Self {
            action,
            name,
            callback: given(NIF_MESSAGE).then_some(data.u32(0x18)?),
            icon: given(NIF_ICON).then_some(HICON(handle(data.u32(0x1C)?))),
            tip: given(NIF_TIP).then_some(data.text(0x20, 128)?),
            hidden: mask.contains(NIS_HIDDEN).then(|| has_state(NIS_HIDDEN)),
            shared: mask.contains(NIS_SHAREDICON) && has_state(NIS_SHAREDICON),
            show_tip: given(NIF_SHOWTIP),
            version: data.u32(0x328)?,
            exe: data.text(0x3C4, 260).unwrap_or_default(),
        })
    }
}

/// 一条什么都不改的更新，Explorer 收下就说明它那里有这个图标。`show_tip` 要照图标现在的来：Explorer 每次更新都
/// 会重设它。
pub fn probe(name: &Name, show_tip: bool) -> Vec<u8> {
    let mut data = vec![0; 0x5CC];
    let mut flags = NOTIFY_ICON_DATA_FLAGS(0);
    if show_tip {
        flags |= NIF_SHOWTIP;
    }
    if let Some(guid) = name.guid {
        flags |= NIF_GUID;
        put(&mut data, 0x3B0, guid.data1);
        put(
            &mut data,
            0x3B4,
            guid.data2 as u32 | (guid.data3 as u32) << 16,
        );
        data[0x3B8..0x3C0].copy_from_slice(&guid.data4);
    }
    for (at, value) in [
        (0x00, SIGNATURE),
        (0x04, NIM_MODIFY.0),
        (0x08, 0x3BC),
        (0x0C, name.owner.0 as u32),
        (0x10, name.uid),
        (0x14, flags.0),
    ] {
        put(&mut data, at, value);
    }
    data
}

/// 太短的数据不动。
fn put(data: &mut [u8], at: usize, value: u32) {
    if let Some(bytes) = data.get_mut(at..at + 4) {
        bytes.copy_from_slice(&value.to_le_bytes());
    }
}

/// 把消息改成另一种操作，其余不动。
pub fn set_action(data: &mut [u8], action: NOTIFY_ICON_MESSAGE) {
    put(data, 0x04, action.0);
}

/// 换掉消息里的图标句柄：托盘图标和气泡里的大图标。`replace` 返回 `None` 就维持原样。
pub fn replace_icons(data: &mut [u8], mut replace: impl FnMut(HICON) -> Option<HICON>) {
    for at in [0x1C, 0x3C0] {
        let icon = Reader(data).u32(at).unwrap_or_default();
        if icon != 0
            && let Some(new) = replace(HICON(handle(icon)))
        {
            put(data, at, new.0 as u32);
        }
    }
}

/// 带不带气泡通知。
pub fn has_balloon(data: &[u8]) -> bool {
    flags(data).contains(NIF_INFO)
}

pub fn drop_balloon(data: &mut [u8]) {
    put(data, 0x14, flags(data).0 & !NIF_INFO.0);
}

/// 把同一个图标后一次的更新并进前一次，和先后各发一次效果相同。返回并没并：两次都带气泡的并不了，那是两条通知。
pub fn merge(older: &mut [u8], newer: &[u8]) -> bool {
    let (before, after) = (flags(older), flags(newer));
    let alike = subject(newer).is_some_and(|(action, _)| action == NIM_MODIFY)
        && subject(older) == subject(newer)
        && older.len() == newer.len()
        && older.len() >= 0x3C4;
    if !alike || before.contains(NIF_INFO) && after.contains(NIF_INFO) {
        return false;
    }
    // 各个标志管着哪几段。气泡的文字、时限、标题、样式连在一起，大图标在末尾
    for (flag, start, end) in [
        (NIF_MESSAGE, 0x18, 0x1C),
        (NIF_ICON, 0x1C, 0x20),
        (NIF_TIP, 0x20, 0x120),
        (NIF_INFO, 0x128, 0x3B0),
        (NIF_INFO, 0x3C0, 0x3C4),
    ] {
        if after.contains(flag) {
            older[start..end].copy_from_slice(&newer[start..end]);
        }
    }
    if after.contains(NIF_STATE) {
        // 状态和它的掩码：只有掩码里有的位算数
        let read = |data: &[u8], at| Reader(data).u32(at).unwrap_or_default();
        let mask = read(newer, 0x124);
        let kept = if before.contains(NIF_STATE) {
            read(older, 0x124) & !mask
        } else {
            0
        };
        let state = read(older, 0x120) & kept | read(newer, 0x120) & mask;
        put(older, 0x120, state);
        put(older, 0x124, kept | mask);
    }
    // 要不要标准提示每次都算数，没带就是不要
    put(older, 0x14, before.0 & !NIF_SHOWTIP.0 | after.0);
    true
}

/// 一次 `Shell_NotifyIconGetRect` 调用会发来两条：先问尺寸，再问左上角。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Locate {
    pub name: Name,
    size: bool,
}

impl Locate {
    pub fn parse(data: &[u8]) -> Option<Self> {
        let data = Reader(data);
        if data.u32(0x00)? != SIGNATURE {
            return None;
        }
        Some(Self {
            size: match data.u32(0x04)? {
                1 => false,
                2 => true,
                _ => return None,
            },
            name: Name {
                owner: HWND(handle(data.u32(0x10)?)),
                uid: data.u32(0x14)?,
                guid: data.guid(0x18)?,
            },
        })
    }

    pub fn reply(&self, rect: RECT) -> LRESULT {
        let (x, y) = if self.size {
            (rect.right - rect.left, rect.bottom - rect.top)
        } else {
            (rect.left, rect.top)
        };
        LRESULT(words(x, y) as isize)
    }
}

/// 两个 16 位数拼成一个，坐标可以是负的。
pub fn words(low: i32, high: i32) -> u32 {
    low as u16 as u32 | (high as u16 as u32) << 16
}

/// 句柄只有低 32 位有意义，换到 64 位要按符号扩展，才和系统给的一致。
pub fn handle(value: u32) -> *mut c_void {
    value as i32 as isize as *mut c_void
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn u32(&self, at: usize) -> Option<u32> {
        let bytes = self.0.get(at..at + 4)?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    }

    /// 最多 `units` 个 UTF-16 单元，到第一个 0 为止。没有 0 就到头为止。
    fn text(&self, at: usize, units: usize) -> Option<String> {
        let (units, _) = self.0.get(at..at + units * 2)?.as_chunks::<2>();
        let text: Vec<u16> = units
            .iter()
            .map(|unit| u16::from_le_bytes(*unit))
            .take_while(|&unit| unit != 0)
            .collect();
        Some(String::from_utf16_lossy(&text))
    }

    /// 全 0 等于没给。
    fn guid(&self, at: usize) -> Option<Option<GUID>> {
        let bytes: [u8; 16] = self.0.get(at..at + 16)?.try_into().ok()?;
        let [a0, a1, a2, a3, b0, b1, c0, c1, rest @ ..] = bytes;
        let guid = GUID {
            data1: u32::from_le_bytes([a0, a1, a2, a3]),
            data2: u16::from_le_bytes([b0, b1]),
            data3: u16::from_le_bytes([c0, c1]),
            data4: rest,
        };
        Some((guid != GUID::zeroed()).then_some(guid))
    }
}

#[cfg(test)]
pub mod tests {
    use windows::Win32::UI::Shell::{NIM_ADD, NIM_SETVERSION};

    use super::*;

    const GUID_BYTES: [u8; 16] = [
        0x73, 0xAE, 0x20, 0x78, 0xE3, 0x23, 0x29, 0x42, 0x82, 0xC1, 0xE4, 0x1C, 0xB6, 0x7D, 0x5B,
        0x9C,
    ];
    const SAMPLE_GUID: GUID = GUID::from_u128(0x7820ae73_23e3_4229_82c1_e41cb67d5b9c);

    /// 照真实格式拼一条消息，字段按偏移填。
    pub struct Packet(pub Vec<u8>);

    impl Packet {
        pub fn notify(action: NOTIFY_ICON_MESSAGE, flags: NOTIFY_ICON_DATA_FLAGS) -> Self {
            Self(vec![0; 0x5CC])
                .u32(0x00, SIGNATURE)
                .u32(0x04, action.0)
                .u32(0x08, 0x3BC)
                .u32(0x14, flags.0)
        }

        pub fn u32(self, at: usize, value: u32) -> Self {
            self.bytes(at, &value.to_le_bytes())
        }

        pub fn text(self, at: usize, text: &str) -> Self {
            let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
            self.bytes(at, &bytes)
        }

        pub fn bytes(mut self, at: usize, bytes: &[u8]) -> Self {
            self.0[at..at + bytes.len()].copy_from_slice(bytes);
            self
        }
    }

    fn full() -> Packet {
        let flags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_STATE | NIF_GUID | NIF_SHOWTIP;
        Packet::notify(NIM_ADD, flags)
            .u32(0x0C, 0x1234)
            .u32(0x10, 7)
            .u32(0x18, 0x8001)
            .u32(0x1C, 0xABCD)
            .text(0x20, "同步中\r\n3 个文件")
            .u32(0x120, NIS_HIDDEN.0)
            .u32(0x124, NIS_HIDDEN.0)
            .bytes(0x3B0, &GUID_BYTES)
            .text(0x3C4, "C:\\app.exe")
    }

    #[test]
    fn 解析登记图标() {
        let notify = Notify::parse(&full().0).unwrap();
        let expected = Notify {
            action: NIM_ADD,
            name: Name {
                owner: HWND(0x1234 as _),
                uid: 7,
                guid: Some(SAMPLE_GUID),
            },
            callback: Some(0x8001),
            icon: Some(HICON(0xABCD as _)),
            tip: Some("同步中\r\n3 个文件".into()),
            hidden: Some(true),
            shared: false,
            show_tip: true,
            version: 0,
            exe: "C:\\app.exe".into(),
        };
        assert_eq!(notify, expected);
    }

    #[test]
    fn 没声明的字段不算数() {
        let Packet(data) = full().u32(0x04, NIM_MODIFY.0).u32(0x14, 0);
        let notify = Notify::parse(&data).unwrap();
        assert_eq!(notify.action, NIM_MODIFY);
        assert_eq!(notify.name.guid, None);
        assert_eq!(notify.callback, None);
        assert_eq!(notify.icon, None);
        assert_eq!(notify.tip, None);
        assert_eq!(notify.hidden, None);
        assert!(!notify.show_tip);
    }

    #[test]
    fn 状态只看掩码里有的位() {
        let state = |state: u32, mask: u32| {
            let packet = Packet::notify(NIM_MODIFY, NIF_STATE);
            let notify = Notify::parse(&packet.u32(0x120, state).u32(0x124, mask).0).unwrap();
            (notify.hidden, notify.shared)
        };
        assert_eq!(state(1, 0), (None, false));
        assert_eq!(state(0, 1), (Some(false), false));
        assert_eq!(state(3, 3), (Some(true), true));
        assert_eq!(state(3, 2), (None, true));
    }

    #[test]
    fn 读版本号() {
        let packet = Packet::notify(NIM_SETVERSION, NOTIFY_ICON_DATA_FLAGS(0)).u32(0x328, 4);
        assert_eq!(Notify::parse(&packet.0).unwrap().version, 4);
    }

    #[test]
    fn 数据不完整也不崩() {
        let Packet(data) = full();
        for length in 0..data.len() {
            let parsed = Notify::parse(&data[..length]);
            // 有的系统不带末尾的 exe 路径，其余缺一点都不行
            assert_eq!(parsed.is_some(), length >= 0x3C0, "长度 {length:#x}");
            let _ = Locate::parse(&data[..length]);
        }
        assert_eq!(Notify::parse(&full().u32(0, 0).0), None);
        assert_eq!(Notify::parse(&[0xFF; 0x5CC]), None);
    }

    #[test]
    fn 提示没有结尾() {
        let packet = full().text(0x20, &"长".repeat(128)).u32(0x120, 0xFFFF_FFFF);
        let tip = Notify::parse(&packet.0).unwrap().tip.unwrap();
        assert_eq!(tip, "长".repeat(128));
        // 截在代理对中间的字换成替代符
        let packet = full().text(0x20, &("a".to_string() + &"😀".repeat(63)));
        let packet = packet.u32(0x20 + 127 * 2, 0xD83D);
        let tip = Notify::parse(&packet.0).unwrap().tip.unwrap();
        assert!(tip.ends_with('\u{FFFD}'));
    }

    #[test]
    fn 句柄按符号扩展() {
        let Packet(data) = full().u32(0x0C, 0x8001_0002).u32(0x1C, 0xFFFF_0001);
        let notify = Notify::parse(&data).unwrap();
        assert_eq!(notify.name.owner.0 as isize, -0x7FFE_FFFE);
        assert_eq!(notify.icon.unwrap().0 as isize, -0xFFFF);
    }

    #[test]
    fn 改写转发的消息() {
        let Packet(mut data) = full().u32(0x3C0, 0x77);
        set_action(&mut data, NIM_MODIFY);
        replace_icons(&mut data, |icon| {
            (icon.0 as usize == 0xABCD).then_some(HICON(-2isize as _))
        });
        let notify = Notify::parse(&data).unwrap();
        assert_eq!(notify.action, NIM_MODIFY);
        assert_eq!(notify.icon, Some(HICON(-2isize as _)));
        assert_eq!(Reader(&data).u32(0x3C0), Some(0x77));
        // 太短的数据不动也不崩
        let mut short = [1, 2, 3];
        set_action(&mut short, NIM_MODIFY);
        replace_icons(&mut short, |_| unreachable!());
        assert_eq!(short, [1, 2, 3]);
    }

    #[test]
    fn 探问图标还在不在() {
        let name = Name {
            owner: HWND(-0x7FFE_FFFEisize as _),
            uid: 7,
            guid: Some(SAMPLE_GUID),
        };
        let notify = Notify::parse(&probe(&name, true)).unwrap();
        assert_eq!((notify.action, notify.name), (NIM_MODIFY, name));
        assert!(notify.show_tip);
        // 别的什么都不改
        assert_eq!((notify.callback, notify.icon), (None, None));
        assert_eq!((notify.tip, notify.hidden), (None, None));

        let name = Name { guid: None, ..name };
        let data = probe(&name, false);
        assert_eq!(subject(&data), Some((NIM_MODIFY, name)));
        assert_eq!(flags(&data).0, 0);
    }

    fn update(flags: NOTIFY_ICON_DATA_FLAGS) -> Packet {
        Packet::notify(NIM_MODIFY, flags).u32(0x0C, 0x1234)
    }

    #[test]
    fn 两次更新并成一次() {
        let Packet(mut data) = update(NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP)
            .u32(0x18, 0x8001)
            .text(0x20, "长一些的旧提示");
        let icon = update(NIF_ICON).u32(0x1C, 0xABCD).u32(0x18, 0x9999);
        assert!(merge(&mut data, &icon.0));
        let notify = Notify::parse(&data).unwrap();
        assert_eq!(notify.callback, Some(0x8001));
        assert_eq!(notify.icon, Some(HICON(0xABCD as _)));
        assert_eq!(notify.tip.as_deref(), Some("长一些的旧提示"));
        assert!(!notify.show_tip);

        let tip = update(NIF_TIP | NIF_SHOWTIP).text(0x20, "新提示");
        assert!(merge(&mut data, &tip.0));
        let notify = Notify::parse(&data).unwrap();
        assert_eq!(notify.tip.as_deref(), Some("新提示"));
        assert_eq!(notify.icon, Some(HICON(0xABCD as _)));
        assert!(notify.show_tip);
    }

    #[test]
    fn 状态按位合并() {
        let state = |state: u32, mask: u32| update(NIF_STATE).u32(0x120, state).u32(0x124, mask);
        let merged = |Packet(mut older): Packet, newer: Packet| {
            assert!(merge(&mut older, &newer.0));
            let read = |at| Reader(&older).u32(at).unwrap();
            (read(0x120), read(0x124))
        };
        assert_eq!(merged(state(1, 1), state(2, 2)), (3, 3));
        assert_eq!(merged(state(3, 3), state(0, 1)), (2, 3));
        // 前一次没声明，里面的就不算数
        let undeclared = update(NIF_TIP).u32(0x120, 2).u32(0x124, 2);
        assert_eq!(merged(undeclared, state(1, 1)), (1, 1));
        assert_eq!(merged(state(1, 1), update(NIF_TIP)), (1, 1));
    }

    #[test]
    fn 气泡不能并掉() {
        let balloon = |text| update(NIF_INFO).text(0x128, text).u32(0x3C0, 0x77);
        let Packet(mut data) = balloon("第一条");
        assert!(!merge(&mut data, &balloon("第二条").0));
        // 只有一次带气泡的可以并，不管先后
        assert!(merge(&mut data, &update(NIF_ICON).u32(0x1C, 5).0));
        assert!(has_balloon(&data));
        assert_eq!(Notify::parse(&data).unwrap().icon, Some(HICON(5 as _)));
        let Packet(mut data) = update(NIF_TIP).text(0x20, "提示");
        assert!(merge(&mut data, &balloon("第三条").0));
        assert_eq!(Reader(&data).text(0x128, 256).unwrap(), "第三条");
        assert_eq!(Reader(&data).u32(0x3C0), Some(0x77));

        drop_balloon(&mut data);
        assert!(!has_balloon(&data));
        assert_eq!(Notify::parse(&data).unwrap().tip.unwrap(), "提示");
    }

    #[test]
    fn 不是一回事的不合并() {
        let Packet(mut data) = update(NIF_TIP);
        let others = [
            update(NIF_TIP).u32(0x10, 9),
            update(NIF_TIP | NIF_GUID).bytes(0x3B0, &GUID_BYTES),
            Packet::notify(NIM_ADD, NIF_TIP).u32(0x0C, 0x1234),
            Packet(update(NIF_TIP).0[..0x3C4].to_vec()),
            Packet(Vec::new()),
        ];
        for Packet(mut other) in others {
            assert!(!merge(&mut data, &other));
            assert!(!merge(&mut other, &data));
        }
        // 两次都是添加也不行
        let Packet(mut add) = Packet::notify(NIM_ADD, NIF_TIP);
        assert!(!merge(&mut add, &Packet::notify(NIM_ADD, NIF_TIP).0));
    }

    #[test]
    fn 认图标() {
        let name = |owner: usize, uid, guid| Name {
            owner: HWND(owner as _),
            uid,
            guid,
        };
        let plain = name(1, 2, None);
        let tagged = name(1, 2, Some(SAMPLE_GUID));
        assert!(plain.refers_to(&plain));
        assert!(!name(1, 3, None).refers_to(&plain));
        assert!(!name(3, 2, None).refers_to(&plain));
        // 带 GUID 时窗口和编号可以不给
        assert!(name(0, 0, Some(SAMPLE_GUID)).refers_to(&tagged));
        assert!(!name(1, 2, Some(GUID::from_u128(1))).refers_to(&tagged));
        // 窗口和编号相同，一个有 GUID 一个没有，是两个图标
        assert!(!tagged.refers_to(&plain));
        assert!(!plain.refers_to(&tagged));
    }

    #[test]
    fn 回答图标位置() {
        let ask = |what: u32| {
            let packet = Packet(vec![0; 0x28])
                .u32(0x00, SIGNATURE)
                .u32(0x04, what)
                .u32(0x08, 0x20)
                .u32(0x10, 0x1234)
                .u32(0x14, 7);
            Locate::parse(&packet.0)
        };
        let rect = RECT {
            left: 1234,
            top: -56,
            right: 1258,
            bottom: -26,
        };
        let size = ask(2).unwrap();
        assert_eq!(size.name.owner, HWND(0x1234 as _));
        assert_eq!((size.name.uid, size.name.guid), (7, None));
        assert_eq!(size.reply(rect).0, 24 | 30 << 16);
        assert_eq!(ask(1).unwrap().reply(rect).0, 1234 | (0x1_0000 - 56) << 16);
        assert_eq!(ask(3), None);
    }
}
