//! 选中的那块网卡的上行和下行速度。
//!
//! 只算一块：开着代理的虚拟网卡时，同一份流量会在虚拟的和真的网卡上各走一遍，加起来就翻倍了。

use std::time::Instant;

use mini_dock_plugin::{Choice, OptionSpec, Options, Plugin, Tile};
use windows::Win32::{
    NetworkManagement::{
        IpHelper::{
            GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
            GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, GetIfEntry2, IP_ADAPTER_ADDRESSES_LH,
            MIB_IF_ROW2,
        },
        Ndis::IfOperStatusUp,
    },
    Networking::WinSock::AF_UNSPEC,
};

const ADAPTER: &str = "adapter";
/// 隔几次重新看一遍该用哪块：可能从无线换到了有线
const REVIEW: u32 = 5;

#[derive(Debug, Clone, PartialEq)]
struct Card {
    id: String,
    name: String,
    index: u32,
    up: bool,
    /// 有网关才上得了网
    gateway: bool,
    /// 真的网卡，不是虚拟出来的
    hardware: bool,
    metric: u32,
}

/// 选中的那块。`wanted` 为空时自动选：优先真的、能上网的，再看系统给的优先级。
fn choose<'a>(cards: &'a [Card], wanted: &str) -> Option<&'a Card> {
    if !wanted.is_empty() {
        return cards.iter().find(|card| card.id == wanted);
    }
    let usable = cards.iter().filter(|card| card.up && card.gateway);
    usable.min_by_key(|card| (!card.hardware, card.metric))
}

struct Network {
    wanted: String,
    index: Option<u32>,
    age: u32,
    /// 上一次的上行、下行总字节数
    last: Option<(Instant, u64, u64)>,
}

impl Plugin for Network {
    fn options() -> Vec<OptionSpec> {
        let mut cards = cards();
        // 正在用的排前面
        cards.sort_by_key(|card| (!card.up, !card.hardware, card.metric));
        let mut choices = vec![Choice::new("", "自动（正在上网的那块）")];
        choices.extend(cards.into_iter().map(|card| {
            let state = if card.up { "" } else { "（未连接）" };
            Choice::new(card.id, format!("{}{state}", card.name))
        }));
        vec![OptionSpec {
            key: ADAPTER.into(),
            label: "网卡".into(),
            choices,
        }]
    }

    fn start(options: &Options) -> Option<Self> {
        Some(Self {
            wanted: options.get(ADAPTER).cloned().unwrap_or_default(),
            index: None,
            age: 0,
            last: None,
        })
    }

    fn sample(&mut self) -> Option<Tile> {
        if self.index.is_none() || self.age >= REVIEW {
            self.age = 0;
            let index = choose(&cards(), &self.wanted).map(|card| card.index);
            if index != self.index {
                (self.index, self.last) = (index, None);
            }
        }
        self.age += 1;
        let now = self
            .index
            .and_then(totals)
            .map(|(up, down)| (Instant::now(), up, down));
        let last = std::mem::replace(&mut self.last, now);
        let speed = match (now, last) {
            (None, _) => None,
            (Some(_), None) => Some((0.0, 0.0)),
            (Some((at, up, down)), Some((before, old_up, old_down))) => {
                let seconds = (at - before).as_secs_f64().max(0.001);
                // 网卡重置后计数会从头来
                let rate = |new: u64, old: u64| new.saturating_sub(old) as f64 / seconds;
                Some((rate(up, old_up), rate(down, old_down)))
            }
        };
        let (up, down) = speed.map_or(("—".into(), "—".into()), |(up, down)| {
            (short(up), short(down))
        });
        Some(Tile {
            top: format!("↑ {up}"),
            bottom: format!("↓ {down}"),
            level: None,
            pair: true,
        })
    }
}

/// 从开机到现在发出和收到的字节数。
fn totals(index: u32) -> Option<(u64, u64)> {
    let row = row(index)?;
    Some((row.OutOctets, row.InOctets))
}

