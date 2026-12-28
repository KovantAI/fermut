//! `fermut merge` — combine multiple JSON shard reports into one, and the
//! shared `i/n` shard-spec parser used by both the CLI flag and the config
//! file value.

use std::collections::{BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};

use crate::filter::shard::{is_unresolved, SHARD_FILTER_NAME};
use crate::report::{MutantOutcome, ProjectSummary, Report, ReportFormat, ReportSinks, Shard};

/// A `Skipped { filter: "shard" }` outcome is not a verdict — it is the
/// placeholder a sharded run emits for every mutant *outside* its own slice.
/// Each shard's report describes the whole universe (its slice with real
/// verdicts, the rest as this placeholder), so merging must let any real
/// verdict win over it rather than last-write-wins. The filter name is the
/// shared `SHARD_FILTER_NAME` const so this cannot drift from `ShardFilter`.
fn is_shard_placeholder(o: &MutantOutcome) -> bool {
    matches!(o, MutantOutcome::Skipped { filter, .. } if filter == SHARD_FILTER_NAME)
}

/// How much an outcome says about its mutant: a `shard` placeholder nothing
/// (another slice owns it), a `time-budget` skip that its owner never got to
/// it, a verdict everything. Merge keeps the highest, so a leftover wave's
/// verdict replaces a budget skip, and a budget skip still beats the
/// placeholders the other shards emitted for the same mutant.
fn rank(o: &MutantOutcome) -> u8 {
    if is_shard_placeholder(o) {
        0
    } else if is_unresolved(o) {
        1
    } else {
        2
    }
}

/// Do two real (non-placeholder) outcomes for the same mutant id carry the same
/// verdict? Compares only the outcome payload, never the `Mutant` itself: a
/// report written by an older fermut may carry a defaulted `stmt_line`, and that
/// skew must not read as a conflict when the verdict is genuinely identical.
/// Still distinguishes same-status skips/errors/equivalents that differ in their
/// reason — the disagreement finding this guards against.
fn same_verdict(a: &MutantOutcome, b: &MutantOutcome) -> bool {
    use MutantOutcome::*;
    match (a, b) {
        (Killed { .. }, Killed { .. })
        | (Survived { .. }, Survived { .. })
        | (TimedOut { .. }, TimedOut { .. }) => true,
        (Skipped { filter: x, .. }, Skipped { filter: y, .. }) => x == y,
        (Error { message: x, .. }, Error { message: y, .. }) => x == y,
        (
            Equivalent {
                reason: r1,
                source: s1,
                ..
            },
            Equivalent {
                reason: r2,
                source: s2,
                ..
            },
        ) => r1 == r2 && s1 == s2,
        _ => false,
    }
}

pub(super) fn parse_shard_spec(s: &str) -> Result<(u32, u32), String> {
    let (i, n) = s
        .split_once('/')
        .ok_or_else(|| format!("expected `i/n`, got {s:?}"))?;
    let i: u32 = i
        .parse()
        .map_err(|e: std::num::ParseIntError| e.to_string())?;
    let n: u32 = n
        .parse()
        .map_err(|e: std::num::ParseIntError| e.to_string())?;
    if n == 0 {
        return Err("shard total must be >= 1".into());
    }
    if i < 1 || i > n {
        return Err(format!("shard index {i} out of range 1..={n}"));
    }
    Ok((i, n))
}

/// Checks the shard specs the input reports recorded: every shard comes from
/// the same `n`, and every index `1..=n` is present. `--expect-shards N` makes
/// it strict: every input must record a shard, `n` must be `N`, and no index
/// may repeat.
#[derive(Default)]
struct ShardCheck {
    expect: Option<u32>,
    total: Option<u32>,
    seen: BTreeSet<u32>,
    untagged: usize,
}

