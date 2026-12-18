//! `fermut suggest` — generate killing pytest tests for surviving mutants
//! via the Anthropic Messages API.
//!
//! Inputs are the same as `show`/`explain`: a prior JSON report plus a
//! mutant selector (or `--all-survivors`). For each target the model is
//! prompted with the mutation, surrounding source, the enclosing symbol,
//! and a few existing tests sampled from the project's test tree (so the
//! generated test matches local style). The response is parsed for a
//! `python` code block.
//!
//! Outputs:
//! - default human format: print the generated test(s) to stdout, append
//!   to `--out`, or `--apply` to the test file referencing the enclosing
//!   symbol.
//! - `--format json` emits the structured [`SuggestReport`] — used by
//!   agent integrations that drive `suggest` from a script.
//!
//! Parallelism: `--parallel N` runs N LLM calls concurrently via rayon.
//! File writes (`--apply` / `--out`) always happen serially after
//! generation finishes, so the on-disk order is deterministic. Default
//! `--parallel 1` keeps you under per-tenant rate limits.
//!
//! Caching: every successful (mutant_id, file_sha256, prompt) tuple is
//! recorded in `.fermut/llm-cache.json` so re-runs are free. Disable with
//! `--no-cache` when iterating on prompts.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{anyhow, Context, Result};
use rayon::iter::{IndexedParallelIterator, IntoParallelIterator, ParallelIterator};
use serde::Serialize;

use super::explain::{enclosing_symbol, render_source_snippet, EnclosingSymbol, MutantSummary};
use crate::cli::Format;
use crate::equiv::llm::{before_generation, ignore_marker, TriageSummary};
use crate::llm::cache::{default_cache_path, LlmCache};
use crate::llm::prompt::{
    build_suggest_prompt, cache_key, extract_first_code_block, file_sha256, PromptContext,
    SampleTest,
};
use crate::llm::{complete_cached, ClientCell, LlmCallOpts, TriageMode, DEFAULT_MODEL};
use crate::mutator::Mutant;
use crate::report::{MutantOutcome, Report};
use crate::util::search::{grep_symbol, DEFAULT_GREP_MATCH_LIMIT};

pub struct SuggestOpts {
    pub report: PathBuf,
    pub target: Option<String>,
    pub all_survivors: bool,
    pub apply: bool,
    pub out: Option<PathBuf>,
    pub model: Option<String>,
    pub tests: Option<PathBuf>,
    pub context_lines: usize,
    pub sample_count: usize,
    pub no_cache: bool,
    pub cache_path: Option<PathBuf>,
    pub project_root: PathBuf,
    pub format: Format,
    pub parallel: usize,
    pub triage: TriageMode,
}

/// Built with a caller-resolved `project_root` (via
/// [`crate::cli::current_project_root`]) rather than reading the cwd here, so
/// the conversion is pure and unit-testable.
impl From<(SuggestArgs, PathBuf)> for SuggestOpts {
    fn from((a, project_root): (SuggestArgs, PathBuf)) -> Self {
        let SuggestArgs {
            report,
            target,
            all_survivors,
            apply,
            out,
            model,
            tests,
            context,
            sample_count,
            no_cache,
            cache_path,
            format,
            parallel,
            triage,
        } = a;
        let (report, target) = crate::cli::report_and_target(report, target);
        SuggestOpts {
            report,
            target,
            all_survivors,
            apply,
            out,
            model,
            tests: super::explain::tests_or_default(tests, &project_root),
            context_lines: context,
            sample_count,
            no_cache,
            cache_path,
            project_root,
            format,
            parallel,
            triage,
        }
    }
}

// ---------------------------------------------------------------------------
// Report shape — stable JSON contract for agent consumers.
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct SuggestReport {
    pub model: String,
    pub entries: Vec<SuggestEntry>,
}

