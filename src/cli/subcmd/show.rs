//! `fermut show` — `mutmut show`-style inspector. Reads a prior JSON report
//! and prints either a filtered list (default: every mutant not killed) or a
//! single mutant's detail view with a regenerated unified diff.

use std::io::Write;
use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::report::{unified_diff_for, MutantOutcome, Report};

/// List-view output format.
#[derive(clap::ValueEnum, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Format {
    /// `[index] STATUS row` lines plus a summary footer.
    #[default]
    Text,
    /// The selected outcomes as a JSON array, in the report's schema.
    Json,
    /// One key per line, ready for `fermut run --mutant`.
    Ids,
    /// Tab-separated, with a header row.
    Tsv,
}

/// Which outcomes the list view prints.
#[derive(Debug, Default)]
pub(crate) struct ListFilter {
    /// Every outcome, regardless of status (`--all`).
    pub all: bool,
    /// Status labels (`timed_out` = `timeout`; `uncovered` = skipped by the
    /// coverage filter). Empty means the default: everything not killed that
    /// a test could still kill.
    pub status: Vec<String>,
    /// Glob over the file path relative to the project root (or absolute).
    pub file: Option<String>,
    /// Operator names; empty means any.
    pub op: Vec<String>,
    pub format: Format,
}

/// The pseudo-status of a mutant no test covers: skipped by the coverage filter.
fn is_uncovered(o: &MutantOutcome) -> bool {
    matches!(o, MutantOutcome::Skipped { filter, .. } if filter == "coverage")
}

fn status_matches(o: &MutantOutcome, status: &str) -> bool {
    match status {
        "uncovered" => is_uncovered(o),
        "timed_out" => o.status_label() == "timeout",
        s => o.status_label() == s,
    }
}

impl ListFilter {
    fn matcher<'a>(&'a self, root: &'a Path) -> Result<impl Fn(&MutantOutcome) -> bool + 'a> {
        let glob = match &self.file {
            Some(g) => Some(globset::Glob::new(g)?.compile_matcher()),
            None => None,
        };
        Ok(move |o: &MutantOutcome| {
            let m = o.mutant();
            let status_ok = if self.all {
                true
            } else if self.status.is_empty() {
                // `mutmut results`: everything a test could still kill.
                matches!(
                    o,
                    MutantOutcome::Survived { .. }
                        | MutantOutcome::TimedOut { .. }
                        | MutantOutcome::Error { .. }
                ) || is_uncovered(o)
            } else {
                self.status.iter().any(|s| status_matches(o, s))
            };
            let file_ok = glob.as_ref().is_none_or(|g| {
                g.is_match(&m.file) || m.file.strip_prefix(root).is_ok_and(|r| g.is_match(r))
            });
            let op_ok = self.op.is_empty() || self.op.iter().any(|op| op == m.operator.name());
            status_ok && file_ok && op_ok
        })
    }
}

pub(crate) fn show(report_path: &Path, target: Option<&str>, filter: &ListFilter) -> Result<()> {
    let report = crate::report::load(report_path)?;

    match target {
        None => list_to(&report, filter, &mut std::io::stdout().lock()),
        Some(_) if filter.format != Format::Text => {
            bail!("--format applies to the list view; drop the selector to list")
        }
        Some(t) => print_detail(&report, t),
    }
}

/// `mutmut apply`: write the selected mutant into the working tree. Refuses
/// when the file no longer holds `original` at the mutant's byte range, i.e.
/// it changed at or before the site since the run.
// ponytail: the report stores no file hashes, so an edit after the site goes
// unnoticed; harmless, the splice only touches bytes the check just matched.
pub(crate) fn apply(report_path: &Path, target: &str) -> Result<()> {
    let report = crate::report::load(report_path)?;
    let m = locate_outcome(&report, target)?.mutant();
    let source = std::fs::read_to_string(&m.file)
        .with_context(|| format!("reading {}", m.file.display()))?;
    let (start, end) = (usize::from(m.range.start()), usize::from(m.range.end()));
    if source.get(start..end) != Some(m.original.as_str()) {
        bail!(
            "{} changed since the run: `{}` is no longer at byte {start}; re-run fermut first",
            m.file.display(),
            m.original
        );
    }
    let diff = unified_diff_for(m)?;
    std::fs::write(
        &m.file,
        crate::emit::patch_source(&source, m.range, &m.replacement),
    )
    .with_context(|| format!("writing {}", m.file.display()))?;
    print!("{diff}");
    eprintln!("applied {} to {}", m.id, m.file.display());
    Ok(())
}

/// [`print_list`], but `fermut show --format ids | head` closing the pipe
/// early is not an error.
fn list_to(report: &Report, filter: &ListFilter, out: &mut impl Write) -> Result<()> {
    match print_list(report, filter, out) {
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::BrokenPipe) =>
        {
            Ok(())
        }
        r => r,
    }
}