impl ShardCheck {
    fn add(&mut self, path: &Path, shard: Option<Shard>) -> Result<()> {
        let Some(Shard { index, total }) = shard else {
            if self.expect.is_some() {
                bail!(
                    "{} records no shard spec; --expect-shards needs every input to come \
                     from `fermut run --shard i/n` with a fermut that records it",
                    path.display()
                );
            }
            self.untagged += 1;
            return Ok(());
        };
        if let Some(n) = self.expect.filter(|&n| n != total) {
            bail!(
                "{} is shard {index}/{total}, but --expect-shards is {n}",
                path.display()
            );
        }
        match self.total {
            Some(t) if t != total => bail!(
                "{} is shard {index}/{total}, but an earlier input is from a {t}-shard run. \
                 Reports from different shard counts don't partition the same way.",
                path.display()
            ),
            _ => self.total = Some(total),
        }
        if !self.seen.insert(index) && self.expect.is_some() {
            bail!(
                "shard {index}/{total} appears more than once ({})",
                path.display()
            );
        }
        Ok(())
    }

    /// Fails on a missing index. Skipped when an input recorded no spec: it
    /// may be the shard that looks missing.
    fn finish(&self) -> Result<()> {
        let Some(total) = self.total.filter(|_| self.untagged == 0) else {
            return Ok(());
        };
        let missing: Vec<String> = (1..=total)
            .filter(|i| !self.seen.contains(i))
            .map(|i| format!("{i}/{total}"))
            .collect();
        if !missing.is_empty() {
            bail!(
                "missing shard report(s): {}. The merged score would cover only part \
                 of the mutant universe.",
                missing.join(", ")
            );
        }
        Ok(())
    }
}

/// Gates on the merged report, beyond the shard checks.
#[derive(Default)]
pub(super) struct MergeGates {
    /// `--expect-shards`: the exact number of shards the inputs must cover.
    pub expect_shards: Option<u32>,
    /// `--max-errored`: fail when more mutants than this errored.
    pub max_errored: Option<usize>,
    /// `--require-complete`: fail when a mutant is still `time-budget`
    /// skipped, so the score would cover only part of the universe.
    pub require_complete: bool,
}

pub(super) fn merge_reports(
    inputs: &[PathBuf],
    sinks: &ReportSinks,
    history: Option<&PathBuf>,
    config_hash: Option<String>,
    project_root: &Path,
    gates: &MergeGates,
) -> Result<()> {
    let merged = match group_by_project(inputs)? {
        None => merge_group(inputs, gates.expect_shards)?,
        Some(groups) => aggregate(groups, gates.expect_shards)?,
    };
    let config_hash = config_hash.or_else(|| merged.config_hash.clone());

    // merge builds no Config: read the thresholds from the project's config,
    // only when they're used.
    let thresholds = match sinks.stryker {
        Some(_) => crate::config::LoadedConfig::load(project_root)?
            .file
            .stryker_thresholds
            .unwrap_or_default()
            .validated()?,
        None => Default::default(),
    };
    sinks.write_all(&merged, project_root, thresholds)?;
    if !sinks.any() && history.is_none() {
        // Nothing requested → print JSON to stdout so the command is useful by default.
        merged.print(ReportFormat::Json);
    }

    // Gates run after the reports are written, so a failed merge still leaves
    // them to inspect, but before the history entry, so it's never recorded.
    let unresolved = merged.outcomes.iter().filter(|o| is_unresolved(o)).count();
    if unresolved > 0 {
        let hint = "re-run them with `fermut run --mutants-from <merged report>` and merge again";
        if gates.require_complete {
            bail!(
                "{unresolved} mutant(s) were never tested (a shard hit --max-time) \
                 (--require-complete): {hint}"
            );
        }
        tracing::warn!(
            "{unresolved} mutant(s) were never tested (a shard hit --max-time) and are left \
             out of the score; {hint}"
        );
    }
    let errored = merged.counts().errored;
    if let Some(max) = gates.max_errored.filter(|&max| errored > max) {
        bail!(
            "{errored} mutant(s) errored (--max-errored {max}): the merged score is untrustworthy"
        );
    }
    if history.is_some() && merged.is_scoreless() {
        bail!(
            "no mutant was scored, so the score is N/A, not 100%. Refusing to write a \
             history entry that would record a vacuous 100% in the trend."
        );
    }

    // Emit a complete history entry from the merged report. This is what lets a
    // sharded CI run record its trend point WITHOUT harvesting one shard's
    // history line as a template: git sha/branch come from the merge checkout
    // (the same commit the shards ran on), `fermut_version` is stamped
    // automatically, and the counts are the merged full-universe totals.
    // `config_hash` is the one the shards agree on (see `shared_config_hash`)
    // unless the caller overrides it with `--config-hash`.
    if let Some(p) = history {
        let entry = crate::history::HistoryEntry::from_outcomes(
            &merged.outcomes,
            &merged.projects,
            project_root,
            merged.duration_ms,
            config_hash,
        );
        let line = serde_json::to_string(&entry).context("serializing merged history entry")?;
        // Single staged entry, overwrite (not append): re-running merge must not
        // stack duplicate lines in the staging file.
        std::fs::write(p, format!("{line}\n"))
            .with_context(|| format!("writing {}", p.display()))?;
    }
    Ok(())
}

