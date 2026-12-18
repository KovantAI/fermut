//! `fermut ledger` — edit the mutant ledger (`.fermut/ledger.toml`, see
//! [`crate::ledger`]).

use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::ledger::{Entry, Kind};

#[derive(clap::Args, Debug)]
pub(crate) struct LedgerArgs {
    #[command(subcommand)]
    cmd: LedgerCmd,
}

#[derive(clap::Subcommand, Debug)]
enum LedgerCmd {
    /// Mark mutants from the last report as equivalent or accepted.
    ///
    /// Each selector is resolved like `fermut show`'s (1-based index, id or
    /// key, or a unique substring) and stored by its key, so
    /// `fermut show --format ids | xargs fermut ledger add --kind accepted
    /// --reason legacy` baselines every current survivor. `show`, `next`
    /// and the other report readers see it at once; the history entry and
    /// `fermut score` on the next `fermut run`.
    Add {
        /// Mutants to mark.
        #[arg(required = true)]
        selectors: Vec<String>,
        /// `equivalent`: no test can tell it apart. `accepted`: a real gap
        /// you chose not to test.
        #[arg(long, value_enum)]
        kind: Kind,
        /// Why; stored with the entry and shown by `fermut show`.
        #[arg(long)]
        reason: String,
        /// Who decided.
        #[arg(long)]
        author: Option<String>,
        /// JSON report to resolve selectors in. Default `.fermut/last.json`.
        #[arg(long, value_name = "PATH")]
        report: Option<PathBuf>,
    },
}

pub(crate) fn run(args: LedgerArgs) -> Result<()> {
    run_in(args, &crate::cli::current_project_root())
}

fn run_in(args: LedgerArgs, cwd: &Path) -> Result<()> {
    let LedgerCmd::Add {
        selectors,
        kind,
        reason,
        author,
        report,
    } = args.cmd;
    let root = crate::history::resolve_root(cwd);
    let report_path = report.unwrap_or_else(|| crate::cli::last_report_path(cwd));
    let report = crate::report::load(&report_path)?;
    let entries = selectors
        .iter()
        .map(|sel| {
            let o = crate::cli::subcmd::explain::locate_outcome_impl(&report.outcomes, sel)?;
            anyhow::ensure!(
                crate::ledger::ledgerable(o),
                "{} is {}: only survived or errored mutants can be added",
                crate::ledger::key_of(o.mutant(), &root),
                o.status_label()
            );
            Ok(Entry {
                key: crate::ledger::key_of(o.mutant(), &root),
                kind,
                reason: reason.clone(),
                author: author.clone(),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let path = crate::ledger::default_ledger_path(&root);
    let n = entries.len();
    let keys: Vec<String> = entries.iter().map(|e| e.key.clone()).collect();
    crate::ledger::add(&path, entries)?;
    for k in keys {
        println!("{k}");
    }
    println!(
        "added {n} entr{} to {}; `fermut show` sees {} now, `fermut score` after the next run",
        if n == 1 { "y" } else { "ies" },
        path.display(),
        if n == 1 { "it" } else { "them" }
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::mutator::{Mutant, Operator};
    use crate::report::{MutantOutcome, Report};

    fn mutant(root: &Path, line: u32) -> Arc<Mutant> {
        let file = root.join("src").join("m.py");
        let key = format!("{}::f@{line}:ror:<-><=", file.display());
        Arc::new(Mutant {
            id: key.clone(),
            file,
            operator: Operator::CompareOpSwap,
            range: ruff_text_size::TextRange::new(0.into(), 1.into()),
            original: "<".into(),
            replacement: "<=".into(),
            line,
            stmt_line: line,
            body_line: 0,
            key,
            site: None,
        })
    }

    fn add(selectors: &[&str], report: Option<PathBuf>) -> LedgerArgs {
        LedgerArgs {
            cmd: LedgerCmd::Add {
                selectors: selectors.iter().map(|s| s.to_string()).collect(),
                kind: Kind::Accepted,
                reason: "legacy".into(),
                author: Some("ann".into()),
                report,
            },
        }
    }

    #[test]
    fn add_stores_slash_keys_and_refuses_killed_mutants() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("pyproject.toml"), "").unwrap();
        let report = Report::new(vec![
            MutantOutcome::survived(mutant(&root, 1)),
            MutantOutcome::killed(mutant(&root, 2)),
        ]);
        let last = root.join(".fermut").join("last.json");
        std::fs::create_dir_all(last.parent().unwrap()).unwrap();
        std::fs::write(&last, serde_json::to_string(&report).unwrap()).unwrap();

        let err = run_in(add(&["2"], None), &root).unwrap_err().to_string();
        assert!(err.contains("is killed"), "{err}");
        assert!(!root.join(".fermut/ledger.toml").exists());

        run_in(add(&["1"], Some(last.clone())), &root).unwrap();
        let text = std::fs::read_to_string(root.join(".fermut/ledger.toml")).unwrap();
        assert!(
            text.contains(r#"key = "src/m.py::f@1:ror:<-><=""#),
            "{text}"
        );
        assert!(text.contains(r#"author = "ann""#), "{text}");
        let o = &crate::report::load(&last).unwrap().outcomes[0];
        assert_eq!(o.status_label(), "equivalent");
    }
}
