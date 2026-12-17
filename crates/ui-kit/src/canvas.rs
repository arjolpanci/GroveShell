//! One drawing interface, two backends.
//!
//! The shell has two ways to put pixels on screen: GDI, which every
//! surface started on, and Direct2D on a DirectComposition surface, which
//! is the only one that can be translucent — GDI has no alpha channel, so
//! every pixel it writes is opaque and a DWM backdrop can never show
//! through it.
//!
//! The top bar solved that with a second painter, which is fine for a
//! surface whose drawing is a few dozen lines. Quick Settings has ~570
//! lines across five pages, and two copies of that would drift apart the
//! first time anyone touched it. So the panel is written **once** against
//! this trait and the backend decides whether the result is opaque GDI or
//! translucent Direct2D.
//!
//! The interface is deliberately stateful — a current text color and font
//! size, set and then used by later `text` calls — because that is how the
//! GDI code it replaces was written. Mirroring that shape kept the
//! conversion mechanical and compiler-checked instead of a hand rewrite of
//! every call site.
//!
//! Coordinates are window-client pixels, already DPI-scaled by the caller:
//! the same values the layout functions and hit-testing use, so what is
//! drawn and what is clickable cannot drift apart.

use windows::Win32::Foundation::{COLORREF, RECT};
use windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT;

use crate::icons::Icon;

/// The drawing operations the shell's panels actually use.
///
/// Deliberately small: this is the set the panels need, not a general 2D
/// API. Anything added here has to be implementable on both backends.
pub trait Canvas {
    /// Sets the color later `text`, `icon` and `glyph` calls draw in.
    fn set_text_color(&mut self, color: COLORREF);

    /// Sets the logical-pixel size later `text` calls draw at. The
    /// backend applies DPI scaling itself.
    fn set_font_size(&mut self, size_px: i32);

    /// Fills a plain rectangle.
    fn fill_rect(&mut self, rect: RECT, color: COLORREF);

    /// Fills a rounded rectangle. A `radius` of 0 is a plain rectangle.
    fn fill_round_rect(&mut self, rect: RECT, radius: i32, color: COLORREF);

    /// Fills a rounded rectangle at `alpha` (0..1).
    ///
    /// On the GDI backend alpha is ignored and the fill is opaque; that
    /// backend has no way to express it, which is the whole reason the
    /// Direct2D one exists.
    fn fill_round_rect_alpha(&mut self, rect: RECT, radius: i32, color: COLORREF, alpha: f32);

    /// Optional glass reflection. Opaque backends keep the flat base fill.
    fn glass_reflection(&mut self, _rect: RECT, _radius: i32, _strength: f32) {}


    /// Strokes a rounded rectangle just inside `rect`.
    fn stroke_round_rect(&mut self, rect: RECT, radius: i32, color: COLORREF, width: f32);

    /// Fills an ellipse bounded by `rect`.
    fn fill_ellipse(&mut self, rect: RECT, color: COLORREF);

    /// Draws a single line of text in the current color and size.
    /// Honors `DT_CENTER` / `DT_RIGHT`; everything else is left-aligned
    /// and vertically centered, which is every label the panels draw.
    fn text(&mut self, rect: RECT, s: &str, flags: DRAW_TEXT_FORMAT);

    /// Draws one shell icon in the current color, sized to `rect`.
    fn icon_colored(&mut self, rect: RECT, icon: Icon, color: COLORREF);

    /// Draws a bare Segoe Fluent Icons glyph in the current color.
    fn glyph(&mut self, rect: RECT, glyph: &str);

    /// Draws a premultiplied 32-bit BGRA picture of `width` × `height`
    /// scaled into `rect`, corners rounded by `radius`. The GDI backend
    /// draws square corners; it has no clean way to round a bitmap.
    fn bitmap_bgra(&mut self, rect: RECT, radius: i32, pixels: &[u8], width: u32, height: u32);

    /// Restricts later drawing to `rect` until [`Canvas::pop_clip`].
    ///
    /// A scrolling surface needs this: its content is drawn at an offset
    /// and would otherwise paint over whatever chrome sits above the
    /// scrolling area. Calls pair strictly.
    fn push_clip(&mut self, rect: RECT);

    /// Undoes the most recent [`Canvas::push_clip`].
    fn pop_clip(&mut self);

