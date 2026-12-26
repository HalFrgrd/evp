//! Kitty graphics protocol integration via `libghostty-vt`.
//!
//! Installs a process-global PNG decoder backed by `lodepng` so terminals accept
//! `f=100` PNG payloads, configures Kitty image storage & transmission media on
//! each terminal, captures sorted visible placements with `Arc`-shared RGBA
//! textures per frame, and encodes/decodes PNG base64 payloads for SVG and JSON.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Once},
};

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use libghostty_vt::{
    Terminal,
    alloc::{Allocator, Bytes},
    kitty::graphics::ImageFormat,
    render::{ImageIterator, ImageLayer as VtImageLayer, ImageProtocol, Snapshot},
    sys::{DecodePng, DecodedImage, PNG_DECODER},
};
use tracing::debug;

use crate::recording::{ImageData, ImageLayer, ImagePlacement};

/// Generous default Kitty image storage budget (64 MiB) so high-resolution
/// images and multi-frame Kitty animations fit comfortably without eviction.
const KITTY_IMAGE_STORAGE_LIMIT_BYTES: u64 = 64 * 1024 * 1024;

struct LodepngDecoder;

impl DecodePng for LodepngDecoder {
    fn decode_png<'alloc>(
        &self,
        alloc: &'alloc Allocator<'_>,
        data: &[u8],
    ) -> Option<DecodedImage<'alloc>> {
        // Inspect header dimensions and allocate via Ghostty's bounded
        // allocator BEFORE decoding pixels so untrusted PNG headers cannot
        // bypass Ghostty's memory cap.
        let mut inspector = lodepng::Decoder::new();
        let (width, height) = inspector.inspect(data).ok()?;
        let width_u32 = u32::try_from(width).ok()?;
        let height_u32 = u32::try_from(height).ok()?;
        let rgba_len = width.checked_mul(height)?.checked_mul(4)?;

        let mut bytes = Bytes::new_zeroed_in(alloc, rgba_len).ok()?;
        let bitmap = lodepng::decode32(data).ok()?;
        if bitmap.width != width || bitmap.height != height {
            return None;
        }
        let expected_pixels = width.checked_mul(height)?;
        if bitmap.buffer.len() != expected_pixels {
            return None;
        }
        for (i, px) in bitmap.buffer.iter().enumerate() {
            let off = i * 4;
            bytes[off] = px.r;
            bytes[off + 1] = px.g;
            bytes[off + 2] = px.b;
            bytes[off + 3] = px.a;
        }
        Some(DecodedImage {
            width: width_u32,
            height: height_u32,
            data: bytes,
        })
    }
}

static PNG_DECODER_INSTANCE: LodepngDecoder = LodepngDecoder;
static INSTALL_PNG_DECODER: Once = Once::new();

/// Install the process-global `lodepng` PNG decoder for `libghostty-vt` Kitty
/// graphics (`f=100`). Safe to call repeatedly; must be called before the first
/// `libghostty-vt` terminal is created so the system-function gate is still open.
pub fn ensure_png_decoder_installed() {
    INSTALL_PNG_DECODER.call_once(|| {
        if let Err(err) = PNG_DECODER.install(&PNG_DECODER_INSTANCE) {
            debug!(?err, "libghostty-vt PNG decoder installation skipped");
        }
    });
}

/// Enable Kitty graphics storage and file/temp/shared-memory media on `terminal`
/// so real-world tools (`kitten icat`, `viu`, `chafa`, `yazi`, custom scripts)
/// work out of the box.
pub(crate) fn configure_kitty_graphics(terminal: &mut Terminal<'_>) {
    let _ = terminal.set_kitty_image_storage_limit(Some(KITTY_IMAGE_STORAGE_LIMIT_BYTES));
    let _ = terminal.allow_kitty_image_from_file(true);
    let _ = terminal.allow_kitty_image_from_shared_mem(true);
    let temp_dir = std::env::temp_dir();
    let _ = terminal.set_kitty_image_temp_file_dir(Some(temp_dir.as_path()));
}

