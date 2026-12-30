//! `tests/compat/bisect_subcommand_surface.rs` — surface contract for
//! `libra bisect run` / `libra bisect view` (C4 plan).
//!
//! Per-handler tests live in `tests/command/bisect_test.rs`. This file pins
//! only the contract guaranteed by [`COMPATIBILITY.md`](../../COMPATIBILITY.md):
//!
//! - `libra bisect --help` lists `start` / `bad` / `good` / `reset` / `skip`
//!   / `log` / `run` / `view`.
//! - The EXAMPLES banner is emitted (proves `BISECT_EXAMPLES` is wired).

#[path = "../helpers/gc14.rs"]
mod gc14;

use gc14::run_probe as run;

#[test]
fn bisect_help_lists_full_subcommand_surface() {
    let output = run(&["bisect", "--help"]);
    assert!(
        output.status.success(),
        "bisect --help should succeed; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    for sub in [
        "start", "bad", "good", "reset", "skip", "log", "run", "view",
    ] {
        assert!(
            stdout.contains(sub),
            "bisect --help must list `{sub}`; stdout: {stdout}"
        );
    }
    assert!(
        stdout.contains("EXAMPLES:"),
        "bisect --help must include EXAMPLES banner; stdout: {stdout}"
    );
}
