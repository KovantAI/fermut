//! Per-mutant result cache.
//!
//! Keyed on `(mutant.id, ast_hash(file), scope)`. The file hash is the
//! AST-structural hash from [`crate::ast_hash`] — reformat / comment edits
//! that leave the AST untouched no longer invalidate the cache. The scope
//! string captures everything that could change the test-run outcome without
//! changing the AST: runner kind, timeout, hypothesis seed, pytest args, a
//! content fingerprint of the test-suite tree, and the per-mutant test
//! selection set when coverage-driven selection is on. A mismatch on any of
//! those invalidates the cached entry so a stale "survived" from a narrow
//! `--coverage` run can't poison a later full-suite run (and vice versa), and
//! editing a test re-evaluates the mutants it might now kill instead of
//! serving the pre-edit verdict.
//!
//! Pipeline code paths hash the AST via [`crate::ast_hash::hash_file_ast`].
//! A legacy raw-byte hash survives as the test-only [`hash_file`].
//!
//! Stored at `.fermut/cache.json` under the source root by default; one JSON
//! file, atomic write on save.
//!
//! ## Journal
//!
//! `cache.json` is rewritten only at the end of a run, so a run that is
//! killed (Ctrl+C, OOM, a CI job timeout) would lose every verdict. The
//! engine's cache ([`Cache::load`]) therefore also appends each insert and
//! removal as one JSON line to `cache.journal` beside it, as it happens.
//! Loading replays the journal over `cache.json` (entries verified like any
//! other; a torn last line from a kill is skipped), and a successful
//! [`Cache::save`] empties it.
//!
//! ## Killer-keyed hits
//!
//! A `Killed` entry whose killing test `T` is known also stores a
//! `killer_scope`: a fingerprint of `T`'s file (plus its conftest chain and
//! shared support files) under the run-shape prefix. When the full `scope`
//! misses — typically because some *other* covering test file was edited —
//! the entry is still served if the source hash matches, `T` still covers the
//! mutant, and `T`'s current killer scope is unchanged ([`Cache::lookup_killer`]).
//! An edit to a test that didn't kill the mutant can't un-kill it. Survived,
//! timed-out, and equivalent verdicts never take this path. The engine audits a
//! sample of killer hits each run to catch flaky or order-dependent kills.
//!
//! ## Survivor deltas
//!
//! A `Survived` (or `Equivalent`) entry whose covering tests were known
//! precisely also stores a [`SurvivorBasis`]: those tests and a fingerprint of
//! each one's file. Every one of them passed. When the full `scope` misses, the
//! engine runs the mutant against only the covering tests that are new or
//! whose file changed ([`Cache::lookup_survivor`]); unchanged tests still pass,
//! and a removed test can't kill it. Timed-out verdicts never take this path:
//! editing the test that hung can turn a timeout into a survivor.
//!
//! Filter-skipped outcomes are deliberately **not** cached — the filter chain
//! changes between invocations (different `--ops`, different `--diff-only`
//! base) and last run's skip may no longer apply.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use hmac::{Hmac, KeyInit, Mac};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use tracing::warn;

use crate::report::MutantOutcome;
use crate::runner::Deselection;

/// Env var that activates HMAC-signed cache entries. When set, every cache
/// entry is signed on insert and verified on load; entries that fail to
/// verify are dropped with a warning. When unset, cache I/O behaves as it
/// always has — no signing, no verification.
///
/// Intended for CI where the cache may be restored from a shared artifact
/// store and a malicious PR could otherwise pre-seed `Killed` outcomes for
/// real survivors to game the score. Store the key as a secret and inject
/// it on every job. The value is treated as raw bytes; pick something with
/// at least 128 bits of entropy.
const CACHE_KEY_ENV: &str = "FERMUT_CACHE_KEY";

type HmacSha256 = Hmac<Sha256>;

fn hmac_sha256(key: &[u8], msg: &[u8]) -> Result<[u8; 32]> {
    let mut mac = HmacSha256::new_from_slice(key).context("hmac key init")?;
    mac.update(msg);
    Ok(mac.finalize().into_bytes().into())
}

/// Atomically write `bytes` to `path`: create the parent dir, write to a
/// sibling tmp file, then rename onto `path`.
///
/// A crash between write and rename leaves the previous file intact — a bare
/// `std::fs::write` truncates first, so an interrupted save can leave a
/// half-written / empty file that the next `load` parses as "no entries",
/// silently discarding a warm cache and re-doing all the work it held. The
/// rename is atomic on the same filesystem; the tmp lives next to the target
/// (not `$TMPDIR`, where a cross-mount rename fails with `EXDEV`). The tmp
/// name includes the PID so concurrent `fermut` processes racing on the same
/// file don't clobber each other's in-flight writes.
pub(crate) fn atomic_write(path: &Path, bytes: impl AsRef<[u8]>) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let tmp = tmp_sibling(path);
    std::fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        // Best-effort cleanup so a failed rename doesn't leave debris.
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("renaming {} -> {}", tmp.display(), path.display()));
    }
    Ok(())
}

/// Tmp path next to `path`, PID-suffixed. Kept a sibling so the follow-up
/// rename stays on one filesystem.
fn tmp_sibling(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| std::ffi::OsString::from("cache"));
    name.push(format!(".tmp.{}", std::process::id()));
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(name),
        _ => PathBuf::from(name),
    }
}

/// Load a JSON cache file, returning `T::default()` on any failure.
///
/// Unlike a bare `unwrap_or_default()`, this:
///
/// - emits a `warn!` so corruption is visible in logs instead of silently
///   wiping the cache (which the user then attributes to "cache invalidation"
///   when really their file is broken);
/// - quarantines the corrupt file as `<path>.corrupt-<pid>` so the user can
///   inspect what was actually on disk rather than have it overwritten by the
///   next `save`.
///
/// Missing file is the normal cold-start path — silent. Anything else
/// (permissions, partial reads, malformed JSON, schema drift) warns.
pub(crate) fn load_or_quarantine<T: Default + DeserializeOwned>(path: &Path) -> T {
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return T::default(),
        Err(e) => {
            warn!(path = %path.display(), error = %e, "cache: read failed; starting from empty");
            return T::default();
        }
    };
    match serde_json::from_str::<T>(&raw) {
        Ok(v) => v,
        Err(e) => {
            let quarantine = path.with_extension(format!("corrupt-{}", std::process::id()));
            let moved = std::fs::rename(path, &quarantine).is_ok();
            warn!(
                path = %path.display(),
                error = %e,
                quarantined = moved,
                quarantine_path = %quarantine.display(),
                "cache: parse failed; starting from empty"
            );
            T::default()
        }
    }
}

#[derive(Default, Debug, Serialize, Deserialize)]
pub struct Cache {
    /// mutant_id -> entry
    #[serde(default)]
    entries: HashMap<String, CacheEntry>,
    /// HMAC key. `Some` => sign-on-insert and verify-on-load are active.
    /// Never serialized — survives only for the life of one `Cache` value.
    /// Populated from `FERMUT_CACHE_KEY` in the `load` family of
    /// constructors; tests use `load_with_key` to pass an explicit value
    /// and avoid races on the process-global env var.
    #[serde(skip)]
    key: Option<Vec<u8>>,
    /// Number of entries dropped during the last `load_with_key` call due
    /// to HMAC verification failure. Surfaced via `dropped_on_load()` so
    /// the engine can include it in the run summary — without an
    /// aggregate, a steady drip of tampered entries looks like noise in
    /// the per-event `warn!` stream.
    #[serde(skip)]
    dropped_on_load: usize,
    /// What the last baseline's pytest deselected, so a run whose mutants
    /// are all cached can narrow without running the baseline (#54).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    deselection: Option<SavedDeselection>,
    /// Open `cache.journal`, appended on every insert/remove (see the module
    /// docs). `None` when no journal was opened or a write to it failed.
    #[serde(skip)]
    journal: Option<File>,
}