/// A TSV cell: tabs and newlines in source text would break the row.
fn tsv(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
}

fn print_list(report: &Report, filter: &ListFilter, out: &mut impl Write) -> Result<()> {
    let root = crate::history::resolve_root(&crate::cli::current_project_root());
    let keep = filter.matcher(&root)?;
    let picked: Vec<(usize, &MutantOutcome)> = report
        .outcomes
        .iter()
        .enumerate()
        .filter(|(_, o)| keep(o))
        .collect();
    match filter.format {
        Format::Json => {
            let outcomes: Vec<_> = picked.iter().map(|(_, o)| o).collect();
            writeln!(out, "{}", serde_json::to_string_pretty(&outcomes)?)?;
            return Ok(());
        }
        Format::Ids => {
            for (_, o) in &picked {
                writeln!(out, "{}", o.mutant().relative_key(&root))?;
            }
            return Ok(());
        }
        Format::Tsv => {
            writeln!(
                out,
                "index\tstatus\tkey\tfile\tline\toperator\toriginal\treplacement"
            )?;
            for (i, o) in &picked {
                let m = o.mutant();
                let file = m.file.strip_prefix(&root).unwrap_or(&m.file);
                writeln!(
                    out,
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    i + 1,
                    o.status_label(),
                    tsv(&m.relative_key(&root)),
                    tsv(&file.display().to_string()),
                    m.line,
                    m.operator.name(),
                    tsv(&m.original),
                    tsv(&m.replacement),
                )?;
            }
            return Ok(());
        }
        Format::Text => {}
    }
    for (i, o) in &picked {
        // Reuse `describe()` so the list carries the same `@offset`
        // disambiguator as `fermut run` — otherwise two co-located same-op
        // mutants render as byte-identical rows distinguished only by index.
        writeln!(
            out,
            "[{:>4}] {:<9} {}",
            i + 1,
            o.status_label().to_uppercase(),
            o.mutant().describe()
        )?;
    }
    let shown = picked.len();
    let c = report.counts();
    writeln!(
        out,
        "\n{} shown of {} total — killed: {}, survived: {}, timeout: {}, skipped: {}, equivalent: {}, errored: {}  | score: {}",
        shown,
        c.total(),
        c.killed,
        c.survived,
        c.timed_out,
        c.skipped,
        c.equivalent,
        c.errored,
        c.score_label()
    )?;
    Ok(())
}

fn print_detail(report: &Report, target: &str) -> Result<()> {
    let outcome = locate_outcome(report, target)?;
    let m = outcome.mutant();
    println!("{}:{}", m.file.display(), m.line);
    println!("operator : {}", m.operator.name());
    println!("status   : {}", outcome.status_label());
    println!("id       : {}", m.id);
    let root = crate::history::resolve_root(&crate::cli::current_project_root());
    println!("key      : {}", m.relative_key(&root));
    println!("mutation : `{}` → `{}`", m.original, m.replacement);
    if let MutantOutcome::Skipped { filter, .. } = outcome {
        println!("filter   : {filter}");
    }
    if let MutantOutcome::Error { message, .. } = outcome {
        println!("error    : {message}");
    }
    if let MutantOutcome::Equivalent { reason, source, .. } = outcome {
        println!("detector : {source}");
        println!("reason   : {reason}");
    }
    println!();
    match unified_diff_for(m) {
        Ok(diff) => print!("{diff}"),
        Err(e) => eprintln!("(could not regenerate diff: {e})"),
    }
    Ok(())
}

fn locate_outcome<'a>(report: &'a Report, target: &str) -> Result<&'a MutantOutcome> {
    // Shared with `explain` — resolves index / full id / printed
    // `file:line@offset` form, and errors (rather than silently picking the
    // first) when a partial selector is ambiguous.
    crate::cli::subcmd::explain::locate_outcome_impl(&report.outcomes, target)
}

#[derive(clap::Args, Debug)]
pub(crate) struct ShowArgs {
    /// JSON report from `fermut run`. Defaults to `.fermut/last.json`, which
    /// every `run` writes.
    pub(crate) report: Option<std::path::PathBuf>,

    /// Optional mutant selector: 1-based index, or mutant id or key (or a
    /// substring of either).
    /// Omit to list every mutant not killed (survived, timeout, error,
    /// uncovered).
    pub(crate) target: Option<String>,

    /// List every outcome, whatever its status.
    #[arg(long, conflicts_with = "status")]
    pub(crate) all: bool,

