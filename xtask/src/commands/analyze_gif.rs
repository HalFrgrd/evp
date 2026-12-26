use std::path::PathBuf;

use anyhow::Result;
use clap::Args;

use crate::util::gif::{analyze_gif, format_analysis_summary};

#[derive(Args, Debug)]
pub struct AnalyzeGifArgs {
    /// Path to the GIF file to analyze
    pub gif: PathBuf,

    /// Expected framerate used to estimate coalesced/skipped frames
    #[arg(long, default_value_t = 50)]
    pub fps: u32,

    /// Label to embed in the analysis report
    #[arg(long)]
    pub label: Option<String>,

    /// Emit JSON instead of key=value summary text
    #[arg(long)]
    pub json: bool,
}

pub fn run(args: AnalyzeGifArgs) -> Result<()> {
    let label = args.label.unwrap_or_else(|| {
        args.gif
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("gif")
            .to_string()
    });
    let analysis = analyze_gif(&args.gif, args.fps, &label)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&analysis)?);
    } else {
        println!("{}", format_analysis_summary(&analysis));
    }
    Ok(())
}