/// One journal line: an entry inserted under `id`, or `id` removed (`null`).
#[derive(Serialize)]
struct JournalOut<'a> {
    id: &'a str,
    entry: Option<&'a CacheEntry>,
}

#[derive(Deserialize)]
struct JournalIn {
    id: String,
    entry: Option<CacheEntry>,
}

/// `cache.json` → `cache.journal`.
pub fn journal_path(cache_path: &Path) -> PathBuf {
    cache_path.with_extension("journal")
}

#[derive(Debug, Serialize, Deserialize)]
struct SavedDeselection {
    /// Fingerprint of everything that decides the deselection (see
    /// `engine::deselection_key`); a different key ignores the entry.
    key: String,
    deselection: Deselection,
    /// HMAC under `FERMUT_CACHE_KEY`, as for entries: a forged deselection
    /// would narrow scopes and skip the baseline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mac: Option<String>,
}

fn deselection_mac(key: &[u8], fingerprint: &str, d: &Deselection) -> Result<String> {
    let json = serde_json::to_string(d).context("serializing deselection")?;
    let msg = format!("deselection\0{fingerprint}\0{json}");
    Ok(hex::encode(hmac_sha256(key, msg.as_bytes())?))
}

/// What a survivor's verdict rested on: every covering test at the time,
/// all of which passed. See the module docs (Survivor deltas).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurvivorBasis {
    /// Run-shape prefix of the scope (runner, interpreter, timeout, ...). A
    /// different prefix means a different run shape: no delta.
    pub prefix: String,
    /// Covering node ids.
    pub tests: BTreeSet<String>,
    /// Test unit ([`test_unit`]) → fingerprint of that test, its conftest
    /// chain and the shared support files. Older entries key whole files;
    /// those lookups miss, so every test counts as changed once.
    pub files: BTreeMap<String, String>,
}

impl SurvivorBasis {
    /// The tests in `self` (the current basis) that `old` didn't vouch for:
    /// new to the covering set, or in a unit whose fingerprint changed.
    #[must_use]
    pub fn delta_from(&self, old: &SurvivorBasis) -> Vec<String> {
        self.tests
            .iter()
            .filter(|t| {
                let unit = test_unit(t);
                !old.tests.contains(*t) || old.files.get(unit) != self.files.get(unit)
            })
            .cloned()
            .collect()
    }
}

/// The file part of a pytest node id (`tests/test_a.py::test_x` → `tests/test_a.py`).
#[must_use]
pub fn test_file(node_id: &str) -> &str {
    node_id.split_once("::").map_or(node_id, |(f, _)| f)
}

