// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Reusable bounded-cardinality attributes and attribute sets for internal telemetry metrics.

use crate::attributes::AttributeEnum;
use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_telemetry_macros::{AttributeEnum, AttributeGroupEnum, attribute_set};

// SignalType belongs to the configuration model because it describes pipeline
// data independently of telemetry. Implement the telemetry-specific trait here
// to reuse that canonical type without making config depend on telemetry.
// This avoids boilerplate conversion between config::SignalType and a separate
// telemetry::MetricSignalType.
//
// Other closed-set attributes use the `AttributeEnum` macro to implement the trait automatically.
impl AttributeEnum for SignalType {
    const CARDINALITY: usize = 3;
    const VARIANTS: &'static [&'static str] = &["traces", "metrics", "logs"];

    fn variant_index(self) -> usize {
        match self {
            Self::Traces => 0,
            Self::Metrics => 1,
            Self::Logs => 2,
        }
    }
}

/// Outcome of a pipeline component operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, AttributeEnum)]
pub enum Outcome {
    /// The operation was accepted and completed at the measured boundary.
    Success,
    /// The operation was attempted but did not complete successfully at the measured boundary.
    Failure,
    /// The operation was explicitly not accepted because of validation, policy,
    /// admission, or capacity.
    Refused,
}

/// Bounded classification for requests rejected before receiver pipeline admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, AttributeEnum)]
pub enum ReceiverRejectionErrorType {
    /// The process is refusing ingress because memory pressure is active.
    MemoryPressure,
    /// No configured admission or concurrency capacity is available.
    ConcurrencyLimit,
    /// The receiver-local rate limit refused the request.
    RateLimit,
    /// The request did not contain a valid authentication credential.
    Authentication,
    /// The authenticated caller was not permitted to perform the request.
    PermissionDenied,
    /// The authorizer could not reach a decision.
    AuthorizationUnavailable,
    /// The encoded or decoded payload exceeds the configured size limit.
    PayloadTooLarge,
    /// The request is malformed or otherwise invalid.
    InvalidRequest,
    /// Receiver state or an internal channel failed unexpectedly.
    Internal,
}

/// Outcome dimension shared by pipeline component metrics.
#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
pub struct OutcomeAttributes {
    /// Terminal outcome of the recorded operation.
    pub outcome: Outcome,
}

/// Signal dimension shared by pipeline component metrics.
#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
pub struct SignalAttributes {
    /// Pipeline signal associated with the metric recording.
    pub signal: SignalType,
}

/// Fixed signal context shared by single-signal pipeline component metrics.
#[attribute_set(item, registration)]
#[derive(Debug, Clone, Copy)]
pub struct SignalRegistrationAttributes {
    /// Pipeline signal associated with every metric in the registration.
    pub signal: SignalType,
}

/// Signal and outcome dimensions shared by pipeline component metrics.
#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
pub struct SignalOutcomeAttributes {
    /// Pipeline signal associated with the metric recording.
    pub signal: SignalType,
    /// Terminal outcome of the recorded operation.
    pub outcome: Outcome,
}

/// Bounded `error.type` category shared by pipeline component metrics.
///
/// Each category has a fixed [`Outcome`], returned by [`ErrorType::outcome`].
/// `refused` categories mean another party said no: the destination, the
/// downstream pipeline, or an admission or validation policy. `failure`
/// categories mean the operation failed without such a decision.
///
/// Each category should point to a distinct investigation or remediation.
/// Nodes map their own failure reasons onto these categories and keep finer
/// detail in node-specific telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, AttributeEnum)]
pub enum ErrorType {
    /// Credentials were missing, unusable, or rejected.
    Authentication,
    /// The authenticated caller was not permitted to perform the operation.
    Authorization,
    /// A rate, concurrency, memory, queue, or capacity limit refused the operation.
    ResourceExhausted,
    /// The operation was refused as invalid or unacceptable.
    Rejected,
    /// This node could not encode or convert data for output.
    Encoding,
    /// This node could not parse, deserialize, or decompress data.
    Decoding,
    /// The operation exceeded its deadline.
    Timeout,
    /// The destination or a required dependency was temporarily unavailable.
    Unavailable,
    /// Network connection, name resolution, or TLS transport failed.
    Transport,
    /// The destination reported a server-side failure.
    ServerError,
    /// Node configuration does not allow the operation to proceed.
    Configuration,
    /// A local file, storage, or stream read or write failed.
    Io,
    /// An unexpected node-local condition failed the operation.
    Internal,
    /// The failure does not match any other category.
    #[attribute_value = "_OTHER"]
    Other,
}

