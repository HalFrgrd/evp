//! 256-colour CIE Lab theme palette generation, SIMD-friendly nearest-colour
//! lookup caches, and per-frame compact local colour table remapping.

use crate::style::{WINDOW_BAR_COLORS, WindowBarStyle};

use super::TRANSPARENT_COLOR_INDEX;

/// If `pixels` uses at most 128 distinct palette entries (including transparency) and is
/// large enough that the smaller LZW `min_code_size` outweighs the local color table bytes,
/// remaps `pixels` in-place and returns `(Some(local_palette), remapped_transparent_idx)`.
pub(super) fn try_compact_local_palette(
    pixels: &mut [u8],
    has_transparent_flag: bool,
    global_palette: &[[u8; 3]; 256],
) -> (Option<Vec<u8>>, Option<u8>) {
    // Smallest possible LCT (4 colors, saved_bits=6) needs at least (4 * 400) / 6 = 266 pixels.
    if pixels.len() < 266 {
        return (
            None,
            has_transparent_flag.then_some(TRANSPARENT_COLOR_INDEX),
        );
    }

    let mut remap = [u8::MAX; 256];
    let mut local_rgb = [0u8; 128 * 3];
    let mut unique = 0usize;
    let mut saw_transparent = false;

    for &px in pixels.iter() {
        if has_transparent_flag && px == TRANSPARENT_COLOR_INDEX {
            saw_transparent = true;
            continue;
        }
        let slot = &mut remap[px as usize];
        if *slot == u8::MAX {
            if unique >= 128 {
                return (
                    None,
                    has_transparent_flag.then_some(TRANSPARENT_COLOR_INDEX),
                );
            }
            *slot = unique as u8;
            let rgb = global_palette[px as usize];
            local_rgb[unique * 3] = rgb[0];
            local_rgb[unique * 3 + 1] = rgb[1];
            local_rgb[unique * 3 + 2] = rgb[2];
            unique += 1;
        }
    }

    let total_slots = unique + usize::from(saw_transparent);
    if total_slots == 0 || total_slots > 128 {
        return (
            None,
            has_transparent_flag.then_some(TRANSPARENT_COLOR_INDEX),
        );
    }

    let table_len = total_slots.next_power_of_two().max(4);
    let bits = table_len.trailing_zeros() as usize; // 2..=7
    let saved_bits = 8 - bits;
    let min_pixels = (table_len * 400) / saved_bits;
    if pixels.len() < min_pixels {
        return (
            None,
            has_transparent_flag.then_some(TRANSPARENT_COLOR_INDEX),
        );
    }

    let trans_idx = saw_transparent.then_some(unique as u8);
    if let Some(t_idx) = trans_idx {
        for p in pixels.iter_mut() {
            *p = if *p == TRANSPARENT_COLOR_INDEX {
                t_idx
            } else {
                remap[*p as usize]
            };
        }
    } else {
        for p in pixels.iter_mut() {
            *p = remap[*p as usize];
        }
    }

    let mut pal = vec![0u8; table_len * 3];
    pal[..unique * 3].copy_from_slice(&local_rgb[..unique * 3]);
    (Some(pal), trans_idx)
}

/// Direct-mapped L2-resident exact cache + lazy 6-bit-per-channel (`64×64×64`) blend LUT
/// in front of SIMD-friendly 255-entry Euclidean RGB matching.
///
/// - [`find`] is 100% bit-exact for solid cell colours, theme colours, shadows, and window bars.
/// - [`find_blended`] uses the lazy `64×64×64` LUT (max channel quantization ±1.5/255, far
///   finer than a 256-colour palette step) for O(1) anti-aliased edge pixel blending without
///   cache thrashing on truecolour stress workloads.
pub(super) struct PaletteLookup {
    pub(super) palette: [[u8; 3]; 256],
    /// Structure-of-Arrays channel tables (entry 255 padded to far-away sentinel) for
    /// auto-vectorized nearest-colour scans on cache misses.
    pr: [i16; 256],
    pg: [i16; 256],
    pb: [i16; 256],
    keys: Vec<u32>,
    vals: Vec<u8>,
    /// Lazy 64×64×64 RGB lookup table (`u8::MAX` = unpopulated) for anti-aliased blending.
    lut6: Vec<u8>,
}