/// A pytest node id without its parameters, the unit a test is fingerprinted
/// by: `tests/t.py::TestA::test_m[1]` → `tests/t.py::TestA::test_m`.
/// Parametrized cases share their function's source.
#[must_use]
pub fn test_unit(node_id: &str) -> &str {
    node_id.find('[').map_or(node_id, |at| &node_id[..at])
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct CacheEntry {
    pub(crate) file_hash: String,
    /// Hash of run-shape inputs (runner, timeout, pytest args, per-mutant
    /// test selection, ...). Empty string for entries written by older
    /// fermut versions — those will simply miss on lookup and be re-run.
    #[serde(default)]
    pub(crate) scope: String,
    pub(crate) outcome: MutantOutcome,
    /// Whether this outcome has already been run through the equivalence
    /// pipeline. A cached `Survived` written by a detector-*off* run is
    /// `false` — it was never classified, so a later detector-*on* run must
    /// classify it once (and rewrite the entry `true`). A `Survived` written
    /// by a detector-*on* run is `true`: the pipeline already cleared it, so
    /// warm runs report it directly instead of re-spawning the CPython
    /// bytecode probe every time. `false` for older fermut versions (default),
    /// which simply forces a one-time reclassify on the next detector-on run.
    #[serde(default)]
    equiv_checked: bool,
    /// Fingerprint of the killing test's scope (see the module docs), present
    /// only on a `Killed` outcome whose killer is known and covered. Lets the
    /// entry survive edits to other covering tests via [`Cache::lookup_killer`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) killer_scope: Option<String>,
    /// The covering tests a `Survived`/`Equivalent` verdict rested on, when
    /// known precisely. Lets a later run re-check only new or changed tests
    /// via [`Cache::lookup_survivor`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) basis: Option<SurvivorBasis>,
    /// Hex-encoded HMAC-SHA256 over `(mutant_id, file_hash, scope, outcome)`
    /// keyed by `FERMUT_CACHE_KEY`. Present only when the key was set at
    /// insert time. Verified at load time when the key is set; ignored when
    /// the key is unset (which keeps unsigned legacy entries usable for
    /// local-dev workflows that don't need integrity).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) mac: Option<String>,
}

fn cache_key_from_env() -> Option<Vec<u8>> {
    match std::env::var(CACHE_KEY_ENV) {
        Ok(v) if v.is_empty() => {
            // Exporting `FERMUT_CACHE_KEY=` (empty) is almost always a
            // misconfiguration: the user thinks signing is on, but the
            // empty-string branch silently disables it. Warn loudly so
            // the next CI log line points straight at the issue.
            warn!(
                "{CACHE_KEY_ENV} is set but empty; cache HMAC signing is DISABLED. \
                 Unset the variable to suppress this warning, or set a real key."
            );
            None
        }
        Ok(v) => {
            if v.len() < 16 {
                // 16 bytes ≈ 128 bits, the documented floor. Short keys
                // still produce a MAC, but the security margin shrinks.
                warn!(
                    bytes = v.len(),
                    "{CACHE_KEY_ENV} is shorter than the documented 16-byte floor; \
                     HMAC strength is reduced."
                );
            }
            Some(v.into_bytes())
        }
        Err(_) => None,
    }
}

fn compute_mac(key: &[u8], mutant_id: &str, entry: &CacheEntry) -> Result<String> {
    // serde_json of the outcome — stable across runs because MutantOutcome
    // serializes its variants and fields by name. Any change to the outcome
    // (status, killing test id, etc.) flips the MAC.
    let outcome_json = serde_json::to_string(&entry.outcome).context("serializing outcome")?;
    let mut msg = Vec::with_capacity(
        mutant_id.len() + entry.file_hash.len() + entry.scope.len() + outcome_json.len() + 3,
    );
    msg.extend_from_slice(mutant_id.as_bytes());
    msg.push(0);
    msg.extend_from_slice(entry.file_hash.as_bytes());
    msg.push(0);
    msg.extend_from_slice(entry.scope.as_bytes());
    msg.push(0);
    msg.extend_from_slice(outcome_json.as_bytes());
    // Fold `equiv_checked` in only when true, so entries with the default
    // (`false`) — including every entry signed by a fermut version that
    // predates this field — hash identically to before and still verify on
    // load. A flip in either direction changes the recomputed MAC and is
    // detected: true→false drops the suffix, false→true adds one.
    if entry.equiv_checked {
        msg.push(0);
        msg.push(1);
    }
    // Same additive scheme for `killer_scope`: absent → no suffix, so entries
    // without one hash as before; present → tagged suffix, so stripping,
    // adding, or editing it on disk fails verification. (The killer node id
    // itself lives in the outcome and is already covered by `outcome_json`.)
    if let Some(ks) = &entry.killer_scope {
        msg.push(0);
        msg.push(2);
        msg.extend_from_slice(ks.as_bytes());
    }
    // And for `basis`: a forged basis would let a run skip tests that kill.
    if let Some(b) = &entry.basis {
        msg.push(0);
        msg.push(3);
        msg.extend_from_slice(
            serde_json::to_string(b)
                .context("serializing survivor basis")?
                .as_bytes(),
        );
    }
    Ok(hex::encode(hmac_sha256(key, &msg)?))
}

fn verify_entry(key: &[u8], mutant_id: &str, entry: &CacheEntry) -> bool {
    let Some(stored) = entry.mac.as_deref() else {
        return false;
    };
    let Ok(expected) = compute_mac(key, mutant_id, entry) else {
        return false;
    };
    // Constant-time compare on the raw hex bytes. Both sides are the same
    // length (64 hex chars from SHA-256) when the mac was computed against
    // the same algorithm, so timing leak via length is moot too.
    stored.as_bytes().ct_eq(expected.as_bytes()).into()
}

impl Cache {
    /// Load for a run: like [`Cache::load_with_key`] with `FERMUT_CACHE_KEY`,
    /// then journal every change made from here on (see the module docs).
    pub fn load(path: &Path) -> Self {
        let mut cache = Self::load_with_key(path, cache_key_from_env());
        cache.open_journal(path);
        cache
    }

    /// Load for inspection (`fermut cache`): like [`Cache::load`], journal
    /// replayed, but without opening one for appends.
    pub fn load_inspect(path: &Path) -> Self {
        Self::load_with_key(path, cache_key_from_env())
    }

    /// The entry stored under `mutant_id`, whatever its hash and scope.
    pub(crate) fn get(&self, mutant_id: &str) -> Option<&CacheEntry> {
        self.entries.get(mutant_id)
    }

    /// Every `(key, entry)`, in no particular order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&String, &CacheEntry)> {
        self.entries.iter()
    }

    /// Drop every entry whose key `keep` rejects; returns how many went.
    /// Not journaled: callers [`save`](Self::save) right after.
    pub fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) -> usize {
        let before = self.entries.len();
        self.entries.retain(|k, _| keep(k));
        before - self.entries.len()
    }

    /// Append from now on to `path`'s journal. A journal that can't be
    /// opened only costs crash safety, so it warns and carries on.
    pub(crate) fn open_journal(&mut self, path: &Path) {
        let jpath = journal_path(path);
        let opened = jpath
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| File::options().create(true).append(true).open(&jpath));
        match opened {
            Ok(f) => self.journal = Some(f),
            Err(e) => {
                warn!(path = %jpath.display(), error = %e, "cache: can't open journal; an interrupted run will lose its verdicts");
            }
        }
    }

    /// Append one change to the journal, if one is open.
    fn journal(&mut self, id: &str, entry: Option<&CacheEntry>) {
        let Some(f) = self.journal.as_mut() else {
            return;
        };
        let written = serde_json::to_vec(&JournalOut { id, entry })
            .map_err(std::io::Error::from)
            .and_then(|mut line| {
                line.push(b'\n');
                // One write per line: with O_APPEND a kill leaves at most a
                // torn last line, which replay skips.
                f.write_all(&line)
            });
        if let Err(e) = written {
            warn!(error = %e, "cache: journal write failed; journaling off for this run");
            self.journal = None;
        }
    }

    /// Fold `path`'s journal into `entries`, in order. Entries that fail the
    /// MAC (when a key is set) are dropped; unparsable lines are skipped.
    /// Returns how many entries failed the MAC.
    fn replay_journal(&mut self, path: &Path, key: Option<&[u8]>) -> usize {
        let jpath = journal_path(path);
        let Ok(raw) = std::fs::read_to_string(&jpath) else {
            return 0;
        };
        let (mut replayed, mut torn, mut dropped) = (0usize, 0usize, 0usize);
        for line in raw.lines().filter(|l| !l.trim().is_empty()) {
            let Ok(JournalIn { id, entry }) = serde_json::from_str::<JournalIn>(line) else {
                torn += 1;
                continue;
            };
            match entry {
                Some(e) if key.is_some_and(|k| !verify_entry(k, &id, &e)) => dropped += 1,
                Some(e) => {
                    self.entries.insert(id, e);
                    replayed += 1;
                }
                None => {
                    self.entries.remove(&id);
                    replayed += 1;
                }
            }
        }
        if replayed > 0 {
            tracing::info!(path = %jpath.display(), replayed, "cache: recovered verdicts from an interrupted run");
        }
        if torn > 0 {
            warn!(path = %jpath.display(), skipped = torn, "cache: skipped unreadable journal lines");
        }
        dropped
    }

    /// Load with an explicit key. Pass `None` to disable signing &
    /// verification; pass `Some(key)` to verify on load and sign on
    /// insert. Used by `load` (which reads `FERMUT_CACHE_KEY`) and by
    /// tests that need to avoid touching the process-global env var.
    pub fn load_with_key(path: &Path, key: Option<Vec<u8>>) -> Self {
        let mut cache: Self = load_or_quarantine(path);
        let journal_dropped = cache.replay_journal(path, key.as_deref());
        if let Some(ref k) = key {
            let before = cache.entries.len();
            cache.entries.retain(|id, entry| verify_entry(k, id, entry));
            let dropped = before - cache.entries.len() + journal_dropped;
            cache.dropped_on_load = dropped;
            if dropped > 0 {
                warn!(
                    path = %path.display(),
                    dropped,
                    kept = cache.entries.len(),
                    "cache: dropped entries that failed HMAC verification"
                );
            }
        }
        if let (Some(k), Some(saved)) = (&key, &cache.deselection) {
            let verified = saved.mac.as_deref().is_some_and(|stored| {
                deselection_mac(k, &saved.key, &saved.deselection)
                    .is_ok_and(|expected| stored.as_bytes().ct_eq(expected.as_bytes()).into())
            });
            if !verified {
                warn!(path = %path.display(), "cache: dropped a saved deselection that failed HMAC verification");
                cache.deselection = None;
            }
        }
        cache.key = key;
        cache
    }

    /// The saved baseline deselection, if it was saved under `key`.
    pub fn deselection(&self, key: &str) -> Option<&Deselection> {
        self.deselection
            .as_ref()
            .filter(|s| s.key == key)
            .map(|s| &s.deselection)
    }

    /// Save a baseline's deselection under `key`, replacing any other.
    pub fn remember_deselection(&mut self, key: String, deselection: Deselection) {
        let mac = self
            .key
            .as_ref()
            .and_then(|k| deselection_mac(k, &key, &deselection).ok());
        self.deselection = Some(SavedDeselection {
            key,
            deselection,
            mac,
        });
    }

    /// Number of entries discarded at load time because their MAC did not
    /// verify. Always 0 when no key is configured. Used by the engine to
    /// emit a one-line end-of-run summary alongside hit/miss counts.
    pub fn dropped_on_load(&self) -> usize {
        self.dropped_on_load
    }

    /// Number of entries currently in the cache. Reported in the run
    /// summary so users can see whether the warm-cache promise is being
    /// honored (constant churn → cache key drift or excessive scope hash
    /// invalidation).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Write `cache.json`, then empty the journal: everything in it is now in
    /// the file. A kill between the two only replays entries already saved.
    pub fn save(&self, path: &Path) -> Result<()> {
        let raw = serde_json::to_string_pretty(self).context("serializing cache")?;
        atomic_write(path, raw)?;
        match &self.journal {
            // Truncate through a fresh write handle: Windows' append-only
            // handle lacks FILE_WRITE_DATA, so `set_len` on it is denied.
            // Appends through ours keep landing at the (new) end.
            Some(_) => {
                File::create(journal_path(path)).context("emptying cache journal")?;
            }
            None => match std::fs::remove_file(journal_path(path)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(e).context("removing cache journal");
                }
                _ => {}
            },
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn lookup(&self, mutant_id: &str, file_hash: &str, scope: &str) -> Option<MutantOutcome> {
        self.lookup_entry(mutant_id, file_hash, scope)
            .map(|(outcome, _)| outcome)
    }

    /// Like [`lookup`], but also returns the entry's `equiv_checked` flag so
    /// the engine can tell an already-classified cached `Survived` (skip the
    /// pipeline, pure flip) from one written by a detector-off run (classify
    /// once, then rewrite).
    pub fn lookup_entry(
        &self,
        mutant_id: &str,
        file_hash: &str,
        scope: &str,
    ) -> Option<(MutantOutcome, bool)> {
        let entry = self.entries.get(mutant_id)?;
        if entry.file_hash == file_hash && entry.scope == scope {
            Some((entry.outcome.clone(), entry.equiv_checked))
        } else {
            None
        }
    }

    /// Killer-keyed fallback for a [`lookup_entry`](Self::lookup_entry) miss.
    /// Serves the cached outcome when it is `Killed` by a known test `T`, the
    /// source hash still matches, and `current_killer_scope(T)` — which the
    /// caller returns as `None` when `T` no longer covers the mutant or its
    /// scope can't be computed — equals the stored killer scope. Returns the
    /// outcome and `T`.
    pub fn lookup_killer(
        &self,
        mutant_id: &str,
        file_hash: &str,
        current_killer_scope: impl FnOnce(&str) -> Option<String>,
    ) -> Option<(MutantOutcome, String)> {
        let entry = self.entries.get(mutant_id)?;
        if entry.file_hash != file_hash {
            return None;
        }
        let stored = entry.killer_scope.as_deref()?;
        let killer = entry.outcome.killer()?;
        let current = current_killer_scope(killer)?;
        (current == stored).then(|| (entry.outcome.clone(), killer.to_string()))
    }

    /// Survivor-delta fallback for a [`lookup_entry`](Self::lookup_entry) miss:
    /// the cached outcome, its `equiv_checked` flag and its basis, when the
    /// entry is a `Survived`/`Equivalent` verdict with a basis and the source
    /// hash still matches. The caller compares bases and runs the delta.
    pub fn lookup_survivor(
        &self,
        mutant_id: &str,
        file_hash: &str,
    ) -> Option<(MutantOutcome, bool, SurvivorBasis)> {
        let entry = self.entries.get(mutant_id)?;
        if entry.file_hash != file_hash
            || !matches!(
                entry.outcome,
                MutantOutcome::Survived { .. } | MutantOutcome::Equivalent { .. }
            )
        {
            return None;
        }
        let basis = entry.basis.clone()?;
        Some((entry.outcome.clone(), entry.equiv_checked, basis))
    }

    /// Rename entries keyed by an absolute path under `root` to the relative
    /// key the engine now uses, so a cache written before keys were relative
    /// keeps hitting. Entries were verified on load; a moved one is re-signed
    /// under its new key. An entry already under the relative key wins. Keys
    /// under another root are left alone.
    pub fn relativize_keys(&mut self, root: &Path) {
        if !root.is_absolute() {
            return;
        }
        let prefix = format!("{}{}", root.display(), std::path::MAIN_SEPARATOR);
        let moved: Vec<String> = self
            .entries
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .cloned()
            .collect();
        for abs in moved {
            let Some(mut entry) = self.entries.remove(&abs) else {
                continue;
            };
            let rel = abs[prefix.len()..].to_string();
            if self.entries.contains_key(&rel) {
                continue;
            }
            if let Some(k) = self.key.as_deref() {
                entry.mac = compute_mac(k, &rel, &entry).ok();
            }
            self.entries.insert(rel, entry);
        }
    }

    /// Drop `mutant_id`'s entry (an audit found its cached kill didn't
    /// reproduce).
    pub fn remove(&mut self, mutant_id: &str) {
        self.entries.remove(mutant_id);
        self.journal(mutant_id, None);
    }

    #[cfg(test)]
    pub fn insert(
        &mut self,
        mutant_id: String,
        file_hash: String,
        scope: String,
        outcome: MutantOutcome,
    ) {
        self.insert_checked(mutant_id, file_hash, scope, outcome, false, None, None);
    }

    /// Insert with an explicit `equiv_checked` marker and optional killer
    /// scope. `insert` is the `(false, None)` shorthand; the engine calls this
    /// directly so a detector-on outcome is stored pre-classified. A
    /// `killer_scope` is kept only on a `Killed` outcome with a known killer —
    /// on anything else it is meaningless and dropped. Likewise `basis` is kept
    /// only on a `Survived`/`Equivalent` outcome.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_checked(
        &mut self,
        mutant_id: String,
        file_hash: String,
        scope: String,
        outcome: MutantOutcome,
        equiv_checked: bool,
        killer_scope: Option<String>,
        basis: Option<SurvivorBasis>,
    ) {
        // Only cache deterministic outcomes — never skipped (filter-dependent)
        // and never errored (transient infra issue).
        if matches!(
            outcome,
            MutantOutcome::Skipped { .. } | MutantOutcome::Error { .. }
        ) {
            return;
        }
        // `--keep-output` text is for this run's report only: never cached
        // (it can hold secrets, and the cache travels between CI runs).
        let outcome = outcome.with_killer_output(None);
        let killer_scope = killer_scope.filter(|_| outcome.killer().is_some());
        let basis = basis.filter(|_| {
            matches!(
                outcome,
                MutantOutcome::Survived { .. } | MutantOutcome::Equivalent { .. }
            )
        });
        let mut entry = CacheEntry {
            file_hash,
            scope,
            outcome,
            equiv_checked,
            killer_scope,
            basis,
            mac: None,
        };
        if let Some(key) = self.key.as_deref() {
            match compute_mac(key, &mutant_id, &entry) {
                Ok(mac) => entry.mac = Some(mac),
                Err(e) => {
                    warn!(error = %e, "cache: failed to compute HMAC; entry stored unsigned");
                }
            }
        }
        self.journal(&mutant_id, Some(&entry));
        self.entries.insert(mutant_id, entry);
    }
}

