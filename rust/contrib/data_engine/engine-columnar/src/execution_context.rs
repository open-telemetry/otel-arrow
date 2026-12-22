// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

#![allow(unused)]

use std::{
    cell::{Ref, RefCell, RefMut},
    fmt::Display,
    ops::Deref,
};

use ahash::AHashMap;
use arrow::{array::BooleanArray, compute::FilterBuilder};
use otel_arrow_contrib_data_engine_expressions::*;
use roaring::RoaringBitmap;

use crate::{engine_diagnostic::*, resolved_value::ResolvedSingleOrDictionaryValue, *};

pub(crate) type VariableMap<'pipeline> =
    AHashMap<Box<str>, ResolvedSingleOrDictionaryValue<'pipeline>>;

pub struct ExecutionContext<'a, 'pipeline, TRecords: ColumnarRecords<'pipeline>> {
    diagnostics: ColumnarEngineDiagnosticReceiverImpl<'a, 'pipeline>,
    pipeline: &'pipeline PipelineExpression,
    variables: ExecutionContextVariables<'a, 'pipeline>,
    records: Option<TRecords>,
    /// Rows the current operation may affect; `None` selects every row.
    key_filter: Option<RoaringBitmap>,
}

impl<'a, 'pipeline, TRecords: ColumnarRecords<'pipeline>>
    ExecutionContext<'a, 'pipeline, TRecords>
{
    /// Creates a pipeline context whose variable reads and writes use shared globals.
    pub(crate) fn new_root(
        diagnostic_level: ColumnarEngineDiagnosticLevel,
        diagnostics: &'a RefCell<Vec<ColumnarEngineDiagnostic<'pipeline>>>,
        pipeline: &'pipeline PipelineExpression,
        global_variables: &'a RefCell<VariableMap<'pipeline>>,
        records: Option<TRecords>,
    ) -> ExecutionContext<'a, 'pipeline, TRecords> {
        Self {
            diagnostics: ColumnarEngineDiagnosticReceiverImpl::new(diagnostic_level, diagnostics),
            pipeline,
            variables: ExecutionContextVariables::new_root(global_variables),
            records,
            key_filter: None,
        }
    }

    /// Creates a context with private local writes and local-first reads that fall back to globals.
    pub(crate) fn new_scope(
        diagnostic_level: ColumnarEngineDiagnosticLevel,
        diagnostics: &'a RefCell<Vec<ColumnarEngineDiagnostic<'pipeline>>>,
        pipeline: &'pipeline PipelineExpression,
        global_variables: &'a RefCell<VariableMap<'pipeline>>,
        local_variables: Option<RefCell<VariableMap<'pipeline>>>,
        records: Option<TRecords>,
    ) -> ExecutionContext<'a, 'pipeline, TRecords> {
        Self {
            diagnostics: ColumnarEngineDiagnosticReceiverImpl::new(diagnostic_level, diagnostics),
            pipeline,
            variables: ExecutionContextVariables::new_scope(global_variables, local_variables),
            records,
            key_filter: None,
        }
    }

    pub(crate) fn get_diagnostic_receiver(
        &self,
    ) -> &ColumnarEngineDiagnosticReceiverImpl<'a, 'pipeline> {
        &self.diagnostics
    }

    /// Creates a context over a copy of this context's records. The copy sees a snapshot of
    /// every visible local and branch variable (its writes never reach this context), shares
    /// the globals, and starts with the same key filter.
    pub(crate) fn new_copy(&self, records: TRecords) -> ExecutionContext<'a, 'pipeline, TRecords> {
        Self {
            diagnostics: self.diagnostics.clone(),
            pipeline: self.pipeline,
            variables: ExecutionContextVariables::new_scope(
                self.variables.global_variables,
                Some(RefCell::new(self.variables.snapshot_locals())),
            ),
            records: Some(records),
            key_filter: self.key_filter.clone(),
        }
    }

    pub fn is_diagnostic_level_enabled(
        &self,
        diagnostic_level: ColumnarEngineDiagnosticLevel,
    ) -> bool {
        self.diagnostics
            .is_diagnostic_level_enabled(diagnostic_level)
    }

    pub fn add_diagnostic_if_enabled<F>(
        &self,
        diagnostic_level: ColumnarEngineDiagnosticLevel,
        expression: &'pipeline dyn Expression,
        generate_message: F,
    ) where
        F: FnOnce() -> String,
    {
        self.diagnostics
            .add_diagnostic_if_enabled(diagnostic_level, expression, generate_message)
    }

    pub fn add_diagnostic(&self, diagnostic: ColumnarEngineDiagnostic<'pipeline>) {
        self.diagnostics.add_diagnostic(diagnostic)
    }

    pub fn get_pipeline(&self) -> &'pipeline PipelineExpression {
        self.pipeline
    }

    pub fn get_variables(&self) -> &ExecutionContextVariables<'a, 'pipeline> {
        &self.variables
    }

    /// Starts a nested variable scope whose writes shadow outer variables until
    /// [`Self::end_branch_scope`] discards it.
    pub(crate) fn begin_branch_scope(&mut self) {
        self.variables.begin_branch_scope();
    }

    pub(crate) fn end_branch_scope(&mut self) {
        self.variables.end_branch_scope();
    }

    pub fn get_records(&self) -> Option<&TRecords> {
        self.records.as_ref()
    }

    pub fn get_records_mut(&mut self) -> Option<&mut TRecords> {
        self.records.as_mut()
    }

    pub fn get_key_filter(&self) -> Option<&RoaringBitmap> {
        self.key_filter.as_ref()
    }

    pub(crate) fn replace_key_filter(
        &mut self,
        key_filter: Option<RoaringBitmap>,
    ) -> Option<RoaringBitmap> {
        std::mem::replace(&mut self.key_filter, key_filter)
    }

    pub(crate) fn get_records_mut_and_key_filter(
        &mut self,
    ) -> (Option<&mut TRecords>, Option<&RoaringBitmap>) {
        (self.records.as_mut(), self.key_filter.as_ref())
    }

    pub(crate) fn filter_local_variables(
        &mut self,
        expression: &'pipeline dyn Expression,
        keep_rows: &BooleanArray,
    ) {
        let Some(locals) = self.variables.local_variables.as_mut() else {
            return;
        };

        let mut predicate = None;
        for (name, value) in locals.get_mut() {
            let ResolvedSingleOrDictionaryValue::Dictionary(dictionary) = value else {
                continue;
            };
            let predicate = predicate.get_or_insert_with(|| FilterBuilder::new(keep_rows).build());
            if let Err(error) = dictionary.filter_rows(keep_rows, predicate) {
                self.diagnostics.add_diagnostic_if_enabled(
                    ColumnarEngineDiagnosticLevel::Warn,
                    expression,
                    || format!("Could not filter local variable '{name}': {error}"),
                );
                *value = ResolvedSingleOrDictionaryValue::Single(ValueOrRef::Null);
            }
        }
    }

    pub fn into_parts(self) -> (Option<TRecords>, Option<RefCell<VariableMap<'pipeline>>>) {
        debug_assert!(self.variables.branch_scopes.is_empty());
        (self.records, self.variables.local_variables)
    }
}

