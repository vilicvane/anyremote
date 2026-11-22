use super::*;
use windows::{Win32::Foundation::PROPERTYKEY, core::implement};

#[implement(IMMNotificationClient)]
struct Notification {
    id: String,
    default_output: bool,
    changed: Arc<Event>,
}
impl Notification_Impl {
    fn matches(&self, id: &PCWSTR) -> bool {
        // SAFETY: Windows supplies a terminated endpoint ID for this callback.
        !id.is_null() && unsafe { id.to_string() }.is_ok_and(|id| id == self.id)
    }
    fn signal(&self) {
        let _ = self.changed.signal();
    }
}
impl IMMNotificationClient_Impl for Notification_Impl {
    fn OnDeviceStateChanged(&self, id: &PCWSTR, state: DEVICE_STATE) -> windows::core::Result<()> {
        if state != DEVICE_STATE_ACTIVE && self.matches(id) {
            self.signal()
        }
        Ok(())
    }
    fn OnDeviceAdded(&self, _: &PCWSTR) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnDeviceRemoved(&self, id: &PCWSTR) -> windows::core::Result<()> {
        if self.matches(id) {
            self.signal()
        }
        Ok(())
    }
    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        id: &PCWSTR,
    ) -> windows::core::Result<()> {
        if self.default_output && flow == eRender && role == eMultimedia && !self.matches(id) {
            self.signal()
        }
        Ok(())
    }
    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> windows::core::Result<()> {
        Ok(())
    }
}

fn id(device: &IMMDevice) -> Result<String> {
    // SAFETY: GetId returns a CoTaskMem-allocated string, released after copying.
    unsafe {
        let raw = device.GetId()?;
        let value = raw.to_string();
        CoTaskMemFree(Some(raw.0.cast()));
        Ok(value?)
    }
}

pub(super) struct Watch {
    enumerator: IMMDeviceEnumerator,
    callback: IMMNotificationClient,
}
impl Watch {
    pub(super) fn new(
        enumerator: &IMMDeviceEnumerator,
        device: &IMMDevice,
        default_output: bool,
        changed: Arc<Event>,
    ) -> Result<Self> {
        let selected = id(device)?;
        let callback: IMMNotificationClient = Notification {
            id: selected.clone(),
            default_output,
            changed,
        }
        .into();
        // SAFETY: the registration holds stable COM objects until Watch::drop.
        unsafe {
            enumerator.RegisterEndpointNotificationCallback(&callback)?;
        }
        let watch = Self {
            enumerator: enumerator.clone(),
            callback,
        };
        // Close the selection/registration race before reporting readiness.
        // SAFETY: these read-only calls inspect the same still-owned endpoint
        // and enumerator on their opening MTA thread.
        unsafe {
            ensure!(
                device.GetState()? == DEVICE_STATE_ACTIVE,
                "render endpoint is unavailable"
            );
            if default_output {
                ensure!(
                    id(&enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia)?)? == selected,
                    "default render endpoint changed while opening"
                );
            }
        }
        Ok(watch)
    }
}
impl Drop for Watch {
    fn drop(&mut self) {
        // SAFETY: both COM references outlive removal on the registering MTA.
        unsafe {
            let _ = self
                .enumerator
                .UnregisterEndpointNotificationCallback(&self.callback);
        }
    }
}
