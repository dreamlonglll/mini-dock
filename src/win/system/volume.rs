//! 默认播放设备的音量。

use windows::Win32::{
    Media::Audio::{
        AUDIO_VOLUME_NOTIFICATION_DATA, DEVICE_STATE, EDataFlow, ERole,
        Endpoints::{
            IAudioEndpointVolume, IAudioEndpointVolumeCallback, IAudioEndpointVolumeCallback_Impl,
        },
        IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator,
        eConsole, eRender,
    },
    System::Com::{CLSCTX_ALL, CoCreateInstance},
};
use windows::core::{PCWSTR, Result, implement};

use super::{Change, Volume, Waker};

pub struct Speaker {
    devices: IMMDeviceEnumerator,
    /// 系统不一定替我们留着回调对象，自己拿住
    _switched: IMMNotificationClient,
    changed: IAudioEndpointVolumeCallback,
    /// 当前的默认播放设备，没有就为空
    endpoint: Option<IAudioEndpointVolume>,
}

impl Speaker {
    pub fn new(waker: Waker) -> Result<Self> {
        let switched: IMMNotificationClient = Listener(waker).into();
        // SAFETY: 标准的 COM 调用，本线程已初始化 COM；回调对象和 Speaker 一样长命
        let devices: IMMDeviceEnumerator = unsafe {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            devices.RegisterEndpointNotificationCallback(&switched)?;
            devices
        };
        Ok(Self {
            devices,
            _switched: switched,
            changed: Listener(waker).into(),
            endpoint: None,
        })
    }

    /// 没有设备，或者它的服务断了，需要再找一次。
    pub fn is_lost(&self) -> bool {
        self.endpoint.is_none()
    }

    /// 换成现在的默认播放设备。
    pub fn reopen(&mut self) {
        // SAFETY: 标准的 COM 调用
        unsafe {
            if let Some(old) = self.endpoint.take() {
                let _ = old.UnregisterControlChangeNotify(&self.changed);
            }
            let open = || -> Result<IAudioEndpointVolume> {
                let device = self.devices.GetDefaultAudioEndpoint(eRender, eConsole)?;
                let endpoint: IAudioEndpointVolume = device.Activate(CLSCTX_ALL, None)?;
                endpoint.RegisterControlChangeNotify(&self.changed)?;
                Ok(endpoint)
            };
            self.endpoint = open()
                .inspect_err(|error| log::debug!("没有播放设备：{error}"))
                .ok();
        }
    }

    pub fn read(&mut self) -> Option<Volume> {
        let endpoint = self.endpoint.as_ref()?;
        // SAFETY: 标准的 COM 调用
        let read = || unsafe {
            Result::Ok(Volume {
                percent: percent(endpoint.GetMasterVolumeLevelScalar()?),
                muted: endpoint.GetMute()?.as_bool(),
            })
        };
        match read() {
            Ok(volume) => Some(volume),
            Err(error) => {
                log::debug!("读不到音量：{error}");
                self.endpoint = None;
                None
            }
        }
    }
}

fn percent(scalar: f32) -> u8 {
    (scalar.clamp(0.0, 1.0) * 100.0).round() as u8
}

/// 系统在它自己的线程上调用，只管叫醒我们。
#[implement(IMMNotificationClient, IAudioEndpointVolumeCallback)]
struct Listener(Waker);

impl IMMNotificationClient_Impl for Listener_Impl {
    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, role: ERole, _: &PCWSTR) -> Result<()> {
        // 换一次设备，每种用途各通知一遍
        if flow == eRender && role == eConsole {
            self.0.wake(Change::Device);
        }
        Ok(())
    }

    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> Result<()> {
        Ok(())
    }

    fn OnDeviceAdded(&self, _: &PCWSTR) -> Result<()> {
        Ok(())
    }

    fn OnDeviceRemoved(&self, _: &PCWSTR) -> Result<()> {
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _: &PCWSTR,
        _: &windows::Win32::Foundation::PROPERTYKEY,
    ) -> Result<()> {
        Ok(())
    }
}

impl IAudioEndpointVolumeCallback_Impl for Listener_Impl {
    fn OnNotify(&self, _: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> Result<()> {
        self.0.wake(Change::Volume);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 音量取整() {
        // 系统里的 30% 存下来是 0.29999998
        assert_eq!(percent(0.299_999_98), 30);
        assert_eq!(percent(0.0), 0);
        assert_eq!(percent(1.0), 100);
        assert_eq!(percent(1.000_000_1), 100);
    }
}
