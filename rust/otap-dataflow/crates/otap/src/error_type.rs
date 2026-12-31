// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Shared classifiers that map HTTP statuses to [`ErrorType`].
//!
//! Nodes use these classifiers so the same HTTP status records the same
//! `error.type` and outcome on every node. Use them only for statuses
//! returned by the remote peer; a status synthesized for a local condition
//! should be classified by that condition instead.

use otel_arrow_dfe_telemetry::common_attributes::ErrorType;

/// Classifies an HTTP response status returned by the destination.
///
/// Statuses that are not client or server errors classify as
/// [`ErrorType::Other`].
#[must_use]
pub fn from_http_status(status: http::StatusCode) -> ErrorType {
    from_http_status_code(status.as_u16())
}

/// Classifies a raw HTTP response status code returned by the destination.
///
/// Codes that are not client or server errors classify as
/// [`ErrorType::Other`].
#[must_use]
pub const fn from_http_status_code(status: u16) -> ErrorType {
    match status {
        401 => ErrorType::Authentication,
        403 => ErrorType::Authorization,
        408 | 504 => ErrorType::Timeout,
        429 => ErrorType::ResourceExhausted,
        502 | 503 => ErrorType::Unavailable,
        400..=499 => ErrorType::Rejected,
        500..=599 => ErrorType::ServerError,
        _ => ErrorType::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scenario: Representative HTTP statuses from each class are classified.
    /// Guarantees: Dedicated statuses map to their own categories, remaining
    /// 4xx and 5xx fall back to `rejected` and `server_error`, and non-error
    /// statuses map to `_OTHER`.
    #[test]
    fn http_status_classification() {
        let cases = [
            (200, ErrorType::Other),
            (302, ErrorType::Other),
            (400, ErrorType::Rejected),
            (401, ErrorType::Authentication),
            (403, ErrorType::Authorization),
            (404, ErrorType::Rejected),
            (408, ErrorType::Timeout),
            (413, ErrorType::Rejected),
            (429, ErrorType::ResourceExhausted),
            (500, ErrorType::ServerError),
            (502, ErrorType::Unavailable),
            (503, ErrorType::Unavailable),
            (504, ErrorType::Timeout),
            (599, ErrorType::ServerError),
        ];
        for (status, expected) in cases {
            let status = http::StatusCode::from_u16(status).expect("valid status");
            assert_eq!(from_http_status(status), expected, "{status}");
        }
    }
}
