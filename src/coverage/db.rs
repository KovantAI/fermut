//! The one owner of coverage.py's `.coverage` SQLite database: every open,
//! query and write against it lives here. coverage.py v7 schema:
//! `file(id, path)`, `context(id, context)`, `line_bits(file_id, context_id,
//! numbits)`, plus `arc` under branch coverage and `tracer` when a plugin
//! recorded one.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};

use crate::util::rel_to;

/// Open read-only: a plain `open` would silently create an empty DB at a
/// mistyped path.
pub(crate) fn open_read_only(path: &Path) -> Result<Connection> {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening coverage database {}", path.display()))
}

fn open(path: &Path) -> Result<Connection> {
    Connection::open(path).with_context(|| format!("opening coverage database {}", path.display()))
}

/// `context.id -> context` and `file.id -> path` (paths as stored).
type Ids = (HashMap<i64, String>, HashMap<i64, String>);

fn load_ids(conn: &Connection) -> Result<Ids> {
    // context id -> nodeid string (with the `|run|setup|teardown` phase
    // suffix still attached; clean_test_ids strips it later).
    let mut ctx_by_id: HashMap<i64, String> = HashMap::new();
    {
        let mut stmt = conn
            .prepare("SELECT id, context FROM context")
            .context("preparing context query")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
            .context("querying context table")?;
        for row in rows {
            let (id, ctx) = row.context("reading context row")?;
            ctx_by_id.insert(id, ctx);
        }
    }

    // file id -> path string (coverage.py stores these absolute).
    let mut path_by_file: HashMap<i64, String> = HashMap::new();
    {
        let mut stmt = conn
            .prepare("SELECT id, path FROM file")
            .context("preparing file query")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
            .context("querying file table")?;
        for row in rows {
            let (id, p) = row.context("reading file row")?;
            path_by_file.insert(id, p);
        }
    }

    Ok((ctx_by_id, path_by_file))
}

/// Branch arc `(from, to)` → raw contexts that took it.
pub(crate) type ArcContexts = HashMap<(i64, i64), Vec<String>>;

/// Per file path as stored, each branch arc `(from, to)` and the raw
/// contexts that took it. Empty without branch coverage (no `arc` table).
/// Negative endpoints (code-object entry/exit) are kept: an early return is
/// an arc of its own.
pub(crate) fn executed_arcs(path: &Path) -> Result<HashMap<String, ArcContexts>> {
    let conn = open_read_only(path)?;
    let mut per_file: HashMap<String, ArcContexts> = HashMap::new();
    if !has_table(&conn, "arc")? {
        return Ok(per_file);
    }
    let (ctx_by_id, path_by_file) = load_ids(&conn)?;
    let mut stmt = conn
        .prepare("SELECT file_id, context_id, fromno, tono FROM arc")
        .context("preparing arc query")?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })
        .context("querying arc table")?;
    for row in rows {
        let (fid, cid, from, to) = row.context("reading arc row")?;
        let (Some(file), Some(ctx)) = (path_by_file.get(&fid), ctx_by_id.get(&cid)) else {
            continue;
        };
        per_file
            .entry(file.clone())
            .or_default()
            .entry((from, to))
            .or_default()
            .push(ctx.clone());
    }
    Ok(per_file)
}

/// Per file path as stored, each executed line and the raw contexts (pytest
/// node id plus `|run`/`|setup`/... phase) that ran it. Inverts the
/// per-(file, context) `numbits` bitmaps (or branch `arc`s) into the
/// per-(file, line) shape the filter wants. A file coverage.py measured but
/// never saw run is listed with no lines.
pub(crate) fn executed_lines(path: &Path) -> Result<HashMap<String, HashMap<u32, Vec<String>>>> {
    let conn = open_read_only(path)?;
    let (ctx_by_id, path_by_file) = load_ids(&conn)?;

    // Invert line_bits (and, under branch coverage, arc) into
    // file_key -> line -> raw nodeids.
    let mut per_file: HashMap<String, HashMap<u32, Vec<String>>> = path_by_file
        .values()
        .map(|p| (p.clone(), HashMap::new()))
        .collect();
    let mut record = |fid: i64, cid: i64, executed: &mut dyn Iterator<Item = u32>| {
        let Some(file_key) = path_by_file.get(&fid) else {
            return;
        };
        let Some(nodeid) = ctx_by_id.get(&cid) else {
            return;
        };
        let lines = per_file.entry(file_key.clone()).or_default();
        for line in executed {
            lines.entry(line).or_default().push(nodeid.clone());
        }
    };
    {
        let mut stmt = conn
            .prepare("SELECT file_id, context_id, numbits FROM line_bits")
            .context("preparing line_bits query")?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                ))
            })
            .context("querying line_bits table")?;
        for row in rows {
            let (fid, cid, blob) = row.context("reading line_bits row")?;
            record(fid, cid, &mut numbits_to_lines(&blob).into_iter());
        }
    }
    // With `branch = true`, coverage.py records `arc(file_id, context_id,
    // fromno, tono)` instead of `line_bits`. The executed lines are every
    // positive arc endpoint (negative numbers mark code-object entry/exit),
    // which is exactly how coverage.py's own `CoverageData.lines()` derives
    // them. Collapse per (file, context) first: each line is the endpoint
    // of several arcs.
    if has_table(&conn, "arc")? {
        let mut arc_lines: HashMap<(i64, i64), BTreeSet<u32>> = HashMap::new();
        let mut stmt = conn
            .prepare("SELECT file_id, context_id, fromno, tono FROM arc")
            .context("preparing arc query")?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })
            .context("querying arc table")?;
        for row in rows {
            let (fid, cid, from, to) = row.context("reading arc row")?;
            let set = arc_lines.entry((fid, cid)).or_default();
            set.extend(
                [from, to]
                    .into_iter()
                    .filter(|&n| n > 0)
                    .filter_map(|n| u32::try_from(n).ok()),
            );
        }
        for ((fid, cid), lines) in arc_lines {
            record(fid, cid, &mut lines.into_iter());
        }
    }
    Ok(per_file)
}

