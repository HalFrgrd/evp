use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, bail};
use crossbeam_channel::Sender;

use crate::{
    RawFrame, Recording, RecordingRenderSettings, RenderOptions, RunStats, SvgOptions,
    render_gif::{self, GifStreamHandle},
    render_json::{self, JsonStreamHandle},
    render_svg::{self, SvgStreamHandle},
};

pub use crate::render_common::ViewportConfig;

#[allow(clippy::large_enum_variant)]
pub enum RendererBackend {
    Gif(RenderOptions),
    Svg(SvgOptions),
    Json(Option<RecordingRenderSettings>),
}

impl RendererBackend {
    pub fn for_path(
        path: &std::path::Path,
        render_opts: &RenderOptions,
        embed_fonts: bool,
        no_system_fonts: bool,
    ) -> Result<Self> {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if ext.eq_ignore_ascii_case("svg") || ext.eq_ignore_ascii_case("svgz") {
            Ok(RendererBackend::Svg(SvgOptions {
                font_path: render_opts.font_path.clone(),
                font_size: render_opts.font_size,
                embed_fonts,
                no_system_fonts,
                window_bar_title: render_opts.window_bar_title.clone(),
                window_bar_font_family: render_opts.window_bar_font_family.clone(),
                window_bar_font_size: render_opts.window_bar_font_size,
                ..Default::default()
            }))
        } else if ext.eq_ignore_ascii_case("json") {
            Ok(RendererBackend::Json(Some(
                RecordingRenderSettings::from_render_options(render_opts),
            )))
        } else if ext.eq_ignore_ascii_case("gif") {
            let mut r_opts = render_opts.clone();
            r_opts.no_system_fonts = no_system_fonts;
            Ok(RendererBackend::Gif(r_opts))
        } else {
            bail!(
                "unsupported output format for `{}` (expected .gif, .svg, .svgz, or .json)",
                path.display()
            )
        }
    }
}

enum RendererJoin {
    Gif(GifStreamHandle),
    Svg(SvgStreamHandle),
    Json(JsonStreamHandle),
}

pub struct RendererHandle {
    pub tx: Sender<RawFrame>,
    join: RendererJoin,
}

impl RendererHandle {
    pub fn join(self) -> Result<()> {
        self.join_with_stats(None)
    }

    pub fn join_with_stats(self, stats: Option<&RunStats>) -> Result<()> {
        // Destructure so we can explicitly drop `tx` BEFORE joining the
        // backend. `tx` is a clone of the worker's sender; the inner handle
        // holds the original. Both must be dropped for the worker's
        // `rx.recv()` to return Err and the worker to exit. If we instead
        // call `h.join()` (which blocks waiting for the worker) while
        // `self.tx` is still alive, we deadlock.
        let RendererHandle { tx, join } = self;
        drop(tx);
        match join {
            RendererJoin::Gif(h) => h.join(),
            RendererJoin::Svg(h) => h.join(),
            RendererJoin::Json(h) => h.join_with_stats(stats),
        }
    }
}

pub fn spawn_renderer(
    cfg: ViewportConfig,
    backend: RendererBackend,
    output: PathBuf,
) -> Result<RendererHandle> {
    match backend {
        RendererBackend::Gif(opts) => {
            let h =
                render_gif::spawn_gif_stream(cfg, opts, output).context("spawning gif renderer")?;
            Ok(RendererHandle {
                tx: h.tx.clone(),
                join: RendererJoin::Gif(h),
            })
        }
        RendererBackend::Svg(opts) => {
            let h =
                render_svg::spawn_svg_stream(cfg, opts, output).context("spawning svg renderer")?;
            Ok(RendererHandle {
                tx: h.tx.clone(),
                join: RendererJoin::Svg(h),
            })
        }
        RendererBackend::Json(render_settings) => {
            let h = render_json::spawn_json_stream(cfg, cfg.framerate * 5, render_settings, output)
                .context("spawning json renderer")?;
            Ok(RendererHandle {
                tx: h.tx.clone(),
                join: RendererJoin::Json(h),
            })
        }
    }
}

pub fn render_recording(rec: &Recording, backend: RendererBackend, output: PathBuf) -> Result<()> {
    let non_json_backend = match backend {
        RendererBackend::Json(_) => return render_json::render_json(rec, &output),
        backend => backend,
    };
    let renderer = spawn_renderer(
        ViewportConfig::new(
            rec.cols,
            rec.rows,
            rec.framerate,
            rec.cell_width_px,
            rec.cell_height_px,
            rec.frame_style,
            rec.font_size_px,
            rec.char_height_px,
            rec.ascent_px,
            rec.letter_spacing,
        ),
        non_json_backend,
        output,
    )?;

    for (i, frame) in rec.reconstruct_iter().enumerate() {
        let frame = frame.ok_or_else(|| anyhow!("failed to reconstruct frame {i}"))?;
        if renderer.tx.send(frame).is_err() {
            break;
        }
    }

    renderer.join()
}
