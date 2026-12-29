//! Terminal output: `--format json` to stdout, or the human survivor list and
//! summary line.

use crate::report::{MutantOutcome, Report, ReportFormat};

impl Report {
    pub fn print(&self, fmt: ReportFormat) {
        match fmt {
            ReportFormat::Json => {
                let s = serde_json::to_string_pretty(self).expect("serialize report");
                println!("{s}");
            }
            ReportFormat::Human => self.print_human(),
        }
    }

    fn print_human(&self) {
        for o in &self.outcomes {
            match o {
                MutantOutcome::Killed { .. } => {}
                MutantOutcome::Survived { mutant, .. } => {
                    println!("SURVIVED  {}", mutant.describe());
                }
                MutantOutcome::TimedOut {
                    mutant, hung_in, ..
                } => match hung_in {
                    Some(t) => println!("TIMEOUT   {} (in {t})", mutant.describe()),
                    None => println!("TIMEOUT   {}", mutant.describe()),
                },
                MutantOutcome::Skipped { .. } => {}
                MutantOutcome::Error {
                    mutant, message, ..
                } => {
                    println!("ERROR     {} :: {message}", mutant.describe());
                }
                MutantOutcome::Equivalent {
                    mutant,
                    reason,
                    source,
                } => {
                    println!("EQUIV     {} [{source}] {reason}", mutant.describe());
                }
            }
        }
        let c = self.counts();
        // Spell out the skip breakdown — a large `skipped` total is almost
        // always operator/parity/experimental filtering, not mutants quietly
        // escaping coverage. Showing the reasons inline pre-empts the "is it
        // silently not testing things?" reaction.
        let skipped = {
            let detail = self.skipped_by_filter();
            if detail.is_empty() {
                c.skipped.to_string()
            } else {
                let parts: Vec<String> = detail.iter().map(|(k, n)| format!("{k} {n}")).collect();
                format!("{} ({})", c.skipped, parts.join(", "))
            }
        };
        // `score_label`, not the floored `mutation_score`: an all-skipped run
        // (e.g. a `--max-time` budget that expired before any mutant ran) has a
        // zero denominator and reads `N/A`, never a vacuous `100.0%`.
        println!(
            "\n{} mutants — killed: {}, survived: {}, timeout: {}, skipped: {}, equivalent: {}, errored: {}  | score: {}",
            c.total(),
            c.killed,
            c.survived,
            c.timed_out,
            skipped,
            c.equivalent,
            c.errored,
            self.score_label()
        );
        // Inferred kills (`--only-dominators`) are in `killed` and the score;
        // never print that score without the observed-only one beside it.
        if c.inferred_killed > 0 {
            let observed = c
                .observed_score_opt()
                .map_or_else(|| "N/A".to_string(), |s| format!("{s:.1}%"));
            println!(
                "{} of the kills inferred from dominators, not run  | observed-only score: {observed}",
                c.inferred_killed
            );
        }
        // Flag operators that produced at least as many survivors as kills:
        // they cost test time for little signal, and are the usual `skip_ops`
        // candidates. Only shown when there is something to act on.
        let noisy: Vec<&str> = self
            .operator_stats()
            .iter()
            .filter(|s| s.is_noisy())
            .map(|s| s.operator)
            .collect();
        if !noisy.is_empty() {
            println!(
                "noisy operators (survivors ≥ kills): {} — add to `skip_ops` if their \
                 survivors aren't observably wrong",
                noisy.join(", ")
            );
        }
    }
}
