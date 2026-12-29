//! Generated JSON Schemas for fermut's JSON outputs, plus a markdown
//! field-table rendering of each. The files are committed under
//! `docs/reference/schemas/` and embedded into `docs/reference/output-schemas.md`
//! via pymdownx snippets, so the published reference is the Rust types. A golden
//! test fails when a type drifts from its committed files; regenerate with
//! `FERMUT_BLESS_SCHEMAS=1 cargo test --lib schema`.
//!
//! Test-only: the schemas are documentation, never emitted at runtime. Adding
//! an output is one entry in [`outputs`] plus a `JsonSchema` derive on its type.
//! Field descriptions are the types' `///` doc comments, so those are written
//! for users of the JSON, not for readers of the Rust.

use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::path::{Path, PathBuf};

use schemars::generate::{Contract, SchemaSettings};
use schemars::{JsonSchema, Schema};
use serde_json::{Map, Value};

use super::subcmd::next::NextEntry;
use super::subcmd::score::ScoreReport;
use crate::history::HistoryEntry;
use crate::report::ReportView;

/// Directory (repo-relative) the committed artifacts live in.
const OUT_DIR: &str = "docs/reference/schemas";

/// One documented JSON output: `name` is the artifact filename stem.
struct Output {
    name: &'static str,
    title: &'static str,
    source: &'static str,
    schema: Schema,
}

/// Draft-07 (schemars 1 defaults to 2020-12) so the dialect and
/// `#/definitions/...` refs stay stable for consumers. Serialize contract:
/// these describe what fermut writes, so a field serde skips when empty is
/// optional.
fn schema_of<T: JsonSchema>(title: &str) -> Schema {
    let mut schema = SchemaSettings::draft07()
        .with(|s| s.contract = Contract::Serialize)
        .into_generator()
        .into_root_schema_for::<T>();
    schema.insert("title".into(), title.into());
    schema
}

fn outputs() -> Vec<Output> {
    vec![
        Output {
            name: "report",
            title: "Run report",
            source: "`fermut run --json`, `fermut merge --json`, `.fermut/last.json`",
            schema: schema_of::<ReportView>("Run report"),
        },
        Output {
            name: "next",
            title: "Next",
            source: "`fermut next` (JSON is the default format)",
            schema: schema_of::<Vec<NextEntry>>("Next"),
        },
        Output {
            name: "score",
            title: "Score",
            source: "`fermut score --format json`",
            schema: schema_of::<ScoreReport>("Score"),
        },
        Output {
            name: "history-entry",
            title: "History entry",
            source: "one line of `.fermut/history.jsonl`",
            schema: schema_of::<HistoryEntry>("History entry"),
        },
    ]
}

/// A generated file: repo-relative path + full contents.
struct GeneratedFile {
    rel_path: String,
    contents: String,
}

/// One `.schema.json` and one `.md` field table per output.
fn generated_files() -> Vec<GeneratedFile> {
    let outputs = outputs();
    let shared = shared_definitions(&outputs);
    let mut files = Vec::new();
    for o in outputs {
        let mut json = serde_json::to_string_pretty(&o.schema).expect("schema serializes");
        json.push('\n');
        files.push(GeneratedFile {
            rel_path: format!("{OUT_DIR}/{}.schema.json", o.name),
            contents: json,
        });
        files.push(GeneratedFile {
            rel_path: format!("{OUT_DIR}/{}.md", o.name),
            contents: render_md(&o, &shared),
        });
    }
    files
}

/// `obj`'s entries sorted by key, independent of serde_json's `preserve_order`.
fn sorted(obj: &Map<String, Value>) -> Vec<(&String, &Value)> {
    let mut entries: Vec<_> = obj.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    entries
}