impl ErrorType {
    /// Every category in declaration order.
    pub const ALL: [Self; 14] = [
        Self::Authentication,
        Self::Authorization,
        Self::ResourceExhausted,
        Self::Rejected,
        Self::Encoding,
        Self::Decoding,
        Self::Timeout,
        Self::Unavailable,
        Self::Transport,
        Self::ServerError,
        Self::Configuration,
        Self::Io,
        Self::Internal,
        Self::Other,
    ];

    /// Returns the fixed outcome recorded with this category.
    #[must_use]
    pub const fn outcome(self) -> Outcome {
        match self {
            Self::Authentication
            | Self::Authorization
            | Self::ResourceExhausted
            | Self::Rejected => Outcome::Refused,
            Self::Encoding
            | Self::Decoding
            | Self::Timeout
            | Self::Unavailable
            | Self::Transport
            | Self::ServerError
            | Self::Configuration
            | Self::Io
            | Self::Internal
            | Self::Other => Outcome::Failure,
        }
    }
}

/// Terminal outcome of an operation with an optional `error.type`.
///
/// Renders `outcome` and, for classified failures and refusals, `error.type`.
/// Each error-type variant renders the fixed outcome of the matching
/// [`ErrorType`], so a mismatched outcome and error type cannot be
/// constructed. Use [`OutcomeStatus::from`] an [`ErrorType`] to select it, and
/// the `Unclassified*` variants for failures or refusals that a node has not
/// classified yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, AttributeGroupEnum)]
#[attribute_group(outcome = Outcome, error_type = ErrorType)]
pub enum OutcomeStatus {
    /// The operation succeeded.
    #[attributes(outcome = "success")]
    Success,
    /// The operation was refused without a classified error type.
    #[attributes(outcome = "refused")]
    UnclassifiedRefusal,
    /// The operation failed without a classified error type.
    #[attributes(outcome = "failure")]
    UnclassifiedFailure,
    /// See [`ErrorType::Authentication`].
    #[attributes(outcome = "refused", error_type = "authentication")]
    Authentication,
    /// See [`ErrorType::Authorization`].
    #[attributes(outcome = "refused", error_type = "authorization")]
    Authorization,
    /// See [`ErrorType::ResourceExhausted`].
    #[attributes(outcome = "refused", error_type = "resource_exhausted")]
    ResourceExhausted,
    /// See [`ErrorType::Rejected`].
    #[attributes(outcome = "refused", error_type = "rejected")]
    Rejected,
    /// See [`ErrorType::Encoding`].
    #[attributes(outcome = "failure", error_type = "encoding")]
    Encoding,
    /// See [`ErrorType::Decoding`].
    #[attributes(outcome = "failure", error_type = "decoding")]
    Decoding,
    /// See [`ErrorType::Timeout`].
    #[attributes(outcome = "failure", error_type = "timeout")]
    Timeout,
    /// See [`ErrorType::Unavailable`].
    #[attributes(outcome = "failure", error_type = "unavailable")]
    Unavailable,
    /// See [`ErrorType::Transport`].
    #[attributes(outcome = "failure", error_type = "transport")]
    Transport,
    /// See [`ErrorType::ServerError`].
    #[attributes(outcome = "failure", error_type = "server_error")]
    ServerError,
    /// See [`ErrorType::Configuration`].
    #[attributes(outcome = "failure", error_type = "configuration")]
    Configuration,
    /// See [`ErrorType::Io`].
    #[attributes(outcome = "failure", error_type = "io")]
    Io,
    /// See [`ErrorType::Internal`].
    #[attributes(outcome = "failure", error_type = "internal")]
    Internal,
    /// See [`ErrorType::Other`].
    #[attributes(outcome = "failure", error_type = "_OTHER")]
    Other,
}

