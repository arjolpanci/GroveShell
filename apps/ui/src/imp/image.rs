//! Decode small WinRT thumbnails off the UI thread.
pub(super) fn square(
    stream: &windows::Storage::Streams::IRandomAccessStreamWithContentType,
    side: u32,
) -> Option<(Vec<u8>, u32, u32)> {
    use windows::Graphics::Imaging::{
        BitmapAlphaMode, BitmapBounds, BitmapDecoder, BitmapInterpolationMode, BitmapPixelFormat,
        BitmapTransform, ColorManagementMode, ExifOrientationMode,
    };
    let decoder = BitmapDecoder::CreateAsync(stream)
        .and_then(|op| op.get())
        .ok()?;
    let (w, h) = (decoder.PixelWidth().ok()?, decoder.PixelHeight().ok()?);
    if w == 0 || h == 0 {
        return None;
    }
    let scale = side as f64 / w.min(h) as f64;
    let (sw, sh) = (
        ((w as f64 * scale).round() as u32).max(side),
        ((h as f64 * scale).round() as u32).max(side),
    );
    let transform = BitmapTransform::new().ok()?;
    transform.SetScaledWidth(sw).ok()?;
    transform.SetScaledHeight(sh).ok()?;
    transform
        .SetInterpolationMode(BitmapInterpolationMode::Fant)
        .ok()?;
    transform
        .SetBounds(BitmapBounds {
            X: (sw - side) / 2,
            Y: (sh - side) / 2,
            Width: side,
            Height: side,
        })
        .ok()?;
    let pixels = decoder
        .GetPixelDataTransformedAsync(
            BitmapPixelFormat::Bgra8,
            BitmapAlphaMode::Premultiplied,
            &transform,
            ExifOrientationMode::RespectExifOrientation,
            ColorManagementMode::DoNotColorManage,
        )
        .and_then(|op| op.get())
        .and_then(|provider| provider.DetachPixelData())
        .map_err(|e| tracing::debug!(error = %e, "thumbnail did not decode"))
        .ok()?;
    let pixels = pixels.to_vec();
    (pixels.len() == (side * side * 4) as usize).then_some((pixels, side, side))
}
