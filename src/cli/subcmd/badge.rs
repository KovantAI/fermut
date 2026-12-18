//! `fermut badge` — write a Shields endpoint badge for the mutation score.
//!
//! The JSON goes wherever a static file can be served (an orphan `badges`
//! branch, Pages); the README points
//! `https://img.shields.io/endpoint?url=<raw json url>` at it.

use std::path::PathBuf;

use anyhow::Result;

#[derive(clap::Args, Debug)]
pub(crate) struct BadgeArgs {
    /// Use this score (percent) instead of reading a report, e.g. the trend
    /// action's `score` output.
    #[arg(long, conflicts_with = "report")]
    score: Option<f64>,
    /// JSON report to read the score from. Default `.fermut/last.json`.
    #[arg(long, value_name = "PATH")]
    report: Option<PathBuf>,
    /// Text on the badge's left half.
    #[arg(long, default_value = "mutation")]
    label: String,
    /// Write here instead of stdout.
    #[arg(short, long, value_name = "PATH")]
    output: Option<PathBuf>,
}

pub(crate) fn run(args: BadgeArgs) -> Result<()> {
    let score = match args.score {
        Some(s) => Some(s),
        None => {
            let path = args.report.unwrap_or_else(|| {
                crate::cli::last_report_path(&crate::cli::current_project_root())
            });
            crate::report::load(&path)?.counts().mutation_score_opt()
        }
    };
    let json = endpoint_json(&args.label, score);
    match args.output {
        Some(p) => std::fs::write(p, json + "\n")?,
        None => println!("{json}"),
    }
    Ok(())
}

/// Shields endpoint schema. `None` (nothing scored) renders `N/A` in grey
/// rather than a vacuous 100%.
fn endpoint_json(label: &str, score: Option<f64>) -> String {
    let (message, color) = match score {
        Some(s) => (
            format!("{s:.1}%"),
            match s {
                s if s >= 90.0 => "brightgreen",
                s if s >= 80.0 => "green",
                s if s >= 70.0 => "yellow",
                _ => "red",
            },
        ),
        None => ("N/A".to_string(), "lightgrey"),
    };
    serde_json::json!({
        "schemaVersion": 1,
        "label": label,
        "message": message,
        "color": color,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_json_colors_by_threshold_and_marks_unscored() {
        let msg = |s| {
            let v: serde_json::Value = serde_json::from_str(&endpoint_json("m", s)).unwrap();
            (
                v["message"].as_str().unwrap().to_string(),
                v["color"].as_str().unwrap().to_string(),
            )
        };
        assert_eq!(msg(Some(90.0)), ("90.0%".into(), "brightgreen".into()));
        assert_eq!(msg(Some(89.96)), ("90.0%".into(), "green".into()));
        assert_eq!(msg(Some(80.0)).1, "green");
        assert_eq!(msg(Some(70.0)).1, "yellow");
        assert_eq!(msg(Some(69.9)).1, "red");
        assert_eq!(msg(None), ("N/A".into(), "lightgrey".into()));
        let v: serde_json::Value =
            serde_json::from_str(&endpoint_json("mutation (x)", None)).unwrap();
        assert_eq!(v["schemaVersion"], 1);
        assert_eq!(v["label"], "mutation (x)");
    }

    #[test]
    fn run_reads_the_report_or_takes_a_score() {
        let dir = tempfile::tempdir().unwrap();
        let report = dir.path().join("last.json");
        let json = serde_json::to_string(&crate::report::Report::new(vec![])).unwrap();
        std::fs::write(&report, json).unwrap();
        let out = dir.path().join("badge.json");
        run(BadgeArgs {
            score: None,
            report: Some(report),
            label: "mutation".into(),
            output: Some(out.clone()),
        })
        .unwrap();
        let text = std::fs::read_to_string(&out).unwrap();
        assert_eq!(text, endpoint_json("mutation", None) + "\n");
        run(BadgeArgs {
            score: Some(75.0),
            report: None,
            label: "m".into(),
            output: None,
        })
        .unwrap();
        assert!(run(BadgeArgs {
            score: None,
            report: Some(dir.path().join("missing.json")),
            label: "m".into(),
            output: None,
        })
        .is_err());
    }
}