impl OutcomeStatus {
    /// Returns the outcome rendered for this status.
    #[must_use]
    pub const fn outcome(self) -> Outcome {
        match self {
            Self::Success => Outcome::Success,
            Self::UnclassifiedRefusal => Outcome::Refused,
            Self::UnclassifiedFailure => Outcome::Failure,
            _ => match self.error_type() {
                Some(error_type) => error_type.outcome(),
                None => Outcome::Failure,
            },
        }
    }

    /// Returns the error type, if any.
    #[must_use]
    pub const fn error_type(self) -> Option<ErrorType> {
        Some(match self {
            Self::Success | Self::UnclassifiedRefusal | Self::UnclassifiedFailure => return None,
            Self::Authentication => ErrorType::Authentication,
            Self::Authorization => ErrorType::Authorization,
            Self::ResourceExhausted => ErrorType::ResourceExhausted,
            Self::Rejected => ErrorType::Rejected,
            Self::Encoding => ErrorType::Encoding,
            Self::Decoding => ErrorType::Decoding,
            Self::Timeout => ErrorType::Timeout,
            Self::Unavailable => ErrorType::Unavailable,
            Self::Transport => ErrorType::Transport,
            Self::ServerError => ErrorType::ServerError,
            Self::Configuration => ErrorType::Configuration,
            Self::Io => ErrorType::Io,
            Self::Internal => ErrorType::Internal,
            Self::Other => ErrorType::Other,
        })
    }
}

impl From<ErrorType> for OutcomeStatus {
    fn from(error_type: ErrorType) -> Self {
        match error_type {
            ErrorType::Authentication => Self::Authentication,
            ErrorType::Authorization => Self::Authorization,
            ErrorType::ResourceExhausted => Self::ResourceExhausted,
            ErrorType::Rejected => Self::Rejected,
            ErrorType::Encoding => Self::Encoding,
            ErrorType::Decoding => Self::Decoding,
            ErrorType::Timeout => Self::Timeout,
            ErrorType::Unavailable => Self::Unavailable,
            ErrorType::Transport => Self::Transport,
            ErrorType::ServerError => Self::ServerError,
            ErrorType::Configuration => Self::Configuration,
            ErrorType::Io => Self::Io,
            ErrorType::Internal => Self::Internal,
            ErrorType::Other => Self::Other,
        }
    }
}

/// Signal, outcome, and optional error type shared by pipeline component metrics.
#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
pub struct SignalStatusAttributes {
    /// Pipeline signal associated with the metric recording.
    pub signal: SignalType,
    /// Terminal outcome and, when classified, the error type of a failed or refused operation.
    #[flatten]
    pub status: OutcomeStatus,
}

/// Optional signal, outcome, and optional error type for pipeline component
/// metrics that also record work refused or failed before its signal is known.
#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
pub struct OptionalSignalStatusAttributes {
    /// Pipeline signal, when the component identified it.
    pub signal: Option<SignalType>,
    /// Terminal outcome and, when classified, the error type of a failed or refused operation.
    #[flatten]
    pub status: OutcomeStatus,
}

/// Outcome and optional error type shared by pipeline component metrics without a signal.
#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
pub struct StatusAttributes {
    /// Terminal outcome and, when classified, the error type of a failed or refused operation.
    #[flatten]
    pub status: OutcomeStatus,
}

/// Optional error type shared by pipeline component duration metrics.
#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
pub struct ErrorTypeAttributes {
    /// Error type of a classified failed or refused operation; absent otherwise.
    pub error_type: Option<ErrorType>,
}

/// Error type dimension shared by receiver rejection metrics.
#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
pub struct ReceiverRejectionAttributes {
    /// Bounded category describing why the receiver rejected the request or batch.
    #[attribute_key = "error.type"]
    pub error_type: ReceiverRejectionErrorType,
}