impl PaletteLookup {
    const CACHE_LEN: usize = 16384;
    const CACHE_MASK: usize = Self::CACHE_LEN - 1;

    pub(super) fn new(palette: [[u8; 3]; 256]) -> Self {
        let mut pr = [0i16; 256];
        let mut pg = [0i16; 256];
        let mut pb = [0i16; 256];
        for i in 0..TRANSPARENT_COLOR_INDEX as usize {
            pr[i] = palette[i][0] as i16;
            pg[i] = palette[i][1] as i16;
            pb[i] = palette[i][2] as i16;
        }
        // Index 255 is transparency; place far away so a fixed 256-lane SIMD loop never picks it.
        pr[TRANSPARENT_COLOR_INDEX as usize] = 10000;
        pg[TRANSPARENT_COLOR_INDEX as usize] = 10000;
        pb[TRANSPARENT_COLOR_INDEX as usize] = 10000;
        Self {
            palette,
            pr,
            pg,
            pb,
            keys: vec![u32::MAX; Self::CACHE_LEN],
            vals: vec![0; Self::CACHE_LEN],
            lut6: vec![u8::MAX; 64 * 64 * 64],
        }
    }

    #[inline]
    pub(super) fn find(&mut self, color: [u8; 3]) -> u8 {
        let key = ((color[0] as u32) << 16) | ((color[1] as u32) << 8) | (color[2] as u32);
        let slot = ((key.wrapping_mul(0x9E37_79B1)) >> 18) as usize & Self::CACHE_MASK;
        if self.keys[slot] == key {
            return self.vals[slot];
        }
        let best = self.find_uncached(color);
        self.keys[slot] = key;
        self.vals[slot] = best;
        best
    }

    #[inline]
    pub(super) fn find_blended(&mut self, color: [u8; 3]) -> u8 {
        let r6 = (color[0] >> 2) as usize;
        let g6 = (color[1] >> 2) as usize;
        let b6 = (color[2] >> 2) as usize;
        let idx = (r6 << 12) | (g6 << 6) | b6;
        let cached = self.lut6[idx];
        if cached != u8::MAX {
            return cached;
        }
        let center = [
            ((r6 as u8) << 2) | 2,
            ((g6 as u8) << 2) | 2,
            ((b6 as u8) << 2) | 2,
        ];
        let best = self.find_uncached(center);
        self.lut6[idx] = best;
        best
    }

    #[inline(never)]
    fn find_uncached(&self, color: [u8; 3]) -> u8 {
        let cr = color[0] as i32;
        let cg = color[1] as i32;
        let cb = color[2] as i32;

        // Compute all 256 squared distances into a stack array so LLVM auto-vectorizes
        // the arithmetic loop cleanly with NEON/SSE/AVX, then pick the first minimum.
        let mut dists = [u32::MAX; 256];
        for i in 0..256 {
            let dr = cr - self.pr[i] as i32;
            let dg = cg - self.pg[i] as i32;
            let db = cb - self.pb[i] as i32;
            dists[i] = (dr * dr + dg * dg + db * db) as u32;
        }
        let mut min_dist = u32::MAX;
        let mut best_idx = 0usize;
        for (i, &d) in dists
            .iter()
            .enumerate()
            .take(TRANSPARENT_COLOR_INDEX as usize)
        {
            if d < min_dist {
                min_dist = d;
                best_idx = i;
            }
        }
        best_idx as u8
    }
}

