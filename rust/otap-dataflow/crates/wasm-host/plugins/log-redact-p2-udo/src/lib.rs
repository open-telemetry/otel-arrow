// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Synchronous WASI P2 log-redaction operator for the RFC #5243 prototype.
//!
//! Exercises string and attribute scanning beyond plain regex matching:
//! - Masks the first 12 digits of Luhn-valid 16-digit ASCII runs with `*`,
//!   leaving non-Luhn 16-digit runs untouched.
//! - Replaces `tok_<6+ ASCII alphanumeric/underscore>` secrets with `[REDACTED]`.
//! - Returns `Err(OperatorError::Failed)` when `FAIL_CLOSED_SENTINEL` appears
//!   so tests can verify the host discards the batch instead of forwarding it.

wit_bindgen::generate!({
    world: "string-edit-udo",
    path: "../../wit-proto",
});

use exports::otel::otap_dataflow_operator::string_edit_operator::{
    Guest, Replacement, SelectedValue, ValueEdit,
};
use otel::otap_dataflow_operator::types::OperatorError;

const FAIL_SENTINEL: &str = "FAIL_CLOSED_SENTINEL";
const TOKEN_PREFIX: &[u8] = b"tok_";

struct LogRedactP2;

fn is_luhn_valid(digits: &[u8]) -> bool {
    let mut sum = 0u32;
    for (idx, &b) in digits.iter().rev().enumerate() {
        let mut d = u32::from(b - b'0');
        if idx % 2 == 1 {
            d *= 2;
            if d > 9 {
                d -= 9;
            }
        }
        sum += d;
    }
    sum % 10 == 0
}

fn scan_value(id: u64, text: &str, out: &mut Vec<ValueEdit>) -> Result<(), OperatorError> {
    if text.contains(FAIL_SENTINEL) {
        return Err(OperatorError::Failed(
            "sentinel triggered fail-closed".into(),
        ));
    }

    // All matched ranges consist strictly of ASCII bytes, so byte offsets stay
    // on UTF-8 character boundaries and remain sorted and non-overlapping.
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < len && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i - start == 16 && is_luhn_valid(&bytes[start..i]) {
                out.push(ValueEdit {
                    id,
                    start: start as u32,
                    end: (start + 12) as u32,
                    replacement: Replacement::Mask(b'*'),
                });
            }
            continue;
        }
        if bytes[i..].starts_with(TOKEN_PREFIX) {
            let start = i;
            i += TOKEN_PREFIX.len();
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            if i - start >= TOKEN_PREFIX.len() + 6 {
                out.push(ValueEdit {
                    id,
                    start: start as u32,
                    end: i as u32,
                    replacement: Replacement::Text("[REDACTED]".into()),
                });
            }
            continue;
        }
        i += 1;
    }
    Ok(())
}

impl Guest for LogRedactP2 {
    fn initialize(_config_json: String) -> Result<(), OperatorError> {
        Ok(())
    }

    fn apply_strings(values: Vec<SelectedValue>) -> Result<Vec<ValueEdit>, OperatorError> {
        let mut edits = Vec::new();
        for val in values {
            scan_value(val.id, &val.text, &mut edits)?;
        }
        Ok(edits)
    }
}

export!(LogRedactP2);
