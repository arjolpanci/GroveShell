# 0013 Inline devices in Control Center

Accepted for Phase 6. Extends ADR 0009.

Enumerate active render endpoints and Bluetooth association endpoints only
when requested. Keep discovery and pairing off both the UI and radio workers.
Transfer display names and IDs, never COM objects. Recheck device identity on
release and before changing it. Windows handles pairing prompts and credentials.
Unpair requires a second activation on the same device.

Use Core Audio for enumeration. For switching, isolate the undocumented
[IPolicyConfig ABI](https://github.com/LizardByte/Sunshine/blob/master/src/platform/windows/PolicyConfig.h)
behind one function. Request console and multimedia roles, leaving the separate
communications policy alone. These calls are not atomic. If Windows rejects
either call, offer retry and retain the Settings link. Keep that fallback for
hardware that needs custom Bluetooth pairing too.