    /// Draws what follows, until [`Canvas::pop_layer`], shifted `dx`
    /// pixels to the right and at `opacity` as a whole: a page sliding
    /// and fading during a transition. The GDI backend shifts but cannot
    /// fade. Calls pair strictly.
    fn push_layer(&mut self, opacity: f32, dx: i32);

    /// Undoes the most recent [`Canvas::push_layer`].
    fn pop_layer(&mut self);

    /// Whether translucent fills and layers really blend. Effects that
    /// only read as soft shadows or crossfades are skipped where they
    /// would land as opaque blocks.
    fn supports_alpha(&self) -> bool;
}

// ---------------------------------------------------------------------
// GDI backend
// ---------------------------------------------------------------------

/// Draws onto a GDI device context. Opaque by construction.
pub struct GdiCanvas {
    hdc: windows::Win32::Graphics::Gdi::HDC,
    dpi: u32,
    color: u32,
    font_px: i32,
    /// `SaveDC` handles, one per unmatched `push_clip`.
    saved_states: Vec<i32>,
}

impl GdiCanvas {
    /// SAFETY: `hdc` must be a valid device context for as long as this
    /// canvas is used.
    pub unsafe fn new(hdc: windows::Win32::Graphics::Gdi::HDC, dpi: u32) -> Self {
        use windows::Win32::Graphics::Gdi::{SetBkMode, TRANSPARENT};
        SetBkMode(hdc, TRANSPARENT);
        Self {
            hdc,
            dpi,
            color: 0,
            font_px: crate::design::typography::BODY_PX,
            saved_states: Vec::new(),
        }
    }
}

impl Canvas for GdiCanvas {
    fn set_text_color(&mut self, color: COLORREF) {
        self.color = color.0;
    }

    fn set_font_size(&mut self, size_px: i32) {
        self.font_px = size_px.max(1);
    }

    fn fill_rect(&mut self, rect: RECT, color: COLORREF) {
        use windows::Win32::Graphics::Gdi::{CreateSolidBrush, DeleteObject, FillRect};
        // SAFETY: `self.hdc` is valid by this type's construction
        // contract; the brush is deleted before returning.
        unsafe {
            let brush = CreateSolidBrush(color);
            FillRect(self.hdc, &rect, brush);
            let _ = DeleteObject(brush);
        }
    }

    fn fill_round_rect(&mut self, rect: RECT, radius: i32, color: COLORREF) {
        use windows::Win32::Graphics::Gdi::{
            CreateSolidBrush, DeleteObject, GetStockObject, RoundRect, SelectObject, NULL_PEN,
        };
        // SAFETY: as `fill_rect`; every object is deselected and deleted.
        unsafe {
            let brush = CreateSolidBrush(color);
            let previous_brush = SelectObject(self.hdc, brush);
            let previous_pen = SelectObject(self.hdc, GetStockObject(NULL_PEN));
            let _ = RoundRect(
                self.hdc,
                rect.left,
                rect.top,
                rect.right,
                rect.bottom,
                radius * 2,
                radius * 2,
            );
            SelectObject(self.hdc, previous_pen);
            SelectObject(self.hdc, previous_brush);
            let _ = DeleteObject(brush);
        }
    }

    fn fill_round_rect_alpha(&mut self, rect: RECT, radius: i32, color: COLORREF, _alpha: f32) {
        // GDI cannot express alpha; an opaque fill is the honest result.
        self.fill_round_rect(rect, radius, color);
    }

    fn stroke_round_rect(&mut self, rect: RECT, radius: i32, color: COLORREF, width: f32) {
        use windows::Win32::Graphics::Gdi::{
            CreatePen, DeleteObject, GetStockObject, RoundRect, SelectObject, HOLLOW_BRUSH,
            PS_SOLID,
        };
        // SAFETY: as `fill_rect`.
        unsafe {
            let pen = CreatePen(PS_SOLID, width.max(1.0) as i32, color);
            let previous_pen = SelectObject(self.hdc, pen);
            let previous_brush = SelectObject(self.hdc, GetStockObject(HOLLOW_BRUSH));
            let _ = RoundRect(
                self.hdc,
                rect.left,
                rect.top,
                rect.right,
                rect.bottom,
                radius * 2,
                radius * 2,
            );
            SelectObject(self.hdc, previous_brush);
            SelectObject(self.hdc, previous_pen);
            let _ = DeleteObject(pen);
        }
    }

