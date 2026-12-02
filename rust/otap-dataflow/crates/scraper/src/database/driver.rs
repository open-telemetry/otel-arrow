// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Contract between the shared polling core and database-specific drivers.

use super::page::{Cursor, QueryPage};
use super::query::CompiledQuery;
use super::row::ColumnMetadata;
use async_trait::async_trait;
use otel_arrow_dfe_engine::error::ReceiverErrorKind;
use std::error::Error;

/// Stable OpenTelemetry database system identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DatabaseSystem {
    /// Oracle Database.
    Oracle,
    /// Microsoft SQL Server.
    SqlServer,
    /// PostgreSQL.
    PostgreSQL,
    /// MySQL.
    MySql,
}

impl DatabaseSystem {
    /// Returns the semantic-convention value for `db.system.name`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Oracle => "oracle.db",
            Self::SqlServer => "microsoft.sql_server",
            Self::PostgreSQL => "postgresql",
            Self::MySql => "mysql",
        }
    }
}

/// Cancellation handle for one database operation running outside the local async core.
#[async_trait(?Send)]
pub trait DriverCancellation: Clone {
    /// Adapter error returned when cancellation cannot be requested.
    type Error: Error + 'static;

    /// Requests cancellation of the whole current operation, not just one native call.
    ///
    /// Set an operation-scoped cancellation flag before interrupting native work.
    /// Any potentially uninterruptible native cancellation call must run outside
    /// the pipeline's Tokio blocking pool so runtime teardown cannot join it indefinitely.
    async fn cancel(&self) -> Result<(), Self::Error>;
}

/// Database-specific query execution required by the shared receiver.
///
/// Timeout values are positive, with no shared upper bound.
/// Adapters must document their timeout scope and any native bounds.
/// A whole-operation deadline must start before credential acquisition and cover
/// connection setup, preparation, all fetches/conversions, and transaction end;
/// resetting a per-call timeout is not equivalent. After expiry, discard partial
/// results and stop native work before reporting a retryable timeout. Bound the
/// cancellation/cleanup wait separately, return a non-retryable error if it
/// cannot be confirmed, and leave resources owned for `shutdown` to join.
/// This does not impose a whole-poll or downstream-ACK deadline.
#[async_trait(?Send)]
pub trait DriverAdapter {
    /// Adapter-specific error; implementations must redact sensitive diagnostic data.
    type Error: Error + 'static;
    /// Cloneable handle used to interrupt one active native operation.
    type Cancellation: DriverCancellation<Error = Self::Error>;

    /// Returns the adapter's stable database system identity.
    fn system(&self) -> DatabaseSystem;

    /// Resets cancellation state before one native operation starts.
    ///
    /// This must also work while disconnected so reconnect can be cancelled.
    /// An error must leave no operation running.
    fn begin_operation(&mut self) -> Result<Self::Cancellation, Self::Error>;

    /// Returns whether a failed operation can be retried after reconnecting.
    ///
    /// Only classify transient availability failures as retryable, never invalid
    /// SQL, incompatible metadata, authorization failures, or unconfirmed worker
    /// cleanup. A retryable error must confirm that the failed operation stopped
    /// and released partial results. The controller retains ownership and retries
    /// indefinitely with bounded backoff; it does not restart the pipeline.
    fn is_retryable(error: &Self::Error) -> bool;

    /// Returns whether a terminal operation failure should pause only this source.
    ///
    /// Checked before retry classification for `validate_query` (including
    /// revalidation), `reconnect`, `execute`, and their `begin_operation` errors.
    /// The failed operation must have stopped and released partial results.
    /// This policy does not apply to cancellation or shutdown failures.
    ///
    /// A paused source emits and checkpoints nothing, remains responsive to
    /// telemetry, memory-pressure and lifecycle controls, and retains its lease
    /// without further automatic connection, validation, or execution attempts.
    /// It resumes only after receiver restart or reconfiguration; shutdown still
    /// requires bounded, confirmed cleanup before ownership can be released.
    /// Use this for deterministic source-local conditions whose pipeline-wide
    /// failure would unnecessarily stop unrelated sources.
    fn should_pause_source(_error: &Self::Error) -> bool {
        false
    }

    /// Replaces failed connection/session state in one bounded, cancellable attempt.
    ///
    /// The controller calls `begin_operation` first, then this method, then
    /// revalidates the query before executing it again. Stop old connection and
    /// statement work before replacement; never overlap sessions with unjoined
    /// native work. Keep blocking cleanup/connect calls on the adapter-owned
    /// worker and honor cancellation and `query.timeout()` for native calls.
    /// Do not retry internally: return errors for shared retry classification.
    ///
    /// Factories must defer transient connection work to `validate_query` or this
    /// method so startup outages can also be recovered inside the receiver.
    async fn reconnect(&mut self, query: &CompiledQuery) -> Result<(), Self::Error>;

