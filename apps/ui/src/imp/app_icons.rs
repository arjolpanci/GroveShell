//! App icons for the docks, as the shell itself renders them.
//!
//! The docks used to mix four icon sources: `ExtractIconExW` for a
//! shortcut with its own icon location (32px), the system image list's
//! jumbo icon for the shortcut's target (256px), `WM_GETICON` for a
//! running window (32–64px), and the Start menu image for a UWP app. Each
//! came back at a different native size, and every frame each one went
//! through GDI's `DrawIconEx` at the icon's current magnified size. GDI
//! scales an icon with nearest-neighbour sampling and an all-or-nothing
//! mask, so large icons came out with stair-stepped edges and small ones
//! came out blocky.
//!
//! Every icon now comes from `IShellItemImageFactory` at 256px: the same
//! picture Explorer and Start show, with no shortcut-arrow overlay, for a
//! shortcut, an executable or a packaged app alike. The pixels are kept
//! premultiplied and handed to Direct2D once, as a bitmap it scales with
//! its high-quality cubic filter. An `HICON` of the same picture is kept
//! for the GDI fallback paths.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use windows::core::HSTRING;
use windows::Win32::Foundation::{CloseHandle, HWND, SIZE};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::{ID2D1Bitmap, ID2D1DeviceContext};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Shell::{
    IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY,
};
use windows::Win32::UI::WindowsAndMessaging::{CopyIcon, CreateIconIndirect, GetIconInfo, HICON, ICONINFO};

use super::gpu;

/// Edge of the picture requested from the shell. Large enough that the
/// crest of the dock's wave is still a downscale at high DPI.
const ICON_PX: i32 = 256;

/// One app's icon: premultiplied BGRA pixels for Direct2D, and an `HICON`
/// of the same picture for GDI.
pub(crate) struct AppIcon {
    pixels: Vec<u8>,
    width: i32,
    height: i32,
    hicon: HICON,
    /// The Direct2D copy, made on first draw. Every GroveShell surface
    /// draws through the one process-wide Direct2D device, so a bitmap
    /// made while painting one surface is valid on all of them.
    bitmap: RefCell<Option<ID2D1Bitmap>>,
}

impl AppIcon {
    /// The icon as an `HICON`, for GDI. Owned by the cache; never destroy it.
    pub(crate) fn hicon(&self) -> HICON {
        self.hicon
    }

    /// Draws the icon filling `rect`, scaled with Direct2D's high-quality
    /// cubic filter.
    pub(crate) fn draw(&self, ctx: &ID2D1DeviceContext, rect: D2D_RECT_F) {
        let mut cached = self.bitmap.borrow_mut();
        if cached.is_none() {
            *cached = gpu::bitmap_from_bgra_sized(ctx, &self.pixels, self.width, self.height);
        }
        if let Some(bitmap) = cached.as_ref() {
            gpu::draw_bitmap_high_quality(ctx, rect, bitmap);
        }
    }
}

// A shell provider or removable volume may be unavailable briefly. Limit
// failed lookups during painting while allowing a later rebuild to recover.
const MISS_TTL: Duration = Duration::from_secs(5);

enum IconEntry {
    Ready(Rc<AppIcon>),
    Missing(Instant),
}

thread_local! {
    static ICONS: RefCell<HashMap<String, IconEntry>> = RefCell::new(HashMap::new());
}

/// The icon for a file: a shortcut, an executable, or anything else the
/// shell can show.
pub(crate) fn for_path(path: &Path) -> Option<Rc<AppIcon>> {
    cached(&path.to_string_lossy(), || from_shell(&path.to_string_lossy()))
}

/// The icon for a running window: its app's, by AppUserModelID when the
/// window carries one (packaged apps, and anything else the taskbar
/// groups by ID), else its executable's, else the window's own icon.
pub(crate) fn for_window(hwnd: isize, pid: u32) -> Option<Rc<AppIcon>> {
    let handle = HWND(hwnd as *mut c_void);
    if let Some(aumid) = super::app_identity::window_aumid(handle) {
        if let Some(icon) = cached(&format!(r"shell:AppsFolder\{aumid}"), || {
            from_shell(&format!(r"shell:AppsFolder\{aumid}"))
        }) {
            return Some(icon);
        }
    }
    if let Some(exe) = process_path(pid) {
        if let Some(icon) = cached(&exe, || from_shell(&exe)) {
            return Some(icon);
        }
    }
    // Last resort, keyed by the window: its icon handle belongs to the
    // window, so a copy is taken rather than borrowing it past the
    // window's lifetime.
    cached(&format!("window:{hwnd:x}"), || {
        super::overview::window_icon_large(handle).and_then(from_hicon)
    })
}

