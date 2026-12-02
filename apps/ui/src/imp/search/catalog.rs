//! Settings pages and Control Panel items search can open.
//!
//! A hand-kept table: Windows has no API listing Settings pages with
//! searchable names, and Start's own index of them is private. Keywords
//! carry what people type that isn't in the name ("wifi", "brightness").

use groveshell_search_core::query::{Query, MatchKind};
use groveshell_search_core::rank::{score, Kind, UsageHistory};

use super::{match_title, usage_id, Hit, Target};

pub(crate) struct CatalogEntry {
    pub(crate) name: &'static str,
    pub(crate) breadcrumb: &'static str,
    pub(crate) keywords: &'static [&'static str],
    pub(crate) uri: &'static str,
}

const fn e(name: &'static str, breadcrumb: &'static str, keywords: &'static [&'static str], uri: &'static str) -> CatalogEntry {
    CatalogEntry { name, breadcrumb, keywords, uri }
}

pub(crate) static CATALOG: &[CatalogEntry] = &[
    e("Wi-Fi", "Network & internet", &["wifi", "wireless", "wlan", "network"], "ms-settings:network-wifi"),
    e("Network & internet", "Settings", &["internet", "ethernet", "connection"], "ms-settings:network"),
    e("Ethernet", "Network & internet", &["cable", "lan", "wired"], "ms-settings:network-ethernet"),
    e("VPN", "Network & internet", &["vpn", "tunnel"], "ms-settings:network-vpn"),
    e("Proxy", "Network & internet", &["proxy"], "ms-settings:network-proxy"),
    e("Airplane mode", "Network & internet", &["flight", "aeroplane"], "ms-settings:network-airplanemode"),
    e("Mobile hotspot", "Network & internet", &["tether", "hotspot", "share internet"], "ms-settings:network-mobilehotspot"),
    e("Bluetooth & devices", "Settings", &["bluetooth", "pair", "headphones"], "ms-settings:bluetooth"),
    e("Printers & scanners", "Bluetooth & devices", &["printer", "scanner", "print"], "ms-settings:printers"),
    e("Mouse", "Bluetooth & devices", &["pointer", "cursor speed", "scroll"], "ms-settings:mousetouchpad"),
    e("Touchpad", "Bluetooth & devices", &["trackpad", "gestures", "tap"], "ms-settings:devices-touchpad"),
    e("Typing", "Bluetooth & devices", &["autocorrect", "spelling", "keyboard"], "ms-settings:typing"),
    e("Display", "System", &["screen", "resolution", "brightness", "scale", "monitor", "hdr"], "ms-settings:display"),
    e("Night light", "System › Display", &["blue light", "warm", "night"], "ms-settings:nightlight"),
    e("Sound", "System", &["audio", "volume", "speakers", "microphone", "output", "input"], "ms-settings:sound"),
    e("Notifications", "System", &["alerts", "toasts", "do not disturb"], "ms-settings:notifications"),
    e("Focus", "System", &["focus assist", "do not disturb", "quiet hours"], "ms-settings:quiethours"),
    e("Power & battery", "System", &["battery", "power", "sleep", "energy saver", "screen timeout"], "ms-settings:powersleep"),
    e("Storage", "System", &["disk", "space", "cleanup", "storage sense", "drive"], "ms-settings:storagesense"),
    e("Multitasking", "System", &["snap", "virtual desktops", "alt tab"], "ms-settings:multitasking"),
    e("Clipboard", "System", &["copy", "paste", "clipboard history"], "ms-settings:clipboard"),
    e("Remote Desktop", "System", &["rdp", "remote"], "ms-settings:remotedesktop"),
    e("Troubleshoot", "System", &["fix", "troubleshooter", "problems"], "ms-settings:troubleshoot"),
    e("Recovery", "System", &["reset this pc", "restore", "advanced startup", "repair"], "ms-settings:recovery"),
    e("Activation", "System", &["product key", "license", "activate"], "ms-settings:activation"),
    e("About", "System", &["pc name", "rename pc", "specs", "system info", "version"], "ms-settings:about"),
    e("Personalization", "Settings", &["theme", "look"], "ms-settings:personalization"),
    e("Background", "Personalization", &["wallpaper", "desktop background"], "ms-settings:personalization-background"),
    e("Colors", "Personalization", &["dark mode", "light mode", "accent", "theme"], "ms-settings:colors"),
    e("Themes", "Personalization", &["theme"], "ms-settings:themes"),
    e("Lock screen", "Personalization", &["lockscreen"], "ms-settings:lockscreen"),
    e("Fonts", "Personalization", &["font", "typeface"], "ms-settings:fonts"),
    e("Taskbar", "Personalization", &["taskbar"], "ms-settings:taskbar"),
    e("Installed apps", "Apps", &["uninstall", "remove program", "programs"], "ms-settings:appsfeatures"),
    e("Default apps", "Apps", &["default browser", "open with", "file associations"], "ms-settings:defaultapps"),
    e("Startup apps", "Apps", &["startup", "autostart", "run at login"], "ms-settings:startupapps"),
    e("Optional features", "Apps", &["features"], "ms-settings:optionalfeatures"),
    e("Your info", "Accounts", &["account", "profile picture"], "ms-settings:yourinfo"),
    e("Sign-in options", "Accounts", &["password", "pin", "windows hello", "fingerprint", "face"], "ms-settings:signinoptions"),
    e("Email & accounts", "Accounts", &["email", "mail accounts"], "ms-settings:emailandaccounts"),
    e("Other users", "Accounts", &["family", "add user", "guest"], "ms-settings:otherusers"),
    e("Date & time", "Time & language", &["clock", "time zone", "timezone", "date"], "ms-settings:dateandtime"),
    e("Language & region", "Time & language", &["language", "region", "locale", "format"], "ms-settings:regionlanguage"),
    e("Keyboard", "Time & language", &["keyboard layout", "input method", "ime"], "ms-settings:keyboard"),
    e("Speech", "Time & language", &["voice", "dictation"], "ms-settings:speech"),
    e("Gaming", "Settings", &["game mode", "xbox game bar"], "ms-settings:gaming-gamemode"),
    e("Accessibility", "Settings", &["ease of access", "a11y"], "ms-settings:easeofaccess"),
    e("Text size", "Accessibility", &["bigger text", "font size"], "ms-settings:easeofaccess-display"),
    e("Narrator", "Accessibility", &["screen reader"], "ms-settings:easeofaccess-narrator"),
    e("Magnifier", "Accessibility", &["zoom"], "ms-settings:easeofaccess-magnifier"),
    e("Privacy & security", "Settings", &["privacy", "permissions"], "ms-settings:privacy"),
    e("Windows Security", "Privacy & security", &["antivirus", "defender", "firewall", "virus"], "ms-settings:windowsdefender"),
    e("Location", "Privacy & security", &["gps", "location services"], "ms-settings:privacy-location"),
    e("Camera", "Privacy & security", &["webcam"], "ms-settings:privacy-webcam"),
    e("Microphone", "Privacy & security", &["mic"], "ms-settings:privacy-microphone"),
    e("Windows Update", "Settings", &["update", "updates", "patch", "upgrade"], "ms-settings:windowsupdate"),
    e("Control Panel", "Control Panel", &["classic settings"], "control"),
    e("Device Manager", "Control Panel", &["drivers", "hardware"], "devmgmt.msc"),
    e("Programs and Features", "Control Panel", &["uninstall a program", "add remove programs"], "appwiz.cpl"),
    e("Network Connections", "Control Panel", &["adapter", "network adapter", "ncpa"], "ncpa.cpl"),
    e("System Properties", "Control Panel", &["environment variables", "path", "computer name", "sysdm"], "sysdm.cpl"),
    e("Sound control panel", "Control Panel", &["playback devices", "recording devices", "mmsys"], "mmsys.cpl"),
    e("Power Options", "Control Panel", &["power plan", "lid"], "powercfg.cpl"),
    e("Disk Management", "Control Panel", &["partition", "format drive", "volumes"], "diskmgmt.msc"),
    e("Services", "Control Panel", &["windows services", "service"], "services.msc"),
    e("Event Viewer", "Control Panel", &["logs", "events"], "eventvwr.msc"),
    e("Task Manager", "Control Panel", &["processes", "end task", "performance"], "taskmgr"),
];

