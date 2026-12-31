//! Fast screen capture provider with Windows DXGI Desktop Duplication (`IDXGIOutputDuplication`),
//! dirty-rect awareness, and automatic transparent fallback to `crate::media::capture_primary_screen_image()`.

use std::sync::{Arc, Mutex, OnceLock};
#[cfg(windows)]
use std::time::Duration;
use std::time::Instant;

use image::{DynamicImage, GenericImageView};

#[cfg(windows)]
const DXGI_RETRY_COOLDOWN: Duration = Duration::from_secs(5);

/// Result of a fast screen capture pass.
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub image: DynamicImage,
    pub backend: &'static str,
    pub dirty_rects_count: usize,
    pub unchanged: bool,
    pub elapsed_ms: u64,
}

#[cfg(windows)]
mod dxgi_imp {
    use image::{DynamicImage, RgbaImage};
    use windows::core::Interface;
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D,
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
        D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::{
        IDXGIDevice, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST,
        DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    };

    pub struct DxgiDuplicator {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        duplication: IDXGIOutputDuplication,
        staging: Option<(u32, u32, ID3D11Texture2D)>,
    }

    // COM interfaces created on MTA/free-threaded D3D11 device are serialized by our Mutex.
    unsafe impl Send for DxgiDuplicator {}

    impl DxgiDuplicator {
        pub fn new() -> Result<Self, String> {
            unsafe {
                let mut device: Option<ID3D11Device> = None;
                let mut context: Option<ID3D11DeviceContext> = None;
                let levels = [D3D_FEATURE_LEVEL_11_0];
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    None,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .map_err(|e| format!("D3D11CreateDevice failed: {e}"))?;

                let device =
                    device.ok_or_else(|| "D3D11CreateDevice returned null device".to_string())?;
                let context =
                    context.ok_or_else(|| "D3D11CreateDevice returned null context".to_string())?;

                let dxgi_device: IDXGIDevice = device
                    .cast()
                    .map_err(|e| format!("cast IDXGIDevice failed: {e}"))?;
                let adapter = dxgi_device
                    .GetAdapter()
                    .map_err(|e| format!("IDXGIDevice::GetAdapter failed: {e}"))?;
                let output = adapter
                    .EnumOutputs(0)
                    .map_err(|e| format!("IDXGIAdapter::EnumOutputs(0) failed: {e}"))?;
                let output1: IDXGIOutput1 = output
                    .cast()
                    .map_err(|e| format!("cast IDXGIOutput1 failed: {e}"))?;
                let device_unk: windows::core::IUnknown = device
                    .cast()
                    .map_err(|e| format!("cast ID3D11Device -> IUnknown failed: {e}"))?;
                let duplication = output1
                    .DuplicateOutput(&device_unk)
                    .map_err(|e| format!("IDXGIOutput1::DuplicateOutput failed: {e}"))?;

                Ok(Self {
                    device,
                    context,
                    duplication,
                    staging: None,
                })
            }
        }

        /// Acquire the next desktop frame via DXGI Desktop Duplication.
        /// Returns `Ok(None)` on `DXGI_ERROR_WAIT_TIMEOUT` or when `skip_unchanged_present`
        /// is set and no desktop pixels were presented (`LastPresentTime == 0`, e.g. cursor-only).
        pub fn acquire_frame(
            &mut self,
            timeout_ms: u32,
            skip_unchanged_present: bool,
        ) -> Result<Option<(DynamicImage, usize)>, String> {
            unsafe {
                let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
                let mut resource: Option<IDXGIResource> = None;
                match self
                    .duplication
                    .AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource)
                {
                    Ok(()) => {}
                    Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                        return Ok(None);
                    }
                    Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                        return Err("DXGI_ERROR_ACCESS_LOST".to_string());
                    }
                    Err(e) => {
                        return Err(format!("AcquireNextFrame failed: {e}"));
                    }
                }

                if skip_unchanged_present
                    && frame_info.LastPresentTime == 0
                    && frame_info.AccumulatedFrames == 0
                {
                    let _ = self.duplication.ReleaseFrame();
                    return Ok(None);
                }

