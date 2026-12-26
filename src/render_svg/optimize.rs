//! Multi-pass span, row, and background-rectangle optimization passes for SVG
//! output.

use std::collections::{HashMap, VecDeque};

use super::serialize::{
    AnimatedProperty, BgRect, StyleAnimation, StyleKeyframe, TSpan, TextElement, YAnimation,
};

type BgScrollKey = (u32, u32, u32, [u8; 3], u32);

pub fn optimize_tspans(elements: &mut [TextElement]) {
    for te in elements {
        if te.tspans.is_empty() {
            continue;
        }
        te.tspans.sort_by(|a, b| {
            a.x_coords[0]
                .partial_cmp(&b.x_coords[0])
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.start_ms.cmp(&b.start_ms))
        });

        let mut merged: Vec<TSpan> = Vec::new();
        for tspan in std::mem::take(&mut te.tspans) {
            if let Some(last) = merged.last_mut() {
                // Scenario A: Horizontal merge (same timeframe, adjacent x, same styling)
                if !last.is_box
                    && !tspan.is_box
                    && last.fg == tspan.fg
                    && last.bold == tspan.bold
                    && last.italic == tspan.italic
                    && last.underline == tspan.underline
                    && last.strikethrough == tspan.strikethrough
                    && last.is_box == tspan.is_box
                    && last.scale_y == tspan.scale_y
                    && last.cell_center_y_offset == tspan.cell_center_y_offset
                    && last.char_center_y_offset == tspan.char_center_y_offset
                    && last.letter_spacing == tspan.letter_spacing
                    && last.start_ms == tspan.start_ms
                    && last.end_ms == tspan.end_ms
                    && last.style_animations.is_empty()
                    && tspan.style_animations.is_empty()
                    && last.style_history.is_empty()
                    && tspan.style_history.is_empty()
                    && !last.text.chars().any(|c| c as u32 > 0xFFFF)
                    && !tspan.text.chars().any(|c| c as u32 > 0xFFFF)
                {
                    last.x_coords.extend(&tspan.x_coords);
                    last.text.push_str(&tspan.text);
                    continue;
                }

                // Scenario B: Temporal merge (same coordinates/text, consecutive times, differing in styles/color)
                if !last.is_box
                    && !tspan.is_box
                    && last.x_coords == tspan.x_coords
                    && last.text == tspan.text
                    && last.is_box == tspan.is_box
                    && last.scale_y == tspan.scale_y
                    && last.cell_center_y_offset == tspan.cell_center_y_offset
                    && last.char_center_y_offset == tspan.char_center_y_offset
                    && last.letter_spacing == tspan.letter_spacing
                    && last.end_ms == tspan.start_ms
                {
                    if last.style_history.is_empty() {
                        last.style_history = vec![
                            StyleKeyframe {
                                start_ms: last.start_ms,
                                fg: last.fg,
                                bold: last.bold,
                                italic: last.italic,
                                underline: last.underline,
                                strikethrough: last.strikethrough,
                            },
                            StyleKeyframe {
                                start_ms: tspan.start_ms,
                                fg: tspan.fg,
                                bold: tspan.bold,
                                italic: tspan.italic,
                                underline: tspan.underline,
                                strikethrough: tspan.strikethrough,
                            },
                        ];
                    } else {
                        last.style_history.push(StyleKeyframe {
                            start_ms: tspan.start_ms,
                            fg: tspan.fg,
                            bold: tspan.bold,
                            italic: tspan.italic,
                            underline: tspan.underline,
                            strikethrough: tspan.strikethrough,
                        });
                    }
                    last.end_ms = tspan.end_ms;
                    continue;
                }
            }
            merged.push(tspan);
        }

        // Finalize all style animations
        for tspan in &mut merged {
            if !tspan.style_history.is_empty() {
                let dur_ms = tspan.end_ms - tspan.start_ms;
                let mut anims = Vec::new();

                // Fg animation
                {
                    let mut kf = Vec::new();
                    for hist in &tspan.style_history {
                        kf.push((hist.start_ms, hist.fg));
                    }
                    let mut unique_kf: Vec<(u32, [u8; 3])> = Vec::new();
                    for item in kf {
                        if let Some(last_item) = unique_kf.last() {
                            if last_item.1 != item.1 {
                                unique_kf.push(item);
                            }
                        } else {
                            unique_kf.push(item);
                        }
                    }
                    if unique_kf.len() > 1 {
                        anims.push(StyleAnimation {
                            begin_ms: tspan.start_ms,
                            dur_ms,
                            property: AnimatedProperty::Fg(unique_kf),
                        });
                    }
                }

                // FontWeight animation
                {
                    let mut kf = Vec::new();
                    for hist in &tspan.style_history {
                        kf.push((hist.start_ms, hist.bold));
                    }
                    let mut unique_kf: Vec<(u32, bool)> = Vec::new();
                    for item in kf {
                        if let Some(last_item) = unique_kf.last() {
                            if last_item.1 != item.1 {
                                unique_kf.push(item);
                            }
                        } else {
                            unique_kf.push(item);
                        }
                    }
                    if unique_kf.len() > 1 {
                        anims.push(StyleAnimation {
                            begin_ms: tspan.start_ms,
                            dur_ms,
                            property: AnimatedProperty::FontWeight(unique_kf),
                        });
                    }
                }

                // FontStyle animation
                {
                    let mut kf = Vec::new();
                    for hist in &tspan.style_history {
                        kf.push((hist.start_ms, hist.italic));
                    }
                    let mut unique_kf: Vec<(u32, bool)> = Vec::new();
                    for item in kf {
                        if let Some(last_item) = unique_kf.last() {
                            if last_item.1 != item.1 {
                                unique_kf.push(item);
                            }
                        } else {
                            unique_kf.push(item);
                        }
                    }
                    if unique_kf.len() > 1 {
                        anims.push(StyleAnimation {
                            begin_ms: tspan.start_ms,
                            dur_ms,
                            property: AnimatedProperty::FontStyle(unique_kf),
                        });
                    }
                }

                // TextDecoration animation
                {
                    let mut kf = Vec::new();
                    for hist in &tspan.style_history {
                        kf.push((hist.start_ms, (hist.underline, hist.strikethrough)));
                    }
                    let mut unique_kf: Vec<(u32, (bool, bool))> = Vec::new();
                    for item in kf {
                        if let Some(last_item) = unique_kf.last() {
                            if last_item.1 != item.1 {
                                unique_kf.push(item);
                            }
                        } else {
                            unique_kf.push(item);
                        }
                    }
                    if unique_kf.len() > 1 {
                        anims.push(StyleAnimation {
                            begin_ms: tspan.start_ms,
                            dur_ms,
                            property: AnimatedProperty::TextDecoration(unique_kf),
                        });
                    }
                }

                tspan.style_animations = anims;
            }
        }

        te.tspans = merged;
    }
}

