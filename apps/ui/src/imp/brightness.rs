//! Display brightness, for panels Windows can dim itself (laptops).
//!
//! Read and written through WMI's `root\WMI` monitor classes. Both calls
//! are slow (a WMI connection each time) and run on the control-state
//! worker thread, never on the UI thread. A desktop monitor reports no
//! instances, so [`current`] is `None` there and the control center
//! leaves the brightness row out entirely.

use windows::core::{w, BSTR, PCWSTR, VARIANT};
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::System::Com::{
    CoCreateInstance, CoSetProxyBlanket, CLSCTX_INPROC_SERVER, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL,
    RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::Wmi::{
    IWbemClassObject, IWbemContext, IWbemLocator, IWbemServices, WbemLocator, WBEM_FLAG_FORWARD_ONLY,
    WBEM_FLAG_RETURN_IMMEDIATELY, WBEM_GENERIC_FLAG_TYPE, WBEM_INFINITE,
};

/// `RPC_C_AUTHN_WINNT` / `RPC_C_AUTHZ_NONE`, spelled out rather than
/// pulling in the RPC bindings for two integers.
const AUTHN_WINNT: u32 = 10;
const AUTHZ_NONE: u32 = 0;

fn services() -> windows::core::Result<IWbemServices> {
    // SAFETY: COM is initialised on the calling (worker) thread; every
    // call is synchronous and its result consumed before returning.
    unsafe {
        let locator: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER)?;
        let services = locator.ConnectServer(
            &BSTR::from("ROOT\\WMI"),
            &BSTR::new(),
            &BSTR::new(),
            &BSTR::new(),
            0,
            &BSTR::new(),
            None::<&IWbemContext>,
        )?;
        CoSetProxyBlanket(
            &services,
            AUTHN_WINNT,
            AUTHZ_NONE,
            PCWSTR::null(),
            RPC_C_AUTHN_LEVEL_CALL,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            None,
            EOAC_NONE,
        )?;
        Ok(services)
    }
}

/// The first object `query` returns, if any.
fn first(services: &IWbemServices, query: &str) -> Option<IWbemClassObject> {
    // SAFETY: as `services`.
    unsafe {
        let found = services
            .ExecQuery(
                &BSTR::from("WQL"),
                &BSTR::from(query),
                WBEM_GENERIC_FLAG_TYPE(WBEM_FLAG_FORWARD_ONLY.0 | WBEM_FLAG_RETURN_IMMEDIATELY.0),
                None::<&IWbemContext>,
            )
            .ok()?;
        let mut objects = [None];
        let mut returned = 0;
        let _ = found.Next(WBEM_INFINITE, &mut objects, &mut returned);
        if returned == 0 {
            return None;
        }
        objects[0].take()
    }
}

/// The active panel's brightness, 0-100, or `None` when no display
/// connected to this machine lets Windows control it.
pub(crate) fn current() -> Option<u8> {
    let services = services().ok()?;
    let monitor = first(&services, "SELECT CurrentBrightness FROM WmiMonitorBrightness WHERE Active=TRUE")?;
    let mut value = VARIANT::default();
    // SAFETY: `value` is a live out-parameter for this synchronous call.
    unsafe { monitor.Get(w!("CurrentBrightness"), 0, &mut value, None, None) }.ok()?;
    u32::try_from(&value).ok().map(|b| b.min(100) as u8)
}

/// Sets the active panel's brightness. Failures are logged, not raised:
/// the slider simply settles back to whatever [`current`] reads next.
pub(crate) fn set(percent: u8) {
    if let Err(error) = try_set(percent.min(100)) {
        tracing::warn!(%error, percent, "could not set display brightness");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    #[ignore = "Talks to the real display through WMI; writes back the value it read"]
    fn reads_and_rewrites_the_panel_brightness() {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
        // SAFETY: initialises COM for this test thread only.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let before = super::current().expect("this machine reports a dimmable panel");
        super::try_set(before).expect("WmiSetBrightness accepted the value");
        assert_eq!(super::current(), Some(before));
    }
}

fn try_set(percent: u8) -> windows::core::Result<()> {
    let fail = || windows::core::Error::from(E_FAIL);
    let services = services()?;
    let instance =
        first(&services, "SELECT * FROM WmiMonitorBrightnessMethods WHERE Active=TRUE").ok_or_else(fail)?;
    // SAFETY: as `services`; every out-parameter is a live local.
    unsafe {
        let mut path = VARIANT::default();
        instance.Get(w!("__PATH"), 0, &mut path, None, None)?;
        let path = BSTR::try_from(&path)?;

        let mut class = None;
        services.GetObject(
            &BSTR::from("WmiMonitorBrightnessMethods"),
            WBEM_GENERIC_FLAG_TYPE(0),
            None::<&IWbemContext>,
            Some(&mut class),
            None,
        )?;
        let mut signature = None;
        class.ok_or_else(fail)?.GetMethod(w!("WmiSetBrightness"), 0, &mut signature, std::ptr::null_mut())?;
        let params = signature.ok_or_else(fail)?.SpawnInstance(0)?;
        // WMI carries a `uint32` parameter as VT_I4; VT_UI4 is rejected
        // as a type mismatch.
        params.Put(w!("Timeout"), 0, &VARIANT::from(0i32), 0)?;
        params.Put(w!("Brightness"), 0, &VARIANT::from(percent), 0)?;
        services.ExecMethod(
            &path,
            &BSTR::from("WmiSetBrightness"),
            WBEM_GENERIC_FLAG_TYPE(0),
            None::<&IWbemContext>,
            &params,
            None,
            None,
        )?;
    }
    Ok(())
}