/// One of the shell's stock icons, such as the Recycle Bin's.
pub(crate) fn for_stock(id: windows::Win32::UI::Shell::SHSTOCKICONID) -> Option<Rc<AppIcon>> {
    use windows::Win32::UI::Shell::{SHGetStockIconInfo, SHGSI_ICON, SHGSI_LARGEICON, SHSTOCKICONINFO};
    cached(&format!("stock:{}", id.0), || {
        let mut info = SHSTOCKICONINFO { cbSize: std::mem::size_of::<SHSTOCKICONINFO>() as u32, ..Default::default() };
        // SAFETY: `info` outlives the call; the icon it returns is ours,
        // copied by `from_hicon` and freed below.
        unsafe {
            SHGetStockIconInfo(id, SHGSI_ICON | SHGSI_LARGEICON, &mut info).ok()?;
            let icon = from_hicon(info.hIcon);
            let _ = windows::Win32::UI::WindowsAndMessaging::DestroyIcon(info.hIcon);
            icon
        }
    })
}

/// The icon for a shell parsing name such as `shell:AppsFolder\<AUMID>`.
pub(crate) fn for_parsing_name(name: &str) -> Option<Rc<AppIcon>> {
    cached(name, || from_shell(name))
}

/// The generic icon for a kind of file (by extension, without the dot)
/// or for a folder, looked up without touching any real file: search
/// shows many files, and reading each one's icon from disk would be
/// slow and would wake sleeping drives.
pub(crate) fn for_file_type(extension: Option<&str>, is_dir: bool) -> Option<Rc<AppIcon>> {
    use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
    use windows::Win32::UI::Shell::{SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON, SHGFI_USEFILEATTRIBUTES};
    let (key, name, attributes) = match (is_dir, extension) {
        (true, _) => ("type:folder".to_string(), "folder".to_string(), FILE_ATTRIBUTE_DIRECTORY),
        (false, Some(ext)) => (format!("type:.{ext}"), format!("file.{ext}"), FILE_ATTRIBUTE_NORMAL),
        (false, None) => ("type:".to_string(), "file".to_string(), FILE_ATTRIBUTE_NORMAL),
    };
    cached(&key, || {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let mut info = SHFILEINFOW::default();
        // SAFETY: `wide` and `info` outlive the call; with
        // SHGFI_USEFILEATTRIBUTES the name need not exist. The returned
        // icon is ours; `from_hicon` copies it, and it is freed below.
        unsafe {
            let ok = SHGetFileInfoW(
                windows::core::PCWSTR(wide.as_ptr()),
                attributes,
                Some(&mut info),
                std::mem::size_of::<SHFILEINFOW>() as u32,
                SHGFI_ICON | SHGFI_LARGEICON | SHGFI_USEFILEATTRIBUTES,
            );
            if ok == 0 || info.hIcon.is_invalid() {
                return None;
            }
            let icon = from_hicon(info.hIcon);
            let _ = windows::Win32::UI::WindowsAndMessaging::DestroyIcon(info.hIcon);
            icon
        }
    })
}

fn cached(key: &str, load: impl FnOnce() -> Option<AppIcon>) -> Option<Rc<AppIcon>> {
    let hit = ICONS.with(|c| match c.borrow().get(key)? {
        IconEntry::Ready(icon) => Some(Some(icon.clone())),
        IconEntry::Missing(at) if at.elapsed() < MISS_TTL => Some(None),
        IconEntry::Missing(_) => None,
    });
    if let Some(hit) = hit {
        return hit;
    }
    // Shell calls may pump messages. Keep the borrow short and preserve a
    // successful re-entrant lookup even when the outer request fails.
    let loaded = load();
    ICONS.with(|c| {
        let mut cache = c.borrow_mut();
        if let Some(IconEntry::Ready(icon)) = cache.get(key) {
            return Some(icon.clone());
        }
        let icon = loaded.map(Rc::new);
        let entry = match &icon {
            Some(icon) => IconEntry::Ready(icon.clone()),
            None => IconEntry::Missing(Instant::now()),
        };
        cache.insert(key.to_string(), entry);
        icon
    })
}

fn from_shell(parsing_name: &str) -> Option<AppIcon> {
    let (pixels, width, height) = shell_pixels(parsing_name, ICON_PX)?;
    from_pixels(pixels, width, height, None)
}

