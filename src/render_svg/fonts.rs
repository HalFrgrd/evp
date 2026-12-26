//! Embedded `@font-face` WOFF2 font subsetting and validation for SVG output.

use std::collections::{BTreeSet, HashMap};

use ab_glyph::Font;
use anyhow::Result;
use base64::prelude::*;

use crate::{
    font::{SvgFontEmbeddingPolicy, load_font_family},
    recording::{RawFrame, style_flags},
    render_common::{is_box_drawing, is_braille},
};

use super::SvgOptions;

pub(super) fn generate_style_block(frames: &[&RawFrame], opts: &SvgOptions) -> Result<String> {
    let loaded = load_font_family(opts.font_path.as_deref())?;

    if !opts.no_system_fonts && !opts.embed_fonts {
        return Ok(String::new());
    }

    let mut used_fonts: HashMap<usize, BTreeSet<char>> = HashMap::new();
    // Cache `(flags, char) -> (font_idx, glyph_found)` so repeated glyphs across
    // frames/cells don't re-walk the font fallback chain.
    let mut char_cache: HashMap<(u8, char), (usize, bool)> = HashMap::with_capacity(256);

    for frame in frames {
        for cell in &frame.cells {
            if cell.text.is_empty() {
                continue;
            }
            let style_key = cell.flags & (style_flags::BOLD | style_flags::ITALIC);
            for c in cell.text.chars() {
                if is_box_drawing(c) || is_braille(c) {
                    continue;
                }
                let (idx, found) = *char_cache.entry((style_key, c)).or_insert_with(|| {
                    let (idx, font) = loaded.font_set.select_for_char(cell.flags, c);
                    (idx, font.glyph_id(c).0 != 0)
                });
                if opts.no_system_fonts && !found {
                    return Err(anyhow::anyhow!(
                        "Glyph not found in embedded fonts for character '{}' (U+{:04X})",
                        c,
                        c as u32
                    ));
                }
                if opts.embed_fonts {
                    used_fonts.entry(idx).or_default().insert(c);
                }
            }
        }
    }

    if !opts.embed_fonts || used_fonts.is_empty() {
        return Ok(String::new());
    }

    let mut style = String::new();
    style.push_str("<style>\n");

    // Embed the used fonts.
    let mut sorted_indices: Vec<_> = used_fonts.keys().copied().collect();
    sorted_indices.sort();

    for idx in sorted_indices {
        if idx >= loaded.font_set.fonts.len() {
            continue;
        }
        let info = &loaded.font_set.fonts[idx];
        let chars = &used_fonts[&idx];
        if chars.is_empty() {
            continue;
        }

        let mut embed_comment = None;
        let (font_bytes, format_str, mime_type) = match info.svg_embedding_policy() {
            Ok(SvgFontEmbeddingPolicy::AllowSubsetting) => match info.subset(chars) {
                Ok(subset) => (subset, "woff2", "font/woff2"),
                Err(err) => {
                    tracing::warn!(
                        "failed to subset font '{}' ({} chars), embedding the entire font: {:?}",
                        info.family_name,
                        chars.len(),
                        err
                    );
                    embed_comment = Some(format!(
                        "/* Font subsetting failed for '{}'; embedding the full font data in this SVG. */\n",
                        info.family_name
                    ));
                    if let Some(ref woff2) = info.woff2_bytes {
                        (woff2.clone(), "woff2", "font/woff2")
                    } else {
                        let is_otf = info.get_ttf_bytes().starts_with(b"OTTO");
                        let (fmt, mime) = if is_otf {
                            ("opentype", "font/opentype")
                        } else {
                            ("truetype", "font/truetype")
                        };
                        (info.get_ttf_bytes().to_vec(), fmt, mime)
                    }
                }
            },
            Ok(SvgFontEmbeddingPolicy::EmbedFullFont { reason }) => {
                embed_comment = Some(format!("/* {} */\n", reason));
                if let Some(ref woff2) = info.woff2_bytes {
                    (woff2.clone(), "woff2", "font/woff2")
                } else {
                    let is_otf = info.get_ttf_bytes().starts_with(b"OTTO");
                    let (fmt, mime) = if is_otf {
                        ("opentype", "font/opentype")
                    } else {
                        ("truetype", "font/truetype")
                    };
                    (info.get_ttf_bytes().to_vec(), fmt, mime)
                }
            }
            Ok(SvgFontEmbeddingPolicy::OmitFont { reason }) => {
                style.push_str(&format!("/* {} */\n", reason));
                continue;
            }
            Err(err) => {
                tracing::warn!(
                    "failed to inspect font permissions for '{}' ({} chars), embedding the entire font: {:?}",
                    info.family_name,
                    chars.len(),
                    err
                );
                embed_comment = Some(format!(
                    "/* Font permission check failed for '{}'; embedding the full font data in this SVG. */\n",
                    info.family_name
                ));
                if let Some(ref woff2) = info.woff2_bytes {
                    (woff2.clone(), "woff2", "font/woff2")
                } else {
                    let is_otf = info.get_ttf_bytes().starts_with(b"OTTO");
                    let (fmt, mime) = if is_otf {
                        ("opentype", "font/opentype")
                    } else {
                        ("truetype", "font/truetype")
                    };
                    (info.get_ttf_bytes().to_vec(), fmt, mime)
                }
            }
        };

        let encoded = BASE64_STANDARD.encode(font_bytes);
        let src = format!("url(data:{mime_type};base64,{encoded})");

        if let Some(comment) = embed_comment {
            style.push_str(&comment);
        }

        let css_template = format!(
            "@font-face {{ font-family: '{}'; src: {} format('{}'); font-weight: {}; font-style: {}; }}\n",
            info.family_name, src, format_str, info.weight, info.style
        );
        style.push_str(&css_template);
    }

    style.push_str("</style>\n");
    Ok(style)
}
