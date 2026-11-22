//! Single-monitor control of the coordinator's remote IDD, never a console DPI
//! setter. Keep this object on the runtime's pumped desktop thread. IOCTL success
//! acknowledges a hint; the caller separately fences new mappings and pictures.
//! Drop only closes the retained handle. Restoration is explicit and observable.
use crate::windows_session::{Authority, DisplayGrant};
pub(crate) type EpochEnded = crate::windows_session::DisplayEpochEnded;
use anyhow::{Context, Result, bail, ensure};
use anyremote_windows_control::{DisplayTracker, TrackedWindow};
use windows::{
    Win32::{
        Devices::DeviceAndDriverInstallation::*,
        Foundation::{CloseHandle, GENERIC_WRITE, HANDLE},
        Graphics::Gdi::{
            DISPLAY_DEVICE_ACTIVE, DISPLAY_DEVICEW, EnumDisplayDevicesW, MONITOR_DEFAULTTONULL,
            MonitorFromWindow,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
            SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
        },
        System::{IO::DeviceIoControl, RemoteDesktop::ProcessIdToSessionId},
        UI::WindowsAndMessaging::EDD_GET_DEVICE_INTERFACE_NAME,
    },
    core::{GUID, PCWSTR},
};

const INTERFACE: GUID = GUID::from_u128(0xc50f9cb7_9a82_4ec7_a83e_29df11750d92);
const SET_SCALE: u32 = (0x22 << 16) | (2 << 14) | (0x801 << 2);
const STANDARD_PERCENT: [u32; 12] = [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

struct Device(HANDLE);
impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: this non-inherited device handle is exclusively owned.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MonitorIdentity {
    interface: String,
    instance: String,
}
#[derive(Clone, Copy)]
struct Scale {
    dpi: u32,
    revision: u64,
}

/// A restoration was submitted but a later native topology/DPI observation has
/// not confirmed it. Retry observation on display events, never resend the hint.
#[derive(Debug)]
pub(crate) struct RestorePending;
impl std::fmt::Display for RestorePending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("original remote display scale is awaiting native confirmation")
    }
}
impl std::error::Error for RestorePending {}

pub(crate) struct Controller {
    grant: DisplayGrant,
    device: Device,
    instance: String,
    interface: String,
    monitor: MonitorIdentity,
    tracker: DisplayTracker,
    original: Scale,
    original_hint_percent: Option<u32>,
    restoration: Restoration,
}

impl Controller {
    /// None preserves configuration for standalone and unassigned coordinated
    /// hosts. An assigned but missing/ambiguous/wrong display is an error.
    pub(crate) fn open(authority: &Authority, window: &TrackedWindow) -> Result<Option<Self>> {
        let Some(grant) = authority.remote_display_grant()? else {
            return Ok(None);
        };
        let instance = format!(
            "SWD\\REMOTEDISPLAYENUM\\ANYREMOTE_REMOTEDISPLAY&SESSIONID_{:04X}",
            grant.session.session_id
        );
        let interface = interface_for(&instance)?;
        let path = wide(&interface);
        // SAFETY: discovery selected exactly one present interface belonging to
        // the fixed session device. The driver independently checks the caller's
        // session via identification impersonation. No handle inheritance.
        let device = Device(
            unsafe {
                CreateFileW(
                    PCWSTR(path.as_ptr()),
                    GENERIC_WRITE.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    None,
                )
            }
            .context("open assigned remote IDD")?,
        );
        let mut tracker = DisplayTracker::new()?;
        let (monitor, original) = observe(
            &mut tracker,
            &instance,
            Some(window),
            grant.session.session_id,
        )?;
        ensure!(
            interface_for(&instance)?.eq_ignore_ascii_case(&interface),
            "remote IDD changed while opening"
        );
        authority.verify_display_grant(&grant, false)?;
        // Restore the observed effective DPI, not an unknown historical hint.
        // Nonstandard originals retain a read-only controller: a matching
        // request needs no write, and other requests must preserve the source.
        let original_hint_percent = reversible_percent(original.dpi);
        Ok(Some(Self {
            grant,
            device,
            instance,
            interface,
            monitor,
            tracker,
            original,
            original_hint_percent,
            restoration: Restoration::default(),
        }))
    }

