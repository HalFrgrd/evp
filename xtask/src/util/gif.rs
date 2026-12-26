use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GifAnalysis {
    pub label: String,
    pub frame_count: usize,
    pub total_duration_ms: u64,
    pub avg_frame_delay_ms: f64,
    pub min_frame_delay_ms: u32,
    pub max_frame_delay_ms: u32,
    pub skipped_frames_est: usize,
    pub expected_frames: usize,
    pub long_frames: usize,
}

pub fn analyze_gif(path: &Path, expected_fps: u32, label: &str) -> Result<GifAnalysis> {
    let file = File::open(path).with_context(|| format!("opening GIF: {}", path.display()))?;
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::Indexed);
    let mut decoder = options
        .read_info(BufReader::new(file))
        .with_context(|| format!("decoding GIF header: {}", path.display()))?;

    let mut delays_ms = Vec::new();
    while let Some(frame) = decoder
        .read_next_frame()
        .with_context(|| format!("decoding GIF frame in {}", path.display()))?
    {
        delays_ms.push(u32::from(frame.delay) * 10);
    }

    let frame_count = delays_ms.len();
    let total_duration_ms: u64 = delays_ms.iter().map(|&d| u64::from(d)).sum();
    let avg_frame_delay_ms = if frame_count > 0 {
        total_duration_ms as f64 / frame_count as f64
    } else {
        0.0
    };
    let min_frame_delay_ms = delays_ms.iter().copied().min().unwrap_or(0);
    let max_frame_delay_ms = delays_ms.iter().copied().max().unwrap_or(0);

    let expected_interval_ms = if expected_fps > 0 {
        1000.0 / f64::from(expected_fps)
    } else {
        20.0
    };

    let expected_frames = if expected_interval_ms > 0.0 {
        (total_duration_ms as f64 / expected_interval_ms).round() as usize
    } else {
        0
    };

    let mut skipped_frames_est = 0;
    let mut long_frames = 0;
    for &delay_ms in &delays_ms {
        if f64::from(delay_ms) > expected_interval_ms * 1.5 {
            long_frames += 1;
            let missed = (f64::from(delay_ms) / expected_interval_ms).round() as usize;
            if missed > 1 {
                skipped_frames_est += missed - 1;
            }
        }
    }

    Ok(GifAnalysis {
        label: label.to_string(),
        frame_count,
        total_duration_ms,
        avg_frame_delay_ms,
        min_frame_delay_ms,
        max_frame_delay_ms,
        skipped_frames_est,
        expected_frames,
        long_frames,
    })
}

pub fn format_analysis_summary(a: &GifAnalysis) -> String {
    format!(
        "label               = {}\n\
         frame_count         = {}\n\
         total_duration_ms   = {}\n\
         avg_frame_delay_ms  = {:.2}\n\
         min_frame_delay_ms  = {}\n\
         max_frame_delay_ms  = {}\n\
         expected_frames     = {}\n\
         long_frames         = {}\n\
         skipped_frames_est  = {}",
        a.label,
        a.frame_count,
        a.total_duration_ms,
        a.avg_frame_delay_ms,
        a.min_frame_delay_ms,
        a.max_frame_delay_ms,
        a.expected_frames,
        a.long_frames,
        a.skipped_frames_est,
    )
}
