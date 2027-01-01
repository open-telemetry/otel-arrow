// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Worker-local prepared-query I/O on an already verified connection.
//!
//! Call these helpers INSIDE [`MySqlSession::run`](super::MySqlSession::run).
//! Keep one exact query plan per session; native statements, column Arcs and
//! borrowed result builders remain local and short-lived. Only bounded normalized
//! metadata/pages leave the worker. These helpers create no owner or runtime.
//!
//! The caller supplies the original cancellation/deadline scope with the query
//! phase ceiling already applied, including after connection establishment.
//! Helpers never reset or extend it. Return failures as outer session-run errors,
//! not `Ok(Err(...))`, and retain the owner until shutdown confirms disposal/join.
//! Neither a completed helper nor a classified error grants retry permission.

use super::{
    MySqlOperation, MySqlQueryPlan, MySqlSessionError, MySqlWorkerError,
    result::{MySqlPageBuilder, MySqlResult, MySqlResultEnd, MySqlResultError},
};
use mysql_async::{Conn, Params, prelude::Queryable};
use otel_arrow_dfe_scraper::database::{ColumnMetadata, Cursor, QueryPage};
use std::future::Future;

/// Data-free execution failures, without cleanup or retry-policy claims.
#[derive(Debug, Eq, PartialEq, thiserror::Error)]
pub enum MySqlExecutionError {
    /// A redacted native or operation failure; the session must retire.
    #[error(transparent)]
    Session(#[from] MySqlSessionError),
    /// Metadata, binding, exact conversion, ordering or bounded admission failed.
    #[error(transparent)]
    Result(#[from] MySqlResultError),
}

impl From<MySqlWorkerError> for MySqlExecutionError {
    fn from(error: MySqlWorkerError) -> Self {
        Self::Session(error.into())
    }
}

type Result<T> = std::result::Result<T, MySqlExecutionError>;

/// Prepares unchanged native SQL and validates actual columns and parameter count.
///
/// Invoke on the verified connection inside `MySqlSession::run`, under the
/// caller's query-phase scope. Returns only bounded normalized metadata.
pub async fn prepare(
    conn: &mut Conn,
    plan: &MySqlQueryPlan,
    operation: &MySqlOperation,
) -> Result<Vec<ColumnMetadata>> {
    let statement = native(operation, conn.prep(plan.driver_sql())).await?;
    let columns = statement.columns();
    let result = MySqlResult::prepare(plan, &columns, statement.num_params().into())?;
    _ = operation.remaining()?;
    Ok(result.into_columns())
}

/// Executes unchanged native SQL with positional binds and assembles one bounded page.
///
/// Invoke inside `MySqlSession::run` using its verified connection and original
/// query-phase scope. A row/byte boundary consumes a strictly later cursor probe;
/// the remaining first-set rows are counted and discarded within the native
/// page limit. Extra sets, including empty OK sets, fail without arbitrary draining.
/// Snapshots have no generated SQL limit: require EOF within all budgets and
/// return overflow immediately, leaving retirement/disposal to the session owner.
/// Any failure must remain an outer session-run error so the owner retires.
pub async fn execute(
    conn: &mut Conn,
    plan: &MySqlQueryPlan,
    cursor: &Cursor,
    operation: &MySqlOperation,
) -> Result<QueryPage> {
    let statement = native(operation, conn.prep(plan.driver_sql())).await?;
    // Execution refreshes the driver's metadata cache. Retain the PRE-execution Arc.
    let prepared_columns = statement.columns();
    let prepared = MySqlResult::prepare(plan, &prepared_columns, statement.num_params().into())?;
    let parameters = Params::Positional(prepared.parameters(cursor)?);
    let mut result = native(operation, conn.exec_iter(statement, parameters)).await?;
    let page = prepared.page(result.columns_ref(), cursor)?;
    let (page, stopped) = collect_rows(
        async || {
            Ok(native(operation, result.next())
                .await?
                .map(|row| row.unwrap_raw()))
        },
        page,
        plan,
        operation,
    )
    .await?;
    // next()==None ends ONE set and may already have loaded another, even an
    // empty OK set. columns() detects that case when is_empty() alone cannot.
    if !result.is_empty() || result.columns().is_some() {
        return Err(MySqlSessionError::Protocol.into());
    }
    // Also surfaces a deferred error from an unexpected following result set.
    native(operation, result.drop_result()).await?;
    let page = page.finish(if stopped {
        MySqlResultEnd::Stopped
    } else {
        MySqlResultEnd::Eof
    })?;
    _ = operation.remaining()?;
    Ok(page)
}

async fn collect_rows<'a>(
    mut next: impl AsyncFnMut() -> Result<Option<Vec<Option<mysql_async::Value>>>>,
    mut page: MySqlPageBuilder<'a>,
    plan: &MySqlQueryPlan,
    operation: &MySqlOperation,
) -> Result<(MySqlPageBuilder<'a>, bool)> {
    let mut stopped = false;
    let mut count = 0;
    loop {
        _ = operation.remaining()?;
        let Some(row) = next().await? else {
            break;
        };
        count += 1;
        if count > plan.page_limit() {
            return Err(MySqlSessionError::Protocol.into());
        }
        if !stopped {
            stopped = page.push(row)?.is_break();
        }
        if count % plan.query().fetch_size_rows() == 0 {
            tokio::task::yield_now().await;
        }
        _ = operation.remaining()?;
    }
    Ok((page, stopped))
}

async fn native<T>(
    operation: &MySqlOperation,
    future: impl Future<Output = mysql_async::Result<T>>,
) -> Result<T> {
    operation
        .wait(async {
            future
                .await
                .map_err(MySqlSessionError::from)
                .map_err(Into::into)
        })
        .await
}

#[cfg(test)]
#[path = "execution_tests.rs"]
pub(super) mod tests;