                let result = (|| -> Result<(DynamicImage, usize), String> {
                    let res = resource
                        .ok_or_else(|| "AcquireNextFrame returned null resource".to_string())?;
                    let desktop_tex: ID3D11Texture2D = res
                        .cast()
                        .map_err(|e| format!("cast ID3D11Texture2D failed: {e}"))?;
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    desktop_tex.GetDesc(&mut desc);
                    let w = desc.Width;
                    let h = desc.Height;

                    let need_new_staging = self
                        .staging
                        .as_ref()
                        .is_none_or(|(sw, sh, _)| *sw != w || *sh != h);
                    if need_new_staging {
                        let mut staging_desc = desc;
                        staging_desc.Usage = D3D11_USAGE_STAGING;
                        staging_desc.BindFlags = 0;
                        staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                        staging_desc.MiscFlags = 0;
                        let mut staging_tex: Option<ID3D11Texture2D> = None;
                        self.device
                            .CreateTexture2D(&staging_desc, None, Some(&mut staging_tex))
                            .map_err(|e| format!("CreateTexture2D staging failed: {e}"))?;
                        let staging_tex = staging_tex
                            .ok_or_else(|| "CreateTexture2D returned null".to_string())?;
                        self.staging = Some((w, h, staging_tex));
                    }

                    let (_, _, ref staging_tex) = self.staging.as_ref().unwrap();
                    let staging_res: ID3D11Resource = staging_tex
                        .cast()
                        .map_err(|e| format!("cast staging -> ID3D11Resource failed: {e}"))?;
                    let desktop_res: ID3D11Resource = desktop_tex
                        .cast()
                        .map_err(|e| format!("cast desktop -> ID3D11Resource failed: {e}"))?;
                    self.context.CopyResource(&staging_res, &desktop_res);

                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    self.context
                        .Map(&staging_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                        .map_err(|e| format!("ID3D11DeviceContext::Map failed: {e}"))?;

                    let row_pitch = mapped.RowPitch as usize;
                    let row_bytes = (w as usize) * 4;
                    let src_ptr = mapped.pData as *const u8;
                    let mut rgba = vec![0u8; row_bytes * (h as usize)];
                    for (y, dst_row) in rgba.chunks_exact_mut(row_bytes).enumerate() {
                        let src_row =
                            std::slice::from_raw_parts(src_ptr.add(y * row_pitch), row_bytes);
                        for (s, d) in src_row
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
                        {
                            d.copy_from_slice(&[s[2], s[1], s[0], 255]);
                        }
                    }
                    self.context.Unmap(&staging_res, 0);

                    let dirty_count = if frame_info.TotalMetadataBufferSize > 0 {
                        (frame_info.TotalMetadataBufferSize as usize / 16).max(1)
                    } else if frame_info.AccumulatedFrames > 0 {
                        frame_info.AccumulatedFrames as usize
                    } else {
                        1
                    };

                    let img = RgbaImage::from_raw(w, h, rgba)
                        .ok_or_else(|| "RgbaImage::from_raw failed".to_string())?;
                    Ok((DynamicImage::ImageRgba8(img), dirty_count))
                })();

                let _ = self.duplication.ReleaseFrame();
                result.map(Some)
            }
        }
    }
}

/// Stateful screen capturer using DXGI Desktop Duplication on Windows with automatic
/// fallback to GDI/X11/macOS `media::capture_primary_screen_image()`.
pub struct ScreenStreamCapturer {
    #[cfg(windows)]
    dxgi: Option<dxgi_imp::DxgiDuplicator>,
    last_frame: Option<Arc<DynamicImage>>,
    last_signature: Option<u64>,
    dxgi_retry_after: Option<Instant>,
}

impl Default for ScreenStreamCapturer {
    fn default() -> Self {
        Self::new()
    }
}

impl ScreenStreamCapturer {
    pub fn new() -> Self {
        Self {
            #[cfg(windows)]
            dxgi: None,
            last_frame: None,
            last_signature: None,
            dxgi_retry_after: None,
        }
    }

    pub fn capture(&mut self) -> Result<CapturedFrame, String> {
        let started = Instant::now();

        #[cfg(windows)]
        let dxgi_ready = self
            .dxgi_retry_after
            .is_none_or(|retry_at| Instant::now() >= retry_at);
        #[cfg(windows)]
        if dxgi_ready {
            self.dxgi_retry_after = None;
            if self.dxgi.is_none() {
                match dxgi_imp::DxgiDuplicator::new() {
                    Ok(dup) => self.dxgi = Some(dup),
                    Err(_) => self.dxgi_retry_after = Some(Instant::now() + DXGI_RETRY_COOLDOWN),
                }
            }
            if let Some(ref mut dup) = self.dxgi {
                let has_cached = self.last_frame.is_some();
                let timeout_ms = if has_cached { 0 } else { 16 };
                match dup.acquire_frame(timeout_ms, has_cached) {
                    Ok(Some((image, dirty_rects_count))) => {
                        return Ok(self.finalize_frame(image, "dxgi", dirty_rects_count, started));
                    }
                    Ok(None) => {
                        if let Some(ref cached) = self.last_frame {
                            return Ok(CapturedFrame {
                                image: cached.as_ref().clone(),
                                backend: "dxgi_cached",
                                dirty_rects_count: 0,
                                unchanged: true,
                                elapsed_ms: started.elapsed().as_millis() as u64,
                            });
                        }
                    }
                    Err(err) => {
                        self.dxgi = None;
                        if !err.contains("ACCESS_LOST") {
                            self.dxgi_retry_after = Some(Instant::now() + DXGI_RETRY_COOLDOWN);
                        }
                    }
                }
            }
        }

        let image = crate::media::capture_primary_screen_image()?;
        let backend = if cfg!(windows) && self.dxgi_retry_after.is_some() {
            "gdi_fallback"
        } else {
            "media_primary"
        };
        Ok(self.finalize_frame(image, backend, 0, started))
    }