/// Merges one shard set into a report: shard checks, verdict combine, the
/// shared `config_hash`, summed duration.
fn merge_group(inputs: &[PathBuf], expect_shards: Option<u32>) -> Result<Report> {
    let mut shards = ShardCheck {
        expect: expect_shards,
        ..ShardCheck::default()
    };
    // Read + parse lazily so `combine_outcomes` holds only one report's
    // outcomes plus the running map at a time. A sharded report is the whole
    // mutant universe, so eagerly collecting all N would be an N× blow-up.
    let mut hashes = Vec::with_capacity(inputs.len());
    let mut durations = Vec::with_capacity(inputs.len());
    let mut coverage = Vec::with_capacity(inputs.len());
    let mut envs = Vec::with_capacity(inputs.len());
    let mut suppressions = std::collections::BTreeSet::new();
    let reports = inputs.iter().map(|path| -> Result<Vec<MutantOutcome>> {
        let report = crate::report::load(path)?;
        shards.add(path, report.shard)?;
        hashes.push(report.config_hash);
        durations.push(report.duration_ms);
        coverage.push(report.coverage_selection);
        envs.push(report.env);
        // Shards of one run list the same diff: dedupe.
        suppressions.extend(report.suppressions);
        Ok(report.outcomes)
    });
    let outcomes = combine_outcomes(reports)?;
    shards.finish()?;
    let mut merged = Report::new(outcomes);
    merged.config_hash = shared_config_hash(hashes)?;
    // Total work across shards. `None` if any shard predates the field, rather
    // than a sum that silently undercounts.
    merged.duration_ms = durations.into_iter().sum();
    merged.coverage_selection = any_coverage(&coverage);
    // The first shard that recorded one: shards of a run share a setup.
    merged.env = envs.into_iter().flatten().next();
    merged.suppressions = suppressions.into_iter().collect();
    Ok(merged)
}

/// A merged report used coverage if any input did; `None` when no input
/// says either way.
fn any_coverage(inputs: &[Option<bool>]) -> Option<bool> {
    inputs.iter().flatten().copied().reduce(|a, b| a || b)
}

/// `(project dir, its input reports)`, in first-seen order.
type Groups = Vec<(String, Vec<PathBuf>)>;

/// Splits `DIR=PATH` inputs into per-project groups, in first-seen order.
/// `None` when no input has a prefix: a plain shard merge.
fn group_by_project(inputs: &[PathBuf]) -> Result<Option<Groups>> {
    let split: Vec<_> = inputs
        .iter()
        .map(|p| p.to_str().and_then(|s| s.split_once('=')))
        .collect();
    if split.iter().all(Option::is_none) {
        return Ok(None);
    }
    let mut groups: Groups = Vec::new();
    for (input, parts) in inputs.iter().zip(split) {
        let Some((dir, path)) = parts else {
            bail!(
                "{} has no `DIR=` prefix, but other inputs do. Prefix every input to \
                 aggregate projects.",
                input.display()
            );
        };
        let dir = dir.trim_end_matches('/');
        let p = Path::new(dir);
        if dir.is_empty() || p.has_root() || p.components().any(|c| c == Component::ParentDir) {
            bail!("project dir {dir:?} must be a non-empty repo-relative path without `..`");
        }
        match groups.iter_mut().find(|(d, _)| d == dir) {
            Some((_, paths)) => paths.push(path.into()),
            None => groups.push((dir.to_string(), vec![path.into()])),
        }
    }
    for (a, _) in &groups {
        if let Some((b, _)) = groups
            .iter()
            .find(|(b, _)| b != a && Path::new(b).starts_with(a))
        {
            bail!("project {b} is nested inside project {a}: their mutants would count twice");
        }
    }
    Ok(Some(groups))
}