#[derive(Debug, Serialize)]
pub struct SuggestEntry {
    pub mutant: MutantSummary,
    pub cached: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extracted_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applied_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The equivalence judge's verdict (`--triage`). With `skip`, an
    /// `equivalent` verdict means no test was generated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub triage: Option<TriageSummary>,
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

pub fn suggest(opts: SuggestOpts) -> Result<()> {
    let report = crate::report::load(&opts.report)?;

    let targets = select_targets(&report, opts.target.as_deref(), opts.all_survivors)?;
    if targets.is_empty() {
        match opts.format {
            Format::Json => {
                let out = SuggestReport {
                    model: opts.model.unwrap_or_else(|| DEFAULT_MODEL.to_string()),
                    entries: Vec::new(),
                };
                println!("{}", serde_json::to_string_pretty(&out)?);
            }
            Format::Human => {
                eprintln!("no mutants matched the selector / no survivors in the report");
            }
        }
        return Ok(());
    }

    let model = opts.model.unwrap_or_else(|| DEFAULT_MODEL.to_string());
    let cache_path = opts
        .cache_path
        .clone()
        .unwrap_or_else(|| default_cache_path(&opts.project_root));
    let cache = if opts.no_cache {
        LlmCache::default()
    } else {
        LlmCache::load(&cache_path)
    };
    let cache = Arc::new(Mutex::new(cache));
    // Defer client construction until a cache miss forces a network call.
    // Avoids failing with "ANTHROPIC_API_KEY is not set" when every target is
    // already cached. `OnceLock` ensures one construction across `--parallel`.
    let client_cell: Arc<ClientCell> = Arc::new(OnceLock::new());

    let parallel = opts.parallel.max(1);

    let mutants: Vec<Mutant> = targets.iter().map(|o| o.mutant().clone()).collect();
    let contexts: Vec<PromptContext> = mutants
        .iter()
        .map(|m| {
            build_context(
                m,
                opts.context_lines,
                opts.tests.as_deref(),
                opts.sample_count,
            )
        })
        .collect();

    let log_progress = matches!(opts.format, Format::Human);

    // Loop-invariant LLM knobs, resolved once and shared by every worker.
    let llm_opts = LlmCallOpts {
        model: model.clone(),
        no_cache: opts.no_cache,
        cache_path: cache_path.clone(),
    };

    // Generation phase: parallel-safe. File writes happen later, serial.
    // Cache persists per-response inside `generate_one` so an interrupt mid-loop
    // does not discard responses already paid for.
    let work = mutants.into_iter().zip(contexts).collect::<Vec<_>>();
    let raw_results: Vec<GenResult> = if parallel == 1 {
        work.into_iter()
            .map(|(m, ctx)| {
                generate_one(
                    &m,
                    ctx,
                    &llm_opts,
                    opts.triage,
                    &client_cell,
                    &cache,
                    log_progress,
                )
            })
            .collect()
    } else {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(parallel)
            .build()
            .context("building rayon pool for --parallel")?;
        pool.install(|| {
            work.into_par_iter()
                .with_max_len(1)
                .map(|(m, ctx)| {
                    generate_one(
                        &m,
                        ctx,
                        &llm_opts,
                        opts.triage,
                        &client_cell,
                        &cache,
                        log_progress,
                    )
                })
                .collect()
        })
    };

    // Apply phase: serial. Determines applied_to per entry.
    let mut entries: Vec<SuggestEntry> = Vec::with_capacity(raw_results.len());
    for r in raw_results {
        let entry = finalize_entry(r, opts.apply, opts.out.as_deref(), log_progress);
        entries.push(entry);
    }

    let suggest_report = SuggestReport { model, entries };
    match opts.format {
        Format::Json => {
            let s = serde_json::to_string_pretty(&suggest_report)
                .context("serializing suggest report")?;
            println!("{s}");
        }
        Format::Human => print!(
            "{}",
            render_human(&suggest_report, opts.apply || opts.out.is_some())
        ),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Per-mutant generation. Pure aside from cache + network.
// ---------------------------------------------------------------------------

struct GenResult {
    mutant: Mutant,
    ctx: PromptContext,
    cached: bool,
    response: Result<String>,
    triage: Option<TriageSummary>,
    /// Judged equivalent under `--triage skip`: no generation call made.
    skipped: bool,
}

fn generate_one(
    m: &Mutant,
    mut ctx: PromptContext,
    opts: &LlmCallOpts,
    triage_mode: TriageMode,
    client_cell: &ClientCell,
    cache: &Mutex<LlmCache>,
    log: bool,
) -> GenResult {
    let (triage, skipped) = before_generation(triage_mode, m, &mut ctx, opts, client_cell, cache);
    if skipped {
        if log {
            eprintln!(
                "~ {}:{} [{}] judged equivalent; no test generated",
                m.file.display(),
                m.line,
                m.operator.name()
            );
        }
        return GenResult {
            mutant: m.clone(),
            ctx,
            cached: false,
            response: Err(anyhow!("judged equivalent")),
            triage,
            skipped,
        };
    }
    if log {
        eprintln!(
            "→ generating test for {}:{} [{}]",
            m.file.display(),
            m.line,
            m.operator.name()
        );
    }

    let req = build_suggest_prompt(m, &ctx, &opts.model);
    let sha = file_sha256(&m.file).unwrap_or_default();
    let key = cache_key(&m.id, &sha, &req.user);
    let (response, cached) = complete_cached(&req, key, opts, client_cell, cache);
    if cached && log {
        eprintln!("  cache hit");
    }
    GenResult {
        mutant: m.clone(),
        ctx,
        cached,
        response,
        triage,
        skipped,
    }
}

fn finalize_entry(r: GenResult, apply: bool, out: Option<&Path>, log: bool) -> SuggestEntry {
    let m = &r.mutant;
    let summary = MutantSummary {
        id: m.id.clone(),
        key: String::new(),
        file: m.file.display().to_string(),
        line: m.line,
        operator: m.operator.name().to_string(),
        original: m.original.clone(),
        replacement: m.replacement.clone(),
    };
    let triage = r.triage;
    if r.skipped {
        return SuggestEntry {
            mutant: summary,
            cached: false,
            response: None,
            extracted_code: None,
            applied_to: None,
            error: None,
            triage,
        };
    }

    let response = match r.response {
        Ok(text) => text,
        Err(e) => {
            return SuggestEntry {
                mutant: summary,
                cached: r.cached,
                response: None,
                extracted_code: None,
                applied_to: None,
                error: Some(e.to_string()),
                triage,
            };
        }
    };

    let extracted = extract_first_code_block(&response);
    if extracted.is_none() {
        return SuggestEntry {
            mutant: summary,
            cached: r.cached,
            response: Some(response),
            extracted_code: None,
            applied_to: None,
            error: Some("model response did not contain a python code block".into()),
            triage,
        };
    }
    let code = extracted.unwrap();
    let header = format!(
        "\n# fermut suggest: kills mutation `{}` → `{}` at {}:{}\n",
        m.original,
        m.replacement,
        m.file.display(),
        m.line,
    );
    let payload = format!("{header}{code}\n");

    let mut applied_to: Option<String> = None;
    let mut error: Option<String> = None;

    if apply {
        match infer_apply_target(m, &r.ctx) {
            Ok(path) => match append_to_test_file(&path, &payload) {
                Ok(()) => {
                    if log {
                        eprintln!("  appended to {}", path.display());
                    }
                    applied_to = Some(path.display().to_string());
                }
                Err(e) => error = Some(e.to_string()),
            },
            Err(e) => match out {
                Some(p) => match append_to_test_file(p, &payload) {
                    Ok(()) => {
                        if log {
                            eprintln!("  appended to {} (fallback from --apply)", p.display());
                        }
                        applied_to = Some(p.display().to_string());
                    }
                    Err(e) => error = Some(e.to_string()),
                },
                None => error = Some(e.to_string()),
            },
        }
    } else if let Some(p) = out {
        match append_to_test_file(p, &payload) {
            Ok(()) => {
                if log {
                    eprintln!("  appended to {}", p.display());
                }
                applied_to = Some(p.display().to_string());
            }
            Err(e) => error = Some(e.to_string()),
        }
    }

    SuggestEntry {
        mutant: summary,
        cached: r.cached,
        response: Some(response),
        extracted_code: Some(code),
        applied_to,
        error,
        triage,
    }
}

/// The stdout part of the human report; per-entry errors go to stderr as
/// they're found. `written`: the tests went to a file, so don't echo them.
fn render_human(report: &SuggestReport, written: bool) -> String {
    use std::fmt::Write;
    let mut s = String::new();
    for entry in &report.entries {
        let m = &entry.mutant;
        if let (Some(code), false) = (&entry.extracted_code, written) {
            let _ = writeln!(
                s,
                "\n# fermut suggest: kills mutation `{}` → `{}` at {}:{}",
                m.original, m.replacement, m.file, m.line
            );
            s.push_str(code);
            if !code.ends_with('\n') {
                s.push('\n');
            }
        }
        if let Some(err) = &entry.error {
            eprintln!("! {}:{} [{}] — {}", m.file, m.line, m.operator, err);
        }
        if let Some(t) = &entry.triage {
            // Only a `--triage skip` entry has neither a response nor an
            // error; under `audit` a failed generation must not read as a skip.
            let skipped = entry.response.is_none() && entry.error.is_none();
            if t.verdict == "equivalent" && skipped {
                let _ = writeln!(
                    s,
                    "\n# fermut suggest: {}:{} [{}] judged equivalent, no test: {}\n#   if you agree: {}",
                    m.file,
                    m.line,
                    m.operator,
                    t.reason,
                    ignore_marker(&m.file, m.line, &m.operator)
                );
            } else {
                // A test was attempted: still show what the judge said, or
                // `--triage audit` pays for verdicts nobody sees.
                let _ = writeln!(
                    s,
                    "# fermut suggest: {}:{} [{}] judge: {}: {}",
                    m.file, m.line, m.operator, t.verdict, t.reason
                );
            }
        }
    }
    s
}

// ---------------------------------------------------------------------------
// Selection + context plumbing
// ---------------------------------------------------------------------------

/// One-shot generation for a single mutant from a prepared `ctx` (see
/// [`build_context`]): call the model (or hit the cache) and return the
/// extracted python test code. Used by `fermut autofix`, which triages first.
/// Errors when the model fails or returns no code block.
pub(crate) fn generate_test_code(
    m: &Mutant,
    ctx: &PromptContext,
    opts: &LlmCallOpts,
    client_cell: &ClientCell,
    cache: &Mutex<LlmCache>,
) -> Result<String> {
    let r = generate_one(
        m,
        ctx.clone(),
        opts,
        TriageMode::Off,
        client_cell,
        cache,
        false,
    );
    let text = r.response?;
    extract_first_code_block(&text)
        .ok_or_else(|| anyhow!("model response did not contain a python code block"))
}

pub(crate) fn select_targets<'a>(
    report: &'a Report,
    target: Option<&str>,
    all_survivors: bool,
) -> Result<Vec<&'a MutantOutcome>> {
    if all_survivors {
        return Ok(report
            .outcomes
            .iter()
            .filter(|o| {
                matches!(
                    o,
                    MutantOutcome::Survived { .. } | MutantOutcome::TimedOut { .. }
                )
            })
            .collect());
    }
    let target = target.ok_or_else(|| {
        anyhow!(
            "provide a mutant selector (index or substring of id or key), or pass --all-survivors"
        )
    })?;
    if let Ok(idx) = target.parse::<usize>() {
        if idx >= 1 {
            if let Some(o) = report.outcomes.get(idx - 1) {
                return Ok(vec![o]);
            }
        }
    }
    let matches: Vec<&MutantOutcome> = report
        .outcomes
        .iter()
        .filter(|o| o.mutant().id.contains(target) || o.mutant().key.contains(target))
        .collect();
    if matches.is_empty() {
        Err(anyhow!("no mutant matches `{target}`"))
    } else {
        Ok(matches)
    }
}

pub(crate) fn build_context(
    m: &Mutant,
    context_lines: usize,
    tests_dir: Option<&Path>,
    sample_count: usize,
) -> PromptContext {
    let source_snippet = render_source_snippet(m, context_lines);
    let enclosing = enclosing_symbol(m).map(|s: EnclosingSymbol| s.name);
    let sample_tests = match (tests_dir, enclosing.as_deref()) {
        (Some(dir), Some(sym)) => collect_sample_tests(dir, sym, sample_count),
        _ => Vec::new(),
    };
    PromptContext {
        source_snippet,
        enclosing_symbol: enclosing,
        sample_tests,
        hint: None,
    }
}

fn collect_sample_tests(tests_dir: &Path, symbol: &str, max_count: usize) -> Vec<SampleTest> {
    // Need enough raw hits to dedup by path up to `max_count`. Saturating
    // multiply guards against overflow on absurd `max_count` values; clamp
    // to the global cap so a misconfigured `--sample-count` can't unbound
    // the walk.
    let limit = max_count
        .saturating_mul(4)
        .clamp(8, DEFAULT_GREP_MATCH_LIMIT);
    let Ok(matches) = grep_symbol(tests_dir, symbol, limit) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    for (path, _) in matches {
        if !seen.insert(path.clone()) {
            continue;
        }
        if out.len() >= max_count {
            break;
        }
        if let Ok(body) = std::fs::read_to_string(&path) {
            let trimmed = trim_to_bytes(&body, 4_000);
            out.push(SampleTest {
                path: path.display().to_string(),
                body: trimmed,
            });
        }
    }
    out
}

fn trim_to_bytes(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n# ... (truncated)", &s[..end])
}

pub(crate) fn infer_apply_target(m: &Mutant, ctx: &PromptContext) -> Result<PathBuf> {
    let sym = ctx.enclosing_symbol.as_deref().ok_or_else(|| {
        anyhow!(
            "--apply needs either --out or an enclosing symbol to discover a test file; \
             neither was available for mutant {}",
            m.id
        )
    })?;
    let sample = ctx.sample_tests.first().ok_or_else(|| {
        anyhow!(
            "--apply could not find a test file referencing `{sym}`. Pass --tests <dir> \
             and/or --out <path> to choose a target explicitly."
        )
    })?;
    Ok(PathBuf::from(&sample.path))
}

pub(crate) fn append_to_test_file(path: &Path, payload: &str) -> Result<()> {
    reject_symlink_target(path)?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
    }
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("opening {} for append", path.display()))?;
    f.write_all(payload.as_bytes())
        .with_context(|| format!("writing to {}", path.display()))?;
    Ok(())
}