/// Decode a coverage.py `numbits` bitmap blob into line numbers. Byte `b`
/// bit `i` (LSB-first) set means line number `b * 8 + i` was executed. This
/// is the inverse of coverage.py's `nums_to_numbits`.
fn numbits_to_lines(blob: &[u8]) -> Vec<u32> {
    let mut out = Vec::new();
    for (b, byte) in blob.iter().enumerate() {
        for i in 0..8u32 {
            if byte & (1 << i) != 0 {
                out.push(b as u32 * 8 + i);
            }
        }
    }
    out
}

/// Whether the coverage database has table `name`. coverage.py creates `arc`
/// only for branch coverage and `tracer` only when a plugin recorded one.
pub(crate) fn has_table(conn: &Connection, name: &str) -> Result<bool> {
    conn.query_row(
        "SELECT count(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [name],
        |r| r.get(0),
    )
    .with_context(|| format!("checking for coverage table {name}"))
}

/// Sniff whether a file is a SQLite database by its 16-byte magic header
/// (`SQLite format 3\0`). coverage.py's `.coverage` is SQLite; the
/// `coverage json` export is JSON. We check the header rather than the
/// extension because the DB has no canonical name.
pub(crate) fn is_sqlite(path: &Path) -> Result<bool> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)
        .with_context(|| format!("opening coverage file {}", path.display()))?;
    let mut header = [0u8; 16];
    match f.read(&mut header) {
        Ok(n) => Ok(n >= 16 && &header == b"SQLite format 3\0"),
        Err(e) => Err(e).with_context(|| format!("reading coverage file {}", path.display())),
    }
}

/// Every recorded context string.
pub(crate) fn contexts(db_path: &Path) -> Result<Vec<String>> {
    let conn = open_read_only(db_path)?;
    let mut stmt = conn.prepare("SELECT context FROM context")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    Ok(rows.filter_map(|r| r.ok()).collect())
}

/// How many contexts are pytest node ids (hold `::`). coverage.py always
/// stores the empty default context, and a static `--context=LABEL` is one
/// non-empty label; neither is per-test.
pub(crate) fn per_test_contexts(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT count(*) FROM context WHERE context LIKE '%::%'",
        [],
        |r| r.get(0),
    )
}

/// Distinct test files whose recorded contexts cover any of `source_rels`
/// (base-dir-relative, forward-slash source paths), returned as base-dir-relative
/// paths. This is the DB half of source-aware invalidation: a changed source
/// file's mutants need fresh line→test mapping, which only re-running its
/// covering tests produces.
///
/// A context node id is `<file>::<test>|<phase>`; the file part is the test
/// file to re-run.
pub(crate) fn tests_covering_sources(
    db_path: &Path,
    source_rels: &[String],
) -> Result<Vec<PathBuf>> {
    let test_files: BTreeSet<String> = contexts_covering_sources(db_path, source_rels)?
        .iter()
        .filter_map(|ctx| {
            // `<file>::<test>|<phase>` → `<file>`; also handles a context with
            // no `::` (module-level) by stripping the trailing `|<phase>`.
            let file = ctx
                .split("::")
                .next()
                .unwrap_or(ctx)
                .split('|')
                .next()
                .unwrap_or("")
                .trim_start_matches("./");
            (!file.is_empty()).then(|| file.to_string())
        })
        .collect();
    Ok(test_files.into_iter().map(PathBuf::from).collect())
}