/// Pools per-project merges into one report. Each project merges on its own
/// (so shard checks and the config agreement stay per project), then its
/// mutants are rebased under `DIR/` so ids from different projects never
/// collide. The pooled counts are the scored-weighted score.
fn aggregate(groups: Groups, expect_shards: Option<u32>) -> Result<Report> {
    let mut outcomes = Vec::new();
    let mut projects = Vec::with_capacity(groups.len());
    let mut durations = Vec::with_capacity(groups.len());
    let mut coverage = Vec::with_capacity(groups.len());
    let mut env = None;
    let mut suppressions = std::collections::BTreeSet::new();
    for (dir, paths) in groups {
        let report =
            merge_group(&paths, expect_shards).with_context(|| format!("project {dir}"))?;
        let counts = report.counts();
        // The vacuous-100% bug one level down: a scoreless project would vanish
        // inside the pooled score.
        if counts.scored() == 0 {
            bail!("project {dir} scored no mutant: its score is N/A, not 100%");
        }
        for mut o in report.outcomes {
            let m = Arc::make_mut(o.mutant_mut());
            let file = repo_relative(&m.file, &dir).with_context(|| {
                format!(
                    "project {dir}: mutant file {} is not under it",
                    m.file.display()
                )
            })?;
            // Ids and keys start with the file path; swap it so they match the file.
            let old = m.file.display().to_string();
            // `/` on every OS: ids are compared across platforms.
            let new = file.display().to_string().replace('\\', "/");
            let rebase = |id: &str| match id.strip_prefix(&old) {
                Some(rest) => format!("{new}{rest}"),
                None => format!("{dir}/{id}"),
            };
            m.id = rebase(&m.id);
            if !m.key.is_empty() {
                m.key = rebase(&m.key);
            }
            m.file = file;
            outcomes.push(o);
        }
        durations.push(report.duration_ms);
        coverage.push(report.coverage_selection);
        if env.is_none() {
            env = report.env;
        }
        // Paths are from the repository top, so projects of one diff agree.
        suppressions.extend(report.suppressions);
        projects.push(ProjectSummary {
            dir,
            config_hash: report.config_hash,
            counts,
        });
    }
    projects.sort_by(|a, b| {
        a.counts
            .mutation_score()
            .total_cmp(&b.counts.mutation_score())
            .then_with(|| a.dir.cmp(&b.dir))
    });
    let mut merged = Report::new(outcomes);
    merged.config_hash = aggregate_hash(&projects);
    merged.duration_ms = durations.into_iter().sum();
    merged.coverage_selection = any_coverage(&coverage);
    merged.env = env;
    merged.suppressions = suppressions.into_iter().collect();
    merged.projects = projects;
    Ok(merged)
}

/// `file` re-rooted at the repo, starting at project `dir`. Mutant paths are
/// absolute (`/ci/checkout/packages/a/src/x.py`), so the repo root is where
/// `dir`'s components first appear; a relative path is project-relative.
/// `None` when an absolute path doesn't contain `dir`.
fn repo_relative(file: &Path, dir: &str) -> Option<PathBuf> {
    // `has_root`, not `is_absolute`: `/ci/x.py` has no drive on Windows.
    if !file.has_root() {
        return Some(Path::new(dir).join(file));
    }
    let parts: Vec<Component> = file.components().collect();
    let want: Vec<Component> = Path::new(dir).components().collect();
    let i = parts.windows(want.len()).position(|w| w == want)?;
    Some(parts[i..].iter().collect())
}

/// Hash over the sorted `(dir, config_hash)` pairs: changes when any project's
/// config changes or a project is added or removed, so the aggregate trend
/// re-baselines instead of reading a different universe as a regression.
/// `None` when any project predates `config_hash`.
fn aggregate_hash(projects: &[ProjectSummary]) -> Option<String> {
    let mut pairs = projects
        .iter()
        .map(|p| Some((p.dir.as_str(), p.config_hash.as_deref()?)))
        .collect::<Option<Vec<_>>>()?;
    pairs.sort_unstable();
    let mut h = Sha256::new();
    h.update(b"agg-v1");
    for (dir, hash) in pairs {
        // NUL can't appear in a command-line path: unambiguous separator.
        h.update(format!("\0{dir}\0{hash}"));
    }
    Some(hex::encode(h.finalize()))
}