    /// Validates SQL and cursor metadata before polling starts.
    ///
    /// Each adapter must validate SQL before execution, including preparation or
    /// metadata inspection. Oracle, PostgreSQL, and SQL Server use
    /// [`super::SourceQuery`]; MySQL retains its dialect-specific query compiler
    /// and checkpoint identity. Both paths must enforce the following contract:
    ///
    /// - Require one read-only tabular source; reject extra statements and row-locking
    ///   forms such as `SELECT ... FOR UPDATE`.
    /// - In snapshot mode, require no cursor binds or columns; ordering and
    ///   uniqueness are unnecessary. Return the entire result or an error when
    ///   row or normalized-byte bounds would truncate it.
    /// - Validate the mandatory authored keyset predicate and matching final
    ///   ascending order, using configured cursor roles and typed native binds.
    /// - Preserve authored null filtering and ordering. Reject any returned null
    ///   cursor; rows excluded by the query cannot be diagnosed.
    /// - For keysets, require present, explicitly projected cursor columns compatible with the declared
    ///   types without rounding, truncation, or signed/unsigned coercion.
    /// - Scalar keys must be unique across the result, not merely within a page.
    ///   String keys require binary UTF-8 ordering without case folding, locale
    ///   collation, or trailing-space equivalence. Reject incompatible collations.
    /// - Timestamp keys use UTC semantics; preserve precision and normalize
    ///   timezone-less values in the adapter, never using the host timezone.
    ///
    /// Match every [`super::CompiledWatermark`] variant explicitly. An adapter
    /// may reject unsupported scalar types but must never reinterpret them as
    /// a timestamp or silently fall back to composite behavior.
    ///
    /// Reject unsupported or ambiguous native constructions. Neutral configuration
    /// checks and a read-only account do not replace the source/result contract.
    /// Source commit ordering, uniqueness, immutability, and retention remain
    /// separate source-data requirements.
    async fn validate_query(
        &mut self,
        query: &CompiledQuery,
    ) -> Result<Vec<ColumnMetadata>, Self::Error>;

    /// Executes a complete snapshot or a keyset page after the committed cursor.
    ///
    /// Snapshot implementations bind no cursor parameters and must return every
    /// row with `Cursor::Snapshot`. Detect overflow with a bounded extra-row
    /// probe and return an error instead of a partial result.
    /// Set [`QueryPage::completion`] to [`super::QueryCompletion::Complete`]
    /// only after observing exhaustion, not merely reaching a configured limit.
    /// The shared receiver rejects incomplete snapshots, even empty ones, before
    /// encoding or registering any delivery/checkpoint candidate.
    ///
    /// Keyset implementations bind the cursor through named database parameters and
    /// return a bounded page whose rows each carry their own cursor.
    /// Mark pages with deferred rows as [`super::QueryCompletion::Incomplete`];
    /// these remain valid because their last emitted cursor resumes the query.
    /// An incomplete page must retain at least one row. If no row can be
    /// retained, return an error rather than an empty non-advancing page; only
    /// proven exhaustion permits a complete empty result.
    /// Observe one successor cursor before cutting at a row or normalized-byte
    /// boundary. Reject duplicate/backward positions before returning any prefix.
    /// The controller checks all returned rows before an encoded-byte split.
    /// Callers must successfully validate this same query with
    /// [`Self::validate_query`] before its first execution. Substitute cursor
    /// values through parameter binding, never SQL string concatenation.
    ///
    /// Check operation cancellation before and after each native fetch and between
    /// native calls made during value conversion. A successful interruption of one
    /// call must not let the loop start another call for the same cancelled operation.
    /// Keep blocking driver work on an adapter-owned bounded worker, not on the
    /// pipeline thread or its runtime-owned blocking pool.
    ///
    /// Notify the local, idempotent `on_failure` observer when collection fails,
    /// before awaiting cancellation or other error cleanup. The observer only
    /// ends accounting; it must not cancel work or drive adapter behavior.
    async fn execute(
        &mut self,
        query: &CompiledQuery,
        cursor: &Cursor,
        on_failure: &dyn Fn(),
    ) -> Result<QueryPage, Self::Error>;

    /// Stops the worker and destroys native resources off the pipeline thread.
    ///
    /// Success must confirm that operation work and native cleanup have stopped.
    /// Dropping or timing out this future does not prove the worker stopped; the
    /// receiver retains ownership when cleanup cannot be confirmed.
    async fn shutdown(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }

    /// Classifies a terminal adapter failure for receiver diagnostics.
    fn classify_error(_error: &Self::Error) -> ReceiverErrorKind {
        ReceiverErrorKind::Other
    }
}