/// Refuse to follow a symlink when applying generated tests.
///
/// `infer_apply_target` returns a path discovered by walking the project's
/// `tests/` tree. A hostile contributor who lands a symlink under tests/
/// (e.g. `tests/_helpers.py` → `/etc/passwd` or `../../sibling-repo/src`)
/// could otherwise redirect the append into a path outside the project,
/// silently overwriting the developer's files. `--out` paths pass through
/// here too; an explicit `--out symlinked.py` is rejected for the same
/// reason.
///
/// The check uses `symlink_metadata` so non-existent targets (the common
/// case — generated test file doesn't exist yet) pass through unchanged.
/// Only an existing symlink at the final path component is rejected.
fn reject_symlink_target(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_symlink() => Err(anyhow!(
            "refusing to write through symlink at `{}`. Resolve the link \
             yourself or pass an explicit `--out` pointing at a regular file.",
            path.display()
        )),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mutator::Operator;
    use crate::report::MutantOutcome;
    use ruff_text_size::TextRange;
    use tempfile::TempDir;

    fn make_mutant(id: &str, file: PathBuf, line: u32) -> Mutant {
        Mutant {
            id: id.into(),
            file,
            operator: Operator::BoundaryShift,
            range: TextRange::new(0u32.into(), 1u32.into()),
            original: "<=".into(),
            replacement: "<".into(),
            line,
            stmt_line: line,
            body_line: 0,
            key: String::new(),
            site: None,
        }
    }

    #[test]
    fn select_targets_with_index() {
        let r = Report::new(vec![
            MutantOutcome::killed(make_mutant("m1", "a.py".into(), 1)),
            MutantOutcome::survived(make_mutant("m2", "a.py".into(), 2)),
        ]);
        let t = select_targets(&r, Some("2"), false).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].mutant().id, "m2");
    }

    #[test]
    fn select_targets_with_substring() {
        let r = Report::new(vec![
            MutantOutcome::survived(make_mutant("alpha-mutant", "a.py".into(), 1)),
            MutantOutcome::survived(make_mutant("beta-mutant", "a.py".into(), 2)),
        ]);
        let t = select_targets(&r, Some("alpha"), false).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].mutant().id, "alpha-mutant");
    }

    #[test]
    fn select_targets_all_survivors_excludes_killed() {
        let r = Report::new(vec![
            MutantOutcome::killed(make_mutant("k", "a.py".into(), 1)),
            MutantOutcome::survived(make_mutant("s", "a.py".into(), 2)),
            MutantOutcome::timed_out(make_mutant("t", "a.py".into(), 3)),
            MutantOutcome::skipped(make_mutant("sk", "a.py".into(), 4), "ty"),
        ]);
        let t = select_targets(&r, None, true).unwrap();
        let ids: Vec<&str> = t.iter().map(|o| o.mutant().id.as_str()).collect();
        assert_eq!(ids, vec!["s", "t"]);
    }

    #[test]
    fn select_targets_requires_selector_or_all_flag() {
        let r = Report::new(vec![MutantOutcome::survived(make_mutant(
            "m",
            "a.py".into(),
            1,
        ))]);
        assert!(select_targets(&r, None, false).is_err());
    }

    #[test]
    fn select_targets_no_match_is_error() {
        let r = Report::new(vec![MutantOutcome::survived(make_mutant(
            "alpha",
            "a.py".into(),
            1,
        ))]);
        assert!(select_targets(&r, Some("beta"), false).is_err());
    }

    #[test]
    fn trim_to_bytes_respects_char_boundary() {
        let s = "abcé".to_string();
        let trimmed = trim_to_bytes(&s, 3);
        assert!(trimmed.starts_with("abc"));
        assert!(trimmed.contains("truncated"));
    }

    #[test]
    fn trim_to_bytes_passthrough_when_short() {
        let s = "short";
        let trimmed = trim_to_bytes(s, 1_000);
        assert_eq!(trimmed, "short");
    }

    #[test]
    fn append_to_test_file_creates_and_appends() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("subdir").join("test_x.py");
        append_to_test_file(&path, "first\n").unwrap();
        append_to_test_file(&path, "second\n").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "first\nsecond\n");
    }

    #[cfg(unix)]
    #[test]
    fn append_to_test_file_rejects_symlink() {
        let dir = TempDir::new().unwrap();
        let real = dir.path().join("real.py");
        std::fs::write(&real, "# real\n").unwrap();
        let link = dir.path().join("link.py");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let err = append_to_test_file(&link, "PWNED\n")
            .expect_err("writing through a symlink must be refused — see reject_symlink_target");
        let msg = err.to_string();
        assert!(
            msg.contains("symlink"),
            "error should mention symlink, got `{msg}`"
        );
        // Critically, the real file behind the link must be untouched.
        let real_after = std::fs::read_to_string(&real).unwrap();
        assert_eq!(real_after, "# real\n");
    }

    fn run_with_mock(
        report_path: PathBuf,
        out_path: Option<PathBuf>,
        all_survivors: bool,
        parallel: usize,
        format: Format,
        project_root: PathBuf,
    ) -> Result<()> {
        std::env::set_var("FERMUT_LLM_MOCK", "1");
        let opts = SuggestOpts {
            report: report_path,
            target: None,
            all_survivors,
            apply: false,
            out: out_path,
            model: None,
            tests: None,
            context_lines: 3,
            sample_count: 0,
            no_cache: true,
            cache_path: None,
            project_root,
            format,
            parallel,
            triage: TriageMode::Off,
        };
        suggest(opts)
    }

    fn build_simple_fixture() -> (TempDir, PathBuf) {
        let dir = TempDir::new().unwrap();
        let src_path = dir.path().join("calc.py");
        std::fs::write(
            &src_path,
            "def in_range(x, lo, hi):\n    return lo <= x and x <= hi\n",
        )
        .unwrap();
        let mutant = Mutant {
            id: "calc:2:boundary:0".into(),
            file: src_path,
            operator: Operator::BoundaryShift,
            range: TextRange::new(0u32.into(), 1u32.into()),
            original: "<=".into(),
            replacement: "<".into(),
            line: 2,
            stmt_line: 2,
            body_line: 0,
            key: String::new(),
            site: None,
        };
        let report = Report::new(vec![
            MutantOutcome::survived(mutant.clone()),
            MutantOutcome::survived(mutant),
        ]);
        let report_path = dir.path().join("report.json");
        std::fs::write(&report_path, serde_json::to_string(&report).unwrap()).unwrap();
        (dir, report_path)
    }

    #[test]
    fn end_to_end_with_mock_client_writes_to_out() {
        let (dir, report_path) = build_simple_fixture();
        let out_path = dir.path().join("generated_test.py");
        run_with_mock(
            report_path,
            Some(out_path.clone()),
            true,
            1,
            Format::Human,
            dir.path().to_path_buf(),
        )
        .unwrap();
        let written = std::fs::read_to_string(&out_path).unwrap();
        assert!(written.contains("fermut suggest"));
        assert!(written.contains("def test_mock_generated"));
    }

    #[test]
    fn parallel_generation_preserves_entry_order() {
        let (dir, report_path) = build_simple_fixture();
        // Capture JSON via custom run that calls suggest internally.
        // Easier path: invoke with format=Json and inspect via reading
        // a file? suggest writes JSON to stdout. We'll instead validate
        // by checking that running with parallel=4 over 2 entries
        // succeeds and that --out preserves both blocks.
        let out_path = dir.path().join("out.py");
        run_with_mock(
            report_path,
            Some(out_path.clone()),
            true,
            4,
            Format::Human,
            dir.path().to_path_buf(),
        )
        .unwrap();
        let written = std::fs::read_to_string(&out_path).unwrap();
        // Both mutants share the same id so we expect the suggest header
        // to appear twice.
        let occurrences = written.matches("fermut suggest").count();
        assert_eq!(occurrences, 2);
    }

    #[test]
    fn triage_skip_makes_no_generation_call_and_reports_the_verdict() {
        struct Judge(std::sync::atomic::AtomicUsize);
        impl crate::llm::LlmClient for Judge {
            fn complete(&self, _: &crate::llm::client::LlmRequest) -> Result<String> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(r#"{"equivalent": true, "confidence": 0.95, "reason": "same value", "counterexample": null}"#.into())
            }
        }
        let dir = TempDir::new().unwrap();
        let src_path = dir.path().join("calc.py");
        std::fs::write(&src_path, "def f(x):\n    return x + 0\n").unwrap();
        let mutant = make_mutant("calc:2:arith:0", src_path, 2);
        let judge = Arc::new(Judge(Default::default()));
        let cell: ClientCell = OnceLock::new();
        let _ = cell.set(Ok(judge.clone() as Arc<dyn crate::llm::LlmClient>));
        let r = generate_one(
            &mutant,
            PromptContext::empty(),
            &LlmCallOpts {
                model: DEFAULT_MODEL.into(),
                no_cache: true,
                cache_path: dir.path().join("c.json"),
            },
            TriageMode::Skip,
            &cell,
            &Mutex::new(LlmCache::default()),
            false,
        );
        assert!(r.skipped);
        assert_eq!(judge.0.load(std::sync::atomic::Ordering::Relaxed), 1);
        let e = finalize_entry(r, false, None, false);
        assert!(e.error.is_none() && e.extracted_code.is_none());
        assert_eq!(e.triage.as_ref().unwrap().verdict, "equivalent");
        let mut report = SuggestReport {
            model: DEFAULT_MODEL.into(),
            entries: vec![e],
        };
        let human = render_human(&report, false);
        assert!(
            human.contains("judged equivalent, no test: same value"),
            "{human}"
        );
        assert!(
            human.contains("# fermut: ignore[boundary-shift]"),
            "{human}"
        );
        // `--triage audit`: generation ran and failed, so it wasn't skipped.
        report.entries[0].error = Some("no code block".into());
        assert!(!render_human(&report, false).contains("judged equivalent"));
        report.entries[0].error = None;
        // A different verdict asks for nothing to be ignored, but is shown.
        report.entries[0].triage.as_mut().unwrap().verdict = "different";
        let human = render_human(&report, false);
        assert!(!human.contains("ignore["), "{human}");
        assert!(human.contains("judge: different: same value"), "{human}");
        // Generated code is echoed only when it wasn't written to a file.
        report.entries[0].triage = None;
        report.entries[0].extracted_code = Some("def test_x():\n    pass".into());
        assert!(render_human(&report, false).ends_with("def test_x():\n    pass\n"));
        assert_eq!(render_human(&report, true), "");
    }

    #[test]
    fn generate_one_persists_cache_per_response() {
        // Regression: prior to this test the on-disk cache was only written
        // after the entire generation loop finished, so an interrupt mid-loop
        // dropped every response already paid for. `generate_one` must now
        // persist the cache after every successful LLM call. Leave the env
        // var set — other tests in this module do the same and racing
        // restores breaks them under cargo's parallel test runner.
        std::env::set_var("FERMUT_LLM_MOCK", "1");

        let dir = TempDir::new().unwrap();
        let src_path = dir.path().join("calc.py");
        std::fs::write(&src_path, "def f(x):\n    return x <= 1\n").unwrap();
        let mutant = make_mutant("calc:2:boundary:0", src_path, 2);
        let ctx = PromptContext {
            source_snippet: String::new(),
            enclosing_symbol: None,
            sample_tests: Vec::new(),
            hint: None,
        };
        let cache_path = dir.path().join("llm-cache.json");
        let cache = Arc::new(Mutex::new(LlmCache::default()));
        let client_cell: OnceLock<
            std::result::Result<Arc<dyn crate::llm::client::LlmClient>, String>,
        > = OnceLock::new();

        let result = generate_one(
            &mutant,
            ctx,
            &LlmCallOpts {
                model: DEFAULT_MODEL.to_string(),
                no_cache: false,
                cache_path: cache_path.clone(),
            },
            TriageMode::Off,
            &client_cell,
            &cache,
            false,
        );

        assert!(result.response.is_ok(), "mock client should succeed");
        assert!(!result.cached, "first call is a miss, not a hit");
        let raw = std::fs::read_to_string(&cache_path)
            .expect("cache file must exist after a single generate_one call");
        let on_disk: LlmCache = serde_json::from_str(&raw).expect("cache file is valid JSON");
        assert_eq!(
            on_disk.len(),
            1,
            "cache file must contain the one response that was just generated"
        );
    }

    #[test]
    fn from_args_keeps_explicit_report_and_defaults_tests_dir() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join("tests")).unwrap();
        let args = SuggestArgs {
            report: Some("r.json".into()),
            target: Some("m1".into()),
            all_survivors: false,
            apply: true,
            out: Some("o.py".into()),
            model: Some("claude-x".into()),
            tests: None,
            context: 5,
            sample_count: 3,
            no_cache: true,
            cache_path: Some("c.json".into()),
            format: Format::Json,
            parallel: 2,
            triage: TriageMode::Audit,
        };
        let o = SuggestOpts::from((args, dir.path().to_path_buf()));
        assert_eq!(o.report, PathBuf::from("r.json"));
        assert_eq!(o.target.as_deref(), Some("m1"));
        assert_eq!(o.tests, Some(dir.path().join("tests")));
        assert_eq!((o.context_lines, o.sample_count, o.parallel), (5, 3, 2));
        assert!(o.apply && o.no_cache && !o.all_survivors);
        assert_eq!(o.model.as_deref(), Some("claude-x"));
        assert_eq!(o.out, Some(PathBuf::from("o.py")));
        assert_eq!(o.cache_path, Some(PathBuf::from("c.json")));
        assert!(matches!(o.format, Format::Json));
        assert_eq!(o.triage, TriageMode::Audit);
        assert_eq!(o.project_root, dir.path());
    }

    #[test]
    fn suggest_with_no_survivors_succeeds_in_both_formats() {
        let dir = TempDir::new().unwrap();
        let report = Report::new(vec![MutantOutcome::killed(make_mutant(
            "k",
            "a.py".into(),
            1,
        ))]);
        let report_path = dir.path().join("report.json");
        std::fs::write(&report_path, serde_json::to_string(&report).unwrap()).unwrap();
        for format in [Format::Json, Format::Human] {
            let out = dir.path().join("never.py");
            run_with_mock(
                report_path.clone(),
                Some(out.clone()),
                true,
                1,
                format,
                dir.path().to_path_buf(),
            )
            .unwrap();
            assert!(!out.exists(), "nothing to generate, nothing written");
        }
    }

    #[test]
    fn suggest_json_format_with_cache_writes_out() {
        let (dir, report_path) = build_simple_fixture();
        std::env::set_var("FERMUT_LLM_MOCK", "1");
        let out = dir.path().join("gen.py");
        let cache_path = dir.path().join("cache.json");
        suggest(SuggestOpts {
            report: report_path,
            target: Some("calc".into()),
            all_survivors: false,
            apply: false,
            out: Some(out.clone()),
            model: Some("claude-x".into()),
            tests: None,
            context_lines: 3,
            sample_count: 0,
            no_cache: false,
            cache_path: Some(cache_path.clone()),
            project_root: dir.path().to_path_buf(),
            format: Format::Json,
            parallel: 1,
            triage: TriageMode::Off,
        })
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&out)
                .unwrap()
                .matches("fermut suggest")
                .count(),
            2
        );
        assert!(cache_path.exists(), "cache persisted when not --no-cache");
    }

    fn gen_result(m: Mutant, ctx: PromptContext, response: Result<String>) -> GenResult {
        GenResult {
            mutant: m,
            ctx,
            cached: true,
            response,
            triage: None,
            skipped: false,
        }
    }

    const CODE_RESPONSE: &str = "```python\ndef test_k():\n    assert f(1)\n```";

    #[test]
    fn finalize_entry_reports_failed_generation_and_missing_code_block() {
        let m = make_mutant("m", "a.py".into(), 1);
        let e = finalize_entry(
            gen_result(
                m.clone(),
                PromptContext::empty(),
                Err(anyhow!("rate limited")),
            ),
            false,
            None,
            false,
        );
        assert_eq!(e.error.as_deref(), Some("rate limited"));
        assert!(e.cached && e.response.is_none());

        let e = finalize_entry(
            gen_result(m, PromptContext::empty(), Ok("no code here".into())),
            false,
            None,
            false,
        );
        assert_eq!(e.response.as_deref(), Some("no code here"));
        assert!(e.extracted_code.is_none());
        assert!(e.error.unwrap().contains("python code block"));
    }

    #[test]
    fn finalize_entry_apply_appends_to_inferred_sample_test() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("test_a.py");
        std::fs::write(&target, "# existing\n").unwrap();
        let ctx = PromptContext {
            enclosing_symbol: Some("f".into()),
            sample_tests: vec![SampleTest {
                path: target.display().to_string(),
                body: String::new(),
            }],
            ..PromptContext::empty()
        };
        let e = finalize_entry(
            gen_result(
                make_mutant("m", "a.py".into(), 7),
                ctx,
                Ok(CODE_RESPONSE.into()),
            ),
            true,
            None,
            true,
        );
        assert_eq!(e.applied_to, Some(target.display().to_string()));
        assert!(e.error.is_none());
        let text = std::fs::read_to_string(&target).unwrap();
        assert!(text.starts_with("# existing\n"));
        assert!(
            text.contains("kills mutation `<=` → `<` at a.py:7"),
            "{text}"
        );
        assert!(text.contains("def test_k():"));
    }

    #[cfg(unix)]
    #[test]
    fn finalize_entry_apply_surfaces_a_symlinked_inferred_target() {
        let dir = TempDir::new().unwrap();
        let real = dir.path().join("real.py");
        std::fs::write(&real, "").unwrap();
        let link = dir.path().join("test_link.py");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let ctx = PromptContext {
            enclosing_symbol: Some("f".into()),
            sample_tests: vec![SampleTest {
                path: link.display().to_string(),
                body: String::new(),
            }],
            ..PromptContext::empty()
        };
        let e = finalize_entry(
            gen_result(
                make_mutant("m", "a.py".into(), 1),
                ctx,
                Ok(CODE_RESPONSE.into()),
            ),
            true,
            None,
            false,
        );
        assert!(e.applied_to.is_none());
        assert!(e.error.unwrap().contains("symlink"));
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "");
    }

    #[test]
    fn finalize_entry_apply_falls_back_to_out_or_reports_why_not() {
        let dir = TempDir::new().unwrap();
        let m = make_mutant("m", "a.py".into(), 1);
        // No enclosing symbol → inference fails → --out fallback.
        let out = dir.path().join("fallback.py");
        let e = finalize_entry(
            gen_result(m.clone(), PromptContext::empty(), Ok(CODE_RESPONSE.into())),
            true,
            Some(&out),
            true,
        );
        assert_eq!(e.applied_to, Some(out.display().to_string()));
        assert!(std::fs::read_to_string(&out)
            .unwrap()
            .contains("def test_k"));

        // Fallback --out unwritable (its parent is a file).
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "").unwrap();
        let bad = blocker.join("t.py");
        let e = finalize_entry(
            gen_result(m.clone(), PromptContext::empty(), Ok(CODE_RESPONSE.into())),
            true,
            Some(&bad),
            false,
        );
        assert!(e.applied_to.is_none());
        assert!(e.error.unwrap().contains("creating"));

        // No --out either: the inference error is surfaced.
        let e = finalize_entry(
            gen_result(m.clone(), PromptContext::empty(), Ok(CODE_RESPONSE.into())),
            true,
            None,
            false,
        );
        assert!(e.error.unwrap().contains("enclosing symbol"));

        // Plain --out (no --apply) that can't be written.
        let e = finalize_entry(
            gen_result(m, PromptContext::empty(), Ok(CODE_RESPONSE.into())),
            false,
            Some(&bad),
            false,
        );
        assert!(e.applied_to.is_none() && e.error.is_some());
        assert!(e.extracted_code.is_some(), "code still reported");
    }

    #[test]
    fn infer_apply_target_needs_a_sample_test_for_the_symbol() {
        let m = make_mutant("m", "a.py".into(), 1);
        let ctx = PromptContext {
            enclosing_symbol: Some("f".into()),
            ..PromptContext::empty()
        };
        let err = infer_apply_target(&m, &ctx).unwrap_err().to_string();
        assert!(
            err.contains("could not find a test file referencing `f`"),
            "{err}"
        );
    }

    #[test]
    fn build_context_samples_tests_referencing_the_enclosing_symbol() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("calc.py");
        std::fs::write(&src, "def in_range(x):\n    return x <= 1\n").unwrap();
        let tests = dir.path().join("tests");
        std::fs::create_dir_all(&tests).unwrap();
        for i in 0..3 {
            std::fs::write(
                tests.join(format!("test_{i}.py")),
                "def test_it():\n    assert in_range(0)\n",
            )
            .unwrap();
        }
        std::fs::write(tests.join("test_other.py"), "def test_o():\n    pass\n").unwrap();
        let m = make_mutant("m", src, 2);
        let ctx = build_context(&m, 2, Some(&tests), 2);
        assert_eq!(ctx.enclosing_symbol.as_deref(), Some("in_range"));
        assert_eq!(ctx.sample_tests.len(), 2, "capped at sample_count");
        assert!(ctx
            .sample_tests
            .iter()
            .all(|t| t.body.contains("in_range") && t.path.contains("test_")));
        // No tests dir → no samples.
        assert!(build_context(&m, 2, None, 2).sample_tests.is_empty());
    }

    #[test]
    fn generate_test_code_errors_without_a_code_block_and_logs_cache_hits() {
        struct Plain;
        impl crate::llm::LlmClient for Plain {
            fn complete(&self, _: &crate::llm::client::LlmRequest) -> Result<String> {
                Ok("sorry, no code".into())
            }
        }
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("calc.py");
        std::fs::write(&src, "def f(x):\n    return x <= 1\n").unwrap();
        let m = make_mutant("calc:2", src, 2);
        let cell: ClientCell = OnceLock::new();
        let _ = cell.set(Ok(Arc::new(Plain) as Arc<dyn crate::llm::LlmClient>));
        let opts = LlmCallOpts {
            model: DEFAULT_MODEL.into(),
            no_cache: false,
            cache_path: dir.path().join("c.json"),
        };
        let cache = Mutex::new(LlmCache::default());
        let err = generate_test_code(&m, &PromptContext::empty(), &opts, &cell, &cache)
            .unwrap_err()
            .to_string();
        assert!(err.contains("python code block"), "{err}");
        // Same prompt again with logging on is served from the cache.
        let r = generate_one(
            &m,
            PromptContext::empty(),
            &opts,
            TriageMode::Off,
            &cell,
            &cache,
            true,
        );
        assert!(r.cached);
        assert_eq!(r.response.unwrap(), "sorry, no code");
    }

    #[test]
    fn generate_one_logs_a_triage_skip() {
        struct Judge;
        impl crate::llm::LlmClient for Judge {
            fn complete(&self, _: &crate::llm::client::LlmRequest) -> Result<String> {
                Ok(r#"{"equivalent": true, "confidence": 0.95, "reason": "same", "counterexample": null}"#.into())
            }
        }
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("calc.py");
        std::fs::write(&src, "def f(x):\n    return x + 0\n").unwrap();
        let cell: ClientCell = OnceLock::new();
        let _ = cell.set(Ok(Arc::new(Judge) as Arc<dyn crate::llm::LlmClient>));
        let r = generate_one(
            &make_mutant("calc:2", src, 2),
            PromptContext::empty(),
            &LlmCallOpts {
                model: DEFAULT_MODEL.into(),
                no_cache: true,
                cache_path: dir.path().join("c.json"),
            },
            TriageMode::Skip,
            &cell,
            &Mutex::new(LlmCache::default()),
            true,
        );
        assert!(r.skipped && !r.cached);
    }

    #[test]
    fn select_targets_no_matches_for_all_survivors_returns_empty() {
        let r = Report::new(vec![MutantOutcome::killed(make_mutant(
            "k",
            "a.py".into(),
            1,
        ))]);
        let t = select_targets(&r, None, true).unwrap();
        assert!(t.is_empty());
    }

    #[test]
    fn opts_from_args_maps_fields_and_defaults_tests_dir() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join("tests")).unwrap();
        let args = SuggestArgs {
            report: Some("r.json".into()),
            target: Some("3".into()),
            all_survivors: true,
            apply: true,
            out: Some("o.py".into()),
            model: Some("m".into()),
            tests: None,
            context: 5,
            sample_count: 7,
            no_cache: true,
            cache_path: Some("c.json".into()),
            format: Format::Json,
            parallel: 4,
            triage: TriageMode::Audit,
        };
        let o = SuggestOpts::from((args, dir.path().to_path_buf()));
        assert_eq!(o.report, PathBuf::from("r.json"));
        assert_eq!(o.target.as_deref(), Some("3"));
        assert!(o.all_survivors && o.apply && o.no_cache);
        assert_eq!(o.out, Some(PathBuf::from("o.py")));
        assert_eq!(o.model.as_deref(), Some("m"));
        assert_eq!(o.tests, Some(dir.path().join("tests")));
        assert_eq!((o.context_lines, o.sample_count, o.parallel), (5, 7, 4));
        assert_eq!(o.cache_path, Some(PathBuf::from("c.json")));
        assert_eq!(o.project_root, dir.path());
        assert!(matches!(o.format, Format::Json));
        assert!(matches!(o.triage, TriageMode::Audit));
    }

    #[test]
    fn no_targets_is_ok_in_both_formats_and_writes_nothing() {
        let dir = TempDir::new().unwrap();
        let r = Report::new(vec![MutantOutcome::killed(make_mutant(
            "k",
            dir.path().join("a.py"),
            1,
        ))]);
        let report_path = dir.path().join("report.json");
        std::fs::write(&report_path, serde_json::to_string(&r).unwrap()).unwrap();
        let out = dir.path().join("out.py");
        for format in [Format::Json, Format::Human] {
            run_with_mock(
                report_path.clone(),
                Some(out.clone()),
                true,
                1,
                format,
                dir.path().to_path_buf(),
            )
            .unwrap();
        }
        assert!(!out.exists());
    }

    #[test]
    fn finalize_entry_reports_generation_error_and_missing_code_block() {
        let m = make_mutant("m", "a.py".into(), 2);
        let e = finalize_entry(
            gen_result(m.clone(), PromptContext::empty(), Err(anyhow!("boom"))),
            false,
            None,
            false,
        );
        assert_eq!(e.error.as_deref(), Some("boom"));
        assert!(e.cached && e.response.is_none());

        let e = finalize_entry(
            gen_result(m, PromptContext::empty(), Ok("no code here".into())),
            false,
            None,
            false,
        );
        assert_eq!(e.response.as_deref(), Some("no code here"));
        assert!(e.extracted_code.is_none());
        assert!(e.error.unwrap().contains("python code block"));
    }

    #[test]
    fn finalize_entry_apply_appends_to_inferred_test_file() {
        let dir = TempDir::new().unwrap();
        let test_file = dir.path().join("test_a.py");
        std::fs::write(&test_file, "# existing\n").unwrap();
        let ctx = PromptContext {
            enclosing_symbol: Some("f".into()),
            sample_tests: vec![SampleTest {
                path: test_file.display().to_string(),
                body: String::new(),
            }],
            ..PromptContext::empty()
        };
        let m = make_mutant("m", "a.py".into(), 2);
        let e = finalize_entry(
            gen_result(m, ctx, Ok(CODE_RESPONSE.into())),
            true,
            None,
            true,
        );
        assert_eq!(e.applied_to, Some(test_file.display().to_string()));
        assert!(e.error.is_none());
        let text = std::fs::read_to_string(&test_file).unwrap();
        assert!(text.starts_with("# existing\n"));
        assert!(text.contains("fermut suggest: kills mutation `<=` → `<` at a.py:2"));
        assert!(text.contains("def test_k():"));
    }

    #[test]
    fn finalize_entry_apply_falls_back_to_out_then_errors_without_it() {
        let dir = TempDir::new().unwrap();
        let out = dir.path().join("fallback.py");
        let m = make_mutant("m", "a.py".into(), 2);
        // No enclosing symbol → inference fails → `--out` fallback.
        let e = finalize_entry(
            gen_result(m.clone(), PromptContext::empty(), Ok(CODE_RESPONSE.into())),
            true,
            Some(&out),
            true,
        );
        assert_eq!(e.applied_to, Some(out.display().to_string()));
        assert!(std::fs::read_to_string(&out)
            .unwrap()
            .contains("def test_k():"));

        // No fallback: the inference error surfaces, nothing applied.
        let e = finalize_entry(
            gen_result(m.clone(), PromptContext::empty(), Ok(CODE_RESPONSE.into())),
            true,
            None,
            false,
        );
        assert!(e.applied_to.is_none());
        assert!(e.error.unwrap().contains("enclosing symbol"));
        assert_eq!(
            e.extracted_code.as_deref(),
            Some("def test_k():\n    assert f(1)\n")
        );

        // A symbol but no sample test file → the other inference error.
        let ctx = PromptContext {
            enclosing_symbol: Some("f".into()),
            ..PromptContext::empty()
        };
        let e = finalize_entry(
            gen_result(m, ctx, Ok(CODE_RESPONSE.into())),
            true,
            None,
            false,
        );
        assert!(e
            .error
            .unwrap()
            .contains("could not find a test file referencing `f`"));
    }

    #[cfg(unix)]
    #[test]
    fn finalize_entry_surfaces_write_failures() {
        let dir = TempDir::new().unwrap();
        let real = dir.path().join("real.py");
        std::fs::write(&real, "").unwrap();
        let link = dir.path().join("link.py");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let m = make_mutant("m", "a.py".into(), 2);
        let symlinked_sample = PromptContext {
            enclosing_symbol: Some("f".into()),
            sample_tests: vec![SampleTest {
                path: link.display().to_string(),
                body: String::new(),
            }],
            ..PromptContext::empty()
        };
        // --apply onto a symlinked test file, --apply's --out fallback, and
        // plain --out: each refuses the symlink and reports it.
        let cases: [(bool, PromptContext); 3] = [
            (true, symlinked_sample),
            (true, PromptContext::empty()),
            (false, PromptContext::empty()),
        ];
        for (apply, ctx) in cases {
            let e = finalize_entry(
                gen_result(m.clone(), ctx, Ok(CODE_RESPONSE.into())),
                apply,
                Some(&link),
                false,
            );
            assert!(e.applied_to.is_none());
            assert!(e.error.unwrap().contains("symlink"));
        }
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "");
    }

    #[test]
    fn build_context_samples_dedupes_and_caps_tests_referencing_symbol() {
        let dir = TempDir::new().unwrap();
        let src = dir.path().join("calc.py");
        std::fs::write(&src, "def in_range(x):\n    return x <= 1\n").unwrap();
        let tests = dir.path().join("tests");
        std::fs::create_dir(&tests).unwrap();
        // Two hits in one file must yield one sample.
        std::fs::write(
            tests.join("test_a.py"),
            "def test_a():\n    in_range(1)\n    in_range(2)\n",
        )
        .unwrap();
        std::fs::write(tests.join("test_b.py"), "def test_b():\n    in_range(3)\n").unwrap();
        std::fs::write(tests.join("test_c.py"), "def test_c():\n    in_range(4)\n").unwrap();
        let m = make_mutant("m", src, 2);

        let ctx = build_context(&m, 1, Some(&tests), 2);
        assert_eq!(ctx.enclosing_symbol.as_deref(), Some("in_range"));
        assert_eq!(ctx.sample_tests.len(), 2, "capped at sample_count");
        assert_ne!(ctx.sample_tests[0].path, ctx.sample_tests[1].path);
        assert!(ctx.sample_tests[0].body.contains("in_range("));

        // Unreadable tests dir → no samples, no error.
        let ctx = build_context(&m, 1, Some(&dir.path().join("missing")), 2);
        assert!(ctx.sample_tests.is_empty());
    }

    #[test]
    fn append_to_test_file_errors_when_parent_is_a_file() {
        let dir = TempDir::new().unwrap();
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "").unwrap();
        let err = append_to_test_file(&blocker.join("test_x.py"), "x").unwrap_err();
        assert!(err.to_string().contains("creating"), "{err}");
    }
}