    fn fill_ellipse(&mut self, rect: RECT, color: COLORREF) {
        use windows::Win32::Graphics::Gdi::{
            CreateSolidBrush, DeleteObject, Ellipse, GetStockObject, SelectObject, NULL_PEN,
        };
        // SAFETY: as `fill_rect`.
        unsafe {
            let brush = CreateSolidBrush(color);
            let previous_brush = SelectObject(self.hdc, brush);
            let previous_pen = SelectObject(self.hdc, GetStockObject(NULL_PEN));
            let _ = Ellipse(self.hdc, rect.left, rect.top, rect.right, rect.bottom);
            SelectObject(self.hdc, previous_pen);
            SelectObject(self.hdc, previous_brush);
            let _ = DeleteObject(brush);
        }
    }

    fn text(&mut self, rect: RECT, s: &str, flags: DRAW_TEXT_FORMAT) {
        use windows::Win32::Graphics::Gdi::{DeleteObject, SelectObject, SetTextColor};
        // SAFETY: as `fill_rect`; the font is deselected and deleted.
        unsafe {
            SetTextColor(self.hdc, COLORREF(self.color));
            let font = crate::text::ui_font(self.font_px, self.dpi);
            let previous = SelectObject(self.hdc, font);
            crate::text::draw_text_in(self.hdc, rect, s, flags);
            SelectObject(self.hdc, previous);
            let _ = DeleteObject(font);
        }
    }

    fn icon_colored(&mut self, rect: RECT, icon: Icon, color: COLORREF) {
        // SAFETY: as `fill_rect`.
        unsafe {
            crate::icons::draw_icon(self.hdc, rect, icon, color);
        }
    }

    fn glyph(&mut self, rect: RECT, glyph: &str) {
        // SAFETY: as `fill_rect`.
        unsafe {
            crate::icons::draw_fluent_glyph(self.hdc, rect, glyph, COLORREF(self.color));
        }
    }

    fn bitmap_bgra(&mut self, rect: RECT, _radius: i32, pixels: &[u8], width: u32, height: u32) {
        use windows::Win32::Graphics::Gdi::{
            SetStretchBltMode, StretchDIBits, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HALFTONE,
            SRCCOPY,
        };
        if width == 0 || height == 0 || pixels.len() < (width * height * 4) as usize {
            return;
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: core::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                // Negative: rows run top to bottom, as the buffer does.
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: as `fill_rect`; `pixels` holds at least `width * height`
        // 32-bit pixels, which is what `StretchDIBits` reads for `info`.
        unsafe {
            SetStretchBltMode(self.hdc, HALFTONE);
            StretchDIBits(
                self.hdc,
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                0,
                0,
                width as i32,
                height as i32,
                Some(pixels.as_ptr() as *const core::ffi::c_void),
                &info,
                DIB_RGB_COLORS,
                SRCCOPY,
            );
        }
    }

    fn push_clip(&mut self, rect: RECT) {
        use windows::Win32::Graphics::Gdi::{IntersectClipRect, SaveDC};
        // SAFETY: `self.hdc` is valid by this type's construction
        // contract; `SaveDC`/`RestoreDC` bracket the clip so `pop_clip`
        // restores exactly the state that was current here.
        unsafe {
            self.saved_states.push(SaveDC(self.hdc));
            IntersectClipRect(self.hdc, rect.left, rect.top, rect.right, rect.bottom);
        }
    }

    fn pop_clip(&mut self) {
        use windows::Win32::Graphics::Gdi::RestoreDC;
        let Some(state) = self.saved_states.pop() else { return };
        // SAFETY: `state` came from this DC's own `SaveDC` above.
        unsafe {
            let _ = RestoreDC(self.hdc, state);
        }
    }

    fn push_layer(&mut self, _opacity: f32, dx: i32) {
        use windows::Win32::Graphics::Gdi::{OffsetViewportOrgEx, SaveDC};
        // SAFETY: as `push_clip`; the saved state restores the origin.
        unsafe {
            self.saved_states.push(SaveDC(self.hdc));
            let _ = OffsetViewportOrgEx(self.hdc, dx, 0, None);
        }
    }

    fn pop_layer(&mut self) {
        self.pop_clip();
    }

    fn supports_alpha(&self) -> bool {
        false
    }
}

// ---------------------------------------------------------------------
// Direct2D backend
// ---------------------------------------------------------------------

/// Draws onto a Direct2D device context backed by a DirectComposition
/// surface, so anything not drawn stays transparent and whatever DWM
/// material sits behind the window shows through.
pub struct D2DCanvas<'a> {
    ctx: &'a windows::Win32::Graphics::Direct2D::ID2D1DeviceContext,
    dpi: u32,
    color: u32,
    font_px: i32,
    /// The transform in force before each unmatched `push_layer`.
    saved_transforms: Vec<windows::Foundation::Numerics::Matrix3x2>,
}

