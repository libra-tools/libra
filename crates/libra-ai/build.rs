use std::path::PathBuf;

#[path = "src/observed_agents/redaction/defaults.rs"]
mod defaults;

// A byte is required only if every path through the expression consumes
// it. Classes (including Unicode case folds) contribute no evidence.
fn required_ascii(hir: &regex_syntax::hir::Hir) -> u128 {
    use regex_syntax::hir::HirKind;
    match hir.kind() {
        HirKind::Literal(literal) => literal
            .0
            .iter()
            .filter(|b| b.is_ascii())
            .fold(0, |mask, &b| mask | (1u128 << b)),
        HirKind::Capture(c) => required_ascii(&c.sub),
        HirKind::Repetition(r) if r.min > 0 => required_ascii(&r.sub),
        HirKind::Concat(parts) => parts.iter().map(required_ascii).fold(0, |a, b| a | b),
        HirKind::Alternation(parts) => parts
            .iter()
            .map(required_ascii)
            .reduce(|a, b| a & b)
            .unwrap_or(0),
        _ => 0,
    }
}

fn hook_requirements() -> Vec<(usize, u128)> {
    defaults::DEFAULT_RULE_PATTERNS
        .iter()
        .map(|&(id, pattern)| {
            // Compile with the actual byte engine as well. Never ship a shortcut
            // for a malformed or oversized rule set.
            regex::bytes::Regex::new(pattern)
                .unwrap_or_else(|e| panic!("invalid built-in rule {id}: {e}"));
            let hir = regex_syntax::ParserBuilder::new()
                .utf8(false)
                .build()
                .parse(pattern)
                .expect("validated regex");
            (
                hir.properties().minimum_len().unwrap_or(0),
                required_ascii(&hir),
            )
        })
        .collect()
}

fn main() {
    let manifest_dir =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set"));
    let workspace_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("crates/libra-ai must live two levels below workspace root");
    println!(
        "cargo:rustc-env=LIBRA_WORKSPACE_ROOT={}",
        workspace_root.display()
    );
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/observed_agents/redaction/defaults.rs");
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("Cargo output directory"));
    // Fixed-width little-endian records keep host and target layouts independent.
    let mut records = Vec::new();
    for (width, mask) in hook_requirements() {
        records.extend_from_slice(&(width as u64).to_le_bytes());
        records.extend_from_slice(&mask.to_le_bytes());
    }
    std::fs::write(out.join("hook_requirements.bin"), records)
        .expect("write hook rule requirements");
}
