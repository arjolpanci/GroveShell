//! Best-effort Wi-Fi radio on/off via `wlanapi.dll`, for the Quick
//! Settings panel's Wi-Fi toggle chip. A machine with no wireless
//! adapter, or with the WLAN AutoConfig service stopped, just reports
//! "unavailable" — this never fails the rest of the panel.

use windows::core::GUID;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::NetworkManagement::WiFi::{
    wlan_intf_opcode_radio_state, WlanCloseHandle, WlanEnumInterfaces, WlanFreeMemory,
    WlanOpenHandle, WlanQueryInterface, WlanSetInterface, WLAN_INTERFACE_INFO_LIST,
    WLAN_OPCODE_VALUE_TYPE, WLAN_PHY_RADIO_STATE, WLAN_RADIO_STATE,
};

const DOT11_RADIO_STATE_ON: u32 = 1;
const DOT11_RADIO_STATE_OFF: u32 = 2;

#[derive(Clone, Debug)]
pub(crate) struct Network {
    pub id: NetworkId,
    pub name: String,
    pub profile: String,
    pub signal: u32,
    pub secured: bool,
    pub connected: bool,
    pub connectable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(crate) struct NetworkId {
    adapter: GUID,
    ssid: Vec<u8>,
    auth: i32,
    cipher: i32,
    infrastructure: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Setup {
    Open,
    Personal,
    Windows,
}

impl Network {
    pub fn setup(&self) -> Setup {
        use windows::Win32::NetworkManagement::WiFi::*;
        if !self.connectable || !self.id.infrastructure || self.id.ssid.is_empty()
            || !self.profile.is_empty() || self.connected
        {
            return Setup::Windows;
        }
        match (DOT11_AUTH_ALGORITHM(self.id.auth), DOT11_CIPHER_ALGORITHM(self.id.cipher), self.secured) {
            (DOT11_AUTH_ALGO_80211_OPEN, DOT11_CIPHER_ALGO_NONE, false) => Setup::Open,
            (DOT11_AUTH_ALGO_RSNA_PSK | DOT11_AUTH_ALGO_WPA3_SAE, DOT11_CIPHER_ALGO_CCMP, true) => Setup::Personal,
            _ => Setup::Windows,
        }
    }
}

#[cfg(test)]
impl NetworkId {
    pub fn example(index: u8, secured: bool) -> Self {
        use windows::Win32::NetworkManagement::WiFi::*;
        Self {
            ssid: vec![index],
            auth: if secured { DOT11_AUTH_ALGO_RSNA_PSK } else { DOT11_AUTH_ALGO_80211_OPEN }.0,
            cipher: if secured { DOT11_CIPHER_ALGO_CCMP } else { DOT11_CIPHER_ALGO_NONE }.0,
            infrastructure: true,
            ..Default::default()
        }
    }
}

/// Copy the variable-length WLAN allocation while its handle is live.
pub(crate) fn available_networks() -> Result<Vec<Network>, u32> {
    with_first_interface(|handle, guid| unsafe {
        use windows::Win32::NetworkManagement::WiFi::*;
        let mut list = std::ptr::null_mut();
        let status = WlanGetAvailableNetworkList(handle, guid, 0, None, &mut list);
        if status != 0 || list.is_null() {
            return Some(Err(if status == 0 { 1 } else { status }));
        }
        // SAFETY: WLAN owns a contiguous array with dwNumberOfItems entries;
        // all strings/flags are copied before WlanFreeMemory below.
        let entries =
            std::slice::from_raw_parts((*list).Network.as_ptr(), (*list).dwNumberOfItems as usize);
        let mut networks: Vec<Network> = entries
            .iter()
            .map(|n| Network {
                id: NetworkId {
                    adapter: *guid,
                    ssid: n.dot11Ssid.ucSSID[..(n.dot11Ssid.uSSIDLength as usize).min(32)].to_vec(),
                    auth: n.dot11DefaultAuthAlgorithm.0,
                    cipher: n.dot11DefaultCipherAlgorithm.0,
                    infrastructure: n.dot11BssType == dot11_BSS_type_infrastructure,
                },
                name: String::from_utf8_lossy(
                    &n.dot11Ssid.ucSSID[..(n.dot11Ssid.uSSIDLength as usize).min(32)],
                )
                .into_owned(),
                profile: String::from_utf16_lossy(
                    &n.strProfileName
                        [..n.strProfileName.iter().position(|c| *c == 0).unwrap_or(256)],
                ),
                signal: n.wlanSignalQuality.min(100),
                secured: n.bSecurityEnabled.as_bool(),
                connected: n.dwFlags & WLAN_AVAILABLE_NETWORK_CONNECTED != 0,
                connectable: n.bNetworkConnectable.as_bool(),
            })
            .collect();
        WlanFreeMemory(list as *const _);
        networks.sort_by(|a, b| {
            b.connected
                .cmp(&a.connected)
                .then(a.name.cmp(&b.name))
                .then(b.profile.cmp(&a.profile))
        });
        networks.dedup_by(|a, b| a.id == b.id);
        Some(Ok(networks))
    })
    .unwrap_or(Err(1062))
}

pub(crate) fn scan() {
    with_first_interface(|handle, guid| {
        // SAFETY: live interface and client handle; optional parameters are null.
        unsafe {
            windows::Win32::NetworkManagement::WiFi::WlanScan(handle, guid, None, None, None);
        }
        Some(())
    });
}

pub(crate) fn connect_saved(profile: &str) -> u32 {
    with_first_interface(|handle, guid| {
        use windows::Win32::NetworkManagement::WiFi::*;
        let profile = windows::core::HSTRING::from(profile);
        let params = WLAN_CONNECTION_PARAMETERS {
            wlanConnectionMode: wlan_connection_mode_profile,
            strProfile: windows::core::PCWSTR(profile.as_ptr()),
            dot11BssType: dot11_BSS_type_infrastructure,
            ..Default::default()
        };
        // SAFETY: profile, parameters and handle remain live for the call.
        Some(unsafe { WlanConnect(handle, guid, &params, None) })
    })
    .unwrap_or(1062)
}

// Never clone, format or persist either the passphrase or profile buffer.
#[derive(Default)]
pub(crate) struct Secret(Vec<u16>);

impl Drop for Secret {
    fn drop(&mut self) {
        for unit in &mut self.0 {
            // SAFETY: unique access to a live element, including on cancellation.
            unsafe { std::ptr::write_volatile(unit, 0) };
        }
    }
}

impl Secret {
    pub fn edit(&mut self, unit: u16) {
        if unit == 8 {
            if let Some(last) = self.0.last_mut() {
                // SAFETY: erase the character before shortening the buffer.
                unsafe { std::ptr::write_volatile(last, 0) };
                self.0.pop();
            }
        } else if (32..=126).contains(&unit) && self.0.len() < 63 {
            if self.0.is_empty() {
                self.0.reserve(63);
            }
            self.0.push(unit);
        }
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }
}

fn temporary_profile(network: &Network, password: &Secret) -> Option<Secret> {
    use windows::Win32::NetworkManagement::WiFi::DOT11_AUTH_ALGO_WPA3_SAE;
    let (auth, cipher) = match network.setup() {
        Setup::Open if password.len() == 0 => ("open", "none"),
        Setup::Personal if (8..=63).contains(&password.len()) => {
            let sae = network.id.auth == DOT11_AUTH_ALGO_WPA3_SAE.0;
            (if sae { "WPA3SAE" } else { "WPA2PSK" }, "AES")
        }
        _ => return None,
    };
    // SSIDs are bytes. Hex preserves their identity without accepting XML.
    let hex: String = network.id.ssid.iter().map(|b| format!("{b:02X}")).collect();
    let head = format!(r#"<WLANProfile xmlns="http://www.microsoft.com/networking/WLAN/profile/v1"><name>GroveShell-{hex}</name><SSIDConfig><SSID><hex>{hex}</hex></SSID></SSIDConfig><connectionType>ESS</connectionType><connectionMode>manual</connectionMode><MSM><security><authEncryption><authentication>{auth}</authentication><encryption>{cipher}</encryption><useOneX>false</useOneX></authEncryption>"#);
    // Reserve before adding secrets, including worst-case XML expansion.
    let mut xml = Secret(Vec::with_capacity(head.len() + 1024));
    xml.0.extend(head.encode_utf16());
    if password.len() > 0 {
        xml.0.extend("<sharedKey><keyType>passPhrase</keyType><protected>false</protected><keyMaterial>".encode_utf16());
        for &unit in &password.0 {
            match unit as u8 {
                b'&' => xml.0.extend("&amp;".encode_utf16()),
                b'<' => xml.0.extend("&lt;".encode_utf16()),
                b'>' => xml.0.extend("&gt;".encode_utf16()),
                _ => xml.0.push(unit),
            }
        }
        xml.0.extend("</keyMaterial></sharedKey>".encode_utf16());
    }
    xml.0.extend("</security></MSM></WLANProfile>".encode_utf16());
    xml.0.push(0);
    Some(xml)
}

pub(crate) fn join(id: &NetworkId, password: &Secret) -> u32 {
    use windows::Win32::NetworkManagement::WiFi::*;
    let networks = match available_networks() {
        Ok(list) => list,
        Err(code) => return code,
    };
    let Some(network) = networks.iter().find(|n| n.id == *id) else { return 1168 };
    let Some(xml) = temporary_profile(network, password) else { return 87 };
    with_first_interface(|handle, guid| {
        if *guid != id.adapter {
            return Some(1168);
        }
        let params = WLAN_CONNECTION_PARAMETERS {
            wlanConnectionMode: wlan_connection_mode_temporary_profile,
            strProfile: windows::core::PCWSTR(xml.0.as_ptr()),
            dot11BssType: dot11_BSS_type_infrastructure,
            ..Default::default()
        };
        // SAFETY: the terminated XML and adapter are live until WlanConnect returns.
        Some(unsafe { WlanConnect(handle, guid, &params, None) })
    }).unwrap_or(1062)
}

fn matches_temporary(id: &NetworkId, current: &windows::Win32::NetworkManagement::WiFi::WLAN_CONNECTION_ATTRIBUTES) -> bool {
    use windows::Win32::NetworkManagement::WiFi::*;
    let association = &current.wlanAssociationAttributes;
    let security = &current.wlanSecurityAttributes;
    let ssid = &association.dot11Ssid;
    current.isState == wlan_interface_state_connected
        && current.wlanConnectionMode == wlan_connection_mode_temporary_profile
        && association.dot11BssType == dot11_BSS_type_infrastructure
        && ssid.ucSSID.get(..ssid.uSSIDLength as usize) == Some(id.ssid.as_slice())
        && security.bSecurityEnabled.as_bool()
        && security.dot11AuthAlgorithm.0 == id.auth
        && security.dot11CipherAlgorithm.0 == id.cipher
}

/// Promote only the confirmed temporary connection. Windows already has
/// the key, so pending requests never need to retain a password.
pub(crate) fn save_connected(id: &NetworkId) -> bool {
    use windows::Win32::NetworkManagement::WiFi::*;
    let name = match std::str::from_utf8(&id.ssid) {
        Ok(s) if !s.is_empty() && !s.contains('\0') => windows::core::HSTRING::from(s),
        _ => windows::core::HSTRING::from(format!("GroveShell-{:02X?}", id.ssid)),
    };
    with_first_interface(|handle, guid| {
        if *guid != id.adapter {
            return Some(false);
        }
        let mut data = std::ptr::null_mut();
        let mut size = 0;
        // SAFETY: the live adapter and output pointers last through the
        // query. This opcode returns a WLAN_CONNECTION_ATTRIBUTES allocation.
        let status = unsafe {
            WlanQueryInterface(handle, guid, wlan_intf_opcode_current_connection,
                None, &mut size, &mut data, None)
        };
        if status != 0 || data.is_null() {
            return Some(false);
        }
        // SAFETY: validate the returned size before borrowing, then free
        // the allocation exactly once before handing the profile to Windows.
        let matches = unsafe {
            let valid = size as usize >= std::mem::size_of::<WLAN_CONNECTION_ATTRIBUTES>()
                && matches_temporary(id, &*data.cast::<WLAN_CONNECTION_ATTRIBUTES>());
            WlanFreeMemory(data);
            valid
        };
        let flags = WLAN_PROFILE_USER | WLAN_PROFILE_CONNECTION_MODE_SET_BY_CLIENT
            | WLAN_PROFILE_CONNECTION_MODE_AUTO;
        // SAFETY: the name is terminated and the WLAN handle and GUID are
        // still live. No all-user permissions or profile overwrite.
        Some(matches && unsafe {
            WlanSaveTemporaryProfile(handle, guid, &name, None, flags, false, None) == 0
        })
    }).unwrap_or(false)
}

pub(crate) fn disconnect() -> u32 {
    with_first_interface(|handle, guid| {
        // SAFETY: the helper owns the live WLAN handle and interface GUID.
        Some(unsafe { windows::Win32::NetworkManagement::WiFi::WlanDisconnect(handle, guid, None) })
    })
    .unwrap_or(1062)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::NetworkManagement::WiFi::*;

    fn airport(secured: bool) -> Network {
        Network {
            id: NetworkId { ssid: b"A&B".to_vec(), ..NetworkId::example(0, secured) },
            name: "A&B".into(),
            profile: String::new(),
            signal: 50,
            secured,
            connected: false,
            connectable: true,
        }
    }

    #[test]
    fn saving_requires_the_same_active_temporary_network() {
        let id = airport(true).id;
        let mut current = WLAN_CONNECTION_ATTRIBUTES {
            isState: wlan_interface_state_connected,
            wlanConnectionMode: wlan_connection_mode_temporary_profile,
            ..Default::default()
        };
        current.wlanAssociationAttributes.dot11BssType = dot11_BSS_type_infrastructure;
        let ssid = &mut current.wlanAssociationAttributes.dot11Ssid;
        ssid.uSSIDLength = 3;
        ssid.ucSSID[..3].copy_from_slice(&id.ssid);
        current.wlanSecurityAttributes.bSecurityEnabled = true.into();
        current.wlanSecurityAttributes.dot11AuthAlgorithm = DOT11_AUTH_ALGO_RSNA_PSK;
        current.wlanSecurityAttributes.dot11CipherAlgorithm = DOT11_CIPHER_ALGO_CCMP;
        assert!(matches_temporary(&id, &current));
        let mut changed = current;
        changed.wlanAssociationAttributes.dot11Ssid.ucSSID[1] = b'!';
        assert!(!matches_temporary(&id, &changed));
        changed = current;
        changed.wlanSecurityAttributes.dot11AuthAlgorithm = DOT11_AUTH_ALGO_WPA3_SAE;
        assert!(!matches_temporary(&id, &changed));
        changed = current;
        changed.wlanConnectionMode = wlan_connection_mode_profile;
        assert!(!matches_temporary(&id, &changed));
        current.isState = wlan_interface_state_disconnected;
        assert!(!matches_temporary(&id, &current));
    }

    #[test]
    fn open_network_uses_exact_ssid_without_a_shared_key() {
        let mut secret = Secret::default();
        let open = airport(false);
        let xml = temporary_profile(&open, &secret).unwrap();
        let text = String::from_utf16(&xml.0).unwrap();
        assert!(text.contains("<hex>412642</hex>"));
        assert!(text.contains("<authentication>open</authentication>"));
        assert!(!text.contains("sharedKey"));
        secret.edit(65);
        assert!(temporary_profile(&open, &secret).is_none());
    }

    #[test]
    fn personal_profiles_escape_input_and_never_downgrade_security() {
        let mut secret = Secret::default();
        for unit in "a<&>1234".encode_utf16() {
            secret.edit(unit);
        }
        let mut n = airport(true);
        for (auth, label) in [(DOT11_AUTH_ALGO_RSNA_PSK, "WPA2PSK"), (DOT11_AUTH_ALGO_WPA3_SAE, "WPA3SAE")] {
            n.id.auth = auth.0;
            let xml = temporary_profile(&n, &secret).unwrap();
            let text = String::from_utf16(&xml.0).unwrap();
            assert!(text.contains(label));
            assert!(text.contains("<keyMaterial>a&lt;&amp;&gt;1234</keyMaterial>"));
            assert!(text.ends_with('\0'));
        }
        n.id.auth = DOT11_AUTH_ALGO_RSNA.0;
        assert_eq!(n.setup(), Setup::Windows);
        assert!(temporary_profile(&n, &secret).is_none());
        assert_ne!(airport(true).id, airport(false).id);
        secret.edit(8);
        assert!(temporary_profile(&airport(true), &secret).is_none());
    }
}

/// Opens a fresh WLAN handle and hands the first available interface's
/// GUID to `f`, same "reacquire every call" tradeoff as the volume
/// control in `quick_settings.rs` — this only ever runs in response to
/// a user opening/clicking the panel.
fn with_first_interface<R>(f: impl FnOnce(HANDLE, &GUID) -> Option<R>) -> Option<R> {
    // SAFETY: every call here is synchronous; `handle` is closed before
    // returning, and `list` is freed via `WlanFreeMemory` before
    // returning, both on every path including early `?` returns via the
    // enclosing `Option`-returning helper below.
    unsafe {
        let mut negotiated = 0u32;
        let mut handle = HANDLE::default();
        if WlanOpenHandle(2, None, &mut negotiated, &mut handle) != 0 {
            return None;
        }
        let result = (|| {
            let mut list_ptr: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
            if WlanEnumInterfaces(handle, None, &mut list_ptr) != 0 || list_ptr.is_null() {
                return None;
            }
            let list = &*list_ptr;
            let out = if list.dwNumberOfItems == 0 {
                None
            } else {
                let guid = list.InterfaceInfo[0].InterfaceGuid;
                f(handle, &guid)
            };
            WlanFreeMemory(list_ptr as *const _);
            out
        })();
        let _ = WlanCloseHandle(handle, None);
        result
    }
}

/// `None` when there's no Wi-Fi adapter to report (or the WLAN service
/// isn't running) — the toggle chip hides itself in that case.
pub(crate) fn wifi_radio_on() -> Option<bool> {
    with_first_interface(|handle, guid| {
        // SAFETY: `handle`/`guid` both came from a live `WlanOpenHandle`/
        // `WlanEnumInterfaces` pair still in scope; `data` is freed via
        // `WlanFreeMemory` before returning on every path.
        unsafe {
            let mut data_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
            let mut data_size = 0u32;
            let mut opcode_type = WLAN_OPCODE_VALUE_TYPE::default();
            let ok = WlanQueryInterface(
                handle,
                guid,
                wlan_intf_opcode_radio_state,
                None,
                &mut data_size,
                &mut data_ptr,
                Some(&mut opcode_type),
            ) == 0
                && !data_ptr.is_null();
            // A *query* for `wlan_intf_opcode_radio_state` returns a
            // `WLAN_RADIO_STATE` (a phy count, then an array of
            // per-phy `WLAN_PHY_RADIO_STATE`) — not a bare
            // `WLAN_PHY_RADIO_STATE` on its own, which is only what
            // `WlanSetInterface` takes for a *set*. Reading it as the
            // wrong shape silently misaligned every field by one
            // `DWORD`, which is why this reported "off" no matter what
            // the adapter's actual state was. Hardware state also
            // isn't required to read exactly "on" — most adapters have
            // no physical kill switch and report it as "unknown"
            // instead, so only treat an explicit hardware-off as
            // meaningful.
            let on = ok.then(|| {
                let state = &*(data_ptr as *const WLAN_RADIO_STATE);
                let phy = &state.PhyRadioState[0];
                phy.dot11SoftwareRadioState.0 as u32 == DOT11_RADIO_STATE_ON
                    && phy.dot11HardwareRadioState.0 as u32 != DOT11_RADIO_STATE_OFF
            });
            if !data_ptr.is_null() {
                WlanFreeMemory(data_ptr);
            }
            on
        }
    })
}

/// Sets the software radio state (the only side a program can control —
/// a hardware kill switch, if the laptop has one, always wins). No-op,
/// silently, if there's no adapter.
pub(crate) fn set_wifi_radio_on(on: bool) {
    with_first_interface(|handle, guid| {
        let mut state = WLAN_PHY_RADIO_STATE {
            dot11SoftwareRadioState: windows::Win32::NetworkManagement::WiFi::DOT11_RADIO_STATE(
                if on {
                    DOT11_RADIO_STATE_ON
                } else {
                    DOT11_RADIO_STATE_OFF
                } as i32,
            ),
            ..Default::default()
        };
        // SAFETY: `handle`/`guid` are live for the duration of this call;
        // `state` is a plain, fully-initialized local passed by pointer
        // only for the duration of the call.
        unsafe {
            let _ = WlanSetInterface(
                handle,
                guid,
                wlan_intf_opcode_radio_state,
                std::mem::size_of::<WLAN_PHY_RADIO_STATE>() as u32,
                &mut state as *mut _ as *const core::ffi::c_void,
                None,
            );
        }
        Some(())
    });
}
