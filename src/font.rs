//! Centralised font loading, caching, and styling helper.
//!
//! Avoids duplicate WOFF2-to-TTF decompression by caching decompressed bytes in OnceLocks,
//! and provides a unified representation of font sets and styles for all renderers.

use std::sync::OnceLock;

use std::collections::BTreeSet;

use ab_glyph::{Font, FontArc};
use anyhow::{Context, Result, anyhow};
use woff2_patched::convert_woff2_to_ttf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SvgFontEmbeddingPolicy {
    AllowSubsetting,
    EmbedFullFont { reason: String },
    OmitFont { reason: String },
}

struct EmbeddedFont {
    name: &'static str,
    bytes: &'static [u8],
    family_name: &'static str,
    weight: &'static str,
    style: &'static str,
    lock: OnceLock<Vec<u8>>,
}

impl EmbeddedFont {
    fn get_ttf(&self) -> &[u8] {
        self.lock.get_or_init(|| {
            convert_woff2_to_ttf(&mut std::io::Cursor::new(self.bytes)).unwrap_or_else(|err| {
                panic!(
                    "failed to decompress embedded WOFF2 face {}: {:?}",
                    self.name, err
                )
            })
        })
    }
}

// We define our embedded font records statically. Each contains a OnceLock for lazy decompression.
static EMBEDDED_FONTS: [EmbeddedFont; 10] = [
    EmbeddedFont {
        name: "JetBrainsMonoNerdFontMono-Regular.woff2",
        bytes: include_bytes!("../assets/fonts/JetBrainsMonoNerdFontMono-Regular.woff2"),
        family_name: "JetBrainsMono Nerd Font Mono",
        weight: "normal",
        style: "normal",
        lock: OnceLock::new(),
    },
    EmbeddedFont {
        name: "JetBrainsMonoNerdFontMono-Bold.woff2",
        bytes: include_bytes!("../assets/fonts/JetBrainsMonoNerdFontMono-Bold.woff2"),
        family_name: "JetBrainsMono Nerd Font Mono",
        weight: "bold",
        style: "normal",
        lock: OnceLock::new(),
    },
    EmbeddedFont {
        name: "JetBrainsMonoNerdFontMono-Italic.woff2",
        bytes: include_bytes!("../assets/fonts/JetBrainsMonoNerdFontMono-Italic.woff2"),
        family_name: "JetBrainsMono Nerd Font Mono",
        weight: "normal",
        style: "italic",
        lock: OnceLock::new(),
    },
    EmbeddedFont {
        name: "JetBrainsMonoNerdFontMono-BoldItalic.woff2",
        bytes: include_bytes!("../assets/fonts/JetBrainsMonoNerdFontMono-BoldItalic.woff2"),
        family_name: "JetBrainsMono Nerd Font Mono",
        weight: "bold",
        style: "italic",
        lock: OnceLock::new(),
    },
    EmbeddedFont {
        name: "NotoSansMono-Regular.woff2",
        bytes: include_bytes!("../assets/fonts/NotoSansMono-Regular.woff2"),
        family_name: "Noto Sans Mono",
        weight: "normal",
        style: "normal",
        lock: OnceLock::new(),
    },
    EmbeddedFont {
        name: "NotoEmoji-Regular.woff2",
        bytes: include_bytes!("../assets/fonts/NotoEmoji-Regular.woff2"),
        family_name: "Noto Emoji",
        weight: "normal",
        style: "normal",
        lock: OnceLock::new(),
    },
    EmbeddedFont {
        name: "NotoSansSymbols2-Regular.woff2",
        bytes: include_bytes!("../assets/fonts/NotoSansSymbols2-Regular.woff2"),
        family_name: "Noto Sans Symbols 2",
        weight: "normal",
        style: "normal",
        lock: OnceLock::new(),
    },
    EmbeddedFont {
        name: "NotoSansMonoCJKjp-Subset.woff2",
        bytes: include_bytes!("../assets/fonts/NotoSansMonoCJKjp-Subset.woff2"),
        family_name: "Noto Sans Mono CJK JP",
        weight: "normal",
        style: "normal",
        lock: OnceLock::new(),
    },
    EmbeddedFont {
        name: "unifont_upper-17.0.04.woff2",
        bytes: include_bytes!("../assets/fonts/unifont_upper-17.0.04.woff2"),
        family_name: "unifont_upper",
        weight: "normal",
        style: "normal",
        lock: OnceLock::new(),
    },
    EmbeddedFont {
        name: "unifont_csur-17.0.04.woff2",
        bytes: include_bytes!("../assets/fonts/unifont_csur-17.0.04.woff2"),
        family_name: "unifont_csur",
        weight: "normal",
        style: "normal",
        lock: OnceLock::new(),
    },
];