/// Definition names used by more than one output. All partials land on one
/// page, so [`render_md`] qualifies these to keep headings (anchors) unique.
fn shared_definitions(outputs: &[Output]) -> HashSet<String> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    for o in outputs {
        if let Some(Value::Object(defs)) = o.schema.get("definitions") {
            for name in defs.keys() {
                *seen.entry(name.clone()).or_default() += 1;
            }
        }
    }
    seen.into_iter()
        .filter(|(_, n)| *n > 1)
        .map(|(name, _)| name)
        .collect()
}

/// The root object at `##`, then each referenced definition at `###`,
/// alphabetically. A definition in `shared` is headed `Name (Title)`.
fn render_md(o: &Output, shared: &HashSet<String>) -> String {
    let mut s = String::from(
        "<!-- Generated from the Rust type by `cargo test --lib schema`. \
         Do not edit by hand; regenerate with FERMUT_BLESS_SCHEMAS=1. -->\n\n",
    );
    let root = o.schema.as_object().expect("root schema is an object");
    render_object(&mut s, "##", o.title, o.source, root);
    if let Some(Value::Object(defs)) = root.get("definitions") {
        let objects = sorted(defs)
            .into_iter()
            .filter_map(|(name, sch)| Some((name, sch.as_object()?)));
        for (name, obj) in objects {
            let heading = if shared.contains(name) {
                format!("{name} ({})", o.title)
            } else {
                name.clone()
            };
            render_object(&mut s, "###", &heading, "", obj);
        }
    }
    let trimmed = s.trim_end().len();
    s.truncate(trimmed);
    s.push('\n');
    s
}

/// One schema as a heading, optional source and description, then whichever
/// of these fits: a property table; a value list (string enum); one table per
/// variant (an internally tagged enum, like an outcome's `status`); or the
/// element type of an array root.
fn render_object(
    s: &mut String,
    level: &str,
    heading: &str,
    source: &str,
    obj: &Map<String, Value>,
) {
    let _ = write!(s, "{level} {heading}\n\n");
    if !source.is_empty() {
        let _ = write!(s, "Source: {source}\n\n");
    }
    if let Some(desc) = description(obj) {
        let _ = write!(s, "{desc}\n\n");
    }
    if let Some(values) = enum_values(obj) {
        let _ = write!(s, "One of: {}.\n\n", values.join(", "));
        return;
    }
    if let Some(Value::Array(variants)) = obj.get("oneOf") {
        for v in variants.iter().filter_map(Value::as_object) {
            let Some((tag, value)) = variant_tag(v) else {
                continue;
            };
            let _ = write!(s, "#### {heading}: `{tag}` = `{value}`\n\n");
            if let Some(desc) = description(v) {
                let _ = write!(s, "{desc}\n\n");
            }
            let mut v = v.clone();
            v["properties"][tag]["description"] =
                format!("Always `{value}` for this variant.").into();
            render_table(s, &v);
        }
        return;
    }
    if obj.get("type").and_then(Value::as_str) == Some("array") {
        if let Some(items) = obj.get("items") {
            let _ = write!(s, "An array of {}.\n\n", type_label(items));
        }
        return;
    }
    render_table(s, obj);
}

