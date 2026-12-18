//! `fermut ledger` — edit the mutant ledger (`.fermut/ledger.toml`, see
//! [`crate::ledger`]).

use std::path::PathBuf;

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
    let LedgerCmd::Add {
        selectors,
        kind,
        reason,
        author,
        report,
    } = args.cmd;
    let cwd = crate::cli::current_project_root();
    let root = crate::history::resolve_root(&cwd);
    let report_path = report.unwrap_or_else(|| crate::cli::last_report_path(&cwd));
    let report = crate::report::load(&report_path)?;
    let entries = selectors
        .iter()
        .map(|sel| {
            let o = crate::cli::subcmd::explain::locate_outcome_impl(&report.outcomes, sel)?;
            anyhow::ensure!(
                crate::ledger::ledgerable(o),
                "{} is {}: only survived or errored mutants can be added",
                o.mutant().relative_key(&root),
                o.status_label()
            );
            Ok(Entry {
                key: o.mutant().relative_key(&root),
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