/// Detailed metadata and raw assets for a loaded font face.
#[derive(Debug, Clone)]
pub enum FontSource {
    Embedded { index: usize },
    Custom { bytes: Vec<u8> },
}

#[derive(Debug, Clone)]
pub struct FontInfo {
    /// ab_glyph FontArc for rasterization (lazily parsed).
    pub font: OnceLock<FontArc>,
    /// Source from which TTF bytes are fetched/decompressed on demand.
    pub source: FontSource,
    /// Original WOFF2 bytes if available (for efficient SVG embedding).
    pub woff2_bytes: Option<Vec<u8>>,
    /// CSS font family name.
    pub family_name: String,
    /// CSS font weight (e.g. "normal", "bold").
    pub weight: String,
    /// CSS font style (e.g. "normal", "italic").
    pub style: String,
    /// Whether this font was explicitly loaded from a custom file path.
    pub is_custom: bool,
}

impl FontInfo {
    pub fn get_ttf_bytes(&self) -> &[u8] {
        match &self.source {
            FontSource::Custom { bytes } => bytes,
            FontSource::Embedded { index } => EMBEDDED_FONTS[*index].get_ttf(),
        }
    }

    pub fn get_font(&self) -> &FontArc {
        self.font.get_or_init(|| {
            FontArc::try_from_vec(self.get_ttf_bytes().to_vec()).expect("invalid font face bytes")
        })
    }

    fn svg_embedding_policy_from_flags(
        family_name: &str,
        embedding_is_lenient: bool,
        embed_only_bitmaps: bool,
        allow_subsetting: bool,
        embedding_desc: &str,
    ) -> SvgFontEmbeddingPolicy {
        if embed_only_bitmaps {
            return SvgFontEmbeddingPolicy::OmitFont {
                reason: format!(
                    "Font permissions for '{}' allow only bitmap embedding; omitting embedded font data from this SVG.",
                    family_name
                ),
            };
        }

        if !embedding_is_lenient {
            return SvgFontEmbeddingPolicy::OmitFont {
                reason: format!(
                    "Font permissions for '{}' do not allow outline embedding ({}); omitting embedded font data from this SVG.",
                    family_name, embedding_desc
                ),
            };
        }

        if !allow_subsetting {
            return SvgFontEmbeddingPolicy::EmbedFullFont {
                reason: format!(
                    "Font permissions for '{}' disallow subsetting; embedding the full font data in this SVG.",
                    family_name
                ),
            };
        }

        SvgFontEmbeddingPolicy::AllowSubsetting
    }

    pub fn svg_embedding_policy(&self) -> Result<SvgFontEmbeddingPolicy> {
        let reader =
            font_subset::FontReader::new(self.get_ttf_bytes()).map_err(|e| anyhow!("{e:?}"))?;
        let font = reader.read().map_err(|e| anyhow!("{e:?}"))?;
        let permissions = font.permissions();

        Ok(Self::svg_embedding_policy_from_flags(
            &self.family_name,
            permissions.embedding.is_lenient(),
            permissions.embed_only_bitmaps,
            permissions.allow_subsetting,
            &format!("{:?}", permissions.embedding),
        ))
    }

    pub fn subset(&self, chars: &BTreeSet<char>) -> Result<Vec<u8>> {
        if chars.is_empty() {
            return Err(anyhow!("no characters to subset"));
        }

        let reader =
            font_subset::FontReader::new(self.get_ttf_bytes()).map_err(|e| anyhow!("{e:?}"))?;
        let font = reader.read().map_err(|e| anyhow!("{e:?}"))?;
        let subset = font.subset(chars).map_err(|e| anyhow!("{e:?}"))?;
        Ok(subset.to_woff2())
    }
}

#[cfg(test)]
mod tests {
    use super::{FontInfo, SvgFontEmbeddingPolicy};