fn render_table(s: &mut String, obj: &Map<String, Value>) {
    let Some(Value::Object(props)) = obj.get("properties") else {
        return;
    };
    let required: Vec<&str> = obj
        .get("required")
        .and_then(Value::as_array)
        .map(|r| r.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    s.push_str("| Field | Type | Required | Description |\n|---|---|---|---|\n");
    for (field, sch) in sorted(props) {
        let required = if required.contains(&field.as_str()) {
            "yes"
        } else {
            "no"
        };
        let desc = sch.as_object().and_then(description).unwrap_or_default();
        let _ = writeln!(
            s,
            "| `{field}` | {} | {required} | {desc} |",
            type_label(sch)
        );
    }
    s.push('\n');
}

/// The string values of an `enum`, or of a `oneOf` whose every branch is a
/// `const` (schemars' shape for an enum with documented variants). A `pattern`
/// branch (`anyOf` then) stands for the names it matches.
fn enum_values(obj: &Map<String, Value>) -> Option<Vec<String>> {
    let tick = |v: &Value| v.as_str().map(|v| format!("`{v}`"));
    if let Some(Value::Array(values)) = obj.get("enum") {
        return values.iter().map(tick).collect();
    }
    let Some(Value::Array(variants)) = obj.get("oneOf").or_else(|| obj.get("anyOf")) else {
        return None;
    };
    // Undocumented variants come grouped as one `enum` branch.
    let mut values = Vec::new();
    for v in variants {
        match (v.get("const"), v.get("enum")) {
            (Some(c), _) => values.push(tick(c)?),
            (None, Some(Value::Array(e))) => {
                values.extend(e.iter().map(tick).collect::<Option<Vec<_>>>()?)
            }
            _ => values.push(format!("a match of {}", tick(v.get("pattern")?)?)),
        }
    }
    Some(values)
}

/// The `(field, value)` pair a tagged-enum variant is told apart by: its one
/// property with a `const`.
fn variant_tag(v: &Map<String, Value>) -> Option<(&str, &str)> {
    let Some(Value::Object(props)) = v.get("properties") else {
        return None;
    };
    sorted(props)
        .into_iter()
        .find_map(|(k, p)| Some((k.as_str(), p.get("const")?.as_str()?)))
}

/// A cell-safe one-line description: newlines folded, `|` escaped.
fn description(obj: &Map<String, Value>) -> Option<String> {
    let raw = obj.get("description")?.as_str()?;
    let flat = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    (!flat.is_empty()).then(|| flat.replace('|', "\\|"))
}

/// A short type label: a referenced type name, a primitive, a `const` value,
/// `array of X`, `object of X`, or `X or null` for a nullable field.
fn type_label(schema: &Value) -> String {
    let Value::Object(o) = schema else {
        return "any".to_string();
    };
    if let Some(r) = o.get("$ref").and_then(Value::as_str) {
        return r.rsplit('/').next().unwrap_or(r).to_string();
    }
    if let Some(c) = o.get("const") {
        return format!("`{c}`");
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(Value::Array(group)) = o.get(key) {
            if !group.is_empty() {
                return group
                    .iter()
                    .map(type_label)
                    .collect::<Vec<_>>()
                    .join(" or ");
            }
        }
    }
    match o.get("type") {
        Some(Value::String(t)) => label_for_instance(t, o),
        Some(Value::Array(ts)) => ts
            .iter()
            .filter_map(Value::as_str)
            .map(|t| label_for_instance(t, o))
            .collect::<Vec<_>>()
            .join(" or "),
        _ => match o.get("additionalProperties") {
            Some(ap) => format!("object of {}", type_label(ap)),
            None => "object".to_string(),
        },
    }
}

fn label_for_instance(t: &str, o: &Map<String, Value>) -> String {
    match (t, o.get("items"), o.get("additionalProperties")) {
        ("array", Some(Value::Array(items)), _) => items.first().map_or_else(
            || "array".to_string(),
            |i| format!("array of {}", type_label(i)),
        ),
        ("array", Some(item), _) => format!("array of {}", type_label(item)),
        ("object", _, Some(ap)) => format!("object of {}", type_label(ap)),
        (other, _, _) => other.to_string(),
    }
}

/// Repo root: the crate root.
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Compare (or, with `bless`, write) `files` under `root`, and flag artifact
/// files in `root/OUT_DIR` that no output produces any more. Returns the stale
/// or orphaned paths (empty after a bless). CRLF checkouts still match.
fn sync(root: &Path, files: &[GeneratedFile], bless: bool) -> Vec<String> {
    let mut stale = Vec::new();
    for f in files {
        let path = root.join(&f.rel_path);
        if bless {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &f.contents).unwrap();
        } else if std::fs::read_to_string(&path)
            .unwrap_or_default()
            .replace("\r\n", "\n")
            != f.contents
        {
            stale.push(f.rel_path.clone());
        }
    }
    let Ok(entries) = std::fs::read_dir(root.join(OUT_DIR)) else {
        return stale;
    };
    for entry in entries {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        let artifact_like = name.ends_with(".schema.json") || name.ends_with(".md");
        if name.starts_with('.') || !artifact_like || !entry.file_type().unwrap().is_file() {
            continue;
        }
        let rel = format!("{OUT_DIR}/{name}");
        if files.iter().any(|f| f.rel_path == rel) {
            continue;
        }
        if bless {
            std::fs::remove_file(root.join(&rel)).unwrap();
        } else {
            stale.push(rel);
        }
    }
    stale
}