pub fn group_text_elements_by_row_and_time(elements: &mut Vec<TextElement>) {
    if elements.is_empty() {
        return;
    }
    elements.sort_by(|a, b| {
        a.y.cmp(&b.y)
            .then(a.start_ms.cmp(&b.start_ms))
            .then(a.end_ms.cmp(&b.end_ms))
    });

    let mut merged: Vec<TextElement> = Vec::new();
    for mut te in std::mem::take(elements) {
        if let Some(last) = merged.last_mut()
            && last.y == te.y
            && last.start_ms == te.start_ms
            && last.end_ms == te.end_ms
        {
            last.tspans.append(&mut te.tspans);
            continue;
        }
        merged.push(te);
    }
    *elements = merged;
}

pub fn optimize_bg_rect_scroll(bg_rects: &mut Vec<BgRect>) {
    if bg_rects.len() < 2 {
        return;
    }
    bg_rects.sort_by_key(|r| r.start_ms);

    let mut out: Vec<BgRect> = Vec::with_capacity(bg_rects.len());
    // Key: (x, w, h, fill, end_ms) -> FIFO indices in `out` ready to chain on `start_ms == end_ms`.
    let mut by_end: HashMap<BgScrollKey, VecDeque<usize>> =
        HashMap::with_capacity(bg_rects.len().min(65536));

    for rect in std::mem::take(bg_rects) {
        let lookup_key = (rect.x, rect.w, rect.h, rect.fill, rect.start_ms);
        let matched_idx = by_end.get_mut(&lookup_key).and_then(|bucket| {
            let pos = bucket
                .iter()
                .position(|&idx| out[idx].clip_path == rect.clip_path)?;
            bucket.remove(pos)
        });

        if let Some(idx) = matched_idx {
            let r1 = &mut out[idx];
            r1.end_ms = rect.end_ms;
            if let Some(ref mut anim) = r1.y_animation {
                anim.segments.push((rect.y, rect.start_ms));
                anim.dur_ms = rect.end_ms - anim.begin_ms;
            } else {
                r1.y_animation = Some(YAnimation {
                    begin_ms: r1.start_ms,
                    segments: vec![(r1.y, r1.start_ms), (rect.y, rect.start_ms)],
                    dur_ms: rect.end_ms - r1.start_ms,
                });
            }
            by_end
                .entry((r1.x, r1.w, r1.h, r1.fill, r1.end_ms))
                .or_default()
                .push_back(idx);
        } else {
            let idx = out.len();
            let end_key = (rect.x, rect.w, rect.h, rect.fill, rect.end_ms);
            out.push(rect);
            by_end.entry(end_key).or_default().push_back(idx);
        }
    }

    *bg_rects = out;
}