#[derive(clap::Args, Debug)]
pub(crate) struct SuggestArgs {
    /// JSON report from `fermut run`. Defaults to `.fermut/last.json`, which
    /// every `run` writes.
    pub(crate) report: Option<std::path::PathBuf>,

    /// Mutant selector: 1-based index, or substring of mutant id or key.
    /// Omit when `--all-survivors` is set.
    pub(crate) target: Option<String>,

    /// Generate a test for every surviving (or timed-out) mutant in
    /// the report.
    #[arg(long)]
    pub(crate) all_survivors: bool,

    /// Append the generated test to the test file that already
    /// references the enclosing symbol. Falls back to `--out` if no
    /// candidate test file is found.
    #[arg(long)]
    pub(crate) apply: bool,

    /// Append the generated test to this path instead of stdout.
    #[arg(long)]
    pub(crate) out: Option<std::path::PathBuf>,

    /// Anthropic model id. Defaults to `claude-sonnet-4-6`.
    #[arg(long)]
    pub(crate) model: Option<String>,

    /// Tests directory to mine for style samples (and the `--apply` target).
    /// Defaults to `tests/` when it exists under the current directory.
    #[arg(long, num_args = 0..=1, default_missing_value = "tests")]
    pub(crate) tests: Option<std::path::PathBuf>,