#[test]
fn generated_schemas_match_committed() {
    let bless = std::env::var_os("FERMUT_BLESS_SCHEMAS").is_some();
    let stale = sync(&repo_root(), &generated_files(), bless);
    assert!(
        stale.is_empty(),
        "schema docs are stale or orphaned: {stale:?}\n\
         regenerate with: FERMUT_BLESS_SCHEMAS=1 cargo test --lib schema"
    );
}

/// A rendered markdown line a JSON reader can't use: a table row with an
/// empty Description cell, or rustdoc link syntax leaking through.
fn badly_documented(line: &str) -> bool {
    let undocumented = line.starts_with("| `") && line.trim_end().ends_with("|  |");
    undocumented
        || ["crate::", "Self::", "`]", "](Self", "](crate"]
            .iter()
            .any(|p| line.contains(p))
}

/// Every published field explains itself, in words for a JSON reader.
#[test]
fn every_schema_field_has_a_user_facing_description() {
    let files = generated_files();
    let bad: Vec<_> = files
        .iter()
        .filter(|f| f.rel_path.ends_with(".md"))
        .flat_map(|f| f.contents.lines().map(move |l| (&f.rel_path, l)))
        .filter(|(_, l)| badly_documented(l))
        .collect();
    assert!(bad.is_empty(), "fix these `///` doc comments: {bad:#?}");
}

#[test]
fn badly_documented_flags_blank_descriptions_and_rustdoc_links() {
    assert!(badly_documented("| `x` | integer | no |  |"));
    assert!(badly_documented("| `x` | integer | no | See [`Foo`]. |"));
    assert!(badly_documented("Uses crate::report."));
    assert!(!badly_documented("| `x` | integer | no | X. |"));
}

#[test]
fn headings_are_unique_across_the_embedded_page() {
    let mut seen = HashSet::new();
    for f in generated_files()
        .iter()
        .filter(|f| f.rel_path.ends_with(".md"))
    {
        for h in f.contents.lines().filter(|l| l.starts_with('#')) {
            assert!(seen.insert(h.to_string()), "duplicate heading {h:?}");
        }
    }
}

