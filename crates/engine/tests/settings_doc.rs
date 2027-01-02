//! Keeps docs/SETTINGS.md in step with the settings structs.

use std::{collections::BTreeMap, path::Path};

/// How often each name stands there. Two sections may have a setting of the same name.
type Names = BTreeMap<String, usize>;

/// The structs a reader of the settings file fills in, and the one of the project file.
const SETTINGS_STRUCTS: [&str; 7] = [
    "Settings", "Worker", "Provider", "Reviews", "Work", "Repairs", "Board",
];
const PROJECT_STRUCTS: [&str; 1] = ["Config"];

fn source(rel_path: &str) -> Vec<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join(rel_path);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read {path:?}: {e}"))
        .lines()
        .map(str::to_owned)
        .collect()
}

/// A field name stands at the start of a line and before its first colon.
fn field_of(line: &str) -> Option<&str> {
    let head = line.trim();
    if head.starts_with("//") || head.starts_with('#') {
        return None;
    }
    let (name, _) = head.split_once(':')?;
    let last = name.split_whitespace().last()?;
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '_';
    (last.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && last.chars().all(plain))
        .then_some(last)
}

/// The field names of the named structs, read from the source text of one file.
fn fields(rel_path: &str, structs: &[&str]) -> Names {
    let mut names = Names::new();
    let mut inside = false;
    for line in source(rel_path) {
        let trimmed = line.trim();
        if inside {
            if trimmed == "}" {
                inside = false;
                continue;
            }
            if let Some(field) = field_of(&line) {
                *names.entry(field.to_owned()).or_default() += 1;
            }
            continue;
        }
        if structs
            .iter()
            .any(|s| trimmed.starts_with(&format!("pub struct {s} ")))
        {
            inside = true;
        }
    }
    assert!(!names.is_empty(), "no field was read from {rel_path}");
    names
}

/// The names in the first column of every table of the page, in backticks.
fn named_settings(page: &str) -> Names {
    let mut names = Names::new();
    let cells = page
        .lines()
        .filter(|l| l.starts_with('|'))
        .filter_map(|l| l.split('|').nth(1))
        .map(str::trim)
        .filter_map(|cell| cell.strip_prefix('`').and_then(|c| c.strip_suffix('`')))
        .filter(|name| {
            name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
        .map(str::to_owned);
    for name in cells {
        *names.entry(name).or_default() += 1;
    }
    names
}

/// Every setting of the code, from both files.
fn known() -> Names {
    let mut known = fields("settings.rs", &SETTINGS_STRUCTS);
    for (name, n) in fields("project.rs", &PROJECT_STRUCTS) {
        *known.entry(name).or_default() += n;
    }
    known
}

/// The names that stand more often in `a` than in `b`.
fn more_often(a: &Names, b: &Names) -> Vec<String> {
    a.iter()
        .filter(|(name, n)| *n > b.get(*name).unwrap_or(&0))
        .map(|(name, _)| name.clone())
        .collect()
}

fn doc() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/SETTINGS.md");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {path:?}: {e}"))
}

#[test]
fn every_setting_stands_on_the_page_as_a_backticked_name() {
    let missing = more_often(&known(), &named_settings(&doc()));
    assert!(
        missing.is_empty(),
        "docs/SETTINGS.md does not name these settings\n  missing: {missing:?}"
    );
}

#[test]
fn the_page_names_no_setting_that_does_not_exist() {
    let stale = more_often(&named_settings(&doc()), &known());
    assert!(
        stale.is_empty(),
        "docs/SETTINGS.md names settings the code does not have\n  stale: {stale:?}"
    );
}