pub fn optimize_bg_rects(bg_rects: &mut Vec<BgRect>) {
    if bg_rects.is_empty() {
        return;
    }
    bg_rects.sort_by(|a, b| {
        a.y.cmp(&b.y)
            .then(a.h.cmp(&b.h))
            .then(a.fill.cmp(&b.fill))
            .then(a.start_ms.cmp(&b.start_ms))
            .then(a.end_ms.cmp(&b.end_ms))
            .then(a.clip_path.cmp(&b.clip_path))
            .then(a.x.cmp(&b.x))
    });

    let mut merged: Vec<BgRect> = Vec::new();
    for rect in std::mem::take(bg_rects) {
        if let Some(last) = merged.last_mut()
            && last.y == rect.y
            && last.h == rect.h
            && last.fill == rect.fill
            && last.start_ms == rect.start_ms
            && last.end_ms == rect.end_ms
            && last.clip_path == rect.clip_path
            && last.x + last.w == rect.x
        {
            last.w += rect.w;
            continue;
        }
        merged.push(rect);
    }
    *bg_rects = merged;
}

pub fn optimize_rows(elements: &mut Vec<TextElement>) {
    if elements.len() < 2 {
        return;
    }
    elements.sort_by_key(|e| e.start_ms);

    let mut out: Vec<TextElement> = Vec::with_capacity(elements.len());
    // Key: (content_hash, end_ms) -> FIFO indices in `out` ready to chain on `start_ms == end_ms`.
    let mut by_end: HashMap<(u64, u32), VecDeque<usize>> =
        HashMap::with_capacity(elements.len().min(65536));

    for el in std::mem::take(elements) {
        // Skip y-animation chaining for tiny 1–2 char elements (e.g. coincidental lone
        // digits or spaces): an `<animate attributeName="y"/>` tag (~140 B) costs far more
        // than letting those tiny spans merge into interval `<g>` groups (~25 B each).
        let visible_chars: usize = el
            .tspans
            .iter()
            .map(|t| t.text.chars().filter(|c| !c.is_whitespace()).count())
            .sum();
        let has_box = el.tspans.iter().any(|t| t.is_box);
        if visible_chars < 3 && !has_box {
            out.push(el);
            continue;
        }

        let h = el.content_hash();
        let matched_idx = by_end.get_mut(&(h, el.start_ms)).and_then(|bucket| {
            let pos = bucket
                .iter()
                .position(|&idx| out[idx].content_equals(&el))?;
            bucket.remove(pos)
        });

        if let Some(idx) = matched_idx {
            let el1 = &mut out[idx];
            let el1_old_end = el1.end_ms;
            el1.end_ms = el.end_ms;

            for tspan in &mut el1.tspans {
                if tspan.end_ms == el1_old_end {
                    tspan.end_ms = el.end_ms;
                }
            }

            if let Some(ref mut anim) = el1.y_animation {
                anim.segments.push((el.y, el.start_ms));
                anim.dur_ms = el.end_ms - anim.begin_ms;
            } else {
                el1.y_animation = Some(YAnimation {
                    begin_ms: el1.start_ms,
                    segments: vec![(el1.y, el1.start_ms), (el.y, el.start_ms)],
                    dur_ms: el.end_ms - el1.start_ms,
                });
            }
            by_end.entry((h, el1.end_ms)).or_default().push_back(idx);
        } else {
            let idx = out.len();
            let end_ms = el.end_ms;
            out.push(el);
            by_end.entry((h, end_ms)).or_default().push_back(idx);
        }
    }

    *elements = out;
}
pub fn group_text_elements_final(elements: &mut Vec<TextElement>) {
    if elements.is_empty() {
        return;
    }
    elements.sort_by(|a, b| {
        a.y.cmp(&b.y)
            .then_with(|| match (&a.y_animation, &b.y_animation) {
                (None, None) => std::cmp::Ordering::Equal,
                (None, Some(_)) => std::cmp::Ordering::Less,
                (Some(_), None) => std::cmp::Ordering::Greater,
                (Some(ax), Some(bx)) => ax
                    .begin_ms
                    .cmp(&bx.begin_ms)
                    .then(ax.dur_ms.cmp(&bx.dur_ms))
                    .then_with(|| ax.segments.cmp(&bx.segments)),
            })
    });

    let mut merged: Vec<TextElement> = Vec::new();
    for mut te in std::mem::take(elements) {
        if let Some(last) = merged.last_mut()
            && last.y == te.y
            && last.y_animation == te.y_animation
        {
            last.start_ms = last.start_ms.min(te.start_ms);
            last.end_ms = last.end_ms.max(te.end_ms);
            last.tspans.append(&mut te.tspans);
            continue;
        }
        merged.push(te);
    }
    for te in &mut merged {
        te.tspans.sort_by(|a, b| {
            a.x_coords[0]
                .partial_cmp(&b.x_coords[0])
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }
    *elements = merged;
}

pub fn append_newlines_to_final_tspans(elements: &mut [TextElement]) {
    for te in elements {
        if te.tspans.is_empty() {
            continue;
        }

        // Collect all unique time boundaries (start_ms and end_ms) for tspans in this TextElement.
        let mut boundaries = Vec::new();
        for tspan in &te.tspans {
            boundaries.push(tspan.start_ms);
            boundaries.push(tspan.end_ms);
        }
        boundaries.sort_unstable();
        boundaries.dedup();

        if boundaries.len() < 2 {
            continue;
        }

        let mut final_indices = std::collections::BTreeSet::new();

        for i in 0..(boundaries.len() - 1) {
            let start = boundaries[i];
            let end = boundaries[i + 1];

            // Since tspans are sorted by x_coords[0] ascending, scanning in reverse finds
            // the rightmost active tspan in O(1) extra memory.
            if let Some((max_idx, _)) = te
                .tspans
                .iter()
                .enumerate()
                .rev()
                .find(|(_, tspan)| tspan.start_ms <= start && tspan.end_ms >= end)
            {
                final_indices.insert(max_idx);
            }
        }

        // Append newline to all final tspans
        for idx in final_indices {
            te.tspans[idx].text.push('\n');
        }
    }
}