    #[test]
    fn svg_policy_omits_bitmap_only_fonts() {
        let policy = FontInfo::svg_embedding_policy_from_flags(
            "Example Font",
            true,
            true,
            true,
            "Installable",
        );
        assert_eq!(
            policy,
            SvgFontEmbeddingPolicy::OmitFont {
                reason: "Font permissions for 'Example Font' allow only bitmap embedding; omitting embedded font data from this SVG.".to_string(),
            }
        );
    }

    #[test]
    fn svg_policy_full_embeds_when_subsetting_disallowed() {
        let policy = FontInfo::svg_embedding_policy_from_flags(
            "Example Font",
            true,
            false,
            false,
            "Installable",
        );
        assert_eq!(
            policy,
            SvgFontEmbeddingPolicy::EmbedFullFont {
                reason: "Font permissions for 'Example Font' disallow subsetting; embedding the full font data in this SVG.".to_string(),
            }
        );
    }

    #[test]
    fn test_braille_font_selection() {
        let loaded = super::load_font_family(None).expect("load font family");
        for c in ['⣼', '⣽', '⣾', '⣿'] {
            let (idx, _font) = loaded.font_set.select_for_char(0, c);
            assert_eq!(
                loaded.font_set.fonts[idx].family_name,
                "Noto Sans Symbols 2"
            );
        }
    }

    #[test]
    fn loads_embedded_font_families_by_name() {
        let jb = super::load_font_family(Some("JetBrains Mono")).expect("JetBrains Mono alias");
        assert_eq!(
            jb.font_set.fonts[jb.font_set.regular[0]].family_name,
            "JetBrainsMono Nerd Font Mono"
        );
        assert!(jb.font_set.fonts.len() >= 10);

        let noto = super::load_font_family(Some("Noto Sans Mono")).expect("Noto Sans Mono");
        assert_eq!(
            noto.font_set.fonts[noto.font_set.regular[0]].family_name,
            "Noto Sans Mono"
        );
        // Embedded fallbacks remain attached for symbols/CJK.
        let (sym_idx, _) = noto.font_set.select_for_char(0, '⣿');
        assert_eq!(
            noto.font_set.fonts[sym_idx].family_name,
            "Noto Sans Symbols 2"
        );
    }
}

/// A collection of font faces organised by style.
#[derive(Debug, Clone)]
pub struct FontSet {
    /// All loaded font faces, indexed.
    pub fonts: Vec<FontInfo>,
    /// Font indices (into `fonts`) to try for regular text, in priority order.
    pub regular: Vec<usize>,
    /// Font indices to try for bold text.
    pub bold: Vec<usize>,
    /// Font indices to try for italic text.
    pub italic: Vec<usize>,
    /// Font indices to try for bold-italic text.
    pub bold_italic: Vec<usize>,
}

impl FontSet {
    /// Returns the ordered font-index slice appropriate for style flags.
    pub fn indices_for_flags(&self, flags: u8) -> &[usize] {
        let want_bold = flags & crate::recording::style_flags::BOLD != 0;
        let want_italic = flags & crate::recording::style_flags::ITALIC != 0;
        let list = match (want_bold, want_italic) {
            (true, true) => &self.bold_italic,
            (true, false) => &self.bold,
            (false, true) => &self.italic,
            (false, false) => &self.regular,
        };
        if list.is_empty() { &self.regular } else { list }
    }

    /// Select the best `(font_index, &FontArc)` for `ch` given cell style flags.
    pub fn select_for_char(&self, flags: u8, ch: char) -> (usize, &FontArc) {
        let indices = self.indices_for_flags(flags);
        for &idx in indices {
            let font = self.fonts[idx].get_font();
            if has_glyph(font, ch) {
                return (idx, font);
            }
        }
        let idx = indices[0];
        (idx, self.fonts[idx].get_font())
    }
}

fn has_glyph(font: &FontArc, ch: char) -> bool {
    font.glyph_id(ch).0 != 0
}

#[derive(Debug, Clone)]
pub struct LoadedFontFamily {
    pub font_set: FontSet,
    pub description: String,
}

/// Extract family name from raw TrueType font bytes using `ttf-parser`.
/// Fall back to a sanitized filename or generic name if not found.
pub fn extract_family_name(ttf_bytes: &[u8], fallback: &str) -> String {
    if let Ok(face) = ttf_parser::Face::parse(ttf_bytes, 0) {
        for name in face.names() {
            if name.name_id == 1
                && let Some(family) = name.to_string()
            {
                return family;
            }
        }
    }
    fallback.to_string()
}