/// Hex-encoded sha256 of the file's bytes. Test-only: the pipeline hashes the
/// AST via [`crate::ast_hash::hash_file_ast`]; this byte-identity hash is kept
/// only to exercise that path in the suite.
#[cfg(test)]
pub fn hash_file(path: &Path) -> Result<String> {
    use sha2::Digest;
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok(hex::encode(hasher.finalize()))
}

/// Default cache location: `<root>/.fermut/cache.json`. `root` is the
/// resolved project root (see [`crate::history::resolve_root`]), not the raw
/// source dir — cache and history share that anchor so they co-locate and the
/// documented `.fermut/cache.json` path is correct.
pub fn default_cache_path(root: &Path) -> PathBuf {
    root.join(".fermut").join("cache.json")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mutator::{Mutant, Operator};
    use ruff_text_size::TextRange;

    fn make_mutant(id: &str) -> Mutant {
        Mutant {
            id: id.into(),
            file: PathBuf::from("test.py"),
            operator: Operator::ArithOpSwap,
            range: TextRange::new(0u32.into(), 1u32.into()),
            original: "+".into(),
            replacement: "-".into(),
            line: 1,
            stmt_line: 1,
            body_line: 0,
            key: String::new(),
            site: None,
        }
    }

    #[test]
    fn retain_drops_rejected_keys_and_counts_them() {
        let mut c = Cache::default();
        for id in ["a", "b", "c"] {
            insert_killed(&mut c, id);
        }
        assert_eq!(c.retain(|k| k == "b"), 2);
        assert_eq!(c.len(), 1);
        assert!(c.get("b").is_some() && c.get("a").is_none());
        assert_eq!(c.retain(|_| true), 0);
    }

    /// A run's cache: loaded under `key`, journaling to `path`'s journal.
    fn journaled(path: &Path, key: Option<&[u8]>) -> Cache {
        let mut c = Cache::load_with_key(path, key.map(<[u8]>::to_vec));
        c.open_journal(path);
        c
    }

    fn insert_killed(c: &mut Cache, id: &str) {
        c.insert(
            id.into(),
            "h".into(),
            "s".into(),
            MutantOutcome::killed(make_mutant(id)),
        );
    }

    #[test]
    fn journal_recovers_verdicts_of_a_run_that_never_saved() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".fermut/cache.json");
        let mut c = journaled(&path, None);
        insert_killed(&mut c, "a");
        insert_killed(&mut c, "b");
        c.remove("b");
        drop(c); // killed mid-run: no save
        assert!(!path.exists());
        let back = Cache::load_with_key(&path, None);
        assert!(back.lookup("a", "h", "s").is_some());
        assert!(back.lookup("b", "h", "s").is_none(), "removal replays too");
    }

    #[test]
    fn journal_skips_a_torn_last_line() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cache.json");
        let mut c = journaled(&path, None);
        insert_killed(&mut c, "a");
        drop(c);
        let mut f = File::options()
            .append(true)
            .open(journal_path(&path))
            .unwrap();
        f.write_all(br#"{"id":"b","entry":{"file_h"#).unwrap();
        let back = Cache::load_with_key(&path, None);
        assert!(back.lookup("a", "h", "s").is_some());
        assert_eq!(back.len(), 1);
    }

    #[test]
    fn save_empties_the_journal_and_later_writes_still_land() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cache.json");
        let mut c = journaled(&path, None);
        insert_killed(&mut c, "a");
        c.save(&path).unwrap();
        assert_eq!(std::fs::read(journal_path(&path)).unwrap().len(), 0);
        // A watch loop keeps the handle: writes after the save still journal.
        insert_killed(&mut c, "b");
        drop(c);
        let back = Cache::load_with_key(&path, None);
        assert!(back.lookup("a", "h", "s").is_some());
        assert!(back.lookup("b", "h", "s").is_some());
        // A save without a journal handle removes the replayed journal.
        back.save(&path).unwrap();
        assert!(!journal_path(&path).exists());
    }

    #[test]
    fn journal_entries_are_verified_like_saved_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cache.json");
        let mut c = journaled(&path, Some(b"k1"));
        insert_killed(&mut c, "a");
        drop(c);
        // A forged line: signed under another key.
        let mut forger = journaled(&path, Some(b"k2"));
        insert_killed(&mut forger, "b");
        drop(forger);
        let back = Cache::load_with_key(&path, Some(b"k1".to_vec()));
        assert!(back.lookup("a", "h", "s").is_some());
        assert!(back.lookup("b", "h", "s").is_none());
        assert_eq!(back.dropped_on_load(), 1);
    }

    #[test]
    fn journal_failures_only_cost_crash_safety() {
        let tmp = tempfile::tempdir().unwrap();
        // Parent is a file: the journal can't be opened, inserts still work.
        let blocker = tmp.path().join("blocker");
        std::fs::write(&blocker, "").unwrap();
        let mut c = journaled(&blocker.join("cache.json"), None);
        assert!(c.journal.is_none());
        insert_killed(&mut c, "a");
        assert_eq!(c.len(), 1);

        // A write that fails turns journaling off.
        let ro = tmp.path().join("ro.journal");
        std::fs::write(&ro, "").unwrap();
        c.journal = Some(File::open(&ro).unwrap());
        insert_killed(&mut c, "b");
        assert!(c.journal.is_none());
        assert_eq!(c.len(), 2);

        // A journal path that can't be removed fails the save.
        let path = tmp.path().join("cache.json");
        std::fs::create_dir(journal_path(&path)).unwrap();
        let err = c.save(&path).unwrap_err();
        assert!(format!("{err:#}").contains("removing cache journal"));
    }

    #[test]
    fn tmp_sibling_handles_bare_and_rootless_paths() {
        let pid = std::process::id();
        assert_eq!(
            tmp_sibling(Path::new("x.json")),
            PathBuf::from(format!("x.json.tmp.{pid}"))
        );
        assert_eq!(
            tmp_sibling(Path::new("/")),
            PathBuf::from(format!("cache.tmp.{pid}"))
        );
        assert_eq!(
            tmp_sibling(Path::new("/a/b.json")),
            PathBuf::from(format!("/a/b.json.tmp.{pid}"))
        );
    }

    #[test]
    fn atomic_write_rename_failure_cleans_up_tmp() {
        let tmp = tempfile::tempdir().unwrap();
        // A non-empty directory at the target makes the rename fail.
        let target = tmp.path().join("cache.json");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("keep"), "x").unwrap();
        let err = atomic_write(&target, "{}").unwrap_err();
        assert!(format!("{err:#}").contains("renaming"), "{err:#}");
        assert!(!tmp_sibling(&target).exists(), "tmp debris left behind");
        assert!(target.join("keep").exists());
    }

    #[test]
    fn load_or_quarantine_unreadable_path_is_default_and_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        // Reading a directory fails with something other than NotFound.
        let c: Cache = load_or_quarantine(tmp.path());
        assert!(c.entries.is_empty());
        assert!(tmp.path().is_dir());
    }

    #[test]
    fn tmp_sibling_lives_next_to_target() {
        let p = Path::new("/tmp/proj/.fermut/cache.json");
        let tmp = tmp_sibling(p);
        assert_eq!(tmp.parent(), p.parent());
        let name = tmp.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with("cache.json.tmp."),
            "unexpected tmp name `{name}`"
        );
    }

    #[test]
    fn atomic_write_creates_parent_and_no_tmp_left() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".fermut").join("out.json");
        atomic_write(&path, b"hello").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hello");
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "stray tmp file: {leftovers:?}");
    }

    #[test]
    fn atomic_write_preserves_prior_file_when_tmp_present() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.json");
        atomic_write(&path, b"first").unwrap();
        // Stray tmp from a hypothetical interrupted save must not corrupt reads.
        std::fs::write(path.with_file_name("out.json.tmp.99999"), "half").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first");
    }

    #[test]
    fn load_missing_file_returns_default() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("nope.json");
        let c = Cache::load(&path);
        assert!(c.lookup("any", "any", "any").is_none());
    }

    #[test]
    fn load_corrupt_file_quarantines_and_returns_default() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cache.json");
        std::fs::write(&path, "{ this is not valid json").unwrap();

        let c = Cache::load(&path);
        assert!(c.lookup("any", "any", "any").is_none());

        // Original path is gone or empty; a sibling `*.corrupt-*` exists with
        // the bad bytes for forensic inspection.
        let original_gone = !path.exists();
        let mut found_quarantine = false;
        for entry in std::fs::read_dir(tmp.path()).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            if name.starts_with("cache.corrupt-") {
                found_quarantine = true;
                break;
            }
        }
        assert!(original_gone, "corrupt cache should be moved aside");
        assert!(found_quarantine, "expected a *.corrupt-* sibling");
    }

    #[test]
    fn save_then_load_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cache.json");

        let mut c = Cache::default();
        c.insert(
            "id-1".into(),
            "hashA".into(),
            "scope-x".into(),
            MutantOutcome::killed(make_mutant("id-1")),
        );
        c.save(&path).unwrap();

        let loaded = Cache::load(&path);
        assert!(matches!(
            loaded.lookup("id-1", "hashA", "scope-x"),
            Some(MutantOutcome::Killed { .. })
        ));
    }

    #[test]
    fn lookup_returns_none_when_hash_differs() {
        let mut c = Cache::default();
        c.insert(
            "id-1".into(),
            "hashA".into(),
            "scope-x".into(),
            MutantOutcome::killed(make_mutant("id-1")),
        );
        assert!(c.lookup("id-1", "hashB", "scope-x").is_none());
    }

    #[test]
    fn lookup_returns_none_when_scope_differs() {
        let mut c = Cache::default();
        c.insert(
            "id-1".into(),
            "hashA".into(),
            "scope-x".into(),
            MutantOutcome::killed(make_mutant("id-1")),
        );
        assert!(c.lookup("id-1", "hashA", "scope-y").is_none());
        assert!(c.lookup("id-1", "hashA", "scope-x").is_some());
    }

    #[test]
    fn legacy_entry_without_scope_misses_on_new_scope() {
        // Old fermut wrote entries with no `scope` field — serde defaults the
        // missing field to "". A new lookup carries a real scope hash, so the
        // entry must miss and force a fresh run rather than return a stale
        // outcome from a different `--coverage` / `--pytest-arg` shape.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cache.json");

        // Build a real entry, then save and rewrite the JSON without the
        // `scope` field to simulate a v0.1 cache on disk.
        let mut c = Cache::default();
        c.insert(
            "id-1".into(),
            "hashA".into(),
            String::new(),
            MutantOutcome::killed(make_mutant("id-1")),
        );
        c.save(&path).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, raw.replace("\"scope\": \"\",", "")).unwrap();

        let loaded = Cache::load(&path);
        // New scope → miss.
        assert!(loaded.lookup("id-1", "hashA", "real-scope").is_none());
        // Empty-scope sentinel still hits, proving the entry parsed and the
        // missing field defaulted as expected.
        assert!(loaded.lookup("id-1", "hashA", "").is_some());
    }

    #[test]
    fn skipped_outcomes_not_cached() {
        let mut c = Cache::default();
        c.insert(
            "id-1".into(),
            "hashA".into(),
            "scope-x".into(),
            MutantOutcome::skipped(make_mutant("id-1"), "ty"),
        );
        assert!(c.lookup("id-1", "hashA", "scope-x").is_none());
    }

    #[test]
    fn errored_outcomes_not_cached() {
        let mut c = Cache::default();
        c.insert(
            "id-1".into(),
            "hashA".into(),
            "scope-x".into(),
            MutantOutcome::error(make_mutant("id-1"), "boom".into()),
        );
        assert!(c.lookup("id-1", "hashA", "scope-x").is_none());
    }

    #[test]
    fn timed_out_outcomes_are_cached_and_reused() {
        // Unlike Skipped/Error, a `TimedOut` verdict IS cached. This is what the
        // smart-ordering docs warn about: once a mutant is cached as timed_out,
        // a later run (even one whose learned ordering would now reach the killer
        // in time and kill it) gets the cached timeout back and never re-runs.
        // Locking it here so the "cached timeout is not re-evaluated" caveat
        // can't silently regress by dropping TimedOut from the cache.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cache.json");

        let mut c = Cache::default();
        c.insert(
            "id-1".into(),
            "hashA".into(),
            "scope-x".into(),
            MutantOutcome::timed_out(make_mutant("id-1")),
        );
        // Retained in-memory…
        assert!(matches!(
            c.lookup("id-1", "hashA", "scope-x"),
            Some(MutantOutcome::TimedOut { .. })
        ));
        // …and survives a save/load roundtrip, so the next run reuses it.
        c.save(&path).unwrap();
        assert!(matches!(
            Cache::load(&path).lookup("id-1", "hashA", "scope-x"),
            Some(MutantOutcome::TimedOut { .. })
        ));
    }

    #[test]
    fn load_missing_file_yields_empty_cache() {
        let cache = Cache::load(&PathBuf::from("/nonexistent/cache.json"));
        assert!(cache.lookup("id", "hash", "scope").is_none());
    }

    #[test]
    fn hash_file_is_stable_and_changes_with_content() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("a.txt");
        std::fs::write(&file, b"hello").unwrap();
        let h1 = hash_file(&file).unwrap();
        let h2 = hash_file(&file).unwrap();
        assert_eq!(h1, h2);

        std::fs::write(&file, b"world").unwrap();
        let h3 = hash_file(&file).unwrap();
        assert_ne!(h1, h3);
    }

    #[test]
    fn default_cache_path_is_under_dot_fermut() {
        let p = default_cache_path(Path::new("/proj"));
        assert!(p.ends_with(Path::new(".fermut").join("cache.json")));
    }

    // ---- HMAC integrity tests --------------------------------------------

    fn keyed_cache(key: &[u8]) -> Cache {
        Cache {
            key: Some(key.to_vec()),
            ..Default::default()
        }
    }

    #[test]
    fn hmac_matches_rfc4231_test_case_2() {
        // RFC 4231 §4.3 — known-answer test for HMAC-SHA256. If this fails
        // either the construction is wrong or someone swapped the
        // underlying hash. Either way the integrity story collapses.
        let key = b"Jefe";
        let data = b"what do ya want for nothing?";
        let got = hex::encode(hmac_sha256(key, data).unwrap());
        assert_eq!(
            got,
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn signed_entry_verifies_and_lookup_succeeds_after_roundtrip() {
        let key = b"test-cache-key-with-enough-entropy".to_vec();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cache.json");

        let mut c = keyed_cache(&key);
        c.insert(
            "id-1".into(),
            "hashA".into(),
            "scope-x".into(),
            MutantOutcome::killed(make_mutant("id-1")),
        );
        c.save(&path).unwrap();

        let loaded = Cache::load_with_key(&path, Some(key));
        assert!(
            loaded.lookup("id-1", "hashA", "scope-x").is_some(),
            "signed entry should verify and stay loadable"
        );
    }

    #[test]
    fn relativize_keys_moves_entries_under_the_root_and_re_signs_them() {
        let key = b"test-cache-key-with-enough-entropy".to_vec();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cache.json");
        let root = tmp.path();
        let sep = std::path::MAIN_SEPARATOR;
        let abs = |k: &str| format!("{}{sep}{k}", root.display());

        let mut c = keyed_cache(&key);
        let put = |c: &mut Cache, id: String, h: &str| {
            c.insert(
                id.clone(),
                h.into(),
                "s".into(),
                MutantOutcome::killed(make_mutant(&id)),
            );
        };
        put(&mut c, abs("m.py::f@3:x:a->b"), "old");
        put(&mut c, abs("n.py@9:x:a->b"), "old");
        put(&mut c, "n.py@9:x:a->b".into(), "new"); // already relative: wins
        put(&mut c, "/other/clone/m.py@1:x:a->b".into(), "other");
        c.relativize_keys(root);
        c.relativize_keys(Path::new("")); // not absolute: no-op
        c.save(&path).unwrap();

        let loaded = Cache::load_with_key(&path, Some(key));
        assert_eq!(loaded.dropped_on_load(), 0, "moved entries re-signed");
        assert!(loaded.lookup("m.py::f@3:x:a->b", "old", "s").is_some());
        assert!(loaded.lookup("n.py@9:x:a->b", "new", "s").is_some());
        assert!(loaded
            .lookup(&abs("m.py::f@3:x:a->b"), "old", "s")
            .is_none());
        assert!(loaded
            .lookup("/other/clone/m.py@1:x:a->b", "other", "s")
            .is_some());
        assert_eq!(loaded.len(), 3);
    }

    #[test]
    fn saved_deselection_round_trips_by_key_and_drops_when_tampered() {
        let key = b"test-cache-key".to_vec();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cache.json");
        let d = Deselection {
            deselected: ["t::b".to_string()].into(),
            ran: ["t::a".to_string()].into(),
        };

        let mut c = keyed_cache(&key);
        c.remember_deselection("k1".into(), d.clone());
        c.save(&path).unwrap();
        let loaded = Cache::load_with_key(&path, Some(key.clone()));
        assert_eq!(loaded.deselection("k1"), Some(&d));
        assert_eq!(loaded.deselection("k2"), None, "another key ignores it");

        let raw = std::fs::read_to_string(&path).unwrap();
        let tampered = raw.replace("t::b", "t::a");
        assert_ne!(raw, tampered, "fixture should differ post-tamper");
        std::fs::write(&path, tampered).unwrap();
        let loaded = Cache::load_with_key(&path, Some(key));
        assert_eq!(loaded.deselection("k1"), None, "forged deselection dropped");
    }

    fn basis(tests: &[(&str, &str)]) -> SurvivorBasis {
        SurvivorBasis {
            prefix: "p".into(),
            tests: tests.iter().map(|(t, _)| (*t).to_string()).collect(),
            files: tests
                .iter()
                .map(|(t, fp)| (test_unit(t).to_string(), (*fp).to_string()))
                .collect(),
        }
    }

    #[test]
    fn test_unit_drops_parameters() {
        assert_eq!(test_unit("t.py::TestA::test_m[1]"), "t.py::TestA::test_m");
        assert_eq!(test_unit("t.py::test_x[a::b]"), "t.py::test_x");
        assert_eq!(test_unit("t.py::test_x"), "t.py::test_x");
        assert_eq!(test_unit("t.py"), "t.py");
    }

    #[test]
    fn delta_is_new_tests_and_tests_in_changed_units() {
        let old = basis(&[("a.py::x", "1"), ("a.py::y", "1"), ("b.py::z", "1")]);
        let now = basis(&[("a.py::x", "1"), ("b.py::z", "2"), ("c.py::w", "1")]);
        // a.py::y was removed: not in the delta.
        assert_eq!(now.delta_from(&old), vec!["b.py::z", "c.py::w"]);
        assert!(old.delta_from(&old).is_empty());
    }

    #[test]
    fn basis_is_kept_on_survivors_only_and_signed() {
        let key = b"test-cache-key-with-enough-entropy".to_vec();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cache.json");
        let b = basis(&[("a.py::x", "1")]);

        let mut c = keyed_cache(&key);
        for (id, outcome) in [
            ("s", MutantOutcome::survived(make_mutant("s"))),
            ("k", MutantOutcome::killed(make_mutant("k"))),
            ("t", MutantOutcome::timed_out(make_mutant("t"))),
        ] {
            c.insert_checked(
                id.into(),
                "h".into(),
                "sc".into(),
                outcome,
                false,
                None,
                Some(b.clone()),
            );
        }
        c.save(&path).unwrap();
        let loaded = Cache::load_with_key(&path, Some(key.clone()));
        assert_eq!(loaded.lookup_survivor("s", "h").map(|(_, _, b)| b), Some(b));
        assert!(loaded.lookup_survivor("k", "h").is_none(), "kill: no basis");
        assert!(
            loaded.lookup_survivor("t", "h").is_none(),
            "timeout: no basis"
        );
        assert!(
            loaded.lookup_survivor("s", "other").is_none(),
            "source changed"
        );

        // Dropping a test from the basis would skip a test that kills.
        let raw = std::fs::read_to_string(&path).unwrap();
        let tampered = raw.replace("\"a.py::x\"", "\"a.py::zz\"");
        assert_ne!(raw, tampered);
        std::fs::write(&path, tampered).unwrap();
        let loaded = Cache::load_with_key(&path, Some(key));
        assert!(
            loaded.lookup_survivor("s", "h").is_none(),
            "forged basis dropped"
        );
    }

    #[test]
    fn tampered_entry_dropped_on_load() {
        let key = b"test-cache-key".to_vec();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cache.json");

        let mut c = keyed_cache(&key);
        c.insert(
            "id-1".into(),
            "hashA".into(),
            "scope-x".into(),
            MutantOutcome::survived(make_mutant("id-1")),
        );
        c.save(&path).unwrap();

        // Tamper: flip the serialized status from survived to killed on
        // disk. MAC was computed over the original survived outcome, so
        // verification must fail. Match the lowercase form serde emits.
        let raw = std::fs::read_to_string(&path).unwrap();
        let tampered = raw.replace("\"status\": \"survived\"", "\"status\": \"killed\"");
        assert_ne!(raw, tampered, "fixture should differ post-tamper");
        std::fs::write(&path, tampered).unwrap();

        let loaded = Cache::load_with_key(&path, Some(key));
        assert!(
            loaded.lookup("id-1", "hashA", "scope-x").is_none(),
            "tampered entry must be dropped, not silently trusted"
        );
    }

    #[test]
    fn equiv_checked_marker_roundtrips() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cache.json");
        let mut c = Cache::default();
        c.insert_checked(
            "checked".into(),
            "hashA".into(),
            "scope-x".into(),
            MutantOutcome::survived(make_mutant("checked")),
            true,
            None,
            None,
        );
        c.insert_checked(
            "unchecked".into(),
            "hashA".into(),
            "scope-x".into(),
            MutantOutcome::survived(make_mutant("unchecked")),
            false,
            None,
            None,
        );
        c.save(&path).unwrap();

        let loaded = Cache::load(&path);
        let (_, checked) = loaded.lookup_entry("checked", "hashA", "scope-x").unwrap();
        assert!(checked, "checked marker must persist");
        let (_, unchecked) = loaded
            .lookup_entry("unchecked", "hashA", "scope-x")
            .unwrap();
        assert!(!unchecked, "unchecked marker must persist");
        assert!(loaded.lookup("checked", "hashA", "scope-x").is_some());
    }

    #[test]
    fn legacy_entry_missing_marker_defaults_unchecked() {
        // An on-disk entry written before `equiv_checked` existed has no such
        // field; serde default must load it as unchecked (forcing a one-time
        // reclassify on the next detector-on run) rather than failing to parse.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cache.json");
        let mut c = Cache::default();
        c.insert_checked(
            "id-1".into(),
            "hashA".into(),
            "scope-x".into(),
            MutantOutcome::survived(make_mutant("id-1")),
            true,
            None,
            None,
        );
        c.save(&path).unwrap();
        // Simulate a pre-marker on-disk shape by dropping the field entirely.
        let raw = std::fs::read_to_string(&path).unwrap();
        let mut val: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let entry = &mut val["entries"]["id-1"];
        assert!(
            entry
                .as_object_mut()
                .unwrap()
                .remove("equiv_checked")
                .is_some(),
            "fixture should drop the field"
        );
        std::fs::write(&path, serde_json::to_string(&val).unwrap()).unwrap();
        let loaded = Cache::load(&path);
        let (_, checked) = loaded.lookup_entry("id-1", "hashA", "scope-x").unwrap();
        assert!(!checked, "legacy entry must default to unchecked");
    }

    #[test]
    fn signed_checked_entry_verifies_and_flag_tamper_is_detected() {
        let key = b"test-cache-key-with-enough-entropy".to_vec();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cache.json");

        let mut c = keyed_cache(&key);
        c.insert_checked(
            "id-1".into(),
            "hashA".into(),
            "scope-x".into(),
            MutantOutcome::survived(make_mutant("id-1")),
            true,
            None,
            None,
        );
        c.save(&path).unwrap();

        // Untampered: the checked flag is folded into the MAC, so it verifies.
        let loaded = Cache::load_with_key(&path, Some(key.clone()));
        assert!(
            loaded.lookup("id-1", "hashA", "scope-x").is_some(),
            "signed checked entry should verify"
        );

        // Flip equiv_checked true→false on disk: MAC dropped its suffix so
        // recomputation no longer matches, and the entry is dropped.
        let raw = std::fs::read_to_string(&path).unwrap();
        let tampered = raw.replace("\"equiv_checked\": true", "\"equiv_checked\": false");
        assert_ne!(raw, tampered, "fixture should differ post-tamper");
        std::fs::write(&path, tampered).unwrap();
        let loaded = Cache::load_with_key(&path, Some(key));
        assert!(
            loaded.lookup("id-1", "hashA", "scope-x").is_none(),
            "flipping equiv_checked must invalidate the MAC"
        );
    }

    #[test]
    fn legacy_signed_entry_still_verifies_with_default_marker() {
        // A MAC computed the pre-marker way (no equiv_checked suffix) must
        // still verify once the field defaults to false — otherwise upgrading
        // fermut would silently drop every signed warm-cache entry. Simulate
        // by signing an entry whose equiv_checked is false: the suffix is
        // omitted, matching the legacy byte layout exactly.
        let key = b"test-cache-key-with-enough-entropy".to_vec();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cache.json");

        let mut c = keyed_cache(&key);
        c.insert_checked(
            "id-1".into(),
            "hashA".into(),
            "scope-x".into(),
            MutantOutcome::killed(make_mutant("id-1")),
            false,
            None,
            None,
        );
        c.save(&path).unwrap();

        let loaded = Cache::load_with_key(&path, Some(key));
        assert!(
            loaded.lookup("id-1", "hashA", "scope-x").is_some(),
            "unchecked signed entry must verify like a legacy entry"
        );
    }

    #[test]
    fn unsigned_entry_dropped_when_key_set() {
        // Pre-seed an unsigned cache (simulating an attacker who knows the
        // legacy on-disk shape but doesn't have the key). Loading with a
        // key set should reject it wholesale.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cache.json");
        let mut c = Cache::default();
        c.insert(
            "id-1".into(),
            "hashA".into(),
            "scope-x".into(),
            MutantOutcome::killed(make_mutant("id-1")),
        );
        c.save(&path).unwrap();

        let loaded = Cache::load_with_key(&path, Some(b"test-cache-key".to_vec()));
        assert!(
            loaded.lookup("id-1", "hashA", "scope-x").is_none(),
            "unsigned entries must be rejected once key is set"
        );
    }

    #[test]
    fn wrong_key_drops_entries_signed_by_another_key() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cache.json");
        let mut c = keyed_cache(b"attacker-key");
        c.insert(
            "id-1".into(),
            "hashA".into(),
            "scope-x".into(),
            MutantOutcome::killed(make_mutant("id-1")),
        );
        c.save(&path).unwrap();

        let loaded = Cache::load_with_key(&path, Some(b"legitimate-key".to_vec()));
        assert!(loaded.lookup("id-1", "hashA", "scope-x").is_none());
    }

    #[test]
    fn key_unset_keeps_legacy_unsigned_entries_loadable() {
        // Backwards compat: a project that never sets the key sees the
        // pre-signing behavior. No MAC stored, no verification done.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cache.json");
        let mut c = Cache::default();
        c.insert(
            "id-1".into(),
            "hashA".into(),
            "scope-x".into(),
            MutantOutcome::killed(make_mutant("id-1")),
        );
        c.save(&path).unwrap();

        let loaded = Cache::load_with_key(&path, None);
        assert!(loaded.lookup("id-1", "hashA", "scope-x").is_some());
    }

    #[test]
    fn kept_output_is_never_cached() {
        let mut c = Cache::default();
        c.insert(
            "id-1".into(),
            "hashA".into(),
            "scope-x".into(),
            killed_by_a("id-1").with_killer_output(Some("E   secret=hunter2".into())),
        );
        let hit = c.lookup("id-1", "hashA", "scope-x").expect("cached");
        assert_eq!(hit.killer(), Some("tests/test_a.py::test_a"));
        assert!(
            matches!(
                hit,
                MutantOutcome::Killed {
                    killer_output: None,
                    ..
                }
            ),
            "{hit:?}"
        );
    }

    // ---- killer-keyed lookup ----------------------------------------------

    fn killed_by_a(id: &str) -> MutantOutcome {
        MutantOutcome::killed_by(make_mutant(id), Some("tests/test_a.py::test_a".into()))
    }

    fn insert_killer(c: &mut Cache, killer_scope: &str) {
        c.insert_checked(
            "id-1".into(),
            "hashA".into(),
            "scope-x".into(),
            killed_by_a("id-1"),
            false,
            Some(killer_scope.into()),
            None,
        );
    }

    #[test]
    fn lookup_killer_hits_on_matching_killer_scope() {
        let mut c = Cache::default();
        insert_killer(&mut c, "ks-1");
        let (out, killer) = c
            .lookup_killer("id-1", "hashA", |t| {
                assert_eq!(t, "tests/test_a.py::test_a");
                Some("ks-1".into())
            })
            .expect("killer hit");
        assert_eq!(killer, "tests/test_a.py::test_a");
        assert_eq!(out.killer(), Some("tests/test_a.py::test_a"));
        // Full key stays as written: a killer hit is not a scope hit.
        assert!(c.lookup("id-1", "hashA", "scope-y").is_none());
    }

    #[test]
    fn lookup_killer_misses_on_changed_scope_hash_or_uncovered_killer() {
        let mut c = Cache::default();
        insert_killer(&mut c, "ks-1");
        assert!(c
            .lookup_killer("id-1", "hashA", |_| Some("ks-2".into()))
            .is_none());
        assert!(c
            .lookup_killer("id-1", "hashB", |_| Some("ks-1".into()))
            .is_none());
        assert!(c.lookup_killer("id-1", "hashA", |_| None).is_none());
        assert!(c
            .lookup_killer("nope", "hashA", |_| Some("ks-1".into()))
            .is_none());
    }

    #[test]
    fn killer_scope_dropped_for_outcomes_without_a_killer() {
        let mut c = Cache::default();
        for (id, outcome) in [
            ("s", MutantOutcome::survived(make_mutant("s"))),
            ("k", MutantOutcome::killed(make_mutant("k"))),
            ("t", MutantOutcome::timed_out(make_mutant("t"))),
        ] {
            c.insert_checked(
                id.into(),
                "h".into(),
                "sc".into(),
                outcome,
                false,
                Some("ks".into()),
                None,
            );
            assert!(c.entries[id].killer_scope.is_none(), "{id}");
            assert!(c.lookup_killer(id, "h", |_| Some("ks".into())).is_none());
        }
    }

    #[test]
    fn killer_fields_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cache.json");
        let mut c = Cache::default();
        insert_killer(&mut c, "ks-1");
        c.save(&path).unwrap();
        let loaded = Cache::load(&path);
        assert!(loaded
            .lookup_killer("id-1", "hashA", |_| Some("ks-1".into()))
            .is_some());
    }

    #[test]
    fn mac_covers_killer_fields() {
        let key = b"test-cache-key-with-enough-entropy".to_vec();
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("cache.json");
        let mut c = keyed_cache(&key);
        insert_killer(&mut c, "ks-1");
        c.save(&path).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();

        // Untampered verifies.
        assert!(Cache::load_with_key(&path, Some(key.clone()))
            .lookup("id-1", "hashA", "scope-x")
            .is_some());

        for (what, tampered) in [
            ("killer_scope", raw.replace("\"ks-1\"", "\"ks-forged\"")),
            (
                "killer",
                raw.replace("test_a.py::test_a", "test_a.py::test_other"),
            ),
            (
                "killer_scope removed",
                raw.replace("\"killer_scope\": \"ks-1\",", ""),
            ),
        ] {
            assert_ne!(raw, tampered, "{what}: fixture should differ");
            std::fs::write(&path, tampered).unwrap();
            assert!(
                Cache::load_with_key(&path, Some(key.clone()))
                    .lookup("id-1", "hashA", "scope-x")
                    .is_none(),
                "tampered {what} must fail MAC verification"
            );
        }
    }

    #[test]
    fn remove_drops_entry() {
        let mut c = Cache::default();
        insert_killer(&mut c, "ks-1");
        c.remove("id-1");
        assert!(c.lookup("id-1", "hashA", "scope-x").is_none());
    }
}
