// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use std::process::Command;

/// Scenario: an author looks up conformance in the task list and opens its help.
/// Guarantees: both entry points advertise component selection and coverage comparison.
#[test]
fn conformance_is_the_advertised_entry_point() {
    let xtask = env!("CARGO_BIN_EXE_xtask");
    for args in [vec!["help"], vec!["conformance", "--help"]] {
        let out = Command::new(xtask).args(args).output().unwrap();
        assert!(out.status.success());
        let help = String::from_utf8(out.stdout).unwrap();
        let usage = help
            .lines()
            .find(|line| line.contains("conformance ["))
            .unwrap();
        assert!(usage.contains("--component FULL_URN"));
        assert!(usage.contains("--base REF"));
    }
}
