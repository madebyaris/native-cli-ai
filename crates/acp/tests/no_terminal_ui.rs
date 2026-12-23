//! `nca acp` runs without a terminal, so nothing it is built from may pull in the terminal UI.

use std::process::Command;

#[test]
fn acp_and_the_crates_below_it_do_not_depend_on_the_terminal_ui() {
    for package in ["nca-acp", "nca-runtime", "nca-core", "nca-common"] {
        let output = Command::new(env!("CARGO"))
            .args(["tree", "--offline", "--edges", "normal", "--prefix", "none"])
            .args(["--format", "{p}", "--package", package])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .expect("run cargo tree");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let tree = String::from_utf8_lossy(&output.stdout);
        assert!(tree.contains(package), "{tree}");
        for name in tree.lines().filter_map(|line| line.split(' ').next()) {
            assert!(
                !["nca-tui", "ratatui", "crossterm", "syntect", "arboard"].contains(&name),
                "{package} depends on {name}"
            );
        }
    }
}