pub(super) fn blend_rgb(fg: [u8; 3], bg: [u8; 3], alpha: f32) -> [u8; 3] {
    [
        (fg[0] as f32 * alpha + bg[0] as f32 * (1.0 - alpha))
            .round()
            .clamp(0.0, 255.0) as u8,
        (fg[1] as f32 * alpha + bg[1] as f32 * (1.0 - alpha))
            .round()
            .clamp(0.0, 255.0) as u8,
        (fg[2] as f32 * alpha + bg[2] as f32 * (1.0 - alpha))
            .round()
            .clamp(0.0, 255.0) as u8,
    ]
}

pub(super) fn dim_color(fg: [u8; 3], bg: [u8; 3]) -> [u8; 3] {
    [
        ((fg[0] as u16 + bg[0] as u16) / 2) as u8,
        ((fg[1] as u16 + bg[1] as u16) / 2) as u8,
        ((fg[2] as u16 + bg[2] as u16) / 2) as u8,
    ]
}

fn clamp(low: f32, high: f32, n: f32) -> f32 {
    n.clamp(low, high)
}

fn rgb_to_lab(rgb: [u8; 3]) -> [f32; 3] {
    let r_val = rgb[0] as f32 / 255.0;
    let g_val = rgb[1] as f32 / 255.0;
    let b_val = rgb[2] as f32 / 255.0;

    let r = if r_val <= 0.04045 {
        r_val / 12.92
    } else {
        ((r_val + 0.055) / 1.055).powf(2.4)
    };
    let g = if g_val <= 0.04045 {
        g_val / 12.92
    } else {
        ((g_val + 0.055) / 1.055).powf(2.4)
    };
    let b = if b_val <= 0.04045 {
        b_val / 12.92
    } else {
        ((b_val + 0.055) / 1.055).powf(2.4)
    };

    let x = (r * 0.4124 + g * 0.3576 + b * 0.1805) / 0.95047;
    let y = r * 0.2126 + g * 0.7152 + b * 0.0722;
    let z = (r * 0.0193 + g * 0.1192 + b * 0.9505) / 1.08883;

    let fx = if x > 0.008856 {
        x.powf(1.0 / 3.0)
    } else {
        7.787 * x + 16.0 / 116.0
    };
    let fy = if y > 0.008856 {
        y.powf(1.0 / 3.0)
    } else {
        7.787 * y + 16.0 / 116.0
    };
    let fz = if z > 0.008856 {
        z.powf(1.0 / 3.0)
    } else {
        7.787 * z + 16.0 / 116.0
    };

    [116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)]
}

fn lab_to_rgb(lab: [f32; 3]) -> [u8; 3] {
    let l = lab[0];
    let a = lab[1];
    let b = lab[2];

    let fy = (l + 16.0) / 116.0;
    let fx = a / 500.0 + fy;
    let fz = fy - b / 200.0;

    let fx3 = fx * fx * fx;
    let fy3 = fy * fy * fy;
    let fz3 = fz * fz * fz;

    let x = if fx3 > 0.008856 {
        fx3
    } else {
        (fx - 16.0 / 116.0) / 7.787
    };
    let y = if fy3 > 0.008856 {
        fy3
    } else {
        (fy - 16.0 / 116.0) / 7.787
    };
    let z = if fz3 > 0.008856 {
        fz3
    } else {
        (fz - 16.0 / 116.0) / 7.787
    };

    let x = x * 0.95047;
    let z = z * 1.08883;

    let r_lin = x * 3.2406 + y * -1.5372 + z * -0.4986;
    let g_lin = x * -0.9689 + y * 1.8758 + z * 0.0415;
    let b_lin = x * 0.0557 + y * -0.2040 + z * 1.0570;

    let r = if r_lin <= 0.0031308 {
        12.92 * r_lin
    } else {
        1.055 * r_lin.powf(1.0 / 2.4) - 0.055
    };
    let g = if g_lin <= 0.0031308 {
        12.92 * g_lin
    } else {
        1.055 * g_lin.powf(1.0 / 2.4) - 0.055
    };
    let b = if b_lin <= 0.0031308 {
        12.92 * b_lin
    } else {
        1.055 * b_lin.powf(1.0 / 2.4) - 0.055
    };

    [
        clamp(0.0, 255.0, r * 255.0 + 0.5) as u8,
        clamp(0.0, 255.0, g * 255.0 + 0.5) as u8,
        clamp(0.0, 255.0, b * 255.0 + 0.5) as u8,
    ]
}