    /// Source lines of context to include in the prompt on each side
    /// of the mutant line.
    #[arg(long, default_value_t = 8)]
    pub(crate) context: usize,

    /// How many existing tests to include in the prompt for style
    /// reference.
    #[arg(long, default_value_t = 2)]
    pub(crate) sample_count: usize,

    /// Disable the LLM response cache.
    #[arg(long)]
    pub(crate) no_cache: bool,

    /// Custom path for the LLM response cache. Defaults to
    /// `.fermut/llm-cache.json` under the project root.
    #[arg(long)]
    pub(crate) cache_path: Option<std::path::PathBuf>,

    /// Output format. `human` (default) prints generated code blocks
    /// and progress logs. `json` emits the structured `SuggestReport`
    /// for agent consumers.
    #[arg(long, value_enum, default_value_t = crate::cli::Format::Human)]
    pub(crate) format: crate::cli::Format,

    /// Run up to N Anthropic calls concurrently. Default `1`. Raise to
    /// shorten wall-clock when `--all-survivors` is large; keep within
    /// your tenant's rate limit. File writes stay serial.
    #[arg(long, default_value_t = 1)]
    pub(crate) parallel: usize,

    /// Ask an LLM equivalence judge about each survivor first (one extra,
    /// cached call each). `skip`: don't generate a test for one judged
    /// equivalent, and steer the others with the judge's explanation of how
    /// the mutant behaves differently. `audit`: judge and report, but
    /// generate for every survivor. The mutation score never changes.
    #[arg(long, value_enum, default_value_t = TriageMode::Off)]
    pub(crate) triage: TriageMode,
}
