//! `muundo view`: the leveled graph of a tree in the embedded viewer, served
//! locally or written as one self-contained page.
//!
//! muundo holds no interface source: the viewer is built in the Elili
//! repository and embedded at a fixed version (`scripts/release/vendor-elili.sh`).

mod page;
mod server;

use std::path::PathBuf;

use muundo_core::viz::graph::ProjectionOptions;
use muundo_core::AnalysisReport;

use super::{Failure, Refusal};

/// Arguments of `muundo view`: what to read, and where to write it.
#[derive(clap::Parser, Debug)]
pub(crate) struct ViewArgs {
    /// Root path of the codebase to analyze
    #[arg(short, long, default_value = ".")]
    pub(crate) root: PathBuf,

    /// Comma-separated list of languages to include (py,js,ts,rs). Empty means all.
    #[arg(short, long, default_value = "")]
    pub(crate) languages: String,

    /// Write one self-contained HTML page instead of serving the graph. The
    /// page embeds source excerpts: share it as you would the source.
    #[arg(long, value_name = "FILE")]
    pub(crate) out: Option<PathBuf>,
}

/// Shows an analysed report: written to `out`, else served until Ctrl-C.
pub(crate) fn show(
    report: &AnalysisReport,
    options: &ProjectionOptions,
    out: Option<&std::path::Path>,
) -> Result<(), Failure> {
    let Some(out) = out else {
        return server::serve(report, options);
    };
    std::fs::write(out, page::standalone(report, options)).map_err(|e| {
        Failure::refused(
            Refusal::InvalidRequest,
            format!("cannot write {}: {e}", out.display()),
        )
    })?;
    println!("wrote {}", out.display());
    Ok(())
}
