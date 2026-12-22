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
        sources: BTreeMap::new(),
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
fn delta_includes_tests_whose_source_changed() {
    let with = |a: &str, b: &str| {
        let mut x = basis(&[("a.py::x", "1"), ("a.py::y", "1")]);
        x.sources = [("a.py::x".into(), a.into()), ("a.py::y".into(), b.into())].into();
        x
    };
    assert_eq!(
        with("s1", "s2").delta_from(&with("s1", "s1")),
        vec!["a.py::y"]
    );
    assert!(with("s1", "s1").delta_from(&with("s1", "s1")).is_empty());
    // No sources recorded before: every test counts as changed once.
    let old = basis(&[("a.py::x", "1"), ("a.py::y", "1")]);
    assert_eq!(with("s1", "s1").delta_from(&old).len(), 2);
}

#[test]
fn rerun_delta_gives_up_when_most_tests_changed() {
    let with = |a: &str, b: &str| {
        let mut x = basis(&[("a.py::x", "1"), ("a.py::y", "1")]);
        x.sources = [("a.py::x".into(), a.into()), ("a.py::y".into(), b.into())].into();
        x
    };
    let old = with("s1", "s1");
    assert_eq!(
        with("s1", "s2").rerun_delta(&old),
        Some(vec!["a.py::y".into()])
    );
    assert_eq!(with("s1", "s1").rerun_delta(&old), Some(vec![]));
    assert_eq!(with("s2", "s2").rerun_delta(&old), None);
}

#[test]
fn survivor_with_sources_is_served_across_a_source_edit() {
    let mut b = basis(&[("a.py::x", "1")]);
    let mut c = Cache::default();
    let put = |c: &mut Cache, b: &SurvivorBasis| {
        c.insert_checked(
            "s".into(),
            "h".into(),
            "sc".into(),
            MutantOutcome::survived(make_mutant("s")),
            false,
            None,
            Some(b.clone()),
        );
    };
    put(&mut c, &b);
    assert!(c.lookup_survivor("s", "other").is_none(), "no sources");
    b.sources = [("a.py::x".into(), "s1".into())].into();
    put(&mut c, &b);
    assert_eq!(c.lookup_survivor("s", "other").map(|(_, _, b)| b), Some(b));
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
fn lookup_killer_with_coverage_scope_ignores_the_identity_hash() {
    let mut c = Cache::default();
    let ks = format!("{COV_KILLER_TAG}ks-1");
    insert_killer(&mut c, &ks);
    // Source edited elsewhere: the identity hash moved, the killer's didn't.
    assert!(c
        .lookup_killer("id-1", "hashB", |_| Some(ks.clone()))
        .is_some());
    let other = format!("{COV_KILLER_TAG}ks-2");
    assert!(c
        .lookup_killer("id-1", "hashB", |_| Some(other.clone()))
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