fn normalize_font_key(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn is_default_embedded_font_alias(spec: &str) -> bool {
    matches!(
        normalize_font_key(spec).as_str(),
        "jetbrainsmono"
            | "jetbrainsmononerdfont"
            | "jetbrainsmononerdfontmono"
            | "jbmono"
            | "default"
    )
}

fn find_embedded_fallback_by_name(spec: &str) -> Option<usize> {
    let key = normalize_font_key(spec);
    if key.is_empty() {
        return None;
    }
    EMBEDDED_FONTS
        .iter()
        .enumerate()
        .skip(4)
        .find(|(_, emb)| normalize_font_key(emb.family_name) == key)
        .map(|(idx, _)| idx)
}

fn append_embedded_fallbacks(fonts: &mut Vec<FontInfo>, skip_embedded_idx: Option<usize>) -> Vec<usize> {
    let mut indices = Vec::new();
    for (i, emb) in EMBEDDED_FONTS.iter().enumerate().skip(4) {
        if Some(i) == skip_embedded_idx {
            continue;
        }
        let font_idx = fonts.len();
        fonts.push(FontInfo {
            font: OnceLock::new(),
            source: FontSource::Embedded { index: i },
            woff2_bytes: Some(emb.bytes.to_vec()),
            family_name: emb.family_name.to_string(),
            weight: emb.weight.to_string(),
            style: emb.style.to_string(),
            is_custom: false,
        });
        indices.push(font_idx);
    }
    indices
}

fn decode_custom_font_bytes(raw_bytes: Vec<u8>, label: &str) -> Result<(Vec<u8>, Option<Vec<u8>>)> {
    let looks_woff2 = raw_bytes.starts_with(b"wOF2")
        || label.to_ascii_lowercase().ends_with(".woff2");
    if looks_woff2 {
        let ttf = convert_woff2_to_ttf(&mut std::io::Cursor::new(&raw_bytes))
            .map_err(|e| anyhow!("failed to decompress WOFF2 font '{label}': {e:?}"))?;
        Ok((ttf, Some(raw_bytes)))
    } else {
        Ok((raw_bytes, None))
    }
}

fn load_custom_font_bytes(raw_bytes: Vec<u8>, label: &str) -> Result<LoadedFontFamily> {
    let (ttf_bytes, woff2_bytes) = decode_custom_font_bytes(raw_bytes, label)?;
    let face = FontArc::try_from_vec(ttf_bytes.clone())
        .with_context(|| format!("invalid font file '{label}'"))?;
    let fallback_name = std::path::Path::new(label)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("CustomFont");
    let family_name = extract_family_name(&ttf_bytes, fallback_name);

    let mut fonts = vec![FontInfo {
        font: OnceLock::from(face),
        source: FontSource::Custom { bytes: ttf_bytes },
        woff2_bytes,
        family_name,
        weight: "normal".to_string(),
        style: "normal".to_string(),
        is_custom: true,
    }];
    let fallback_indices = append_embedded_fallbacks(&mut fonts, None);
    let chain: Vec<usize> = std::iter::once(0).chain(fallback_indices).collect();

    Ok(LoadedFontFamily {
        font_set: FontSet {
            fonts,
            regular: chain.clone(),
            bold: chain.clone(),
            italic: chain.clone(),
            bold_italic: chain,
        },
        description: format!("custom font: {label} + embedded fallbacks"),
    })
}

fn system_font_search_dirs() -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);

    #[cfg(target_os = "macos")]
    {
        if let Some(ref h) = home {
            dirs.push(h.join("Library/Fonts"));
        }
        dirs.push(std::path::PathBuf::from("/Library/Fonts"));
        dirs.push(std::path::PathBuf::from("/System/Library/Fonts"));
    }

    #[cfg(not(target_os = "macos"))]
    {
        if let Some(ref h) = home {
            dirs.push(h.join(".local/share/fonts"));
            dirs.push(h.join(".fonts"));
        }
        dirs.push(std::path::PathBuf::from("/usr/local/share/fonts"));
        dirs.push(std::path::PathBuf::from("/usr/share/fonts"));
    }

    dirs
}