pub(super) fn sender_pixels(id: &str) -> Option<(Vec<u8>, u32, u32)> {
    if id.is_empty() || id.contains(['/', '\\', '\0']) {
        return None;
    }
    let (pixels, w, h) = shell_pixels(&format!(r"shell:AppsFolder\{id}"), 48)?;
    Some((split_alpha(pixels).0, w as u32, h as u32))
}

fn shell_pixels(parsing_name: &str, size: i32) -> Option<(Vec<u8>, i32, i32)> {
    // SAFETY: `parsing_name` outlives the call. `GetImage` hands back a
    // bitmap this process owns; it is read and then freed below.
    unsafe {
        let factory: IShellItemImageFactory =
            SHCreateItemFromParsingName(&HSTRING::from(parsing_name), None).ok()?;
        let color = factory
            .GetImage(SIZE { cx: size, cy: size }, SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK)
            .ok()?;
        let pixels = read_pixels(color);
        let _ = DeleteObject(color);
        pixels
    }
}

/// Builds an icon from BGRA pixels in either alpha form (see
/// [`split_alpha`]). `hicon` is used as the GDI icon if given; otherwise
/// one is made from the pixels.
fn from_pixels(pixels: Vec<u8>, width: i32, height: i32, hicon: Option<HICON>) -> Option<AppIcon> {
    let (premultiplied, straight) = split_alpha(pixels);
    let hicon = match hicon {
        Some(h) => h,
        None => icon_from_straight(&straight, width, height)?,
    };
    Some(AppIcon { pixels: premultiplied, width, height, hicon, bitmap: RefCell::new(None) })
}

/// The same BGRA pixels as premultiplied (for Direct2D) and as straight
/// alpha (for an `HICON`, which GDI reads as straight).
///
/// The shell does not say which form it hands back, and in practice
/// returns straight alpha for some icons, while GDI's `DrawIconEx` into
/// a cleared bitmap produces premultiplied. Taking one for the other
/// either way leaves a halo round every soft edge. A colour channel
/// brighter than its pixel's alpha cannot occur in premultiplied data,
/// so finding one means the pixels are straight; otherwise they are
/// already premultiplied.
fn split_alpha(pixels: Vec<u8>) -> (Vec<u8>, Vec<u8>) {
    let straight_input = pixels.chunks_exact(4).any(|p| p[0] > p[3] || p[1] > p[3] || p[2] > p[3]);
    let mut other = pixels.clone();
    for px in other.chunks_exact_mut(4) {
        let a = px[3] as u32;
        for c in &mut px[..3] {
            *c = if straight_input {
                ((*c as u32 * a + 127) / 255) as u8
            } else if a == 0 {
                0
            } else {
                ((*c as u32 * 255 + a / 2) / a).min(255) as u8
            };
        }
    }
    if straight_input {
        (other, pixels)
    } else {
        (pixels, other)
    }
}

/// An `HICON` from straight-alpha top-down BGRA pixels.
fn icon_from_straight(pixels: &[u8], width: i32, height: i32) -> Option<HICON> {
    // SAFETY: the DIB is created here with exactly `pixels`' size and
    // filled before use; `CreateIconIndirect` copies both bitmaps, which
    // are freed before returning.
    unsafe {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0 as u32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let color = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        if bits.is_null() {
            let _ = DeleteObject(color);
            return None;
        }
        std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u8, pixels.len());
        // With a 32-bit colour bitmap the mask is ignored, but it must
        // exist and match in size.
        let mask = CreateBitmap(width, height, 1, 1, None);
        let icon = CreateIconIndirect(&ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: color,
        })
        .ok();
        let _ = DeleteObject(mask);
        let _ = DeleteObject(color);
        icon.filter(|i| !i.is_invalid())
    }
}

/// An icon from a window's own icon handle, rendered at its native size.
fn from_hicon(source: HICON) -> Option<AppIcon> {
    let size = native_size(source).unwrap_or(32).max(1);
    let rendered = super::overview_gpu::icon_to_hbitmap(source, size)?;
    // SAFETY: `rendered` was created above and is owned here; `CopyIcon`
    // returns a new icon this cache owns from now on.
    unsafe {
        let pixels = read_pixels(rendered);
        let _ = DeleteObject(rendered);
        let (pixels, width, height) = pixels?;
        from_pixels(pixels, width, height, Some(CopyIcon(source).ok()?))
    }
}