    /// List only this status. Repeatable. `uncovered` = skipped because no
    /// test covers it.
    #[arg(long, value_name = "STATUS", value_parser = [
        "survived", "killed", "timeout", "timed_out", "error", "skipped", "equivalent", "uncovered",
    ])]
    pub(crate) status: Vec<String>,

    /// List only mutants in files matching this glob (relative to the project
    /// root), e.g. `src/pkg/**`.
    #[arg(long, value_name = "GLOB")]
    pub(crate) file: Option<String>,

    /// List only this operator, as the `operator :` line of `show N` names it
    /// (e.g. `boundary-shift`). Repeatable.
    #[arg(long, value_name = "NAME")]
    pub(crate) op: Vec<String>,

    /// List format. `ids` prints one key per line for `fermut run --mutant`.
    #[arg(long, value_enum, default_value_t)]
    pub(crate) format: Format,

    /// Write the selected mutant into the working tree (`mutmut apply`).
    /// Refuses if the source changed at the mutant's site since the run.
    /// Undo with `git checkout -- <file>`.
    #[arg(long)]
    pub(crate) apply: bool,
}

/// Dispatch handler: unpacks [`ShowArgs`] and runs the inspector.
pub(crate) fn run(args: ShowArgs) -> Result<()> {
    let ShowArgs {
        report,
        target,
        all,
        status,
        file,
        op,
        format,
        apply: apply_it,
    } = args;
    let (report, target) = crate::cli::report_and_target(report, target);
    if apply_it {
        let Some(t) = target else {
            bail!("--apply needs a mutant selector, e.g. `fermut show 3 --apply`");
        };
        return apply(&report, &t);
    }
    let filter = ListFilter {
        all,
        status,
        file,
        op,
        format,
    };
    show(&report, target.as_deref(), &filter)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::testing::make_mutant;

    #[test]
    fn list_and_detail_views_render_every_status() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("t.py");
        std::fs::write(&src, "a + b\n").unwrap();
        let mut m = make_mutant();
        m.file = src;
        let mut missing = make_mutant();
        missing.id = "gone".into();
        missing.file = tmp.path().join("missing.py");
        let report = Report::new(vec![
            MutantOutcome::survived(m.clone()),
            MutantOutcome::killed(m.clone()),
            MutantOutcome::skipped(m.clone(), "ty"),
            MutantOutcome::error(m.clone(), "boom".into()),
            MutantOutcome::equivalent(m, "same bytecode", "bytecode-identity"),
            MutantOutcome::survived(missing),
        ]);
        let path = tmp.path().join("r.json");
        std::fs::write(&path, serde_json::to_string(&report).unwrap()).unwrap();

        let plain = ListFilter::default();
        show(&path, None, &plain).unwrap();
        for format in [Format::Text, Format::Json, Format::Ids, Format::Tsv] {
            run(ShowArgs {
                report: Some(path.clone()),
                target: None,
                all: true,
                status: Vec::new(),
                file: None,
                op: Vec::new(),
                format,
                apply: false,
            })
            .unwrap();
        }
        for i in 1..=6 {
            show(&path, Some(&i.to_string()), &plain).unwrap();
        }
        assert!(show(&path, Some("99"), &plain).is_err());
        assert!(show(&tmp.path().join("nope.json"), None, &plain).is_err());
        let json = ListFilter {
            format: Format::Json,
            ..Default::default()
        };
        assert!(show(&path, Some("1"), &json).is_err());
        let bad_glob = ListFilter {
            file: Some("[".into()),
            ..Default::default()
        };
        assert!(show(&path, None, &bad_glob).is_err());
    }

    fn picked(filter: &ListFilter, outcomes: &[MutantOutcome]) -> Vec<&'static str> {
        let root = Path::new("/p");
        let keep = filter.matcher(root).unwrap();
        outcomes
            .iter()
            .filter(|o| keep(o))
            .map(|o| o.status_label())
            .collect()
    }

    #[test]
    fn default_list_is_everything_a_test_could_still_kill() {
        let mut m = make_mutant();
        m.file = "/p/src/pkg/a.py".into();
        let outcomes = [
            MutantOutcome::killed(m.clone()),
            MutantOutcome::survived(m.clone()),
            MutantOutcome::timed_out(m.clone()),
            MutantOutcome::error(m.clone(), "boom".into()),
            MutantOutcome::skipped(m.clone(), "coverage"),
            MutantOutcome::skipped(m.clone(), "ty"),
            MutantOutcome::equivalent(m, "same", "bytecode-identity"),
        ];
        let f = ListFilter::default();
        assert_eq!(
            picked(&f, &outcomes),
            ["survived", "timeout", "error", "skipped"]
        );
        let all = ListFilter {
            all: true,
            ..Default::default()
        };
        assert_eq!(picked(&all, &outcomes).len(), outcomes.len());
        let st = |s: &[&str]| ListFilter {
            status: s.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        assert_eq!(picked(&st(&["uncovered"]), &outcomes), ["skipped"]);
        assert_eq!(picked(&st(&["skipped"]), &outcomes), ["skipped", "skipped"]);
        assert_eq!(
            picked(&st(&["timed_out", "killed"]), &outcomes),
            ["killed", "timeout"]
        );
    }

    #[test]
    fn file_and_op_filters_narrow_the_list() {
        let mut a = make_mutant();
        a.file = "/p/src/pkg/a.py".into();
        let mut b = a.clone();
        b.file = "/p/src/other/b.py".into();
        let op = a.operator.name();
        let outcomes = [
            MutantOutcome::survived(a),
            MutantOutcome::error(b, "x".into()),
        ];
        let f = |file: Option<&str>, ops: &[&str]| ListFilter {
            file: file.map(Into::into),
            op: ops.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        assert_eq!(picked(&f(Some("src/pkg/**"), &[]), &outcomes), ["survived"]);
        assert_eq!(
            picked(&f(Some("/p/src/other/*"), &[]), &outcomes),
            ["error"]
        );
        assert_eq!(picked(&f(None, &[op]), &outcomes).len(), 2);
        assert!(picked(&f(None, &["no-such-op"]), &outcomes).is_empty());
    }

    #[test]
    fn ids_and_tsv_print_relative_keys() {
        let mut m = make_mutant();
        m.file = crate::history::resolve_root(&crate::cli::current_project_root()).join("src/a.py");
        m.key = format!("{}::f@1:op:\t->x", m.file.display());
        let report = Report::new(vec![MutantOutcome::survived(m)]);
        let render = |format| {
            let mut out = Vec::new();
            let f = ListFilter {
                format,
                ..Default::default()
            };
            print_list(&report, &f, &mut out).unwrap();
            String::from_utf8(out).unwrap()
        };
        assert_eq!(render(Format::Ids), "src/a.py::f@1:op:\t->x\n");
        let tsv = render(Format::Tsv);
        let row = tsv.lines().nth(1).unwrap();
        assert!(
            row.starts_with("1\tsurvived\tsrc/a.py::f@1:op:\\t->x\tsrc/a.py\t"),
            "{row}"
        );
    }

    #[test]
    fn apply_splices_the_mutant_and_refuses_a_changed_file() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("t.py");
        std::fs::write(&src, "x = a + b\n").unwrap();
        let mut m = make_mutant();
        m.file = src.clone();
        m.range = ruff_text_size::TextRange::new(6.into(), 7.into());
        m.original = "+".into();
        m.replacement = "-".into();
        let path = tmp.path().join("r.json");
        let report = Report::new(vec![MutantOutcome::survived(m)]);
        std::fs::write(&path, serde_json::to_string(&report).unwrap()).unwrap();

        let args = |target: Option<&str>| ShowArgs {
            report: Some(path.clone()),
            target: target.map(Into::into),
            all: false,
            status: Vec::new(),
            file: None,
            op: Vec::new(),
            format: Format::Text,
            apply: true,
        };
        assert!(run(args(None)).is_err(), "--apply needs a selector");
        run(args(Some("1"))).unwrap();
        assert_eq!(std::fs::read_to_string(&src).unwrap(), "x = a - b\n");
        // Applied once: `+` is gone, so a second apply refuses.
        assert!(apply(&path, "1").is_err());
        std::fs::write(&src, "x\n").unwrap();
        assert!(apply(&path, "1").is_err(), "range past EOF");
        assert_eq!(std::fs::read_to_string(&src).unwrap(), "x\n");
    }

    #[test]
    fn tsv_escapes_separators() {
        assert_eq!(tsv("a\tb\nc\\d"), "a\\tb\\nc\\\\d");
    }

    /// Fails every write after the first `ok` calls.
    struct FailAfter {
        ok: usize,
        kind: std::io::ErrorKind,
    }

    impl Write for FailAfter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.ok == 0 {
                return Err(self.kind.into());
            }
            self.ok -= 1;
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn write_errors_propagate_except_broken_pipe() {
        let report = Report::new(vec![MutantOutcome::survived(make_mutant())]);
        let empty = Report::new(Vec::new());
        for format in [Format::Text, Format::Json, Format::Ids, Format::Tsv] {
            let f = ListFilter {
                format,
                ..Default::default()
            };
            for r in [&report, &empty] {
                // Fail at every write in turn until the whole list fits.
                let mut ok = 0;
                loop {
                    let mut pipe = FailAfter {
                        ok,
                        kind: std::io::ErrorKind::BrokenPipe,
                    };
                    list_to(r, &f, &mut pipe).unwrap();
                    let mut full = FailAfter {
                        ok,
                        kind: std::io::ErrorKind::Other,
                    };
                    if list_to(r, &f, &mut full).is_ok() {
                        full.flush().unwrap();
                        break;
                    }
                    ok += 1;
                }
            }
        }
    }
}
