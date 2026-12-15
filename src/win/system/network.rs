//! 网络：现在靠哪块网卡上网。
//!
//! 只认实体网卡：开着 VPN 或代理时，上网走的是虚拟网卡，但用户想看的是背后那块的信号。

use std::{ptr, slice};

use windows::{
    Win32::{
        Foundation::{HANDLE, HWND, NO_ERROR},
        NetworkManagement::{
            IpHelper::*,
            Ndis::{IfOperStatusUp, NET_LUID_LH},
            WiFi::{
                WlanCloseHandle, WlanFreeMemory, WlanOpenHandle, WlanQueryInterface,
                wlan_intf_opcode_rssi,
            },
        },
        Networking::WinSock::AF_UNSPEC,
    },
    core::GUID,
};

use super::{Change, Network, Waker};

/// `MIB_IF_ROW2::InterfaceAndOperStatusFlags` 的第一位：有对应的硬件
const HARDWARE: u8 = 1;

/// 一块连上了的实体网卡。
struct Adapter {
    wifi: Option<GUID>,
    /// 默认路由的代价，越小越优先；没有默认路由就为空，也就是上不了网
    metric: Option<u32>,
}

/// 网卡或默认路由有变化时叫醒系统线程。
pub fn watch(window: HWND) {
    unsafe extern "system" fn on_interface(
        window: *const std::ffi::c_void,
        _: *const MIB_IPINTERFACE_ROW,
        _: MIB_NOTIFICATION_TYPE,
    ) {
        Waker(window as isize).wake(Change::Network);
    }
    unsafe extern "system" fn on_route(
        window: *const std::ffi::c_void,
        _: *const MIB_IPFORWARD_ROW2,
        _: MIB_NOTIFICATION_TYPE,
    ) {
        Waker(window as isize).wake(Change::Network);
    }
    let mut handle = HANDLE::default();
    // SAFETY: 传过去的是窗口句柄，不当指针用；一直不注销，跟进程一起结束
    let watched = unsafe {
        let window = window.0.cast_const();
        [
            NotifyIpInterfaceChange(
                AF_UNSPEC,
                Some(on_interface),
                Some(window),
                false,
                &mut handle,
            ),
            NotifyRouteChange2(AF_UNSPEC, Some(on_route), window, false, &mut handle),
        ]
    };
    for error in watched {
        if error != NO_ERROR {
            log::error!("收不到网络变化的通知：{error:?}");
        }
    }
}

pub fn read() -> Network {
    match pick(adapters()) {
        None => Network::Offline,
        Some(Adapter { wifi: None, .. }) => Network::Wired,
        // 读不到信号时至少是连着的
        Some(Adapter {
            wifi: Some(guid), ..
        }) => Network::Wifi(signal(&guid).map_or(3, bars)),
    }
}

/// 上网走的那块。都上不了网时，有连着的也算，网线优先。
fn pick(adapters: Vec<Adapter>) -> Option<Adapter> {
    adapters
        .into_iter()
        .min_by_key(|adapter| (adapter.metric.unwrap_or(u32::MAX), adapter.wifi.is_some()))
}

fn adapters() -> Vec<Adapter> {
    let routes = default_routes();
    let mut table = ptr::null_mut::<MIB_IF_TABLE2>();
    // SAFETY: 成功时系统分配一张表，行数由 NumEntries 给出；用完释放
    unsafe {
        if GetIfTable2(&mut table) != NO_ERROR {
            return Vec::new();
        }
        let first = (&raw const (*table).Table).cast::<MIB_IF_ROW2>();
        let rows = slice::from_raw_parts(first, (*table).NumEntries as usize);
        let connected = rows.iter().filter(|row| {
            row.InterfaceAndOperStatusFlags._bitfield & HARDWARE != 0
                && row.OperStatus == IfOperStatusUp
        });
        let adapters = connected.map(|row| Adapter {
            wifi: (row.Type == IF_TYPE_IEEE80211).then_some(row.InterfaceGuid),
            metric: routes
                .iter()
                .filter(|(luid, _)| *luid == row.InterfaceLuid.Value)
                .map(|(_, metric)| *metric)
                .min(),
        });
        let adapters = adapters.collect();
        FreeMibTable(table.cast());
        adapters
    }
}

