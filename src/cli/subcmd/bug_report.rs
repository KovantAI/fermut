//! `fermut bug-report` — one Markdown document with what a bug report needs,
//! so nobody fills versions in by hand.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::Result;

#[derive(clap::Args, Debug)]
pub(crate) struct BugReportArgs {
    /// Project to describe (as for `fermut run`). Defaults to cwd.
    #[arg(default_value = ".")]
    path: PathBuf,
    /// Write here instead of stdout.
    #[arg(short, long, value_name = "PATH")]
    output: Option<PathBuf>,
}

pub(crate) fn run(args: BugReportArgs) -> Result<()> {
    // Home → `~` over the whole document: config, doctor and an older
    // `last.json` all hold absolute paths.
    let text = crate::report::env::redact_home(&render(&args.path));
    match args.output {
        Some(p) => {
            std::fs::write(&p, text)?;
            eprintln!(
                "wrote {} — home is `~` and secrets in the command line are masked, but it holds \
                 project paths and config: review it before posting",
                p.display()
            );
        }
        None => print!("{text}"),
    }
    Ok(())
}

fn fenced(out: &mut String, lang: &str, body: &str) {
    let _ = writeln!(out, "```{lang}\n{}\n```\n", body.trim_end());
}

fn json(v: &impl serde::Serialize) -> String {
    serde_json::to_string_pretty(v).unwrap_or_else(|e| format!("<unserializable: {e}>"))
}

/// Every section renders even when an earlier one failed: a broken config is
/// exactly when the report is wanted.
fn render(path: &Path) -> String {
    let mut out = String::from(
        "# fermut bug report\n\n\
         Home directory shown as `~`; `--pytest-arg` values and `KEY=VALUE` arguments masked. \
         Still holds project paths and config: review before posting.\n\n",
    );

    out.push_str("## Version\n\n");
    fenced(
        &mut out,
        "text",
        &format!("fermut {}", crate::cli::LONG_VERSION),
    );

    let cfg = crate::cli::build_config::build_config(
        Some(path.to_path_buf()),
        crate::cli::RunConfigArgs::default(),
    );
    out.push_str("## Environment\n\n");
    match &cfg {
        Ok(c) => fenced(
            &mut out,
            "json",
            &json(&crate::report::env::RunEnv::capture(c)),
        ),
        Err(e) => fenced(&mut out, "text", &format!("config failed to load: {e:#}")),
    }

    out.push_str("## Effective config\n\n");
    match &cfg {
        Ok(c) => fenced(&mut out, "text", &format!("{c:#?}")),
        Err(e) => fenced(&mut out, "text", &format!("{e:#}")),
    }

    out.push_str("## doctor\n\n");
    fenced(&mut out, "json", &json(&super::doctor::diagnose(path)));

    let dir = crate::util::root::resolve_root(path).join(".fermut");
    out.push_str("## .fermut/\n\n");
    fenced(&mut out, "text", &listing(&dir));

    out.push_str("## Last run\n\n");
    let last = dir.join("last.json");
    match crate::report::load(&last) {
        Ok(r) => fenced(
            &mut out,
            "json",
            &json(&serde_json::json!({
                "summary": r.summary(),
                "config_hash": r.config_hash,
                "duration_ms": r.duration_ms,
                "coverage_selection": r.coverage_selection,
                "env": r.env,
            })),
        ),
        Err(e) => fenced(&mut out, "text", &format!("{}: {e:#}", last.display())),
    }
    out
}

/// `size  name` per entry, sorted; directories marked with `/`.
fn listing(dir: &Path) -> String {
    let Ok(read) = std::fs::read_dir(dir) else {
        return format!("{} does not exist", dir.display());
    };
    let mut rows: Vec<(String, String)> = read
        .filter_map(Result::ok)
        .map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            // `DirEntry::metadata` is an lstat: it fails only on a race.
            let m = e.metadata().ok();
            match m {
                Some(m) if m.is_dir() => (format!("{name}/"), "-".into()),
                m => (name, m.map_or("?".into(), |m| m.len().to_string())),
            }
        })
        .collect();
    rows.sort();
    let mut s = format!("{}\n", dir.display());
    for (name, size) in rows {
        let _ = writeln!(s, "{size:>12}  {name}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_has_every_section_without_a_project() {
        let tmp = tempfile::tempdir().unwrap();
        let text = render(tmp.path());
        for h in [
            "## Version",
            "## Environment",
            "## Effective config",
            "## doctor",
            "## .fermut/",
            "## Last run",
        ] {
            assert!(text.contains(h), "missing {h}:\n{text}");
        }
        assert!(text.contains(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn run_writes_the_report_to_output() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("report.md");
        run(BugReportArgs {
            path: tmp.path().to_path_buf(),
            output: Some(out.clone()),
        })
        .unwrap();
        let text = std::fs::read_to_string(&out).unwrap();
        assert!(text.starts_with("# fermut bug report"), "{text}");
    }

    #[test]
    fn run_prints_to_stdout_without_output() {
        let tmp = tempfile::tempdir().unwrap();
        run(BugReportArgs {
            path: tmp.path().to_path_buf(),
            output: None,
        })
        .unwrap();
    }

    #[test]
    fn broken_config_still_renders_every_section() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("fermut.toml"), "not = = valid\n").unwrap();
        let text = render(tmp.path());
        assert!(text.contains("config failed to load:"), "{text}");
        assert!(text.contains("## Last run"), "{text}");
    }

    #[test]
    fn last_run_summary_comes_from_last_json() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("fermut.toml"), "").unwrap();
        let dir = tmp.path().join(".fermut");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(
            dir.join("last.json"),
            r#"{"outcomes": [], "config_hash": "abc", "duration_ms": 7}"#,
        )
        .unwrap();
        let text = render(tmp.path());
        let last = &text[text.find("## Last run").unwrap()..];
        assert!(last.contains("\"config_hash\": \"abc\""), "{last}");
        assert!(last.contains("\"duration_ms\": 7"), "{last}");
        assert!(last.contains("\"summary\""), "{last}");
    }

    #[test]
    fn json_pretty_prints() {
        assert_eq!(json(&serde_json::json!({"a": 1})), "{\n  \"a\": 1\n}");
    }

    #[test]
    fn listing_shows_sizes_and_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("cache.json"), "{}").unwrap();
        std::fs::create_dir(tmp.path().join("sub")).unwrap();
        let s = listing(tmp.path());
        assert!(s.contains("           2  cache.json"), "{s}");
        assert!(s.contains("sub/"), "{s}");
    }
}
