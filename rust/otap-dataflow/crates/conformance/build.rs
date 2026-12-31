// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! include_dir! embeds the entire directory, including newly added recipes.
fn main() {
    println!("cargo:rerun-if-changed=scenarios");
}