    pub(crate) fn original_dpi(&self) -> u32 {
        self.original.dpi
    }

    /// Keep an already matching actual DPI without any write. Otherwise choose
    /// the nearest standard effective DPI only when the original is restorable;
    /// ties select the higher DPI. The caller reports an adjusted selection.
    pub(crate) fn select_dpi(&self, requested: u32, current: u32) -> Option<u32> {
        select_dpi(self.original_hint_percent.is_some(), requested, current)
    }

    /// Read-only cleanup fence, including after successful scale restoration.
    /// Call immediately before any original window-placement restoration.
    pub(crate) fn check_restore_authority(&mut self, authority: &Authority) -> Result<()> {
        self.sample(authority, None, true).map(|_| ())
    }

    /// Monitor DPI, not GetDpiForWindow's awareness-dependent APP DPI.
    pub(crate) fn observe(
        &mut self,
        authority: &Authority,
        window: Option<&TrackedWindow>,
    ) -> Result<u32> {
        Ok(self.sample(authority, window, false)?.dpi)
    }

    /// Submit one display-scale hint. No synchronous application/DPI guarantee.
    pub(crate) fn request_dpi(&mut self, authority: &Authority, dpi: u32) -> Result<()> {
        let current = self.sample(authority, None, false)?;
        if !self.restoration.dirty && current.dpi == dpi {
            return Ok(());
        }
        ensure!(
            self.original_hint_percent.is_some(),
            "original effective DPI cannot be restored"
        );
        let percent =
            reversible_percent(dpi).context("target DPI is not a selected standard scale")?;
        authority.verify_display_grant(&self.grant, false)?;
        let sequence = self.restoration.requested(dpi)?;
        // Dirty precedes the call: an uncertain native failure cannot erase an
        // already admitted or partially processed configuration request.
        self.write_scale(authority, percent, false)?;
        self.restoration.accepted(sequence);
        Ok(())
    }

    /// The caller has observed a new frame beyond its latest mapping barrier.
    /// Recheck native scale and that this was the latest successful hint. A
    /// confirmed round trip to the original scale needs no extra no-op restore.
    pub(crate) fn confirm_dpi(
        &mut self,
        authority: &Authority,
        window: &TrackedWindow,
        dpi: u32,
    ) -> Result<()> {
        let current = self.sample(authority, Some(window), false)?;
        ensure!(
            current.dpi == dpi,
            "remote DPI changed before frame confirmation: expected {dpi}, observed {}, original {}",
            current.dpi,
            self.original_dpi()
        );
        self.restoration.confirm(self.original.dpi, current)
    }

    /// Cleanup-only: allowed after Return revocation while the same coordinator
    /// and original remote epoch still live. EpochEnded means close without any
    /// write; other errors do not prove retirement. RestorePending keeps ownership.
    /// A potentially unobserved earlier hint is always countermanded, even when
    /// the current pixels still show the original DPI. No implicit retry budget.
    pub(crate) fn restore(&mut self, authority: &Authority) -> Result<()> {
        let current = self.sample(authority, None, true)?;
        authority.verify_display_grant(&self.grant, true)?;
        match self.restoration.restore(self.original, current)? {
            RestoreAction::Complete => Ok(()),
            RestoreAction::Submit(sequence) => {
                self.write_scale(
                    authority,
                    self.original_hint_percent
                        .context("original effective DPI cannot be restored")?,
                    true,
                )?;
                self.restoration.accepted(sequence);
                Err(RestorePending.into())
            }
            RestoreAction::Pending => Err(RestorePending.into()),
        }
    }

    fn sample(
        &mut self,
        authority: &Authority,
        window: Option<&TrackedWindow>,
        cleanup: bool,
    ) -> Result<Scale> {
        authority.verify_display_grant(&self.grant, cleanup)?;
        ensure!(
            interface_for(&self.instance)?.eq_ignore_ascii_case(&self.interface),
            "assigned remote IDD interface changed"
        );
        let (monitor, scale) = observe(
            &mut self.tracker,
            &self.instance,
            window,
            self.grant.session.session_id,
        )?;
        same_monitor(&self.monitor, &monitor)?;
        authority.verify_display_grant(&self.grant, cleanup)?;
        Ok(scale)
    }