/// The `config_hash` every input report carries, ignoring `--shard` (see
/// [`Report::config_hash`]). Shards that disagree ran different configs, so
/// their union is not one run and merging it would record a meaningless score.
/// `None` when any input predates the field.
fn shared_config_hash(hashes: Vec<Option<String>>) -> Result<Option<String>> {
    let Some(hashes) = hashes.into_iter().collect::<Option<Vec<_>>>() else {
        return Ok(None);
    };
    if let Some(other) = hashes.iter().find(|h| **h != hashes[0]) {
        bail!(
            "input reports were produced with different configs (config_hash {} vs {other}). \
             Every shard must run with the same flags and fermut.toml; re-run the odd one out.",
            hashes[0]
        );
    }
    Ok(hashes.into_iter().next())
}

/// Combine per-report outcome lists into one, in first-seen id order.
///
/// The rule that fixes sharded merges: a real verdict always wins over a
/// `Skipped { filter: "shard" }` placeholder, regardless of input order. Two
/// *different* real outcomes for one id are a conflict (disjoint shards cannot
/// produce it) and error out; identical ones are an idempotent re-merge. Any
/// placeholder still standing at the end means a shard is missing, which also
/// errors — scoring a partial universe as if whole is the failure mode this
/// guards against.
///
/// This is stricter than the old last-write-wins merge on purpose: overlapping
/// or non-shard inputs whose verdicts disagree can no longer be silently
/// collapsed — they must be resolved by the caller.
///
/// Takes a fallible iterator so callers can read+parse each report lazily; only
/// one report's outcomes are live at a time alongside the running map.
fn combine_outcomes(
    reports: impl IntoIterator<Item = Result<Vec<MutantOutcome>>>,
) -> Result<Vec<MutantOutcome>> {
    let mut by_id: HashMap<String, MutantOutcome> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut report_count = 0usize;
    for outcomes in reports {
        let outcomes = outcomes?;
        report_count += 1;
        for outcome in outcomes {
            let Some(existing) = by_id.get_mut(&outcome.mutant().id) else {
                // First sighting of this id — record it and its order slot.
                let id = outcome.mutant().id.clone();
                order.push(id.clone());
                by_id.insert(id, outcome);
                continue;
            };
            match rank(existing).cmp(&rank(&outcome)) {
                // An incoming placeholder must never overwrite what a prior
                // shard already produced — this is the bug.
                std::cmp::Ordering::Greater => {}
                // Upgrade a placeholder (or a budget skip) to the better outcome.
                std::cmp::Ordering::Less => *existing = outcome,
                // Same unresolved rank: keep the first.
                std::cmp::Ordering::Equal if rank(existing) < 2 => {}
                // Two real outcomes for one id: the same verdict is an
                // idempotent re-merge; a differing verdict — including same
                // status with a different skip filter or error message — is a
                // genuine conflict and must not be silently resolved.
                std::cmp::Ordering::Equal => {
                    if !same_verdict(existing, &outcome) {
                        bail!(
                            "conflicting verdicts for mutant {:?}: {} vs {}. \
                             Shard reports must cover disjoint mutant sets; overlapping or \
                             non-shard inputs cannot be merged unambiguously. If every input \
                             is a different shard of one `fermut run --shard i/n` config, \
                             fermut split them wrongly: please report it at {}",
                            outcome.mutant().id,
                            existing.status_label(),
                            outcome.status_label(),
                            crate::ISSUES_URL,
                        );
                    }
                }
            }
        }
    }

    let outcomes: Vec<MutantOutcome> = order
        .into_iter()
        .filter_map(|id| by_id.remove(&id))
        .collect();

    // A surviving placeholder means no input ever supplied a real verdict for
    // that mutant — a shard is missing. Folds the union-completeness check the
    // CI reimplements in jq into `fermut merge` itself.
    let residual = outcomes.iter().filter(|o| is_shard_placeholder(o)).count();
    if residual > 0 {
        bail!(
            "{residual} mutant(s) remain shard-skipped after merging {report_count} report(s): no \
             input supplied a real verdict for them, so a shard is missing. The merged score would \
             cover only part of the mutant universe. Include every shard's report and re-run. \
             If every shard's report is already included, fermut split them wrongly: please \
             report it at {}",
            crate::ISSUES_URL
        );
    }

    Ok(outcomes)
}