/// Captured image placements and their shared RGBA buffers for one frame.
pub(crate) type CapturedFrameImages = (Vec<ImagePlacement>, HashMap<u64, Arc<ImageData>>);

/// Reusable per-session capture state that reads Kitty graphics placements from
/// `libghostty-vt` snapshots and caches decoded RGBA buffers by `(id, generation)`
/// so static images incur zero pixel copies across frames.
pub struct KittyCaptureState<'a> {
    image_it: ImageIterator<'a>,
    cache: HashMap<(u32, u64), (u64, Arc<ImageData>)>,
    next_key: u64,
}

impl<'a> KittyCaptureState<'a> {
    pub fn new() -> Result<Self> {
        ensure_png_decoder_installed();
        Ok(Self {
            image_it: ImageIterator::new()?,
            cache: HashMap::new(),
            next_key: 1,
        })
    }

    /// Capture all visible Kitty graphics placements for the current snapshot,
    /// sorted stably in draw order (`layer`, then `z`), along with the `Arc`
    /// pixel buffers referenced by those placements.
    pub(crate) fn capture_placements(
        &mut self,
        terminal: &Terminal<'_>,
        snap: &Snapshot<'a, '_>,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Result<CapturedFrameImages> {
        let mut placements_iter = self.image_it.update(snap)?;
        let mut placements = Vec::new();
        let mut frame_images: HashMap<u64, Arc<ImageData>> = HashMap::new();
        let mut used_pairs: HashSet<(u32, u64)> = HashSet::new();
        let mut graphics = None;

        let cw = i32::try_from(cell_width_px.max(1)).unwrap_or(1);
        let ch = i32::try_from(cell_height_px.max(1)).unwrap_or(1);

        while let Some(pl) = placements_iter.next() {
            let Ok(ImageProtocol::Kitty) = pl.protocol() else {
                continue;
            };
            let pixel_w = pl.pixel_width()?;
            let pixel_h = pl.pixel_height()?;
            let src_w = pl.source_width()?;
            let src_h = pl.source_height()?;
            if pixel_w == 0 || pixel_h == 0 || src_w == 0 || src_h == 0 {
                continue;
            }

            let image_id = pl.image_id()?;
            let image_gen = pl.image_generation()?;
            let pair = (image_id, image_gen);

            let (image_key, img_arc) = if let Some((key, arc)) = self.cache.get(&pair) {
                (*key, Arc::clone(arc))
            } else {
                let gfx = match graphics {
                    Some(ref g) => g,
                    None => {
                        let Ok(g) = terminal.kitty_graphics() else {
                            continue;
                        };
                        graphics.insert(g)
                    }
                };
                let Some(img) = gfx.image(image_id) else {
                    continue;
                };
                let Some(raw_pixels) = img.data()? else {
                    continue;
                };
                let width = img.width()?;
                let height = img.height()?;
                let format = img.format()?;
                let Some(rgba) = normalize_to_rgba(raw_pixels, width, height, format) else {
                    continue;
                };
                let key = self.next_key;
                self.next_key = self.next_key.saturating_add(1);
                let arc = Arc::new(ImageData {
                    width,
                    height,
                    rgba,
                });
                self.cache.insert(pair, (key, Arc::clone(&arc)));
                (key, arc)
            };

            used_pairs.insert(pair);
            frame_images.entry(image_key).or_insert(img_arc);

            let layer = match pl.layer()? {
                VtImageLayer::BelowBackground => ImageLayer::BelowBackground,
                VtImageLayer::BelowText => ImageLayer::BelowText,
                VtImageLayer::AboveText => ImageLayer::AboveText,
            };
            let x_px = pl
                .viewport_col()?
                .saturating_mul(cw)
                .saturating_add(i32::try_from(pl.cell_offset_x()?).unwrap_or(0));
            let y_px = pl
                .viewport_row()?
                .saturating_mul(ch)
                .saturating_add(i32::try_from(pl.cell_offset_y()?).unwrap_or(0));

            placements.push(ImagePlacement {
                image_key,
                layer,
                z: pl.z()?,
                x_px,
                y_px,
                width_px: pixel_w,
                height_px: pixel_h,
                src_x: pl.source_x()?,
                src_y: pl.source_y()?,
                src_w,
                src_h,
            });
        }

        // Evict textures no longer displayed on screen so long sessions stay bounded.
        self.cache.retain(|pair, _| used_pairs.contains(pair));

        // Sort stably in draw order: layer first, then z-index ascending.
        placements.sort_by_key(|p| (p.layer, p.z));

        Ok((placements, frame_images))
    }
}

/// Convert decoded Kitty image pixels in any `ImageFormat` into packed 8-bit RGBA.
fn normalize_to_rgba(raw: &[u8], width: u32, height: u32, format: ImageFormat) -> Option<Vec<u8>> {
    let pixel_count = (width as usize).checked_mul(height as usize)?;
    if pixel_count == 0 {
        return None;
    }
    match format {
        ImageFormat::Rgba => {
            let expected = pixel_count.checked_mul(4)?;
            if raw.len() < expected {
                return None;
            }
            Some(raw[..expected].to_vec())
        }
        ImageFormat::Rgb => {
            let expected = pixel_count.checked_mul(3)?;
            if raw.len() < expected {
                return None;
            }
            let mut out = Vec::with_capacity(pixel_count.checked_mul(4)?);
            for px in raw[..expected].as_chunks::<3>().0 {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            Some(out)
        }
        ImageFormat::Gray => {
            if raw.len() < pixel_count {
                return None;
            }
            let mut out = Vec::with_capacity(pixel_count.checked_mul(4)?);
            for &g in &raw[..pixel_count] {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            Some(out)
        }
        ImageFormat::GrayAlpha => {
            let expected = pixel_count.checked_mul(2)?;
            if raw.len() < expected {
                return None;
            }
            let mut out = Vec::with_capacity(pixel_count.checked_mul(4)?);
            for px in raw[..expected].as_chunks::<2>().0 {
                out.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
            Some(out)
        }
        ImageFormat::Png => {
            let bitmap = lodepng::decode32(raw).ok()?;
            let mut out = Vec::with_capacity(bitmap.buffer.len() * 4);
            for px in bitmap.buffer {
                out.extend_from_slice(&[px.r, px.g, px.b, px.a]);
            }
            Some(out)
        }
        _ => None,
    }
}

/// Crop `(src_x, src_y, src_w, src_h)` from `img` and encode it as a base64 PNG.
pub fn encode_rgba_crop_to_png_base64(
    img: &ImageData,
    src_x: u32,
    src_y: u32,
    src_w: u32,
    src_h: u32,
) -> Result<String> {
    if img.width == 0 || img.height == 0 {
        bail!("cannot encode empty image");
    }
    let sx = src_x.min(img.width.saturating_sub(1));
    let sy = src_y.min(img.height.saturating_sub(1));
    let sw = src_w.min(img.width.saturating_sub(sx)).max(1);
    let sh = src_h.min(img.height.saturating_sub(sy)).max(1);

    let png_bytes = if sx == 0 && sy == 0 && sw == img.width && sh == img.height {
        lodepng::encode32(&img.rgba, img.width as usize, img.height as usize)
            .context("encoding RGBA image to PNG")?
    } else {
        let mut cropped = Vec::with_capacity(sw as usize * sh as usize * 4);
        let stride = img.width as usize * 4;
        let row_bytes = sw as usize * 4;
        let x_off = sx as usize * 4;
        for row in sy..(sy + sh) {
            let start = row as usize * stride + x_off;
            let end = start + row_bytes;
            if end <= img.rgba.len() {
                cropped.extend_from_slice(&img.rgba[start..end]);
            } else {
                cropped.resize(cropped.len() + row_bytes, 0);
            }
        }
        lodepng::encode32(&cropped, sw as usize, sh as usize)
            .context("encoding cropped RGBA image to PNG")?
    };

    Ok(base64::engine::general_purpose::STANDARD.encode(png_bytes))
}

/// Decode a base64-encoded PNG back into packed 8-bit RGBA [`ImageData`].
pub fn decode_png_base64_to_rgba(b64: &str) -> Result<ImageData> {
    let png_bytes = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .context("decoding base64 PNG")?;
    let bitmap = lodepng::decode32(&png_bytes).context("decoding PNG pixels")?;
    let mut rgba = Vec::with_capacity(bitmap.buffer.len() * 4);
    for px in bitmap.buffer {
        rgba.extend_from_slice(&[px.r, px.g, px.b, px.a]);
    }
    Ok(ImageData {
        width: bitmap.width as u32,
        height: bitmap.height as u32,
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_and_decode_png_crop_round_trips() {
        // 2x2 image: red, green, blue, semi-transparent white.
        let img = ImageData {
            width: 2,
            height: 2,
            rgba: vec![
                255, 0, 0, 255, 0, 255, 0, 255, // row 0
                0, 0, 255, 255, 255, 255, 255, 128, // row 1
            ],
        };
        let full_b64 = encode_rgba_crop_to_png_base64(&img, 0, 0, 2, 2).unwrap();
        let decoded = decode_png_base64_to_rgba(&full_b64).unwrap();
        assert_eq!(decoded, img);

        // Crop bottom-right 1x1 pixel.
        let crop_b64 = encode_rgba_crop_to_png_base64(&img, 1, 1, 1, 1).unwrap();
        let cropped = decode_png_base64_to_rgba(&crop_b64).unwrap();
        assert_eq!(cropped.width, 1);
        assert_eq!(cropped.height, 1);
        assert_eq!(cropped.rgba, vec![255, 255, 255, 128]);
    }

    #[test]
    fn kitty_capture_reads_direct_rgb_and_png_placements() {
        ensure_png_decoder_installed();
        let mut terminal = Terminal::new(40, 12).expect("terminal");
        terminal.resize(40, 12, 10, 20).expect("resize");
        configure_kitty_graphics(&mut terminal);

        // 1. Transmit & place a 2x2 red RGB image (f=24) at cursor (0, 0), z=0.
        let rgb = [255u8, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0];
        let rgb_b64 = base64::engine::general_purpose::STANDARD.encode(rgb);
        terminal.vt_write(
            format!("\x1b_Ga=T,f=24,s=2,v=2,i=1,c=2,r=1,z=0,q=2;{rgb_b64}\x1b\\").as_bytes(),
        );

        // 2. Transmit & place a 2x2 blue PNG image (f=100) below text (z=-1).
        let blue_rgba = [0u8, 128, 255, 200].repeat(4);
        let png_bytes = lodepng::encode32(&blue_rgba, 2, 2).unwrap();
        let png_b64 = base64::engine::general_purpose::STANDARD.encode(png_bytes);
        terminal.vt_write(
            format!("\x1b[2;3H\x1b_Ga=T,f=100,i=2,c=3,r=2,z=-1,q=2;{png_b64}\x1b\\").as_bytes(),
        );

        let mut render_state = libghostty_vt::render::RenderState::new().unwrap();
        let mut kitty = KittyCaptureState::new().unwrap();
        let snap = render_state.update(&terminal).unwrap();
        let (placements, images) = kitty.capture_placements(&terminal, &snap, 10, 20).unwrap();

        // Must be sorted by layer: BelowText (z=-1) first, then AboveText (z=0).
        assert_eq!(placements.len(), 2);
        assert_eq!(placements[0].layer, ImageLayer::BelowText);
        assert_eq!(placements[0].z, -1);
        assert_eq!(placements[0].x_px, 20); // col 2 * 10px
        assert_eq!(placements[0].y_px, 20); // row 1 * 20px
        assert_eq!(placements[0].width_px, 30);
        assert_eq!(placements[0].height_px, 40);

        let img_png = images.get(&placements[0].image_key).unwrap();
        assert_eq!(img_png.width, 2);
        assert_eq!(img_png.height, 2);
        assert_eq!(&img_png.rgba[..4], &[0, 128, 255, 200]);

        assert_eq!(placements[1].layer, ImageLayer::AboveText);
        assert_eq!(placements[1].z, 0);
        let img_rgb = images.get(&placements[1].image_key).unwrap();
        assert_eq!(&img_rgb.rgba[..4], &[255, 0, 0, 255]);
    }
}