/// Raw contexts (`<nodeid>|<phase>`, `<file>|collect`, or `""`) that executed
/// any line (or branch arc) of any of `source_rels`.
///
/// coverage.py stores source paths absolute or relative depending on
/// `relative_files`, so each is matched by exact or path-suffix equality.
pub(crate) fn contexts_covering_sources(
    db_path: &Path,
    source_rels: &[String],
) -> Result<BTreeSet<String>> {
    let conn = open_read_only(db_path)?;
    // Branch coverage records `arc` rows instead of `line_bits`; a context
    // covers the file if it has either.
    let data = if has_table(&conn, "arc")? {
        "(SELECT file_id, context_id FROM line_bits \
          UNION SELECT file_id, context_id FROM arc)"
    } else {
        "line_bits"
    };
    let mut out = BTreeSet::new();
    for src in source_rels {
        let suffix = like_suffix(src);
        let mut stmt = conn.prepare(&format!(
            "SELECT DISTINCT c.context \
             FROM {data} lb \
             JOIN context c ON c.id = lb.context_id \
             WHERE lb.file_id IN ({FILE_IDS_MATCHING})"
        ))?;
        let rows = stmt.query_map((src, &suffix), |r| r.get::<_, String>(0))?;
        out.extend(rows.filter_map(|r| r.ok()));
    }
    Ok(out)
}

/// `file` ids whose stored path is `?1` exactly or ends in `/?1` (`?2` is
/// [`like_suffix`] of it). coverage.py stores paths absolute or relative
/// depending on `relative_files`, hence the suffix arm.
const FILE_IDS_MATCHING: &str = "SELECT id FROM file WHERE path = ?1 OR path LIKE ?2 ESCAPE '\\'";

/// LIKE pattern matching any stored path ending in `/<rel>`. Escapes LIKE
/// metacharacters so a filename's `_` (ubiquitous in Python) or `%` matches
/// literally, not as a wildcard — otherwise `my_module.py` would also match
/// `myXmodule.py`. `\` is the ESCAPE char in [`FILE_IDS_MATCHING`].
fn like_suffix(rel: &str) -> String {
    let escaped = rel
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%/{escaped}")
}

/// Delete the import-time coverage (`line_bits` / `arc` rows under the empty
/// `""` context) of each file in `file_rels`, leaving every other file's
/// import-time bits and all per-test contexts alone. Returns the number of
/// `line_bits` rows removed.
pub(crate) fn purge_import_time(db_path: &Path, file_rels: &[String]) -> Result<usize> {
    if file_rels.is_empty() {
        return Ok(0);
    }
    let mut conn = open(db_path)?;
    let tx = conn.transaction()?;
    let mut removed = 0usize;
    for rel in file_rels {
        let suffix = like_suffix(rel);
        let filter = format!(
            "context_id IN (SELECT id FROM context WHERE context = '') \
             AND file_id IN ({FILE_IDS_MATCHING})"
        );
        removed += tx.execute(
            &format!("DELETE FROM line_bits WHERE {filter}"),
            (rel, &suffix),
        )?;
        // `arc` only exists when branch coverage was recorded.
        let _ = tx.execute(&format!("DELETE FROM arc WHERE {filter}"), (rel, &suffix));
    }
    tx.commit()?;
    Ok(removed)
}

/// Delete every context whose pytest node id belongs to one of `prefixes`
/// (a test-file path like `tests/test_a.py`), plus its `line_bits`/`arc`
/// rows. Returns how many context rows were removed. Matches the bare path,
/// any `path::...` node id, and the module's `path|collect` context.
pub(crate) fn purge_contexts(db_path: &Path, prefixes: &[String]) -> Result<usize> {
    if prefixes.is_empty() {
        return Ok(0);
    }
    let mut conn = open(db_path)?;
    // One transaction: a crash mid-loop must not leave a half-purged DB whose
    // sidecar still claims the old baseline.
    let tx = conn.transaction()?;
    let conn = &tx;
    let mut removed = 0usize;
    for prefix in prefixes {
        let like = format!("{prefix}::%");
        // The module's import-time context, `<file>|collect`.
        let collect = format!("{prefix}|collect");
        // Collect matching context ids first.
        let ids: Vec<i64> = {
            let mut stmt = conn.prepare(
                "SELECT id FROM context WHERE context = ?1 OR context LIKE ?2 OR context = ?3",
            )?;
            let rows = stmt.query_map((prefix, &like, &collect), |r| r.get::<_, i64>(0))?;
            rows.filter_map(|r| r.ok()).collect()
        };
        for id in ids {
            conn.execute("DELETE FROM line_bits WHERE context_id = ?1", [id])?;
            // `arc` only exists when branch coverage was recorded; ignore the
            // "no such table" error so line-only databases still purge.
            let _ = conn.execute("DELETE FROM arc WHERE context_id = ?1", [id]);
            removed += conn.execute("DELETE FROM context WHERE id = ?1", [id])?;
        }
    }
    tx.commit()?;
    Ok(removed)
}