#[cfg(test)]
mod tests;

#[derive(clap::Args, Debug)]
pub(crate) struct MergeArgs {
    /// Input JSON reports to combine. At least one required. Prefix each
    /// with `DIR=` (repo-relative project root) to aggregate several
    /// projects into one pooled report with a per-project breakdown.
    #[arg(required = true, num_args = 1..)]
    pub(crate) inputs: Vec<std::path::PathBuf>,

    /// Write the combined JSON report here. Otherwise prints to stdout.
    #[arg(long)]
    pub(crate) json: Option<std::path::PathBuf>,

    /// Also write a JUnit XML report.
    #[arg(long)]
    pub(crate) junit: Option<std::path::PathBuf>,

    /// Also write an HTML report.
    #[arg(long)]
    pub(crate) html: Option<std::path::PathBuf>,

    /// Also write a Markdown report.
    #[arg(long)]
    pub(crate) markdown: Option<std::path::PathBuf>,

    /// Also write a Stryker `mutation-testing-elements` JSON report (schema
    /// 2), viewable in any mutation-testing-elements viewer. Embeds the full
    /// source of every mutated file.
    #[arg(long, value_name = "PATH")]
    pub(crate) stryker: Option<std::path::PathBuf>,

    /// Also write a GitLab Code Quality JSON report: survived and errored
    /// mutants as issues for `artifacts:reports:codequality`.
    #[arg(long, value_name = "PATH")]
    pub(crate) codequality: Option<std::path::PathBuf>,

    /// Also write a SARIF 2.1.0 report: survived and errored mutants as
    /// results, for GitHub code scanning and IDE SARIF viewers.
    #[arg(long, value_name = "PATH")]
    pub(crate) sarif: Option<std::path::PathBuf>,

    /// Write a single history entry built from the merged report to this
    /// path (overwriting). Git sha/branch are read from the merge checkout
    /// and the fermut version is stamped automatically; the counts are the
    /// merged full-universe totals. Lets a sharded run record its trend
    /// point without harvesting a shard's history line as a template.
    #[arg(long, value_name = "PATH")]
    pub(crate) history: Option<std::path::PathBuf>,

    /// `config_hash` to stamp into the `--history` entry. Defaults to the hash
    /// the shard reports share; pass it only for shards that predate it, e.g.
    /// `$(jq -r .config_hash shard-1-entry.json)`.
    #[arg(long, value_name = "HEX")]
    pub(crate) config_hash: Option<String>,

    /// Project root for git sha/branch discovery in the `--history` entry.
    /// Defaults to the current directory (the merge checkout).
    #[arg(long, value_name = "DIR", default_value = ".")]
    pub(crate) project: std::path::PathBuf,

    /// Require exactly N shards: every input must record its shard (from
    /// `fermut run --shard i/n`), all with total N, each index once. Without
    /// it, merge still refuses mixed shard totals and a missing index.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    pub(crate) expect_shards: Option<u32>,

    /// Fail when more than N mutants errored in the merged report. The
    /// reports are still written; the `--history` entry is not.
    #[arg(long, value_name = "N")]
    pub(crate) max_errored: Option<usize>,

    /// Fail when a mutant is still `skipped/time-budget` (its shard hit
    /// `--max-time` first), so the score would cover only part of the
    /// universe. Re-run those with `fermut run --mutants-from <merged
    /// report>` and merge that report in. The reports are still written; the
    /// `--history` entry is not. Without it merge only warns.
    #[arg(long)]
    pub(crate) require_complete: bool,
}

/// Dispatch handler: nests the output-path flags into a [`ReportSinks`] and
/// runs the shard merge.
pub(crate) fn run(args: MergeArgs) -> Result<()> {
    let MergeArgs {
        inputs,
        json,
        junit,
        html,
        markdown,
        stryker,
        codequality,
        sarif,
        history,
        config_hash,
        project,
        expect_shards,
        max_errored,
        require_complete,
    } = args;
    merge_reports(
        &inputs,
        &ReportSinks {
            json,
            junit,
            html,
            markdown,
            stryker,
            codequality,
            sarif,
        },
        history.as_ref(),
        config_hash,
        &project,
        &MergeGates {
            expect_shards,
            max_errored,
            require_complete,
        },
    )
}
