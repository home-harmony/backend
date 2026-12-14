//! Dependency-direction guard for the `domain` bounded-context modules.
//!
//! Variant A keeps every context in one crate, so Cargo cannot stop a wrong-way import. This test
//! does: it scans `src/<context>/**/*.rs` for `crate::<other_context>` references and fails on any
//! edge not listed in [`allowed`]. See `documentation/roadmap/refactoring/`.

use std::fs;
use std::path::{Path, PathBuf};

const CONTEXTS: [&str; 9] = [
    "shared_kernel",
    "family",
    "accounts",
    "ledger",
    "debt",
    "fx",
    "recurring",
    "budget",
    "planning",
];

/// Contexts that `context` may import. Anything else is a boundary violation.
/// The `recurring`, `budget` and `planning` rows are the ADR-0023 amendment 2026-12-14.
fn allowed(context: &str) -> &'static [&'static str] {
    match context {
        "family" | "accounts" | "fx" => &["shared_kernel"],
        "ledger" => &["shared_kernel", "accounts"],
        "debt" | "recurring" | "planning" => &["shared_kernel", "accounts", "ledger"],
        "budget" => &["shared_kernel", "ledger", "recurring", "debt"],
        _ => &[],
    }
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

fn leading_ident(text: &str) -> String {
    text.chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect()
}

/// First path segment of each item inside a `crate::{ a::X, b::{Y, Z} }` group.
fn group_roots(block: &str) -> Vec<String> {
    let mut roots = Vec::new();
    let mut depth = 0_usize;
    let mut at_item_start = true;
    for (index, byte) in block.bytes().enumerate() {
        match byte {
            b'{' => {
                depth += 1;
                at_item_start = true;
            }
            b'}' if depth == 0 => break,
            b'}' => {
                depth -= 1;
                at_item_start = false;
            }
            b',' => at_item_start = true,
            b if b.is_ascii_whitespace() => {}
            _ if at_item_start && depth == 0 => {
                roots.push(leading_ident(&block[index..]));
                at_item_start = false;
            }
            _ => at_item_start = false,
        }
    }
    roots
}

/// First path segment after every `crate::` in `text` (plain paths and `crate::{…}` groups).
fn crate_roots(text: &str) -> Vec<String> {
    const PREFIX: &str = "crate::";
    let mut roots = Vec::new();
    let mut rest = text;
    while let Some(position) = rest.find(PREFIX) {
        rest = &rest[position + PREFIX.len()..];
        match rest.strip_prefix('{') {
            Some(block) => roots.extend(group_roots(block)),
            None => roots.push(leading_ident(rest)),
        }
    }
    roots
}

fn violations_in(context: &str, file: &Path) -> Vec<String> {
    let text = fs::read_to_string(file).unwrap_or_default();
    crate_roots(&text)
        .into_iter()
        .filter(|root| CONTEXTS.contains(&root.as_str()))
        .filter(|root| root != context && !allowed(context).contains(&root.as_str()))
        .map(|root| {
            format!(
                "{} imports `crate::{root}` (not allowed for `{context}`)",
                file.display()
            )
        })
        .collect()
}

#[test]
fn contexts_only_import_contexts_they_are_allowed_to() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut violations = Vec::new();
    for context in CONTEXTS {
        let mut files = Vec::new();
        rust_files(&src.join(context), &mut files);
        for file in &files {
            violations.extend(violations_in(context, file));
        }
    }
    assert!(
        violations.is_empty(),
        "module boundary violations:\n{}",
        violations.join("\n")
    );
}

#[test]
fn debt_repayment_only_imports_shared_kernel() {
    let repayment_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/debt/repayment");
    let mut files = Vec::new();
    rust_files(&repayment_dir, &mut files);
    assert!(
        !files.is_empty(),
        "expected Rust files under debt/repayment"
    );

    let mut violations = Vec::new();
    for file in &files {
        let text = fs::read_to_string(file).unwrap_or_default();
        for root in crate_roots(&text) {
            // ADR-0023 amendment 2026-12-14: the engine raises its own `RepaymentError`, so the
            // 2026-12-09 exception for the root `errors` module is gone.
            if root != "shared_kernel" {
                violations.push(format!(
                    "{} imports `crate::{root}` (only `shared_kernel` allowed in `debt::repayment`)",
                    file.display()
                ));
            }
        }
        if text.contains("super::") {
            violations.push(format!(
                "{} uses `super::` which could reach `debt` outside `shared_kernel`",
                file.display()
            ));
        }
    }
    assert!(
        violations.is_empty(),
        "debt::repayment boundary violations:\n{}",
        violations.join("\n")
    );
}

#[test]
fn import_parser_finds_plain_and_grouped_crate_paths() {
    let source = "use crate::ledger::Thing;\n\
                  use crate::{\n    errors::DomainError,\n    accounts::{A, B},\n    shared_kernel::Id,\n};\n\
                  let x = crate::family::Family::new();";
    let roots = crate_roots(source);
    assert_eq!(
        roots,
        ["ledger", "errors", "accounts", "shared_kernel", "family"]
    );
}

/// ADR-0023 amendment 2026-12-14: the root `errors` / `events` modules import a context module
/// only for its wrapper variant (`crate::<context>::errors::*` / `crate::<context>::events::*`).
#[test]
fn root_errors_and_events_import_contexts_only_for_wrappers() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut violations = Vec::new();
    for (file, allowed_child) in [("errors.rs", "errors"), ("events/mod.rs", "events")] {
        let text = fs::read_to_string(src.join(file)).unwrap_or_default();
        let code = text.split("#[cfg(test)]").next().unwrap_or_default();
        for line in code
            .lines()
            .filter(|line| line.trim_start().starts_with("use crate::"))
        {
            let path = line.trim_start().trim_start_matches("use crate::");
            let root = leading_ident(path);
            if !CONTEXTS.contains(&root.as_str()) || root == "shared_kernel" {
                continue;
            }
            let child = leading_ident(path.get(root.len() + 2..).unwrap_or_default());
            if child != allowed_child {
                violations.push(format!("src/{file}: `{}`", line.trim()));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "root modules import context internals:\n{}",
        violations.join("\n")
    );
}

#[test]
fn every_context_has_a_module_directory() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for context in CONTEXTS {
        assert!(
            src.join(context).join("mod.rs").is_file(),
            "missing src/{context}/mod.rs"
        );
    }
}

#[test]
fn no_existing_context_imports_the_sprint_6_contexts() {
    // ADR-0023 amendment 2026-12-14: `debt` never imports `recurring` (it reads linked insurance
    // through its own `LinkedObligationsReader`) or `budget` (it reads TDS through `SurplusReader`).
    for context in ["family", "accounts", "ledger", "debt", "fx"] {
        for new_context in ["recurring", "budget", "planning"] {
            assert!(
                !allowed(context).contains(&new_context),
                "`{context}` must not import `{new_context}`"
            );
        }
    }
}

#[test]
fn dependency_table_has_no_cycles() {
    for context in CONTEXTS {
        for dependency in allowed(context) {
            assert!(
                !allowed(dependency).contains(&context),
                "`{context}` and `{dependency}` depend on each other"
            );
        }
    }
}