/// 各条默认路由走的网卡和代价。
fn default_routes() -> Vec<(u64, u32)> {
    let mut table = ptr::null_mut::<MIB_IPFORWARD_TABLE2>();
    // SAFETY: 同 adapters
    unsafe {
        if GetIpForwardTable2(AF_UNSPEC, &mut table) != NO_ERROR {
            return Vec::new();
        }
        let first = (&raw const (*table).Table).cast::<MIB_IPFORWARD_ROW2>();
        let rows = slice::from_raw_parts(first, (*table).NumEntries as usize);
        let defaults = rows
            .iter()
            .filter(|row| row.DestinationPrefix.PrefixLength == 0);
        let routes = defaults.map(|row| {
            let mut interface = MIB_IPINTERFACE_ROW {
                Family: row.DestinationPrefix.Prefix.si_family,
                InterfaceLuid: NET_LUID_LH {
                    Value: row.InterfaceLuid.Value,
                },
                ..Default::default()
            };
            // 查不到就只按路由自己的算
            let _ = GetIpInterfaceEntry(&mut interface);
            let metric = row.Metric.saturating_add(interface.Metric);
            (row.InterfaceLuid.Value, metric)
        });
        let routes = routes.collect();
        FreeMibTable(table.cast());
        routes
    }
}

/// 信号强度（dBm）。
///
/// 信号变化有通知（`WLAN_NOTIFICATION_SOURCE_MSM`），但 Win11 24H2 起订阅它要用户同意使用定位，还会一直亮着
/// “正在使用位置信息”。所以改成时钟每分钟醒来时顺便看一眼，读这一项不要定位权限。
fn signal(adapter: &GUID) -> Option<i32> {
    let (mut version, mut client) = (0, HANDLE::default());
    let (mut size, mut data) = (0, ptr::null_mut());
    // SAFETY: 输出指针都有效；成功时系统分配 4 个字节放结果，用完释放
    unsafe {
        if WlanOpenHandle(2, None, &mut version, &mut client) != 0 {
            return None;
        }
        let error = WlanQueryInterface(
            client,
            adapter,
            wlan_intf_opcode_rssi,
            None,
            &mut size,
            &mut data,
            None,
        );
        let strength = (error == 0 && size == 4).then(|| *data.cast::<i32>());
        if error == 0 {
            WlanFreeMemory(data);
        } else {
            log::debug!("读不到无线信号：{error}");
        }
        WlanCloseHandle(client, None);
        strength
    }
}

fn bars(dbm: i32) -> u8 {
    match dbm {
        -60.. => 3,
        -70.. => 2,
        -80.. => 1,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIFI: Option<GUID> = Some(GUID::zeroed());

    fn picked(adapters: &[(Option<GUID>, Option<u32>)]) -> Option<(bool, Option<u32>)> {
        let adapters = adapters.iter();
        let adapter = pick(
            adapters
                .map(|&(wifi, metric)| Adapter { wifi, metric })
                .collect(),
        )?;
        Some((adapter.wifi.is_some(), adapter.metric))
    }

    #[test]
    fn 选出上网的网卡() {
        assert_eq!(picked(&[]), None);
        // 网线和无线都能上网时，走代价小的
        let both = [(WIFI, Some(50)), (None, Some(25))];
        assert_eq!(picked(&both), Some((false, Some(25))));
        let both = [(WIFI, Some(20)), (None, Some(25))];
        assert_eq!(picked(&both), Some((true, Some(20))));
        // 网线插着但上不了网
        assert_eq!(
            picked(&[(None, None), (WIFI, Some(50))]),
            Some((true, Some(50)))
        );
        // 都上不了网
        assert_eq!(picked(&[(WIFI, None), (None, None)]), Some((false, None)));
    }

    #[test]
    fn 信号分档() {
        let steps = [
            (-38, 3),
            (-60, 3),
            (-61, 2),
            (-70, 2),
            (-71, 1),
            (-80, 1),
            (-81, 0),
            (-100, 0),
        ];
        for (dbm, level) in steps {
            assert_eq!(bars(dbm), level, "{dbm}");
        }
    }
}