#[cfg(test)]
impl<'pipeline, TRecords: ColumnarRecords<'pipeline>> Display
    for ExecutionContext<'_, 'pipeline, TRecords>
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        format_diagnostics(
            self.pipeline.get_query(),
            self.diagnostics.get_diagnostics().deref(),
            f,
        )
    }
}

pub struct ExecutionContextVariables<'a, 'pipeline> {
    global_variables: &'a RefCell<VariableMap<'pipeline>>,
    local_variables: Option<RefCell<VariableMap<'pipeline>>>,
    /// Nested branch scopes, innermost last. They shadow the locals and globals and are
    /// discarded when their branch ends.
    branch_scopes: Vec<RefCell<VariableMap<'pipeline>>>,
}

impl<'a, 'pipeline> ExecutionContextVariables<'a, 'pipeline> {
    pub(crate) fn new_root(global_variables: &'a RefCell<VariableMap<'pipeline>>) -> Self {
        Self {
            global_variables,
            local_variables: None,
            branch_scopes: Vec::new(),
        }
    }

    pub(crate) fn new_scope(
        global_variables: &'a RefCell<VariableMap<'pipeline>>,
        local_variables: Option<RefCell<VariableMap<'pipeline>>>,
    ) -> Self {
        Self {
            global_variables,
            local_variables: Some(local_variables.unwrap_or_else(|| RefCell::new(AHashMap::new()))),
            branch_scopes: Vec::new(),
        }
    }

