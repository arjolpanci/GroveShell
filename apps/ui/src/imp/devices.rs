//! On-demand device pages. Only plain IDs and display strings cross threads.
use super::qs_layout::Page;
use std::{cell::RefCell, sync::mpsc};
use windows::core::{Interface, Result, GUID, HRESULT, HSTRING, PCWSTR};
use windows::Devices::{
    Bluetooth::{BluetoothDevice, BluetoothLEDevice},
    Enumeration::*,
};
use windows::Win32::{
    Devices::FunctionDiscovery::PKEY_Device_FriendlyName, Media::Audio::*, System::Com::*,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Device {
    pub id: String,
    pub name: String,
    pub active: bool,
}

fn endpoint_id(device: &IMMDevice) -> Result<String> {
    // SAFETY: GetId returns an owned, NUL-terminated COM allocation.
    unsafe {
        let p = device.GetId()?;
        let id = p.to_string();
        CoTaskMemFree(Some(p.0.cast()));
        Ok(id?)
    }
}

fn outputs() -> Result<Vec<Device>> {
    // SAFETY: all interfaces remain on the initialized worker apartment.
    unsafe {
        let e: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let current = e
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .and_then(|d| endpoint_id(&d))
            .ok();
        let list = e.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        let mut out = Vec::new();
        for i in 0..list.GetCount()? {
            let Ok(d) = list.Item(i) else { continue };
            let Ok(id) = endpoint_id(&d) else { continue };
            let Ok(value) = d
                .OpenPropertyStore(STGM_READ)
                .and_then(|s| s.GetValue(&PKEY_Device_FriendlyName))
            else {
                continue;
            };
            out.push(Device {
                active: current.as_ref() == Some(&id),
                id,
                name: value.to_string(),
            });
        }
        Ok(out)
    }
}

// IPolicyConfig, see ADR 0013. No calls to the unused vtable slots.
windows_core::imp::define_interface!(
    IPolicyConfig,
    PolicyVtbl,
    0xf8679f50_850a_41cf_9c72_430f290290c8
);
#[repr(C)]
pub struct PolicyVtbl {
    base: windows_core::IUnknown_Vtbl,
    unused: [usize; 10],
    set: unsafe extern "system" fn(*mut std::ffi::c_void, PCWSTR, ERole) -> HRESULT,
}
fn select_output(id: &str) -> Result<()> {
    if !outputs()?.iter().any(|d| d.id == id) {
        return Err(windows_core::Error::from_hresult(
            windows::Win32::Foundation::E_INVALIDARG,
        ));
    }
    let id = HSTRING::from(id);
    // SAFETY: CoCreateInstance queries the exact IID. The COM reference and
    // NUL-terminated endpoint ID outlive both synchronous calls.
    unsafe {
        let policy: IPolicyConfig = CoCreateInstance(
            &GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9),
            None,
            CLSCTX_ALL,
        )?;
        for role in [eConsole, eMultimedia] {
            (policy.vtable().set)(policy.as_raw(), PCWSTR(id.as_ptr()), role).ok()?;
        }
    }
    Ok(())
}