/// A bitmap's pixels as tightly packed top-down BGRA, whichever way up
/// the bitmap itself is stored.
///
/// # Safety
/// `bitmap` must be a valid bitmap handle, not selected into a DC.
unsafe fn read_pixels(bitmap: HBITMAP) -> Option<(Vec<u8>, i32, i32)> {
    let mut bm = BITMAP::default();
    let got = GetObjectW(bitmap, std::mem::size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut c_void));
    if got == 0 || bm.bmWidth <= 0 || bm.bmHeight <= 0 || bm.bmBitsPixel != 32 {
        return None;
    }
    let (width, height) = (bm.bmWidth, bm.bmHeight);
    let mut pixels = vec![0u8; width as usize * height as usize * 4];
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height, // ask for top-down rows
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0 as u32,
            ..Default::default()
        },
        ..Default::default()
    };
    let screen = GetDC(None);
    let lines = GetDIBits(
        screen,
        bitmap,
        0,
        height as u32,
        Some(pixels.as_mut_ptr() as *mut c_void),
        &mut info,
        DIB_RGB_COLORS,
    );
    ReleaseDC(None, screen);
    (lines == height).then_some((pixels, width, height))
}

fn native_size(icon: HICON) -> Option<i32> {
    // SAFETY: `GetIconInfo` hands back copies of the icon's bitmaps,
    // which are ours to free and are freed before returning.
    unsafe {
        let mut info = ICONINFO::default();
        GetIconInfo(icon, &mut info).ok()?;
        let source = if info.hbmColor.is_invalid() { info.hbmMask } else { info.hbmColor };
        let mut bm = BITMAP::default();
        GetObjectW(source, std::mem::size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut c_void));
        let _ = DeleteObject(info.hbmColor);
        let _ = DeleteObject(info.hbmMask);
        (bm.bmWidth > 0).then_some(bm.bmWidth)
    }
}

/// Full path of a process's executable.
pub(super) fn process_path(pid: u32) -> Option<String> {
    // SAFETY: a stale pid makes `OpenProcess` fail; the handle is closed
    // on every path once opened.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(process);
        ok.then(|| String::from_utf16_lossy(&buf[..len as usize]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explorer_comes_back_at_full_size_with_soft_edges() {
        // SAFETY: COM on this test thread, as the UI thread has.
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        }
        let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
        let icon = for_path(&Path::new(&windir).join("explorer.exe")).expect("explorer has a shell icon");
        assert_eq!((icon.width, icon.height), (ICON_PX, ICON_PX));
        // Antialiased edges: plenty of partly transparent pixels. The GDI
        // path this replaced produced almost none.
        let partial = icon.pixels.chunks_exact(4).filter(|p| p[3] > 0 && p[3] < 255).count();
        assert!(partial > 100, "only {partial} soft edge pixels");
        // Premultiplied: no colour channel exceeds its alpha.
        assert!(icon.pixels.chunks_exact(4).all(|p| p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]));
    }

    #[test]
    fn split_alpha_premultiplies_straight_pixels() {
        // Half-transparent pure red, straight: colour above alpha gives it away.
        let (pre, straight) = split_alpha(vec![0, 0, 255, 128, 10, 20, 30, 255]);
        assert_eq!(pre, vec![0, 0, 128, 128, 10, 20, 30, 255]);
        assert_eq!(straight, vec![0, 0, 255, 128, 10, 20, 30, 255]);
    }

    #[test]
    fn split_alpha_unpremultiplies_premultiplied_pixels() {
        let (pre, straight) = split_alpha(vec![0, 0, 128, 128, 0, 0, 0, 0]);
        assert_eq!(pre, vec![0, 0, 128, 128, 0, 0, 0, 0]);
        assert_eq!(straight, vec![0, 0, 255, 128, 0, 0, 0, 0]);
    }

    #[test]
    fn missing_icons_are_throttled_then_retried_and_cached() {
        let key = "test:transient";
        assert!(cached(key, || None).is_none());
        assert!(cached(key, || panic!("retried too soon")).is_none());
        ICONS.with(|cache| {
            cache.borrow_mut().insert(key.into(), IconEntry::Missing(Instant::now() - MISS_TTL));
        });
        let a = cached(key, || Some(AppIcon {
            pixels: vec![0; 4],
            width: 1,
            height: 1,
            hicon: HICON::default(),
            bitmap: RefCell::new(None),
        })).unwrap();
        let b = cached(key, || panic!("reloaded a cached icon")).unwrap();
        assert!(Rc::ptr_eq(&a, &b));
    }
}
