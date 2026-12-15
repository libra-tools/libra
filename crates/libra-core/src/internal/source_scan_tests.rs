use super::source_scan::*;

#[cfg(test)]
mod tests {
    use super::*;

    /// The stripper on the shapes that broke two textual predecessors.
    ///
    /// Each case corresponds to a REAL construct in this tree that a
    /// substring-based stripper mis-read as "a test item starts here", after
    /// which it deleted production code. Asserted in both directions:
    /// production code survives, genuine test-only code does not.
    #[test]
    fn cfg_test_stripping_keeps_exactly_the_production_half() {
        const FIXTURE: &str = r##"
            // A line comment that merely MENTIONS #[cfg(test)] — the text
            // stripper skipped to the next brace and ate this file.
            fn commented_marker() {
                let _ = "kept_after_comment";
            }

            struct Mixed {
                real: u8,
                #[cfg(test)]
                only_for_tests: u8,
            }

            #[cfg(test)]
            use std::collections::{BTreeMap, BTreeSet};

            fn after_braced_use() {
                let _ = "kept_after_use";
            }

            #[cfg(feature = "test-network")]
            fn feature_gated_is_production() {
                let _ = "kept_feature_gate";
            }

            #[cfg(not(test))]
            fn production_only() {
                let _ = "kept_not_test";
            }

            #[cfg(any(test, debug_assertions))]
            fn test_or_debug() {
                let _ = "kept_any_test_or_debug";
            }

            #[cfg(all(feature = "x", test))]
            fn name_value_then_test() {
                let _ = "dropped_name_value_then_test";
            }

            fn attributed_statements() {
                #[cfg(test)]
                {
                    let _ = "dropped_stmt";
                }
                #[cfg(not(test))]
                {
                    let _ = "kept_stmt";
                }
                #[cfg(all(test, unix))]
                assert_eq!("dropped_macro_stmt", "");
                let _ = format!("kept_macro_stmt{}", "");
            }

            #[cfg(all(test, unix))]
            mod tests {
                fn fixture() {
                    let _ = "dropped_in_test_module";
                }
            }

            fn trailing_production() {
                let _ = "kept_after_test_module";
            }
        "##;

        #[derive(Default)]
        struct Literals(Vec<String>);
        impl<'ast> syn::visit::Visit<'ast> for Literals {
            fn visit_lit_str(&mut self, lit: &'ast syn::LitStr) {
                self.0.push(lit.value());
            }
            fn visit_macro(&mut self, mac: &'ast syn::Macro) {
                if let Ok(args) = mac.parse_body_with(
                    syn::punctuated::Punctuated::<syn::Expr, syn::Token![,]>::parse_terminated,
                ) {
                    let mut nested = Literals::default();
                    for arg in &args {
                        syn::visit::visit_expr(&mut nested, arg);
                    }
                    self.0.extend(nested.0);
                }
                syn::visit::visit_macro(self, mac);
            }
        }

        let file = parse_production_file("fixture.rs", FIXTURE);
        let mut found = Literals::default();
        syn::visit::Visit::visit_file(&mut found, &file);
        found.0.sort();
        found.0.retain(|value| !value.is_empty());
        assert_eq!(
            found.0,
            vec![
                "kept_after_comment",
                "kept_after_test_module",
                "kept_after_use",
                "kept_any_test_or_debug",
                "kept_feature_gate",
                "kept_macro_stmt{}",
                "kept_not_test",
                "kept_stmt",
            ],
            "production code must survive every marker-shaped construct, and \
             test-only code must not"
        );
    }

    /// Out-of-line test modules use BOTH `*_test.rs` and `*_tests.rs`
    /// namings in this tree (`api_tests.rs`, `ls_remote_tests.rs`, …) and
    /// carry no `#[cfg(test)]` marker of their own — the path predicate is
    /// the only thing keeping them out of the production corpus (W5-09 /
    /// Codex r5: a resolver call in such a file would otherwise masquerade
    /// as a production callsite).
    #[test]
    fn test_only_path_predicate_covers_both_out_of_line_namings() {
        for test_path in [
            "src/command/tests.rs",
            "src/command/tests/helper.rs",
            "src/command/ls_remote_tests.rs",
            "src/internal/ai/providers/gemini/api_tests.rs",
        ] {
            assert!(
                is_test_only_path(test_path),
                "{test_path} must classify as test-only"
            );
        }
        for production_path in [
            "src/command/maintenance.rs",
            "src/internal/ai/skills/loader.rs",
            "src/internal/source_scan.rs",
        ] {
            assert!(
                !is_test_only_path(production_path),
                "{production_path} must stay in the production corpus"
            );
        }
    }
}