    fn write_scale(&self, authority: &Authority, percent: u32, cleanup: bool) -> Result<()> {
        // The caller has just checked authority before marking the submission.
        // No fallible pre-write operation follows that sticky state transition.
        let request = [1u32, percent];
        let mut returned = 0;
        // SAFETY: bounded versioned input lives through this synchronous call;
        // this is the original device handle, never a rediscovered replacement.
        // The scalar driver operation also rejects a topology with != 1 monitor.
        unsafe {
            DeviceIoControl(
                self.device.0,
                SET_SCALE,
                Some(request.as_ptr().cast()),
                size_of_val(&request) as u32,
                None,
                0,
                Some(&mut returned),
                None,
            )
        }
        .context("submit assigned remote IDD scale")?;
        authority.verify_display_grant(&self.grant, cleanup)
    }
}

#[derive(Clone, Copy)]
struct Hint {
    sequence: u64,
    dpi: u32,
    accepted: bool,
    confirmed: bool,
}
#[derive(Default)]
struct Restoration {
    dirty: bool,
    sequence: u64,
    latest: Option<Hint>,
    submitted_revision: Option<u64>,
}
#[derive(Debug, PartialEq, Eq)]
enum RestoreAction {
    Complete,
    Submit(u64),
    Pending,
}
impl Restoration {
    fn requested(&mut self, dpi: u32) -> Result<u64> {
        ensure!(
            self.submitted_revision.is_none(),
            "display restoration is in progress"
        );
        ensure!(
            self.latest.is_none_or(|hint| hint.confirmed),
            "previous display hint has not been confirmed"
        );
        self.submit(dpi)
    }
    fn submit(&mut self, dpi: u32) -> Result<u64> {
        let sequence = self
            .sequence
            .checked_add(1)
            .context("display hint sequence exhausted")?;
        self.sequence = sequence;
        self.dirty = true;
        self.latest = Some(Hint {
            sequence,
            dpi,
            accepted: false,
            confirmed: false,
        });
        Ok(sequence)
    }
    fn accepted(&mut self, sequence: u64) {
        // Only the synchronous call associated with this sequence may record
        // success. A stale success can never confirm a newer or failed hint.
        if let Some(hint) = self
            .latest
            .as_mut()
            .filter(|hint| hint.sequence == sequence)
        {
            hint.accepted = true;
        }
    }
    fn confirm(&mut self, original_dpi: u32, current: Scale) -> Result<()> {
        ensure!(
            self.submitted_revision.is_none(),
            "display restoration is in progress"
        );
        if let Some(hint) = &mut self.latest {
            ensure!(
                hint.accepted && hint.dpi == current.dpi,
                "latest display hint is not confirmed by native effective DPI"
            );
            hint.confirmed = true;
        } else {
            ensure!(
                current.dpi == original_dpi,
                "display scale changed outside this controller"
            );
        }
        self.dirty = current.dpi != original_dpi;
        Ok(())
    }
    fn restore(&mut self, original: Scale, current: Scale) -> Result<RestoreAction> {
        if !self.dirty {
            ensure!(
                current.dpi == original.dpi,
                "display scale changed outside this controller"
            );
            return Ok(RestoreAction::Complete);
        }
        let Some(submitted) = self.submitted_revision else {
            let sequence = self.submit(original.dpi)?;
            self.submitted_revision = Some(current.revision);
            return Ok(RestoreAction::Submit(sequence));
        };
        if current.revision > submitted
            && current.dpi == original.dpi
            && self
                .latest
                .is_some_and(|hint| hint.accepted && hint.dpi == original.dpi)
        {
            self.dirty = false;
            self.submitted_revision = None;
            if let Some(hint) = &mut self.latest {
                hint.confirmed = true;
            }
            Ok(RestoreAction::Complete)
        } else {
            Ok(RestoreAction::Pending)
        }
    }
}

