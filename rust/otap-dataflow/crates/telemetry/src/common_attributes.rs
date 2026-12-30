// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Reusable bounded-cardinality attributes and attribute sets for internal telemetry metrics.

use crate::attributes::{AttributeEnum, AttributeGroupEnum};
use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_telemetry_macros::{AttributeEnum, attribute_set};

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
/// Renders `outcome` and, when present, `error.type`. Use `None` for failures
/// or refusals that a node has not classified yet. Prefer
/// [`OutcomeStatus::from`] an [`ErrorType`], which selects the variant that
/// matches [`ErrorType::outcome`].
///
/// An error type always renders with its fixed outcome. Pairing it with the
/// other variant, such as `Refused(Some(ErrorType::Timeout))`, is a caller bug:
/// it fails a debug assertion, and release builds render the error type's
/// outcome, so exported data never contains an invalid pair.
///
/// The pairing is checked at runtime rather than by the type because enum
/// variant payloads cannot be restricted in Rust. Ruling it out statically
/// would need separate refused and failure error-type enums, splitting the
/// single taxonomy that nodes classify into and that renders as one
/// `error.type` attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutcomeStatus {
    /// The operation succeeded.
    Success,
    /// The operation was refused, optionally with a refused error type.
    Refused(Option<ErrorType>),
    /// The operation failed, optionally with a failure error type.
    Failure(Option<ErrorType>),
}

impl OutcomeStatus {
    /// Returns the outcome rendered for this status.
    #[must_use]
    pub const fn outcome(self) -> Outcome {
        match self {
            Self::Success => Outcome::Success,
            Self::Refused(None) => Outcome::Refused,
            Self::Failure(None) => Outcome::Failure,
            Self::Refused(Some(error_type)) | Self::Failure(Some(error_type)) => {
                self.checked_error_outcome(error_type)
            }
        }
    }

    /// Returns `error_type`'s fixed outcome, which wins over a mismatched variant.
    const fn checked_error_outcome(self, error_type: ErrorType) -> Outcome {
        let outcome = error_type.outcome();
        debug_assert!(
            matches!(
                (self, outcome),
                (Self::Refused(_), Outcome::Refused) | (Self::Failure(_), Outcome::Failure)
            ),
            "error type paired with a mismatched outcome"
        );
        outcome
    }

    /// Returns the error type, if any.
    #[must_use]
    pub const fn error_type(self) -> Option<ErrorType> {
        match self {
            Self::Success => None,
            Self::Refused(error_type) | Self::Failure(error_type) => error_type,
        }
    }
}

impl From<ErrorType> for OutcomeStatus {
    fn from(error_type: ErrorType) -> Self {
        if matches!(error_type.outcome(), Outcome::Refused) {
            Self::Refused(Some(error_type))
        } else {
            Self::Failure(Some(error_type))
        }
    }
}

const UNCLASSIFIED_STATUSES: usize = 3;
const OUTCOME_STATUS_CARDINALITY: usize =
    UNCLASSIFIED_STATUSES + <ErrorType as AttributeEnum>::CARDINALITY;

const fn outcome_value(outcome: Outcome) -> Option<&'static str> {
    Some(<Outcome as AttributeEnum>::VARIANTS[outcome as usize])
}

const OUTCOME_STATUS_VALUES: [Option<&str>; OUTCOME_STATUS_CARDINALITY * 2] = {
    let mut values = [None; OUTCOME_STATUS_CARDINALITY * 2];
    values[0] = outcome_value(Outcome::Success);
    values[2] = outcome_value(Outcome::Refused);
    values[4] = outcome_value(Outcome::Failure);
    let mut index = 0;
    while index < ErrorType::ALL.len() {
        let row = (UNCLASSIFIED_STATUSES + index) * 2;
        values[row] = outcome_value(ErrorType::ALL[index].outcome());
        values[row + 1] = Some(<ErrorType as AttributeEnum>::VARIANTS[index]);
        index += 1;
    }
    values
};

impl AttributeGroupEnum for OutcomeStatus {
    const CARDINALITY: usize = OUTCOME_STATUS_CARDINALITY;
    const KEYS: &'static [&'static str] = &["outcome", "error.type"];
    const VALUES: &'static [Option<&'static str>] = &OUTCOME_STATUS_VALUES;

    fn variant_index(self) -> usize {
        match self {
            Self::Success => 0,
            Self::Refused(None) => 1,
            Self::Failure(None) => 2,
            Self::Refused(Some(error_type)) | Self::Failure(Some(error_type)) => {
                let _ = self.checked_error_outcome(error_type);
                UNCLASSIFIED_STATUSES + error_type as usize
            }
        }
    }
}