fn row(index: u32) -> Option<MIB_IF_ROW2> {
    let mut row = MIB_IF_ROW2 {
        InterfaceIndex: index,
        ..Default::default()
    };
    // SAFETY: 按编号查，其余字段由系统填
    unsafe { GetIfEntry2(&mut row) }.is_ok().then_some(row)
}

fn cards() -> Vec<Card> {
    /// 回环，不是网卡
    const LOOPBACK: u32 = 24;
    const HARDWARE: u8 = 1;
    let flags = GAA_FLAG_INCLUDE_GATEWAYS
        | GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 32 * 1024u32;
    let mut found = Vec::new();
    for _ in 0..3 {
        // 用 u64 分配，对齐才够
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let first = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: 缓冲区有 size 字节；链表和里面的字符串都在缓冲区里，用完之前不释放
        unsafe {
            const OVERFLOW: u32 = 111;
            match GetAdaptersAddresses(AF_UNSPEC.0.into(), flags, None, Some(first), &mut size) {
                0 => {}
                OVERFLOW => continue,
                _ => return found,
            }
            let mut next = first.cast_const();
            while let Some(adapter) = next.as_ref() {
                next = adapter.Next;
                let index = match adapter.Anonymous1.Anonymous.IfIndex {
                    0 => adapter.Ipv6IfIndex,
                    index => index,
                };
                if adapter.IfType == LOOPBACK {
                    continue;
                }
                let flags = row(index).map_or(0, |row| row.InterfaceAndOperStatusFlags._bitfield);
                found.push(Card {
                    id: adapter.AdapterName.to_string().unwrap_or_default(),
                    name: adapter.FriendlyName.to_string().unwrap_or_default(),
                    index,
                    up: adapter.OperStatus == IfOperStatusUp,
                    gateway: !adapter.FirstGatewayAddress.is_null(),
                    hardware: flags & HARDWARE != 0,
                    metric: adapter.Ipv4Metric,
                });
            }
        }
        break;
    }
    found
}

/// 三位有效数字以内，不到 1 KB 的也按 KB 写，免得单位跳来跳去。
fn short(bytes: f64) -> String {
    let mut value = bytes / 1024.0;
    let mut unit = "KB/s";
    for bigger in ["MB/s", "GB/s"] {
        if value < 999.5 {
            break;
        }
        value /= 1024.0;
        unit = bigger;
    }
    if (0.05..99.95).contains(&value) {
        format!("{value:.1} {unit}")
    } else {
        format!("{value:.0} {unit}")
    }
}

fn main() {
    mini_dock_plugin::run::<Network>();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(id: &str, up: bool, gateway: bool, hardware: bool, metric: u32) -> Card {
        Card {
            id: id.into(),
            name: id.into(),
            index: 1,
            up,
            gateway,
            hardware,
            metric,
        }
    }

    #[test]
    fn 自动时选真的能上网的那块() {
        let cards = [
            card("代理", true, true, false, 5),
            card("无线", true, true, true, 35),
            card("有线", true, true, true, 25),
            card("没插线", false, true, true, 1),
            card("虚拟机", true, false, false, 1),
        ];
        assert_eq!(choose(&cards, "").unwrap().id, "有线");
        assert_eq!(choose(&cards[..1], "").unwrap().id, "代理");
        assert_eq!(choose(&cards[3..], ""), None);
        // 指定的哪怕没连上也不换成别的
        assert_eq!(choose(&cards, "没插线").unwrap().id, "没插线");
        assert_eq!(choose(&cards, "拔掉了"), None);
    }

    #[test]
    fn 速度写得短() {
        let k = 1024.0;
        for (bytes, text) in [
            (0.0, "0 KB/s"),
            (12.0, "0 KB/s"),
            (88.2 * k, "88.2 KB/s"),
            (130.0 * k, "130 KB/s"),
            (1.4 * k * k, "1.4 MB/s"),
            (1000.0 * k, "1.0 MB/s"),
            (2.5 * k * k * k, "2.5 GB/s"),
        ] {
            assert_eq!(short(bytes), text);
        }
    }
}