fn reversible_percent(dpi: u32) -> Option<u32> {
    let scaled = dpi.checked_mul(100)?;
    if scaled % 96 != 0 {
        return None;
    }
    let percent = scaled / 96;
    STANDARD_PERCENT.contains(&percent).then_some(percent)
}

fn select_dpi(restorable: bool, requested: u32, current: u32) -> Option<u32> {
    if requested == current {
        return Some(current);
    }
    if !restorable || !(96..=480).contains(&requested) {
        return None;
    }
    STANDARD_PERCENT
        .iter()
        .map(|percent| percent * 96 / 100)
        .min_by_key(|dpi| (dpi.abs_diff(requested), std::cmp::Reverse(*dpi)))
}
fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}
fn text(value: &[u16]) -> Result<String> {
    let end = value
        .iter()
        .position(|c| *c == 0)
        .context("unterminated native device string")?;
    ensure!(end > 0, "empty native device string");
    Ok(String::from_utf16(&value[..end])?)
}
fn one_interface(value: &[u16]) -> Result<String> {
    ensure!(
        value.len() >= 2 && value.ends_with(&[0, 0]),
        "invalid device interface list"
    );
    let end = value.iter().position(|v| *v == 0).expect("terminated list");
    ensure!(
        end > 0 && value[end..].iter().all(|v| *v == 0),
        "expected exactly one assigned remote IDD interface"
    );
    Ok(String::from_utf16(&value[..end])?)
}
fn interface_for(instance: &str) -> Result<String> {
    let instance = wide(instance);
    for _ in 0..3 {
        let mut count = 0;
        // SAFETY: fixed class and exact terminated device instance, bounded output.
        let result = unsafe {
            CM_Get_Device_Interface_List_SizeW(
                &mut count,
                &INTERFACE,
                PCWSTR(instance.as_ptr()),
                CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
            )
        };
        ensure!(
            result == CR_SUCCESS && (2..=32768).contains(&count),
            "remote IDD list size failed: {}",
            result.0
        );
        let mut list = vec![0u16; count as usize];
        // SAFETY: output covers the reported UTF-16 length. Only actual PnP size
        // races are retried; no discovery polling or fallback to another device.
        let result = unsafe {
            CM_Get_Device_Interface_ListW(
                &INTERFACE,
                PCWSTR(instance.as_ptr()),
                &mut list,
                CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
            )
        };
        if result == CR_BUFFER_SMALL {
            continue;
        }
        ensure!(
            result == CR_SUCCESS,
            "remote IDD discovery failed: {}",
            result.0
        );
        return one_interface(&list);
    }
    bail!("remote IDD interface changed during discovery")
}

fn same_monitor(expected: &MonitorIdentity, actual: &MonitorIdentity) -> Result<()> {
    ensure!(
        expected.interface.eq_ignore_ascii_case(&actual.interface)
            && expected.instance.eq_ignore_ascii_case(&actual.instance),
        "assigned remote monitor was replaced"
    );
    Ok(())
}