    pub fn capture_arc(&mut self) -> Result<Arc<DynamicImage>, String> {
        let frame = self.capture()?;
        if let Some(ref cached) = self.last_frame {
            return Ok(Arc::clone(cached));
        }
        Ok(Arc::new(frame.image))
    }

    fn finalize_frame(
        &mut self,
        image: DynamicImage,
        backend: &'static str,
        dirty_rects_count: usize,
        started: Instant,
    ) -> CapturedFrame {
        let sig = frame_signature(&image);
        let unchanged = self.last_signature == Some(sig)
            && self
                .last_frame
                .as_ref()
                .is_some_and(|prev| prev.dimensions() == image.dimensions());

        let effective_dirty_rects = if unchanged {
            0
        } else if dirty_rects_count > 0 {
            dirty_rects_count
        } else {
            1
        };

        let image_arc = Arc::new(image);
        self.last_signature = Some(sig);
        self.last_frame = Some(Arc::clone(&image_arc));

        CapturedFrame {
            image: Arc::try_unwrap(image_arc).unwrap_or_else(|a| (*a).clone()),
            backend,
            dirty_rects_count: effective_dirty_rects,
            unchanged,
            elapsed_ms: started.elapsed().as_millis() as u64,
        }
    }
}

fn frame_signature(image: &DynamicImage) -> u64 {
    let (w, h) = image.dimensions();
    let owned_rgba;
    let (raw, stride): (&[u8], usize) = if let Some(rgba) = image.as_rgba8() {
        (rgba.as_raw(), 4)
    } else if let Some(rgb) = image.as_rgb8() {
        (rgb.as_raw(), 3)
    } else {
        owned_rgba = image.to_rgba8();
        (owned_rgba.as_raw(), 4)
    };

    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in (w as u64)
        .to_le_bytes()
        .iter()
        .chain((h as u64).to_le_bytes().iter())
    {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let step = (raw.len() / 4096).max(stride);
    for chunk in raw.chunks(step) {
        if let Some(&b) = chunk.first() {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}

static GLOBAL_CAPTURER: OnceLock<Mutex<ScreenStreamCapturer>> = OnceLock::new();

/// Thread-safe global helper that reuses a cached `ScreenStreamCapturer`.
pub fn capture_fast_frame() -> Result<CapturedFrame, String> {
    capture_fast_frame_meta()
}

/// Thread-safe global helper returning the full `CapturedFrame` metadata (dirty rects, unchanged, backend).
pub(crate) fn capture_fast_frame_meta() -> Result<CapturedFrame, String> {
    let lock = GLOBAL_CAPTURER.get_or_init(|| Mutex::new(ScreenStreamCapturer::new()));
    let mut guard = lock
        .lock()
        .map_err(|_| "screen stream capturer mutex poisoned".to_string())?;
    guard.capture()
}

/// Thread-safe global helper returning a shared `Arc<DynamicImage>` to avoid redundant full-frame clones.
#[allow(dead_code)]
pub(crate) fn capture_fast_frame_arc() -> Result<Arc<DynamicImage>, String> {
    let lock = GLOBAL_CAPTURER.get_or_init(|| Mutex::new(ScreenStreamCapturer::new()));
    let mut guard = lock
        .lock()
        .map_err(|_| "screen stream capturer mutex poisoned".to_string())?;
    guard.capture_arc()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    #[test]
    fn finalize_frame_detects_unchanged_and_dirty_frames() {
        let mut capturer = ScreenStreamCapturer::new();
        let img_a = DynamicImage::ImageRgba8(RgbaImage::from_pixel(4, 4, Rgba([10, 20, 30, 255])));
        let img_b = DynamicImage::ImageRgba8(RgbaImage::from_pixel(4, 4, Rgba([99, 20, 30, 255])));

        let start = Instant::now();
        let f1 = capturer.finalize_frame(img_a.clone(), "test", 0, start);
        assert!(!f1.unchanged);
        assert_eq!(f1.dirty_rects_count, 1);

        let f2 = capturer.finalize_frame(img_a, "test", 0, start);
        assert!(f2.unchanged);
        assert_eq!(f2.dirty_rects_count, 0);

        let f3 = capturer.finalize_frame(img_b, "test", 2, start);
        assert!(!f3.unchanged);
        assert_eq!(f3.dirty_rects_count, 2);
    }

    #[test]
    fn default_capturer_starts_clean() {
        let capturer = ScreenStreamCapturer::default();
        assert!(capturer.last_frame.is_none());
        assert!(capturer.last_signature.is_none());
        assert!(capturer.dxgi_retry_after.is_none());
    }

    #[test]
    fn frame_signature_fast_paths_match_for_identical_content() {
        let rgba = DynamicImage::ImageRgba8(RgbaImage::from_pixel(8, 8, Rgba([12, 34, 56, 255])));
        let rgb =
            DynamicImage::ImageRgb8(image::RgbImage::from_pixel(8, 8, image::Rgb([12, 34, 56])));
        assert_eq!(frame_signature(&rgba), frame_signature(&rgb));
    }
}