/// Result category for an HTTP request attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, AttributeEnum)]
pub enum HttpResponse {
    /// A successful 2xx response.
    #[attribute_value = "http_2xx"]
    Http2xx,
    /// A bad-request response.
    #[attribute_value = "http_400"]
    Http400,
    /// An unauthorized response.
    #[attribute_value = "http_401"]
    Http401,
    /// A forbidden response.
    #[attribute_value = "http_403"]
    Http403,
    /// A not-found response.
    #[attribute_value = "http_404"]
    Http404,
    /// A payload-too-large response.
    #[attribute_value = "http_413"]
    Http413,
    /// A rate-limited response.
    #[attribute_value = "http_429"]
    Http429,
    /// A server-error response.
    #[attribute_value = "http_5xx"]
    Http5xx,
    /// A transport failure before a response was received.
    NetworkError,
    /// A response that is not otherwise classified.
    Other,
}

/// HTTP response dimension shared by pipeline component metrics.
#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
pub struct HttpResponseAttributes {
    /// Result category for the recorded HTTP request attempt.
    pub response: HttpResponse,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attributes::MeasurementAttributeSet;
    use crate::descriptor::decode_measurement_bucket;

    fn rendered<A: MeasurementAttributeSet>(attributes: A) -> Vec<(&'static str, &'static str)> {
        decode_measurement_bucket(A::DESCRIPTORS, attributes.bucket_index()).collect()
    }

    /// Scenario: Every outcome status, with and without an error type, is rendered as signal-attributed measurement attributes.
    /// Guarantees: Success and unclassified statuses omit error.type, each error type maps to one status that renders and reports its fixed outcome, and every status has a distinct in-range bucket.
    #[test]
    fn outcome_status_renders_fixed_outcome_and_optional_error_type() {
        let mut statuses = vec![
            (OutcomeStatus::Success, vec![("outcome", "success")]),
            (
                OutcomeStatus::UnclassifiedRefusal,
                vec![("outcome", "refused")],
            ),
            (
                OutcomeStatus::UnclassifiedFailure,
                vec![("outcome", "failure")],
            ),
        ];
        for error_type in ErrorType::ALL {
            let outcome = if matches!(error_type.outcome(), Outcome::Refused) {
                "refused"
            } else {
                "failure"
            };
            let status = OutcomeStatus::from(error_type);
            assert_eq!(status.error_type(), Some(error_type));
            assert_eq!(status.outcome(), error_type.outcome());
            statuses.push((
                status,
                vec![("outcome", outcome), ("error.type", error_type.as_str())],
            ));
        }
        assert_eq!(
            SignalStatusAttributes::CARDINALITY,
            3 * (3 + ErrorType::CARDINALITY)
        );

        let mut buckets = std::collections::BTreeSet::new();
        for (status, expected) in statuses {
            let attributes = SignalStatusAttributes {
                signal: SignalType::Metrics,
                status,
            };
            assert!(buckets.insert(attributes.bucket_index()));
            assert!(attributes.bucket_index() < SignalStatusAttributes::CARDINALITY);
            let mut expected_with_signal = vec![("signal", "metrics")];
            expected_with_signal.extend(expected);
            assert_eq!(rendered(attributes), expected_with_signal, "{status:?}");
        }
    }

    /// Scenario: Duration attributes are recorded without an error type and with each error type.
    /// Guarantees: `None` renders no attributes and each error type renders only error.type.
    #[test]
    fn optional_error_type_renders_only_when_present() {
        assert_eq!(rendered(ErrorTypeAttributes { error_type: None }), []);
        for error_type in ErrorType::ALL {
            assert_eq!(
                rendered(ErrorTypeAttributes {
                    error_type: Some(error_type),
                }),
                [("error.type", error_type.as_str())]
            );
        }
    }

    /// Scenario: The declaration-order list of error types is compared with the derived enum ordinals.
    /// Guarantees: Constant rendering tables built from ErrorType::ALL stay aligned with AttributeEnum indexes.
    #[test]
    fn error_type_all_matches_declaration_order() {
        assert_eq!(ErrorType::ALL.len(), ErrorType::CARDINALITY);
        for (index, error_type) in ErrorType::ALL.into_iter().enumerate() {
            assert_eq!(error_type.variant_index(), index);
        }
    }
}