fn search_font_in_dir(
    dir: &std::path::Path,
    target_key: &str,
    depth: usize,
    family_match: &mut Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    if depth > 4 || !dir.is_dir() {
        return None;
    }
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(exact) = search_font_in_dir(&path, target_key, depth + 1, family_match) {
                return Some(exact);
            }
            continue;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !matches!(ext.as_str(), "ttf" | "otf" | "woff2") {
            continue;
        }
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        let stem_key = normalize_font_key(stem);
        let stripped_regular = stem_key
            .strip_suffix("regular")
            .unwrap_or(&stem_key);
        if stem_key == target_key || stripped_regular == target_key {
            return Some(path);
        }
        if family_match.is_none()
            && stem_key.contains(target_key)
            && let Ok(raw) = std::fs::read(&path)
            && let Ok((ttf, _)) = decode_custom_font_bytes(raw, &ext)
            && normalize_font_key(&extract_family_name(&ttf, "")) == target_key
        {
            *family_match = Some(path);
        }
    }
    None
}

fn find_system_font(spec: &str) -> Option<std::path::PathBuf> {
    let target_key = normalize_font_key(spec);
    if target_key.is_empty() {
        return None;
    }
    let mut family_match = None;
    for dir in system_font_search_dirs() {
        if let Some(exact) = search_font_in_dir(&dir, &target_key, 0, &mut family_match) {
            return Some(exact);
        }
    }
    family_match
}

/// Load the requested font set.
///
/// `spec` may be `None` (default embedded JetBrains Mono family), an embedded
/// font family name (e.g. `"JetBrains Mono"`, `"Noto Sans Mono"`), a file path
/// to a `.ttf`/`.otf`/`.woff2` font, or an installed system font family name.
pub fn load_font_family(spec: Option<&str>) -> Result<LoadedFontFamily> {
    let Some(raw_spec) = spec.map(str::trim).filter(|s| !s.is_empty()) else {
        return load_default_cached();
    };

    // Primary family name in a comma-separated CSS stack if someone passed one.
    let first_candidate = raw_spec
        .split(',')
        .next()
        .unwrap_or(raw_spec)
        .trim()
        .trim_matches(|c| c == '\'' || c == '"');

    if is_default_embedded_font_alias(raw_spec) || is_default_embedded_font_alias(first_candidate) {
        return load_default_cached();
    }

    if let Some(emb_idx) =
        find_embedded_fallback_by_name(raw_spec).or_else(|| find_embedded_fallback_by_name(first_candidate))
    {
        let emb = &EMBEDDED_FONTS[emb_idx];
        let mut fonts = vec![FontInfo {
            font: OnceLock::new(),
            source: FontSource::Embedded { index: emb_idx },
            woff2_bytes: Some(emb.bytes.to_vec()),
            family_name: emb.family_name.to_string(),
            weight: emb.weight.to_string(),
            style: emb.style.to_string(),
            is_custom: false,
        }];
        let fallback_indices = append_embedded_fallbacks(&mut fonts, Some(emb_idx));
        let chain: Vec<usize> = std::iter::once(0).chain(fallback_indices).collect();
        return Ok(LoadedFontFamily {
            font_set: FontSet {
                fonts,
                regular: chain.clone(),
                bold: chain.clone(),
                italic: chain.clone(),
                bold_italic: chain,
            },
            description: format!("embedded font: {} + fallbacks", emb.family_name),
        });
    }

    let as_path = std::path::Path::new(raw_spec);
    if as_path.is_file() {
        let bytes = std::fs::read(as_path).with_context(|| format!("reading font {raw_spec}"))?;
        return load_custom_font_bytes(bytes, raw_spec);
    }

    if let Some(sys_path) = find_system_font(first_candidate) {
        let label = sys_path.to_string_lossy().into_owned();
        let bytes = std::fs::read(&sys_path).with_context(|| format!("reading font {label}"))?;
        return load_custom_font_bytes(bytes, &label);
    }

    Err(anyhow!(
        "could not load font '{raw_spec}': not an embedded font family, existing font file, or installed TTF/OTF/WOFF2 system font"
    ))
}

