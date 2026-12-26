// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! This module contains types and utilities for expressions that evaluate on an entire batch at a
//! time as opposed to columns of data contained within the batch. For example, these types of
//! expressions could be evaluating the type of signal contained in the batch, retrieving values
//! from batch metadata. Generally, when evaluated, these types of expressions will produce a
//! scalar value.

use datafusion::scalar::ScalarValue;

use otel_arrow_dfe_config::SignalType;

use crate::error::Result;
use crate::pipeline::expr::eval::EvalContext;

pub(crate) mod metadata;

/// An evaluation of a property of the entire `OtapArrowRecords` batch.
///
/// Results are uniform across all rows, so the evaluation produces a [`ScalarValue`].
pub(crate) trait BatchEval: std::fmt::Debug {
    /// Attribute rows have access to batch metadata but have no signal type.
    fn evaluate(
        &self,
        signal_type: Option<SignalType>,
        eval_ctx: &EvalContext<'_>,
    ) -> Result<Option<ScalarValue>>;
}

/// Checks whether the batch contains a specific signal type.
#[derive(Debug)]
pub(crate) struct SignalTypePredicate {
    pub signal_type: SignalType,
}

impl SignalTypePredicate {
    pub fn new(signal_type: SignalType) -> Self {
        Self { signal_type }
    }
}

impl BatchEval for SignalTypePredicate {
    fn evaluate(
        &self,
        signal_type: Option<SignalType>,
        _eval_ctx: &EvalContext<'_>,
    ) -> Result<Option<ScalarValue>> {
        Ok(Some(ScalarValue::Boolean(Some(
            signal_type == Some(self.signal_type),
        ))))
    }
}