fn observe(
    tracker: &mut DisplayTracker,
    instance: &str,
    window: Option<&TrackedWindow>,
    session: u32,
) -> Result<(MonitorIdentity, Scale)> {
    let monitors = tracker.refresh()?;
    ensure!(
        monitors.len() == 1,
        "remote display assignment requires exactly one active monitor"
    );
    let snapshot = monitors[0].snapshot()?;
    if let Some(window) = window {
        let target = window.snapshot()?;
        let mut actual_session = 0;
        // SAFETY: retained tracked target is checked before and after the native
        // PID/monitor observations. No window movement or input occurs.
        unsafe {
            ProcessIdToSessionId(target.pid, &mut actual_session)?;
            ensure!(
                actual_session == session,
                "source window belongs to another session"
            );
            ensure!(
                MonitorFromWindow(window.hwnd(), MONITOR_DEFAULTTONULL) == snapshot.monitor,
                "source window is outside the assigned monitor"
            );
        }
        window.validate()?;
    }
    let name = wide(&snapshot.device_name);
    let mut interfaces = Vec::new();
    for index in 0..=64 {
        let mut device = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: asks only for monitor interfaces of this observed GDI device.
        if !unsafe {
            EnumDisplayDevicesW(
                PCWSTR(name.as_ptr()),
                index,
                &mut device,
                EDD_GET_DEVICE_INTERFACE_NAME,
            )
        }
        .as_bool()
        {
            break;
        }
        ensure!(index < 64, "monitor interface enumeration exceeds bound");
        if device.StateFlags.contains(DISPLAY_DEVICE_ACTIVE) {
            interfaces.push(text(&device.DeviceID)?);
        }
    }
    ensure!(
        interfaces.len() == 1,
        "assigned GDI monitor has no unique native interface"
    );
    let interface = interfaces.pop().unwrap();
    let monitor_instance = monitor_parent(&interface, instance)?;
    let after = monitors[0].snapshot()?;
    ensure!(
        after == snapshot && snapshot.dpi[0] == snapshot.dpi[1] && snapshot.dpi[0] > 0,
        "remote monitor changed during DPI observation"
    );
    Ok((
        MonitorIdentity {
            interface,
            instance: monitor_instance,
        },
        Scale {
            dpi: snapshot.dpi[0],
            revision: snapshot.revision,
        },
    ))
}

struct DeviceInfo(HDEVINFO);
impl Drop for DeviceInfo {
    fn drop(&mut self) {
        // SAFETY: only this enumeration set is owned, not any device in it.
        unsafe {
            let _ = SetupDiDestroyDeviceInfoList(self.0);
        }
    }
}
fn monitor_parent(interface: &str, expected: &str) -> Result<String> {
    // SAFETY: an empty local information set; no device installation/removal.
    let set = DeviceInfo(unsafe { SetupDiCreateDeviceInfoList(None, None) }?);
    let mut data = SP_DEVICE_INTERFACE_DATA {
        cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
        ..Default::default()
    };
    let path = wide(interface);
    // SAFETY: read-only lookup of the observed monitor's exact interface.
    unsafe { SetupDiOpenDeviceInterfaceW(set.0, PCWSTR(path.as_ptr()), 0, Some(&mut data)) }?;
    let mut needed = 0;
    // SAFETY: the first call only obtains the required detail size.
    let _ =
        unsafe { SetupDiGetDeviceInterfaceDetailW(set.0, &data, None, 0, Some(&mut needed), None) };
    ensure!(
        (size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32..=65536).contains(&needed),
        "invalid monitor device detail size"
    );
    let mut storage = vec![0u64; (needed as usize).div_ceil(8)];
    let detail = storage
        .as_mut_ptr()
        .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
    let mut node = SP_DEVINFO_DATA {
        cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
        ..Default::default()
    };
    // SAFETY: u64 storage supplies required alignment/size; structures have their
    // documented cbSize and Windows fills the monitor devnode on success.
    unsafe {
        (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
        SetupDiGetDeviceInterfaceDetailW(
            set.0,
            &data,
            Some(detail),
            needed,
            None,
            Some(&mut node),
        )?;
    }
    let monitor = node_id(node.DevInst)?;
    let mut current = node.DevInst;
    for _ in 0..32 {
        if node_id(current)?.eq_ignore_ascii_case(expected) {
            return Ok(monitor);
        }
        let mut parent = 0;
        // SAFETY: native parent lookup is read-only. A missing/racing chain is
        // rejected rather than accepting friendly names or display ordinals.
        let result = unsafe { CM_Get_Parent(&mut parent, current, 0) };
        ensure!(
            result == CR_SUCCESS && parent != current,
            "monitor ancestry does not prove the assigned remote IDD"
        );
        current = parent;
    }
    bail!("monitor device ancestry exceeds bound")
}
fn node_id(node: u32) -> Result<String> {
    let mut value = [0u16; 1024];
    // SAFETY: fixed bounded buffer; a longer/missing identity fails closed.
    let result = unsafe { CM_Get_Device_IDW(node, &mut value, 0) };
    ensure!(
        result == CR_SUCCESS,
        "read monitor device identity failed: {}",
        result.0
    );
    text(&value)
}

#[cfg(test)]
#[path = "remote_display_tests.rs"]
mod tests;
