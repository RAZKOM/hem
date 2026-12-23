//! `hem templates <file>`: print mined line templates as a table.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{anyhow, Result};
use clap::Args;

use hem_core::cluster::{self, Clusters};
use hem_core::source::{Notice, Source, SourceOptions};
use hem_core::view::Base;
use hem_tui::config::Config;

#[derive(Args, Debug, Clone)]
pub struct TemplatesArgs {
    /// The log file to mine.
    #[arg(value_name = "FILE")]
    file: PathBuf,

    /// Number of templates to print.
    #[arg(short = 'n', long, default_value_t = 30)]
    top: usize,

    /// Sort rarest first instead of most common first.
    #[arg(long)]
    rare: bool,

    /// Maximum lines to sample (0 = all).
    #[arg(long, default_value_t = 2_000_000)]
    cap: usize,

    /// Line format: auto, json, logfmt, syslog, nginx, plain, or a custom
    /// format name from the config.
    #[arg(long, default_value = "auto")]
    format: String,

    /// Print as JSON lines instead of a table.
    #[arg(long)]
    json: bool,
}

pub fn run(args: TemplatesArgs, config: Option<&Path>) -> Result<ExitCode> {
    let format = crate::select_format(&args.format, || Ok(Config::load(config)?.0))?;
    let src = Source::open(
        &args.file,
        SourceOptions {
            follow: false,
            format,
            ..Default::default()
        },
    )
    .map_err(|e| anyhow!("{e}"))?;
    let base = Base::Single(src.clone());
    let cap = if args.cap == 0 {
        usize::MAX / 2
    } else {
        args.cap
    };
    let clusters = Clusters::start(base, cap);
    // Wait for indexing + clustering.
    while !src.is_complete() {
        std::thread::sleep(Duration::from_millis(10));
    }
    if !cluster::wait_complete(&clusters, Duration::from_secs(3600)) {
        return Err(anyhow!("clustering timed out"));
    }
    if let Some(msg) = hem_core::crash::failure() {
        return Err(anyhow!("internal error in {msg}"));
    }
    let mut templates: Vec<_> = clusters.templates().iter().cloned().collect();
    templates.sort_by(|a, b| {
        if args.rare {
            a.count.cmp(&b.count)
        } else {
            b.count.cmp(&a.count)
        }
    });
    let stride = clusters.stride();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let res = (|| -> io::Result<()> {
        if args.json {
            for t in templates.iter().take(args.top) {
                let levels: Vec<(String, u64)> = hem_core::Level::ALL
                    .iter()
                    .map(|l| (l.as_str().to_lowercase(), t.levels[l.index()]))
                    .filter(|(_, n)| *n > 0)
                    .collect();
                let obj = serde_json_line(
                    t.display().as_str(),
                    t.count * stride,
                    &levels,
                    t.first.line() + 1,
                    t.last.line() + 1,
                );
                writeln!(out, "{obj}")?;
            }
            return Ok(());
        }
        // Sized for what is printed: the count scaled by the sampling
        // stride, not the sampled count.
        let width = templates
            .iter()
            .take(args.top)
            .map(|t| (t.count * stride).to_string().len())
            .max()
            .unwrap_or(5)
            .max(5)
            + 1;
        writeln!(
            out,
            "{:>w$}  {:<6} {:>9} {:>9}  template",
            if stride > 1 { "~count" } else { "count" },
            "level",
            "first",
            "last",
            w = width
        )?;
        for t in templates.iter().take(args.top) {
            let level = t.max_level().map(|l| l.as_str()).unwrap_or("-");
            writeln!(
                out,
                "{:>w$}  {:<6} {:>9} {:>9}  {}",
                t.count * stride,
                level,
                t.first.line() + 1,
                t.last.line() + 1,
                t.display(),
                w = width
            )?;
        }
        if stride > 1 {
            writeln!(
                out,
                "(sampled every {stride} lines of {}; counts are estimates)",
                src.line_count()
            )?;
        }
        Ok(())
    })();
    match res {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => return Ok(ExitCode::SUCCESS),
        Err(e) => return Err(e.into()),
    }
    out.flush().ok();
    // A file that could only be read in part (a damaged `.gz`) gives counts
    // for that part: say so, as plain mode does.
    let mut code = ExitCode::SUCCESS;
    for n in src.take_notices() {
        if let Notice::Error(e) = n {
            eprintln!("hem: {}: {e}", src.name());
            code = ExitCode::from(1);
        }
    }
    Ok(code)
}

fn serde_json_line(
    template: &str,
    count: u64,
    levels: &[(String, u64)],
    first: u64,
    last: u64,
) -> String {
    let lv: Vec<String> = levels
        .iter()
        .map(|(k, v)| format!("\"{}\":{v}", json_escape(k)))
        .collect();
    format!(
        "{{\"template\":\"{}\",\"count\":{count},\"levels\":{{{}}},\"first_line\":{first},\"last_line\":{last}}}",
        json_escape(template),
        lv.join(",")
    )
}

/// Escape `s` for a JSON string.  Control characters have to be escaped
/// too: a template can hold whatever bytes the log had (an ESC from a
/// colour code, a NUL), and a raw one makes the line invalid JSON.
fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_lines_escape_control_characters() {
        let line = serde_json_line("a\u{1}b \"q\" c:\\d\u{1b}[0m\tend", 3, &[], 1, 2);
        assert!(
            !line.chars().any(|c| (c as u32) < 0x20),
            "raw control character in {line:?}"
        );
        assert!(
            line.contains(r#"a\u0001b \"q\" c:\\d\u001b[0m\tend"#),
            "{line}"
        );
    }
}
