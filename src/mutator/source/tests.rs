use super::*;
use crate::report::testing::make_mutant;

/// `body` written to a temp file, and a mutant on its 1-based `line`.
fn at(body: &str, line: u32) -> (tempfile::TempDir, Mutant) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("m.py");
    std::fs::write(&file, body).unwrap();
    let m = Mutant {
        file,
        line,
        ..make_mutant()
    };
    (dir, m)
}

#[test]
fn enclosing_symbol_finds_def() {
    let src = "def outer():\n    pass\n\ndef target(x):\n    if x >= 0:\n        return x\n";
    let (_d, m) = at(src, 5);
    let sym = enclosing_symbol(&m).expect("found");
    assert_eq!(sym.kind, "def");
    assert_eq!(sym.name, "target");
}

#[test]
fn enclosing_symbol_finds_class_when_no_def() {
    let (_d, m) = at("class C:\n    x = 1\n    y = 2\n", 3);
    let sym = enclosing_symbol(&m).expect("found");
    assert_eq!(sym.kind, "class");
    assert_eq!(sym.name, "C");
}

#[test]
fn enclosing_symbol_handles_async_def() {
    let (_d, m) = at("async def fetch(u):\n    return await go(u)\n", 2);
    let sym = enclosing_symbol(&m).expect("found");
    assert_eq!(sym.kind, "def");
    assert_eq!(sym.name, "fetch");
}

#[test]
fn enclosing_symbol_none_at_module_scope() {
    let (_d, m) = at("x = 1\ny = 2\n", 1);
    assert!(enclosing_symbol(&m).is_none());
}

#[test]
fn enclosing_symbol_skips_headers_without_an_identifier() {
    // `def (`, `async def (`, `class :` have no name to extract; the scan
    // walks past them to the real enclosing def.
    let src = "def outer():\n  def (:\n   async def (:\n    class :\n     x = 1\n";
    let (_d, m) = at(src, 5);
    assert_eq!(enclosing_symbol(&m).expect("found outer").name, "outer");
}

#[test]
fn source_snippet_marks_the_line_and_tolerates_bad_input() {
    let (_d, m) = at("a\nb\nc\n", 2);
    assert_eq!(render_source_snippet(&m, 0), "► b\n");
    let m1 = Mutant {
        line: 1,
        ..m.clone()
    };
    assert_eq!(render_source_snippet(&m1, 5), "► a\n  b\n  c\n");
    let m4 = Mutant {
        line: 4,
        ..m.clone()
    };
    assert_eq!(render_source_snippet(&m4, 1), "");
    let missing = Mutant {
        file: "/nonexistent/snippet.py".into(),
        line: 1,
        ..m
    };
    assert_eq!(render_source_snippet(&missing, 1), "");
}