fn bluetooth(change: Option<&Device>) -> Result<Vec<Device>> {
    let mut list = Vec::new();
    for paired in [true, false] {
        for filter in [
            BluetoothDevice::GetDeviceSelectorFromPairingState(paired)?,
            BluetoothLEDevice::GetDeviceSelectorFromPairingState(paired)?,
        ] {
            for d in DeviceInformation::FindAllAsyncAqsFilter(&filter)?.get()? {
                let id = d.Id()?.to_string();
                let name = d.Name()?.to_string();
                if name.is_empty() || list.iter().any(|row: &Device| row.id == id) {
                    continue;
                }
                let pairing = d.Pairing()?;
                if pairing.IsPaired()? != paired || (!paired && !pairing.CanPair()?) {
                    continue;
                }
                let item = Device {
                    id,
                    name,
                    active: paired,
                };
                if change == Some(&item) {
                    let ok = if paired {
                        pairing.UnpairAsync()?.get()?.Status()?
                            == DeviceUnpairingResultStatus::Unpaired
                    } else {
                        pairing.PairAsync()?.get()?.Status()? == DevicePairingResultStatus::Paired
                    };
                    if !ok {
                        break;
                    }
                    return bluetooth(None);
                }
                list.push(item);
            }
        }
    }
    if change.is_some() {
        return Err(windows_core::Error::from_hresult(
            windows::Win32::Foundation::E_FAIL,
        ));
    }
    Ok(list)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Row {
    Device(Device),
    Next,
    Refresh,
    Busy,
    Error,
    Empty,
}
#[derive(Default)]
struct State {
    page: Option<Page>,
    list: Vec<Device>,
    offset: usize,
    confirm: Option<String>,
    pending: Option<mpsc::Receiver<Result<Vec<Device>>>>,
    failed: bool,
}
thread_local! {static STATE: RefCell<State> = RefCell::new(State::default());}
const LIMIT: usize = 4;

type Job = (Page, Option<Device>, mpsc::Sender<Result<Vec<Device>>>);
thread_local! {
    static WORKER:mpsc::SyncSender<Job> = {
        let (tx,rx)=mpsc::sync_channel::<Job>(2);
        let _=std::thread::Builder::new().name("control-devices".into()).spawn(move||{
            // SAFETY: fresh worker, interfaces dropped before apartment teardown.
            if unsafe{CoInitializeEx(None,COINIT_MULTITHREADED)}.is_err(){return;}
            while let Ok((page,change,reply))=rx.recv(){
                let result=if page==Page::Sound {
                    change.as_ref().map_or(Ok(()),|d|select_output(&d.id)).and_then(|_|outputs())
                } else { bluetooth(change.as_ref()) };
                let _=reply.send(result);
            }
            // SAFETY: balances the successful initialization above.
            unsafe{CoUninitialize();}
        });
        tx
    };
}

fn request(page: Page, change: Option<Device>) {
    let (tx, rx) = mpsc::channel();
    STATE.with(|s| {
        *s.borrow_mut() = State {
            page: Some(page),
            pending: Some(rx),
            ..Default::default()
        }
    });
    // Bound discovery work even if a user repeatedly changes pages. Dropping
    // an unsent job disconnects its receiver, which presents Retry.
    WORKER.with(|worker| {
        let _ = worker.try_send((page, change, tx));
    });
}

pub(super) fn enter(page: Page) {
    if matches!(page, Page::Sound | Page::Bluetooth) {
        request(page, None);
    } else {
        STATE.with(|s| *s.borrow_mut() = State::default());
    }
}
pub(super) fn poll() -> bool {
    STATE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(rx) = &s.pending else { return false };
        match rx.try_recv() {
            Ok(Ok(list)) => s.list = list,
            Err(mpsc::TryRecvError::Empty) => return false,
            _ => s.failed = true,
        }
        s.pending = None;
        true
    })
}
impl State {
    fn rows(&self, page: Page) -> Vec<Row> {
        if self.page != Some(page) {
            return vec![];
        }
        if self.pending.is_some() {
            return vec![Row::Busy];
        }
        if self.failed {
            return vec![Row::Error];
        }
        if self.list.is_empty() {
            return vec![Row::Empty];
        }
        let mut rows: Vec<_> = self
            .list
            .iter()
            .skip(self.offset)
            .take(LIMIT)
            .cloned()
            .map(Row::Device)
            .collect();
        if self.list.len() > LIMIT {
            rows.push(Row::Next);
        }
        rows.push(Row::Refresh);
        rows
    }
}
pub(super) fn rows(page: Page) -> Vec<Row> {
    STATE.with(|s| s.borrow().rows(page))
}
pub(super) fn disarm() {
    STATE.with(|s| s.borrow_mut().confirm = None);
}
pub(super) fn label(page: Page, row: &Row) -> String {
    match row {
        Row::Busy => "Checking devices…".into(),
        Row::Error => "Couldn't update devices · Retry".into(),
        Row::Empty => "No devices found · Refresh".into(),
        Row::Refresh => "Refresh devices".into(),
        Row::Next => "More devices".into(),
        Row::Device(d) => {
            let action = if page == Page::Sound {
                if d.active {
                    "Selected"
                } else {
                    "Use"
                }
            } else if !d.active {
                "Pair"
            } else if STATE.with(|s| s.borrow().confirm.as_ref() == Some(&d.id)) {
                "Confirm removal"
            } else {
                "Unpair"
            };
            format!("{action} · {}", d.name)
        }
    }
}
pub(super) fn activate(page: Page, row: Row) {
    match row {
        Row::Busy => (),
        Row::Device(d) => {
            if page == Page::Bluetooth
                && d.active
                && !STATE
                    .with(|s| s.borrow_mut().confirm.replace(d.id.clone()).as_ref() == Some(&d.id))
            {
                return;
            }
            request(page, Some(d));
        }
        Row::Next => STATE.with(|s| {
            let mut s = s.borrow_mut();
            s.confirm = None;
            s.offset += LIMIT;
            if s.offset >= s.list.len() {
                s.offset = 0;
            }
        }),
        _ => request(page, None),
    }
}
#[cfg(test)]
pub(super) fn set_test_devices(page: Page, names: &[&str]) {
    let list = names
        .iter()
        .enumerate()
        .map(|(i, name)| Device {
            id: i.to_string(),
            name: name.to_string(),
            active: i == 0,
        })
        .collect();
    STATE.with(|s| {
        *s.borrow_mut() = State {
            page: Some(page),
            list,
            ..Default::default()
        }
    });
}

#[test]
fn device_pages_are_bounded_and_removal_requires_confirmation() {
    let list = (0..12)
        .map(|i| Device {
            id: i.to_string(),
            name: "Headset".into(),
            active: true,
        })
        .collect();
    let page = Page::Bluetooth;
    STATE.with(|s| {
        *s.borrow_mut() = State {
            page: Some(page),
            list,
            ..Default::default()
        }
    });
    let first = rows(page);
    assert_eq!(first.len(), LIMIT + 2);
    activate(page, first[0].clone());
    assert!(label(page, &first[0]).starts_with("Confirm"));
    assert!(!label(page, &first[1]).starts_with("Confirm"));
    activate(page, Row::Next);
    assert_ne!(first[0], rows(page)[0]);
    assert!(rows(Page::Sound).is_empty());
    enter(Page::Home);
}