fn lerp_lab(t: f32, lab1: [f32; 3], lab2: [f32; 3]) -> [f32; 3] {
    [
        lab1[0] + t * (lab2[0] - lab1[0]),
        lab1[1] + t * (lab2[1] - lab1[1]),
        lab1[2] + t * (lab2[2] - lab1[2]),
    ]
}

/// Generates a cohesive 256-color palette based on the active terminal theme.
pub(super) fn generate_256_palette(
    base16: [[u8; 3]; 16],
    bg: [u8; 3],
    fg: [u8; 3],
    margin_fill: [u8; 3],
    window_bar: WindowBarStyle,
    window_shadow: bool,
) -> [[u8; 3]; 256] {
    let bg_lab = rgb_to_lab(bg);
    let fg_lab = rgb_to_lab(fg);

    let base8_lab = [
        bg_lab,
        rgb_to_lab(base16[1]),
        rgb_to_lab(base16[2]),
        rgb_to_lab(base16[3]),
        rgb_to_lab(base16[4]),
        rgb_to_lab(base16[5]),
        rgb_to_lab(base16[6]),
        fg_lab,
    ];

    let mut palette = [[0u8; 3]; 256];
    palette[..16].copy_from_slice(&base16);

    let mut idx = 16;
    for r in 0..6 {
        let c0 = lerp_lab(r as f32 / 5.0, base8_lab[0], base8_lab[1]);
        let c1 = lerp_lab(r as f32 / 5.0, base8_lab[2], base8_lab[3]);
        let c2 = lerp_lab(r as f32 / 5.0, base8_lab[4], base8_lab[5]);
        let c3 = lerp_lab(r as f32 / 5.0, base8_lab[6], base8_lab[7]);
        for g in 0..6 {
            let c4 = lerp_lab(g as f32 / 5.0, c0, c1);
            let c5 = lerp_lab(g as f32 / 5.0, c2, c3);
            for b in 0..6 {
                let c6 = lerp_lab(b as f32 / 5.0, c4, c5);
                if idx < 232 {
                    palette[idx] = lab_to_rgb(c6);
                    idx += 1;
                }
            }
        }
    }

    // Reserve dedicated slots from index 254 downward for exact margin_fill,
    // window-bar traffic lights + AA midpoints, and floating shadow ramp + rim.
    let mut reserved_start = 254usize;
    palette[254] = margin_fill;

    if window_bar.enabled() {
        reserved_start -= 6;
        for (i, &c) in WINDOW_BAR_COLORS.iter().enumerate() {
            palette[reserved_start + i] = dim_color(c, bg);
            palette[reserved_start + 3 + i] = c;
        }
    }

    if window_shadow {
        // Reserve 12 smooth shadow opacity steps across 0.02..0.38 plus 1 rim
        // highlight slot so the Gaussian drop shadow renders without banding or stipple.
        const SHADOW_STEPS: usize = 12;
        reserved_start -= SHADOW_STEPS + 1;
        for i in 0..SHADOW_STEPS {
            let alpha = 0.02 + (i as f32 / (SHADOW_STEPS - 1) as f32) * 0.36;
            palette[reserved_start + i] = blend_rgb([0, 0, 0], margin_fill, alpha);
        }
        palette[reserved_start + SHADOW_STEPS] = blend_rgb([255, 255, 255], bg, 0.15);
    }

    let gray_steps = reserved_start.saturating_sub(idx);
    for i in 0..gray_steps {
        let t = (i as f32 + 1.0) / (gray_steps as f32 + 1.0);
        let lab = lerp_lab(t, base8_lab[0], base8_lab[7]);
        palette[idx] = lab_to_rgb(lab);
        idx += 1;
    }

    palette[TRANSPARENT_COLOR_INDEX as usize] = [0, 0, 0];

    palette
}