fn load_default_cached() -> Result<LoadedFontFamily> {
    static DEFAULT_FAMILY: OnceLock<LoadedFontFamily> = OnceLock::new();
    if let Some(cached) = DEFAULT_FAMILY.get() {
        return Ok(cached.clone());
    }

    let default_family = load_default_font_family_internal()?;
    let _ = DEFAULT_FAMILY.set(default_family.clone());
    Ok(default_family)
}

fn load_default_font_family_internal() -> Result<LoadedFontFamily> {
    let _timer = crate::telemetry::ScopeTimer::new("font_init");
    // Default embedded fonts.
    let mut fonts = Vec::new();
    // Regular, Bold, Italic, BoldItalic variants of JetBrains Mono.
    fonts.push(FontInfo {
        font: OnceLock::new(),
        source: FontSource::Embedded { index: 0 },
        woff2_bytes: Some(EMBEDDED_FONTS[0].bytes.to_vec()),
        family_name: EMBEDDED_FONTS[0].family_name.to_string(),
        weight: EMBEDDED_FONTS[0].weight.to_string(),
        style: EMBEDDED_FONTS[0].style.to_string(),
        is_custom: false,
    });

    let idx_bold = {
        let i = fonts.len();
        fonts.push(FontInfo {
            font: OnceLock::new(),
            source: FontSource::Embedded { index: 1 },
            woff2_bytes: Some(EMBEDDED_FONTS[1].bytes.to_vec()),
            family_name: EMBEDDED_FONTS[1].family_name.to_string(),
            weight: EMBEDDED_FONTS[1].weight.to_string(),
            style: EMBEDDED_FONTS[1].style.to_string(),
            is_custom: false,
        });
        Some(i)
    };

    let idx_italic = {
        let i = fonts.len();
        fonts.push(FontInfo {
            font: OnceLock::new(),
            source: FontSource::Embedded { index: 2 },
            woff2_bytes: Some(EMBEDDED_FONTS[2].bytes.to_vec()),
            family_name: EMBEDDED_FONTS[2].family_name.to_string(),
            weight: EMBEDDED_FONTS[2].weight.to_string(),
            style: EMBEDDED_FONTS[2].style.to_string(),
            is_custom: false,
        });
        Some(i)
    };

    let idx_bold_italic = {
        let i = fonts.len();
        fonts.push(FontInfo {
            font: OnceLock::new(),
            source: FontSource::Embedded { index: 3 },
            woff2_bytes: Some(EMBEDDED_FONTS[3].bytes.to_vec()),
            family_name: EMBEDDED_FONTS[3].family_name.to_string(),
            weight: EMBEDDED_FONTS[3].weight.to_string(),
            style: EMBEDDED_FONTS[3].style.to_string(),
            is_custom: false,
        });
        Some(i)
    };

    // Fallbacks
    let fallback_start = fonts.len();
    let mut fallback_names = Vec::new();

    for (i, emb) in EMBEDDED_FONTS.iter().enumerate().skip(4) {
        fonts.push(FontInfo {
            font: OnceLock::new(),
            source: FontSource::Embedded { index: i },
            woff2_bytes: Some(emb.bytes.to_vec()),
            family_name: emb.family_name.to_string(),
            weight: emb.weight.to_string(),
            style: emb.style.to_string(),
            is_custom: false,
        });
        fallback_names.push(format!("{} (embedded)", emb.family_name));
    }

    let fallback_indices: Vec<usize> = (fallback_start..fonts.len()).collect();

    let regular: Vec<usize> = std::iter::once(0)
        .chain(fallback_indices.iter().copied())
        .collect();
    let bold: Vec<usize> = idx_bold
        .into_iter()
        .chain(fallback_indices.iter().copied())
        .collect();
    let italic: Vec<usize> = idx_italic
        .into_iter()
        .chain(fallback_indices.iter().copied())
        .collect();
    let bold_italic: Vec<usize> = idx_bold_italic
        .into_iter()
        .chain(fallback_indices.iter().copied())
        .collect();

    let description = if fallback_names.is_empty() {
        "embedded default: JetBrainsMono Nerd Font Mono family".to_string()
    } else {
        format!(
            "embedded default: JetBrainsMono Nerd Font Mono family + fallbacks [{}]",
            fallback_names.join(" -> ")
        )
    };

    Ok(LoadedFontFamily {
        font_set: FontSet {
            fonts,
            regular,
            bold,
            italic,
            bold_italic,
        },
        description,
    })
}