    fn begin_branch_scope(&mut self) {
        self.branch_scopes.push(RefCell::new(AHashMap::new()));
    }

    fn end_branch_scope(&mut self) {
        self.branch_scopes.pop().expect("branch scope was started");
    }

    fn get_innermost_variables(&self) -> &RefCell<VariableMap<'pipeline>> {
        self.branch_scopes
            .last()
            .or(self.local_variables.as_ref())
            .unwrap_or(self.global_variables)
    }

    /// Flattens the locals and branch scopes into one map; inner scopes win.
    fn snapshot_locals(&self) -> VariableMap<'pipeline> {
        let mut snapshot = VariableMap::new();
        for vars in self
            .local_variables
            .iter()
            .chain(self.branch_scopes.iter())
        {
            snapshot.extend(
                vars.borrow()
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone())),
            );
        }
        snapshot
    }

    /// Reads a variable from the innermost scope which defines it.
    pub fn get_global_or_local_variable(
        &self,
        name: &str,
    ) -> Option<Ref<'_, ResolvedSingleOrDictionaryValue<'pipeline>>> {
        for vars in self
            .branch_scopes
            .iter()
            .rev()
            .chain(self.local_variables.as_ref())
        {
            if let Ok(v) = Ref::filter_map(vars.borrow(), |v| v.get(name)) {
                return Some(v);
            }
        }

        Ref::filter_map(self.global_variables.borrow(), |v| v.get(name)).ok()
    }

    /// Borrows a variable for an in-place update. A variable defined only in an outer scope
    /// is first copied into the writable scope so the outer value is never changed.
    pub fn get_variable_for_update(
        &self,
        name: &str,
    ) -> Option<RefMut<'_, ResolvedSingleOrDictionaryValue<'pipeline>>> {
        let innermost = self.get_innermost_variables();
        if !innermost.borrow().contains_key(name) {
            let value = self.get_global_or_local_variable(name)?.clone();
            innermost.borrow_mut().insert(name.into(), value);
        }

        RefMut::filter_map(innermost.borrow_mut(), |v| v.get_mut(name)).ok()
    }

    #[cfg(test)]
    pub fn get_local_variables(&self) -> Option<Ref<'_, VariableMap<'pipeline>>> {
        self.local_variables.as_ref().map(RefCell::borrow)
    }

    #[cfg(test)]
    pub fn get_global_variables(&self) -> Ref<'_, VariableMap<'pipeline>> {
        self.global_variables.borrow()
    }

    /// Borrows the writable map: the innermost branch scope, else the locals in a scope,
    /// else the globals at the root.
    pub fn get_variables_mut(&self) -> RefMut<'_, VariableMap<'pipeline>> {
        self.get_innermost_variables().borrow_mut()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scenario: A root context writes a variable and a new root context uses the same global map.
    /// Guarantees: Root writes are visible after context reconstruction and unknown names return None.
    #[test]
    fn test_root_context_reads_and_writes_shared_globals() {
        let globals = RefCell::new(AHashMap::new());
        let diagnostics = RefCell::new(Vec::new());
        let pipeline = PipelineExpression::default();
        let root = || {
            ExecutionContext::<EmptyRecords>::new_root(
                ColumnarEngineDiagnosticLevel::Warn,
                &diagnostics,
                &pipeline,
                &globals,
                None,
            )
        };
        root().get_variables().get_variables_mut().insert(
            "global".into(),
            ResolvedSingleOrDictionaryValue::Single(ValueOrRef::Integer(42)),
        );

        let context = root();
        let variables = context.get_variables();
        assert!(variables.get_local_variables().is_none());
        assert!(matches!(
            variables.get_global_or_local_variable("global").as_deref(),
            Some(ResolvedSingleOrDictionaryValue::Single(
                ValueOrRef::Integer(42)
            )),
        ));
        assert!(variables.get_global_or_local_variable("missing").is_none());
    }

    /// Scenario: One scoped context shadows a global with an integer or null while another scope shares the globals.
    /// Guarantees: Scoped writes are private, and removing the local override reveals the unchanged global.
    #[test]
    fn test_local_variables_shadow_globals() {
        for local in [ValueOrRef::Integer(42), ValueOrRef::Null] {
            let globals = RefCell::new(AHashMap::from([(
                "shared".into(),
                ResolvedSingleOrDictionaryValue::Single(ValueOrRef::Integer(7)),
            )]));
            let diagnostics = RefCell::new(Vec::new());
            let pipeline = PipelineExpression::default();
            let scope = || {
                ExecutionContext::<EmptyRecords>::new_scope(
                    ColumnarEngineDiagnosticLevel::Warn,
                    &diagnostics,
                    &pipeline,
                    &globals,
                    None,
                    None,
                )
            };
            let context = scope();
            let variables = context.get_variables();
            variables.get_variables_mut().insert(
                "shared".into(),
                ResolvedSingleOrDictionaryValue::Single(local.clone()),
            );

            assert!(
                matches!(
                    variables.get_global_or_local_variable("shared").as_deref(),
                    Some(ResolvedSingleOrDictionaryValue::Single(actual)) if actual == &local,
                ),
                "expected local override {local:?}",
            );
            assert!(matches!(
                scope()
                    .get_variables()
                    .get_global_or_local_variable("shared")
                    .as_deref(),
                Some(ResolvedSingleOrDictionaryValue::Single(
                    ValueOrRef::Integer(7)
                )),
            ));

            variables
                .get_variables_mut()
                .remove("shared")
                .expect("local override exists");

            assert!(matches!(
                variables.get_global_or_local_variable("shared").as_deref(),
                Some(ResolvedSingleOrDictionaryValue::Single(
                    ValueOrRef::Integer(7)
                )),
            ));
        }
    }

    /// Scenario: A scope is taken apart with into_parts and its locals are passed to a new scope.
    /// Guarantees: Locals survive context reconstruction, keep shadowing globals, and never leak into the global map.
    #[test]
    fn test_scope_locals_survive_context_reconstruction() {
        let globals = RefCell::new(AHashMap::from([(
            "shared".into(),
            ResolvedSingleOrDictionaryValue::Single(ValueOrRef::Integer(7)),
        )]));
        let diagnostics = RefCell::new(Vec::new());
        let pipeline = PipelineExpression::default();
        let scope = |locals| {
            ExecutionContext::<EmptyRecords>::new_scope(
                ColumnarEngineDiagnosticLevel::Warn,
                &diagnostics,
                &pipeline,
                &globals,
                locals,
                None,
            )
        };
        let context = scope(None);
        context.get_variables().get_variables_mut().insert(
            "shared".into(),
            ResolvedSingleOrDictionaryValue::Single(ValueOrRef::Integer(42)),
        );

        let (records, locals) = context.into_parts();
        assert!(records.is_none());
        let context = scope(locals);

        assert!(matches!(
            context
                .get_variables()
                .get_global_or_local_variable("shared")
                .as_deref(),
            Some(ResolvedSingleOrDictionaryValue::Single(
                ValueOrRef::Integer(42)
            )),
        ));
        assert!(matches!(
            globals.borrow().get("shared"),
            Some(ResolvedSingleOrDictionaryValue::Single(
                ValueOrRef::Integer(7)
            )),
        ));
    }
}
