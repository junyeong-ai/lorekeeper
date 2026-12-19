//! Generates the parser identities `content/recipe.rs` hashes into every processing recipe.
//!
//! Generated rather than listed: what a projection crate runs is every package it resolves
//! to, and a hand-written list is a copy of that closure that nothing compares. Such a list
//! named serde-saphyr but not granit-parser, the YAML parser serde-saphyr runs, and
//! html5ever but not web_atoms, which holds the tag names it parses into.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::PathBuf;

use toml_edit::{ArrayOfTables, Item, Value};

/// The external crates the hashed projection sources call to decode, parse, rewrite or
/// render input, with the YAML and template engines the manual recipe and page rendering
/// read. Every package they resolve to in `Cargo.lock` enters the recipe, so a refresh
/// anywhere beneath them re-derives projections. A crate that only moves the bytes
/// (`reqwest`) or dates an admission (`jiff`) is not one.
const PROJECTION_CRATES: &[&str] = &[
    "aho-corasick",
    "dom_smoothie",
    "encoding_rs",
    "htmd",
    "html5ever",
    "markup5ever_rcdom",
    "mime",
    "minijinja",
    "pulldown-cmark",
    "pulldown-cmark-to-cmark",
    "regex",
    "serde",
    "serde-saphyr",
    "serde_json",
    "unicode-normalization",
    "url",
];

struct Package {
    name: String,
    version: String,
    source: Option<String>,
    dependencies: Vec<String>,
}

fn main() {
    let lock = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
        .join("../../Cargo.lock");
    println!("cargo:rerun-if-changed={}", lock.display());
    let text =
        std::fs::read_to_string(&lock).unwrap_or_else(|e| panic!("read {}: {e}", lock.display()));
    let document = toml_edit::Document::parse(text)
        .unwrap_or_else(|e| panic!("parse {}: {e}", lock.display()));
    let packages = document
        .as_item()
        .get("package")
        .and_then(Item::as_array_of_tables)
        .map(read_packages)
        .expect("Cargo.lock lists its packages");

    let mut pending = Vec::new();
    for root in PROJECTION_CRATES {
        let resolved = (0..packages.len())
            .filter(|&index| packages[index].name == *root)
            .collect::<Vec<_>>();
        // A workspace member has no source; its version is a release stamp, not a parser.
        assert!(
            !resolved.is_empty()
                && resolved
                    .iter()
                    .all(|&index| packages[index].source.is_some()),
            "projection crate `{root}` is not an external package in Cargo.lock"
        );
        pending.extend(resolved);
    }
    let mut closure = BTreeSet::new();
    while let Some(index) = pending.pop() {
        if closure.insert(index) {
            pending.extend(
                packages[index]
                    .dependencies
                    .iter()
                    .map(|spec| resolve(&packages, spec)),
            );
        }
    }

    let identities = closure
        .into_iter()
        .map(|index| (&packages[index].name, &packages[index].version))
        .collect::<BTreeSet<_>>();
    let mut out = String::from("&[\n");
    for (name, version) in identities {
        writeln!(out, "    ({name:?}, {version:?}),").unwrap();
    }
    out.push(']');
    let dest =
        PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR")).join("parser_identities.rs");
    std::fs::write(&dest, out).unwrap_or_else(|e| panic!("write {}: {e}", dest.display()));
}

fn read_packages(tables: &ArrayOfTables) -> Vec<Package> {
    tables
        .iter()
        .map(|table| {
            let field = |key| table.get(key).and_then(Item::as_str).map(str::to_owned);
            Package {
                name: field("name").expect("locked package name"),
                version: field("version").expect("locked package version"),
                source: field("source"),
                dependencies: table
                    .get("dependencies")
                    .and_then(Item::as_array)
                    .map(|specs| {
                        specs
                            .iter()
                            .map(|spec| Value::as_str(spec).expect("dependency spec").to_owned())
                            .collect()
                    })
                    .unwrap_or_default(),
            }
        })
        .collect()
}

/// Cargo.lock names a dependency by its name, adding the version and then the
/// parenthesized source only where the shorter spelling would be ambiguous.
fn resolve(packages: &[Package], spec: &str) -> usize {
    let mut parts = spec.splitn(3, ' ');
    let name = parts.next().expect("dependency name");
    let version = parts.next();
    let source = parts
        .next()
        .map(|source| source.trim_start_matches('(').trim_end_matches(')'));
    let matches = (0..packages.len())
        .filter(|&index| {
            let package = &packages[index];
            package.name == name
                && version.is_none_or(|version| package.version == version)
                && source.is_none_or(|source| package.source.as_deref() == Some(source))
        })
        .collect::<Vec<_>>();
    match matches[..] {
        [index] => index,
        _ => panic!(
            "Cargo.lock dependency `{spec}` names {} packages",
            matches.len()
        ),
    }
}