/// Outcome of [`prune_orphan_files`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Prune {
    /// These base-dir-relative paths (absolute when outside `base_dir`) were
    /// dropped from the DB. Empty when nothing was orphaned.
    Pruned(Vec<String>),
    /// Too many recorded files are missing for it to be real deletions — most
    /// likely the DB was restored onto a different checkout root. Nothing was
    /// touched.
    Skipped { missing: usize, total: usize },
}

/// Delete `file` rows (and their `line_bits` / `arc` / `tracer` children)
/// whose path resolves under `source_root` but no longer exists on disk.
///
/// Trusts the filesystem rather than the fingerprint diff, so a DB that
/// already carries stale rows (e.g. a cached CI generation from before this
/// prune existed) heals on its next incremental run.
///
/// Conservative by construction, since a wrong resolution would wipe the DB:
/// - relative paths resolve against `base_dir` (pytest's cwd); absolute paths
///   count only when under `source_root` in raw or canonical form (macOS
///   `/var` vs `/private/var`). Anything else — a foreign CI root, a `..`
///   path, a file outside the measured tree — is kept;
/// - if every file under the root, or more than half of them, is missing, it
///   prunes nothing and returns [`Prune::Skipped`]. Pure deletions that large
///   are rare; a checkout-root mismatch is the likely explanation.
pub(crate) fn prune_orphan_files(
    db_path: &Path,
    base_dir: &Path,
    source_root: &Path,
) -> Result<Prune> {
    let mut conn = open(db_path)?;

    let forms = |p: &Path| -> Vec<PathBuf> {
        let mut v = vec![p.to_path_buf()];
        if let Ok(c) = p.canonicalize() {
            if c != p {
                v.push(c);
            }
        }
        v
    };
    let base_forms = forms(base_dir);
    let mut source_forms = forms(source_root);
    // `source_root` as seen from each base form, so a canonical base pairs with
    // a canonical source even when only the base is a symlink.
    if let Some(rel) = rel_to(source_root, base_dir) {
        for b in &base_forms {
            let s = b.join(&rel);
            if !source_forms.contains(&s) {
                source_forms.push(s);
            }
        }
    }

    // (file id, display path) for every row under the source root, and the
    // subset missing on disk.
    let mut total = 0usize;
    let mut missing: Vec<(i64, String)> = Vec::new();
    {
        let mut stmt = conn.prepare("SELECT id, path FROM file")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (id, stored) = row?;
            let stored_path = Path::new(&stored);
            let abs = if stored_path.is_absolute() {
                stored_path.to_path_buf()
            } else if stored_path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                continue; // can't place it confidently → keep
            } else {
                base_dir.join(stored_path)
            };
            if !source_forms.iter().any(|s| abs.starts_with(s)) {
                continue; // outside the measured tree (or a foreign root) → keep
            }
            total += 1;
            if !abs.exists() {
                let shown = base_forms
                    .iter()
                    .find_map(|b| abs.strip_prefix(b).ok())
                    .map(|r| r.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_else(|| abs.display().to_string());
                missing.push((id, shown));
            }
        }
    }

    if missing.is_empty() {
        return Ok(Prune::Pruned(Vec::new()));
    }
    if missing.len() == total || missing.len() * 2 > total {
        return Ok(Prune::Skipped {
            missing: missing.len(),
            total,
        });
    }

    let tx = conn.transaction()?;
    for (id, _) in &missing {
        tx.execute("DELETE FROM line_bits WHERE file_id = ?1", [id])?;
        // `arc` exists only with branch coverage and `tracer` only when a
        // plugin/tracer was recorded; ignore "no such table" on line-only DBs.
        let _ = tx.execute("DELETE FROM arc WHERE file_id = ?1", [id]);
        let _ = tx.execute("DELETE FROM tracer WHERE file_id = ?1", [id]);
        tx.execute("DELETE FROM file WHERE id = ?1", [id])?;
    }
    // Drop contexts the prune left with no data. Harmless to keep, but they'd
    // otherwise accumulate as the tree churns.
    let orphan_ctx = if has_table(&tx, "arc")? {
        "DELETE FROM context WHERE id NOT IN (SELECT context_id FROM line_bits) \
         AND id NOT IN (SELECT context_id FROM arc)"
    } else {
        "DELETE FROM context WHERE id NOT IN (SELECT context_id FROM line_bits)"
    };
    tx.execute(orphan_ctx, [])?;
    tx.commit()?;

    Ok(Prune::Pruned(missing.into_iter().map(|(_, p)| p).collect()))
}

#[cfg(test)]
pub(crate) mod tests;