impl<'a> D2DCanvas<'a> {
    pub fn new(
        ctx: &'a windows::Win32::Graphics::Direct2D::ID2D1DeviceContext,
        dpi: u32,
    ) -> Self {
        Self { ctx, dpi, color: 0, font_px: crate::design::typography::BODY_PX, saved_transforms: Vec::new() }
    }

    fn rect(r: RECT) -> windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
        windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
            left: r.left as f32,
            top: r.top as f32,
            right: r.right as f32,
            bottom: r.bottom as f32,
        }
    }
}

impl Canvas for D2DCanvas<'_> {
    fn push_clip(&mut self, rect: RECT) {
        // SAFETY: `self.ctx` is inside an active `BeginDraw`/`EndDraw`
        // bracket (see `gpu::redraw`), which is what Direct2D requires
        // for a clip; `pop_clip` pairs with this.
        unsafe {
            self.ctx.PushAxisAlignedClip(
                &Self::rect(rect),
                windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_ALIASED,
            );
        }
    }

    fn pop_clip(&mut self) {
        // SAFETY: pairs with `push_clip` above, inside the same draw
        // bracket.
        unsafe {
            self.ctx.PopAxisAlignedClip();
        }
    }

    fn push_layer(&mut self, opacity: f32, dx: i32) {
        use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
        use windows::Win32::Graphics::Direct2D::{
            D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_LAYER_OPTIONS1_NONE, D2D1_LAYER_PARAMETERS1,
        };
        // SAFETY: inside `gpu::redraw`'s draw bracket, as `push_clip`. The
        // transform is composed onto the current one (which already
        // carries the surface's update offset) and restored in
        // `pop_layer`; the parameters hold no COM references to release.
        unsafe {
            let mut current = windows::Foundation::Numerics::Matrix3x2::default();
            self.ctx.GetTransform(&mut current);
            self.saved_transforms.push(current);
            let shifted = windows::Foundation::Numerics::Matrix3x2 { M31: current.M31 + dx as f32, ..current };
            self.ctx.SetTransform(&shifted);
            let params = D2D1_LAYER_PARAMETERS1 {
                contentBounds: D2D_RECT_F { left: -f32::MAX, top: -f32::MAX, right: f32::MAX, bottom: f32::MAX },
                geometricMask: core::mem::ManuallyDrop::new(None),
                maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                maskTransform: windows::Foundation::Numerics::Matrix3x2 { M11: 1.0, M22: 1.0, ..Default::default() },
                opacity: opacity.clamp(0.0, 1.0),
                opacityBrush: core::mem::ManuallyDrop::new(None),
                layerOptions: D2D1_LAYER_OPTIONS1_NONE,
            };
            self.ctx.PushLayer(&params, None);
        }
    }

    fn pop_layer(&mut self) {
        let Some(previous) = self.saved_transforms.pop() else { return };
        // SAFETY: pairs with `push_layer` above, inside the same bracket.
        unsafe {
            self.ctx.PopLayer();
            self.ctx.SetTransform(&previous);
        }
    }

    fn supports_alpha(&self) -> bool {
        true
    }

    fn set_text_color(&mut self, color: COLORREF) {
        self.color = color.0;
    }

    fn set_font_size(&mut self, size_px: i32) {
        self.font_px = size_px.max(1);
    }

    fn fill_rect(&mut self, rect: RECT, color: COLORREF) {
        crate::gpu::fill_rect(self.ctx, Self::rect(rect), color.0);
    }

    fn fill_round_rect(&mut self, rect: RECT, radius: i32, color: COLORREF) {
        crate::gpu::fill_rounded_rect(self.ctx, Self::rect(rect), radius as f32, color.0);
    }

    fn fill_round_rect_alpha(&mut self, rect: RECT, radius: i32, color: COLORREF, alpha: f32) {
        crate::gpu::fill_rounded_rect_alpha(self.ctx, Self::rect(rect), radius as f32, color.0, alpha);
    }

    fn glass_reflection(&mut self, rect: RECT, radius: i32, strength: f32) {
        crate::gpu::glass_reflection(self.ctx, Self::rect(rect), radius as f32, strength);
    }

    fn stroke_round_rect(&mut self, rect: RECT, radius: i32, color: COLORREF, width: f32) {
        crate::gpu::stroke_rounded_rect(
            self.ctx,
            Self::rect(rect),
            radius as f32,
            color.0,
            1.0,
            width,
        );
    }

    fn fill_ellipse(&mut self, rect: RECT, color: COLORREF) {
        // A circle is a rounded rect whose radius is half its shorter
        // side, so Direct2D needs no separate ellipse primitive.
        let radius = ((rect.right - rect.left).min(rect.bottom - rect.top) / 2).max(0);
        crate::gpu::fill_rounded_rect(self.ctx, Self::rect(rect), radius as f32, color.0);
    }

    fn text(&mut self, rect: RECT, s: &str, flags: DRAW_TEXT_FORMAT) {
        use windows::Win32::Graphics::Gdi::{DT_CENTER, DT_END_ELLIPSIS, DT_RIGHT};
        let align = if (flags.0 & DT_CENTER.0) != 0 {
            crate::gpu::TextAlign::Center
        } else if (flags.0 & DT_RIGHT.0) != 0 {
            crate::gpu::TextAlign::Trailing
        } else {
            crate::gpu::TextAlign::Leading
        };
        crate::gpu::draw_text_aligned(
            self.ctx,
            Self::rect(rect),
            s,
            self.color,
            crate::runtime::scaled(self.font_px, self.dpi) as f32,
            align,
            (flags.0 & DT_END_ELLIPSIS.0) != 0,
            crate::design::typography::resolved_ui_face(),
        );
    }

    fn icon_colored(&mut self, rect: RECT, icon: Icon, color: COLORREF) {
        // The Direct2D path draws icons as glyphs; the bundled PNGs are a
        // GDI-only fallback, and this backend only runs where the Fluent
        // face is present.
        let previous = self.color;
        self.color = color.0;
        if let Some(g) = crate::icons::fluent_glyph(icon) {
            self.glyph(rect, g);
        }
        self.color = previous;
    }

    fn glyph(&mut self, rect: RECT, glyph: &str) {
        let size = (rect.bottom - rect.top).max(1) as f32;
        crate::gpu::draw_text_in_font(
            self.ctx,
            Self::rect(rect),
            glyph,
            self.color,
            size,
            true,
            crate::design::typography::ICON_FACE,
        );
    }

    fn bitmap_bgra(&mut self, rect: RECT, radius: i32, pixels: &[u8], width: u32, height: u32) {
        if let Some(bitmap) = crate::gpu::bitmap_from_bgra_sized(self.ctx, pixels, width as i32, height as i32) {
            crate::gpu::draw_rounded_bitmap(self.ctx, Self::rect(rect), radius as f32, &bitmap);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gdi_bitmap_lands_in_its_rect() {
        use windows::Win32::Graphics::Gdi::{
            CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, SelectObject, BITMAPINFO,
            BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
        };
        // SAFETY: the test owns its memory DC and DIB, keeps the bitmap
        // selected while drawing and reading, then releases both.
        unsafe {
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: 40,
                    biWidth: 20,
                    biHeight: -20,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let dc = CreateCompatibleDC(None);
            let mut bits = std::ptr::null_mut();
            let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
            let old = SelectObject(dc, bitmap);
            let mut canvas = GdiCanvas::new(dc, 96);
            let red: Vec<u8> = [0u8, 0, 255, 255].repeat(4);
            canvas.bitmap_bgra(RECT { left: 5, top: 5, right: 15, bottom: 15 }, 0, &red, 2, 2);
            let _ = GdiFlush();
            let pixels = std::slice::from_raw_parts(bits as *const u8, 20 * 20 * 4);
            let at = |x: usize, y: usize| &pixels[(y * 20 + x) * 4..(y * 20 + x) * 4 + 3];
            assert_eq!(at(10, 10), &[0, 0, 255], "inside the rect is the bitmap");
            assert_eq!(at(1, 1), &[0, 0, 0], "outside the rect is untouched");
            SelectObject(dc, old);
            let _ = DeleteObject(bitmap);
            let _ = DeleteDC(dc);
        }
    }
}
