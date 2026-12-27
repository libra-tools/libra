use std::collections::BTreeSet;

fn pascal_to_kebab(name: &str) -> String {
    let mut out = String::new();
    let mut prev_is_lower_or_digit = false;
    for ch in name.chars() {
        if ch.is_ascii_uppercase() {
            if !out.is_empty() && prev_is_lower_or_digit {
                out.push('-');
            }
            out.push(ch.to_ascii_lowercase());
            prev_is_lower_or_digit = false;
        } else {
            out.push(ch);
            prev_is_lower_or_digit = ch.is_ascii_lowercase() || ch.is_ascii_digit();
        }
    }
    out
}

// Inspect the full top-level grammar regardless of visibility, formatting or
// additional entry points such as the hook-only parser.
pub(crate) fn cli_commands() -> BTreeSet<String> {
    let source = include_str!("../../src/cli.rs");
    let file = syn::parse_file(source).expect("parse src/cli.rs");
    let commands = file
        .items
        .iter()
        .find_map(|item| match item {
            syn::Item::Enum(item) if item.ident == "Commands" => Some(item),
            _ => None,
        })
        .expect("src/cli.rs must declare a top-level Commands enum");
    commands
        .variants
        .iter()
        .map(|variant| pascal_to_kebab(&variant.ident.to_string()))
        .collect()
}