/// Settings whose name, or failing that a keyword, matches. A keyword
/// match counts at best as a word start, so a page named for the query
/// ranks above pages that merely mention it.
pub(crate) fn setting_hits(query: &Query, usage: &UsageHistory, now: u64) -> Vec<Hit> {
    let mut hits: Vec<Hit> = CATALOG
        .iter()
        .filter_map(|entry| {
            let quality = match_title(entry.name, query).or_else(|| {
                entry
                    .keywords
                    .iter()
                    .filter_map(|k| match_title(k, query))
                    .max()
                    .map(|m| m.min(MatchKind::WordStart))
            })?;
            let target = Target::Uri(entry.uri.to_string());
            let boost = usage_id(&target).map(|id| usage.boost(&id, now)).unwrap_or(0.0);
            Some(Hit {
                kind: Kind::Setting,
                title: entry.name.to_string(),
                subtitle: entry.breadcrumb.to_string(),
                score: score(Kind::Setting, quality, boost, 0.0),
                target,
                icon_key: None,
            })
        })
        .collect();
    hits.sort_by(|a, b| b.score.total_cmp(&a.score));
    hits
}

#[cfg(test)]
mod tests {
    use super::*;
    use groveshell_search_core::query::Query;
    use groveshell_search_core::rank::UsageHistory;

    #[test]
    fn wifi_finds_the_wifi_page_by_keyword() {
        let hits = setting_hits(&Query::parse("wifi"), &UsageHistory::default(), 0);
        assert!(hits.iter().any(|h| h.title == "Wi-Fi"));
    }

    #[test]
    fn names_rank_above_keywords() {
        let hits = setting_hits(&Query::parse("display"), &UsageHistory::default(), 0);
        assert_eq!(hits[0].title, "Display");
    }

    #[test]
    fn catalog_uris_are_well_formed() {
        for e in CATALOG {
            assert!(
                e.uri.starts_with("ms-settings:")
                    || e.uri.ends_with(".cpl")
                    || e.uri.ends_with(".msc")
                    || e.uri == "control"
                    || e.uri == "taskmgr",
                "{}",
                e.name
            );
            assert!(!e.breadcrumb.is_empty(), "{}", e.name);
        }
    }

    #[test]
    fn catalog_names_are_unique() {
        let mut names: Vec<_> = CATALOG.iter().map(|e| e.name).collect();
        names.sort();
        let before = names.len();
        names.dedup();
        assert_eq!(before, names.len());
    }
}
