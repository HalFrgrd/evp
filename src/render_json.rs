//! JSON raw-frame consumer for the intermediate [`Recording`] format.

use std::{
    path::{Path, PathBuf},
    thread::{self, JoinHandle},
};

use anyhow::{Context, Result, anyhow};
use crossbeam_channel::{Receiver, Sender, bounded};

use crate::recording::{
    RawFrame, Recording, RecordingBuilder, RecordingConfig, RecordingRenderSettings,
};
use crate::render_common::{RAW_FRAME_CONSUMER_CHANNEL_CAPACITY, ViewportConfig};

pub struct JsonStreamHandle {
    pub tx: Sender<RawFrame>,
    join: JoinHandle<Result<()>>,
}

impl JsonStreamHandle {
    pub fn join(self) -> Result<()> {
        drop(self.tx);
        self.join.join().expect("json stream worker panicked")
    }
}

pub fn spawn_json_stream(
    cfg: ViewportConfig,
    keyframe_interval: u32,
    render_settings: Option<RecordingRenderSettings>,
    output: PathBuf,
) -> Result<JsonStreamHandle> {
    let (tx, rx): (Sender<RawFrame>, Receiver<RawFrame>) =
        bounded(RAW_FRAME_CONSUMER_CHANNEL_CAPACITY);
    let join = thread::Builder::new()
        .name("evp-json-stream".into())
        .spawn(move || run_json_stream_worker(rx, cfg, keyframe_interval, render_settings, output))
        .expect("failed to spawn json stream worker");
    Ok(JsonStreamHandle { tx, join })
}

pub fn render_json(rec: &Recording, out: &Path) -> Result<()> {
    if rec.frames.is_empty() {
        return Err(anyhow!("json renderer received no frames"));
    }
    if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating parent directory for {}", out.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(rec).context("serialising recording")?;
    std::fs::write(out, bytes).with_context(|| format!("writing {}", out.display()))
}

fn run_json_stream_worker(
    rx: Receiver<RawFrame>,
    cfg: ViewportConfig,
    keyframe_interval: u32,
    render_settings: Option<RecordingRenderSettings>,
    output: PathBuf,
) -> Result<()> {
    let mut builder = RecordingBuilder::new(RecordingConfig {
        viewport: cfg,
        keyframe_interval,
        render_settings,
    });

    while let Ok(frame) = rx.recv() {
        builder.push_raw(frame);
    }

    let recording = builder.finish();
    if recording.frames.is_empty() {
        return Err(anyhow!("json renderer received no frames"));
    }
    render_json(&recording, &output)
}