#[test]
fn sync_reports_missing_stale_and_orphaned_files_and_bless_fixes_them() {
    let root = std::env::temp_dir().join(format!("fermut-schema-sync-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let file = |name: &str, contents: &str| GeneratedFile {
        rel_path: format!("{OUT_DIR}/{name}"),
        contents: contents.to_string(),
    };
    let files = [file("a.md", "a\nb\n"), file("a.schema.json", "{}\n")];
    let dir = root.join(OUT_DIR);

    assert_eq!(
        sync(&root, &files, false).len(),
        2,
        "missing files are stale"
    );
    assert!(sync(&root, &files, true).is_empty());
    assert!(sync(&root, &files, false).is_empty());

    std::fs::write(dir.join("a.md"), "a\r\nb\r\n").unwrap();
    assert!(sync(&root, &files, false).is_empty(), "CRLF still matches");

    std::fs::write(dir.join("a.schema.json"), "{\"x\":1}\n").unwrap();
    std::fs::write(dir.join("old.md"), "gone\n").unwrap();
    std::fs::write(dir.join(".DS_Store"), "").unwrap();
    let mut stale = sync(&root, &files, false);
    stale.sort();
    assert_eq!(
        stale,
        [
            format!("{OUT_DIR}/a.schema.json"),
            format!("{OUT_DIR}/old.md")
        ]
    );

    assert!(sync(&root, &files, true).is_empty());
    assert!(!dir.join("old.md").exists());
    assert!(
        dir.join(".DS_Store").exists(),
        "non-artifacts survive bless"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn type_label_covers_every_schema_shape() {
    use serde_json::json;
    let label = |v: Value| type_label(&v);
    assert_eq!(label(json!(true)), "any");
    assert_eq!(label(json!({"$ref": "#/definitions/Foo"})), "Foo");
    assert_eq!(
        label(json!({"const": "killed", "type": "string"})),
        "`\"killed\"`"
    );
    assert_eq!(
        label(json!({"anyOf": [{"$ref": "#/definitions/Foo"}, {"type": "null"}]})),
        "Foo or null"
    );
    assert_eq!(label(json!({"type": ["number", "null"]})), "number or null");
    assert_eq!(
        label(json!({"type": "array", "items": {"type": "string"}})),
        "array of string"
    );
    assert_eq!(
        label(json!({"type": "array", "items": [{"type": "integer"}, {"type": "integer"}]})),
        "array of integer"
    );
    assert_eq!(label(json!({"type": "array"})), "array");
    assert_eq!(
        label(json!({"type": "object", "additionalProperties": {"type": "string"}})),
        "object of string"
    );
    assert_eq!(label(json!({"type": "object"})), "object");
    assert_eq!(label(json!({})), "object");
    assert_eq!(label(json!({"anyOf": []})), "object");
    assert_eq!(
        label(json!({"additionalProperties": {"type": "integer"}})),
        "object of integer"
    );
    assert_eq!(label(json!({"type": "array", "items": []})), "array");
}

#[test]
fn render_object_lists_enums_and_splits_tagged_variants() {
    use serde_json::json;
    let obj = |v: Value| v.as_object().unwrap().clone();

    let mut s = String::new();
    render_object(
        &mut s,
        "###",
        "Ease",
        "",
        &obj(json!({"type": "string", "enum": ["low", "high"]})),
    );
    assert_eq!(s, "### Ease\n\nOne of: `low`, `high`.\n\n");

    let mut s = String::new();
    let consts = json!({"oneOf": [{"const": "a", "description": "A."}, {"const": "b"}]});
    render_object(&mut s, "###", "Op", "", &obj(consts));
    assert_eq!(s, "### Op\n\nOne of: `a`, `b`.\n\n");

    let mut s = String::new();
    let tagged = json!({"oneOf": [{
        "type": "object",
        "description": "Gone.",
        "properties": {"status": {"type": "string", "const": "killed"}, "x": {"type": "integer", "description": "X."}},
        "required": ["status"]
    }]});
    render_object(&mut s, "###", "Outcome", "", &obj(tagged));
    assert!(
        s.contains("#### Outcome: `status` = `killed`\n\nGone.\n\n"),
        "{s}"
    );
    assert!(s.contains("| `x` | integer | no | X. |"), "{s}");

    let mut s = String::new();
    let untagged = json!({"oneOf": [{"type": "object"}]});
    render_object(&mut s, "###", "Odd", "", &obj(untagged));
    assert_eq!(s, "### Odd\n\n", "untagged variants are skipped");

    let mut s = String::new();
    render_object(&mut s, "###", "Bare", "", &obj(json!({"type": "object"})));
    assert_eq!(s, "### Bare\n\n", "no properties, no table");
}

#[test]
fn description_folds_whitespace_escapes_pipes_and_drops_blank() {
    use serde_json::json;
    let obj = |v: Value| v.as_object().unwrap().clone();
    assert_eq!(
        description(&obj(json!({"description": "a\n   b | c"}))).as_deref(),
        Some("a b \\| c")
    );
    assert_eq!(description(&obj(json!({"description": " \n "}))), None);
}