const OPTIONAL_ERROR_TYPE_CARDINALITY: usize = 1 + <ErrorType as AttributeEnum>::CARDINALITY;

const OPTIONAL_ERROR_TYPE_VALUES: [Option<&str>; OPTIONAL_ERROR_TYPE_CARDINALITY] = {
    let mut values = [None; OPTIONAL_ERROR_TYPE_CARDINALITY];
    let mut index = 0;
    while index < ErrorType::ALL.len() {
        values[1 + index] = Some(<ErrorType as AttributeEnum>::VARIANTS[index]);
        index += 1;
    }
    values
};

/// `error.type` that is absent for `None`.
impl AttributeGroupEnum for Option<ErrorType> {
    const CARDINALITY: usize = OPTIONAL_ERROR_TYPE_CARDINALITY;
    const KEYS: &'static [&'static str] = &["error.type"];
    const VALUES: &'static [Option<&'static str>] = &OPTIONAL_ERROR_TYPE_VALUES;

    fn variant_index(self) -> usize {
        self.map_or(0, |error_type| 1 + error_type as usize)
    }
}

const OPTIONAL_SIGNAL_CARDINALITY: usize = 1 + <SignalType as AttributeEnum>::CARDINALITY;

const OPTIONAL_SIGNAL_VALUES: [Option<&str>; OPTIONAL_SIGNAL_CARDINALITY] = {
    let mut values = [None; OPTIONAL_SIGNAL_CARDINALITY];
    let mut index = 0;
    while index < <SignalType as AttributeEnum>::CARDINALITY {
        values[1 + index] = Some(<SignalType as AttributeEnum>::VARIANTS[index]);
        index += 1;
    }
    values
};

/// `signal` that is absent for `None`, such as work refused before the
/// receiver identified its signal.
impl AttributeGroupEnum for Option<SignalType> {
    const CARDINALITY: usize = OPTIONAL_SIGNAL_CARDINALITY;
    const KEYS: &'static [&'static str] = &["signal"];
    const VALUES: &'static [Option<&'static str>] = &OPTIONAL_SIGNAL_VALUES;

    fn variant_index(self) -> usize {
        self.map_or(0, |signal| 1 + AttributeEnum::variant_index(signal))
    }
}

/// Signal, outcome, and optional error type shared by pipeline component metrics.
#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
pub struct SignalStatusAttributes {
    /// Pipeline signal associated with the metric recording.
    pub signal: SignalType,
    /// Terminal outcome and, when classified, the error type of a failed or refused operation.
    #[attribute_group(outcome = Outcome, error_type = ErrorType)]
    pub status: OutcomeStatus,
}

/// Optional signal, outcome, and optional error type for pipeline component
/// metrics that also record work refused or failed before its signal is known.
#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
pub struct OptionalSignalStatusAttributes {
    /// Pipeline signal, when the component identified it.
    #[attribute_group(signal = SignalType)]
    pub signal: Option<SignalType>,
    /// Terminal outcome and, when classified, the error type of a failed or refused operation.
    #[attribute_group(outcome = Outcome, error_type = ErrorType)]
    pub status: OutcomeStatus,
}

/// Outcome and optional error type shared by pipeline component metrics without a signal.
#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
pub struct StatusAttributes {
    /// Terminal outcome and, when classified, the error type of a failed or refused operation.
    #[attribute_group(outcome = Outcome, error_type = ErrorType)]
    pub status: OutcomeStatus,
}

/// Optional error type shared by pipeline component duration metrics.
#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
pub struct ErrorTypeAttributes {
    /// Error type of a classified failed or refused operation; absent otherwise.
    #[attribute_group(error_type = ErrorType)]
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
    /// Guarantees: Success and unclassified statuses omit error.type, each error type renders its fixed outcome, and every status has a distinct in-range bucket.
    #[test]
    fn outcome_status_renders_fixed_outcome_and_optional_error_type() {
        let mut statuses = vec![
            (OutcomeStatus::Success, vec![("outcome", "success")]),
            (OutcomeStatus::Refused(None), vec![("outcome", "refused")]),
            (OutcomeStatus::Failure(None), vec![("outcome", "failure")]),
        ];
        for error_type in ErrorType::ALL {
            let outcome = if matches!(error_type.outcome(), Outcome::Refused) {
                "refused"
            } else {
                "failure"
            };
            statuses.push((
                OutcomeStatus::from(error_type),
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

    /// Scenario: A caller pairs a failure error type with the refused variant.
    /// Guarantees: Debug builds reject the mismatched pair before it can render.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "mismatched outcome")]
    fn mismatched_outcome_status_fails_debug_assertion() {
        let _ = OutcomeStatus::Refused(Some(ErrorType::Timeout)).outcome();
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
