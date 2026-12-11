// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Engine and pipeline policy declarations.

use crate::byte_units;
use crate::context::authorized_identity::AuthorizedIdentityPolicy;
use crate::context::policy::ContextPolicy;
use crate::context::transport_policy::TransportHeadersPolicy;
use crate::health::HealthPolicy;
use schemars::JsonSchema;
use serde::Deserializer;
use serde::de;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fmt::Display;
use std::time::Duration;

/// Top-level policy set.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub struct Policies {
    /// Channel capacity policy.
    ///
    /// When absent, a parent scope's channel capacity policy or the built-in
    /// default applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) channel_capacity: Option<ChannelCapacityPolicy>,
    /// Health policy used by observed-state liveness/readiness evaluation.
    ///
    /// When absent, a parent scope's health policy or the built-in default
    /// applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) health: Option<HealthPolicy>,
    /// Runtime telemetry policy controlling pipeline-local metric collection.
    ///
    /// When absent, a parent scope's telemetry policy or the built-in default
    /// applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) telemetry: Option<TelemetryPolicy>,
    /// Resources policy controlling runtime core allocation.
    ///
    /// When absent, a parent scope's resources policy or the built-in default
    /// applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) resources: Option<ResourcesPolicy>,
    /// Controller-managed recovery policy for failed regular pipeline runtimes.
    ///
    /// When absent, a parent scope's runtime recovery policy or the built-in
    /// default applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) runtime_recovery: Option<RuntimeRecoveryPolicy>,
    /// Transport headers policy controlling header capture at receivers
    /// and propagation at exporters.
    ///
    /// When absent, transport headers are not captured or propagated
    /// (the feature is entirely opt-in).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) transport_headers: Option<TransportHeadersPolicy>,
    /// Authorized identity policy selecting verified claims for context storage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) authorized_identity: Option<AuthorizedIdentityPolicy>,
    /// Composite context entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) context: Option<ContextPolicy>,
}

impl Policies {
    /// Override the resources policy.
    pub fn set_resources(&mut self, resources: ResourcesPolicy) {
        self.resources = Some(resources);
    }

    /// Returns the explicitly configured resources policy, if any.
    #[must_use]
    pub fn resources(&self) -> Option<&ResourcesPolicy> {
        self.resources.as_ref()
    }

    /// Named CPU pools declared at this scope (only permitted at the root).
    #[must_use]
    pub fn cpu_pools(&self) -> Option<&BTreeMap<String, CpuPool>> {
        self.resources()?.cpu_pools.as_ref()
    }

    /// Returns a clone of this policy set with the context declarations
    /// cleared, for comparisons that intentionally ignore context-only
    /// changes (which live control compares per pipeline through its compiled context).
    #[must_use]
    pub fn without_context(&self) -> Self {
        Self {
            context: None,
            ..self.clone()
        }
    }

    /// Resolves a fully-populated policy set from scopes ordered by precedence.
    #[must_use]
    pub fn resolve<'a>(scopes: impl IntoIterator<Item = &'a Policies>) -> ResolvedPolicies {
        let mut channel_capacity = None;
        let mut health = None;
        let mut runtime_recovery = None;
        let mut telemetry = None;
        let mut core_allocation = None;
        let mut memory_limiter = None;
        let mut transport_headers = None;
        let mut authorized_identity = None;
        let mut effective_rate_limiters = None;
        let mut rate_limiters_resolved = false;
        for scope in scopes {
            if channel_capacity.is_none() {
                channel_capacity = scope.channel_capacity.as_ref();
            }
            if health.is_none() {
                health = scope.health.as_ref();
            }
            if runtime_recovery.is_none() {
                runtime_recovery = scope.runtime_recovery.as_ref();
            }
            if telemetry.is_none() {
                telemetry = scope.telemetry.as_ref();
            }
            if let Some(resources) = scope.resources.as_ref() {
                if core_allocation.is_none() {
                    core_allocation = resources.core_allocation.as_ref();
                }
                if memory_limiter.is_none() {
                    memory_limiter = resources.memory_limiter.as_ref();
                }
            }
            if transport_headers.is_none() {
                transport_headers = scope.transport_headers.as_ref();
            }
            if authorized_identity.is_none() {
                authorized_identity = scope.authorized_identity.as_ref();
            }
            if !rate_limiters_resolved
                && let Some(rate_limiters) = scope
                    .resources
                    .as_ref()
                    .and_then(|resources| resources.rate_limiters.as_ref())
            {
                effective_rate_limiters = Some(rate_limiters.clone());
                rate_limiters_resolved = true;
            }
        }
        ResolvedPolicies {
            channel_capacity: channel_capacity.cloned().unwrap_or_default(),
            health: health.cloned().unwrap_or_default(),
            runtime_recovery: runtime_recovery.cloned().unwrap_or_default(),
            telemetry: telemetry.cloned().unwrap_or_default(),
            resources: ResolvedResourcesPolicy {
                core_allocation: core_allocation.cloned().unwrap_or_default(),
                memory_limiter: memory_limiter.cloned(),
            },
            transport_headers: transport_headers.cloned(),
            authorized_identity: authorized_identity.cloned(),
            context: ContextPolicy::default(),
            rate_limiters: effective_rate_limiters.unwrap_or_default(),
            rate_limiter_scope: None,
        }
    }

    /// Returns validation errors for explicitly configured fields.
    #[must_use]
    pub fn validation_errors(&self, path_prefix: &str) -> Vec<String> {
        let mut errors = Vec::new();
        if let Some(channel_capacity) = &self.channel_capacity {
            if channel_capacity.control.node == 0 {
                errors.push(format!(
                    "{path_prefix}.channel_capacity.control.node must be greater than 0"
                ));
            }
            if channel_capacity.control.pipeline == 0 {
                errors.push(format!(
                    "{path_prefix}.channel_capacity.control.pipeline must be greater than 0"
                ));
            }
            if channel_capacity.control.completion == 0 {
                errors.push(format!(
                    "{path_prefix}.channel_capacity.control.completion must be greater than 0"
                ));
            }
            if channel_capacity.pdata == 0 {
                errors.push(format!(
                    "{path_prefix}.channel_capacity.pdata must be greater than 0"
                ));
            }
        }
        if let Some(memory_limiter) = self
            .resources
            .as_ref()
            .and_then(|resources| resources.memory_limiter.as_ref())
        {
            let limiter_path = format!("{path_prefix}.resources.memory_limiter");
            if memory_limiter.check_interval < Duration::from_millis(100) {
                errors.push(format!(
                    "{limiter_path}.check_interval must be at least 100ms"
                ));
            }
            if memory_limiter.retry_after_secs == 0 {
                errors.push(format!(
                    "{limiter_path}.retry_after_secs must be greater than 0"
                ));
            }
            if memory_limiter.purge_on_hard && memory_limiter.purge_min_interval.is_zero() {
                errors.push(format!(
                    "{limiter_path}.purge_min_interval must be greater than 0"
                ));
            }
            match (memory_limiter.soft_limit, memory_limiter.hard_limit) {
                (Some(soft_limit), Some(hard_limit)) => {
                    if soft_limit == 0 {
                        errors.push(format!(
                            "{limiter_path}.soft_limit must be greater than 0"
                        ));
                    }
                    if hard_limit <= soft_limit {
                        errors.push(format!(
                            "{limiter_path}.hard_limit must be greater than {limiter_path}.soft_limit"
                        ));
                    }
                    if let Some(hysteresis) = memory_limiter.hysteresis
                        && hysteresis >= soft_limit
                    {
                        errors.push(format!(
                            "{limiter_path}.hysteresis must be smaller than {limiter_path}.soft_limit"
                        ));
                    }
                }
                (None, None) => {
                    if memory_limiter.source != MemoryLimiterSource::Auto {
                        errors.push(format!(
                            "{limiter_path}.soft_limit and {limiter_path}.hard_limit must be set when {limiter_path}.source is not auto"
                        ));
                    }
                }
                _ => errors.push(format!(
                    "{limiter_path}.soft_limit and {limiter_path}.hard_limit must either both be set or both be omitted"
                )),
            }
        }

        if let Some(core_allocation) = self
            .resources
            .as_ref()
            .and_then(|resources| resources.core_allocation.as_ref())
            && let Err(e) = core_allocation.validate()
        {
            errors.push(format!("{path_prefix}.resources.core_allocation: {e}"));
        }
        if let Some(runtime_recovery) = &self.runtime_recovery {
            errors.extend(
                runtime_recovery.validation_errors(&format!("{path_prefix}.runtime_recovery")),
            );
        }
        if let Some(telemetry) = &self.telemetry {
            errors.extend(telemetry.validation_errors(&format!("{path_prefix}.telemetry")));
        }
        if let Some(transport_headers) = &self.transport_headers
            && let Err(e) = transport_headers.header_propagation.validate()
        {
            errors.push(format!(
                "{path_prefix}.transport_headers.header_propagation.default.selector: {e}"
            ));
        }
        if let Some(authorized_identity) = &self.authorized_identity
            && let Err(e) = authorized_identity.validate()
        {
            errors.push(format!("{path_prefix}.authorized_identity: {e}"));
        }
        if let Some(context) = &self.context {
            errors.extend(context.validation_errors(&format!("{path_prefix}.context")));
        }
        if let Some(rate_limiters) = self
            .resources
            .as_ref()
            .and_then(|resources| resources.rate_limiters.as_ref())
        {
            let rate_limiters_path = format!("{path_prefix}.resources.rate_limiters");
            for (name, rate_limiter) in rate_limiters {
                if name.is_empty() {
                    errors.push(format!("{rate_limiters_path} names must not be empty"));
                }
                errors.extend(
                    rate_limiter.validation_errors(&format!("{rate_limiters_path}.{name}")),
                );
            }
        }
        errors
    }
}

/// Engine-wide metric level controlling channel, node, and shared control-plane
/// Fully-resolved policy snapshot where every field is populated.
#[derive(Debug, Clone, Default)]
pub struct ResolvedPolicies {
    /// Channel capacity policy.
    pub channel_capacity: ChannelCapacityPolicy,
    /// Health policy.
    pub health: HealthPolicy,
    /// Runtime telemetry policy.
    pub telemetry: TelemetryPolicy,
    /// Controller-managed runtime recovery policy.
    pub runtime_recovery: RuntimeRecoveryPolicy,
    /// Effective resource policy resolved field-by-field across scopes.
    pub resources: ResolvedResourcesPolicy,
    /// Transport headers policy. `None` when the feature is not configured
    /// (opt-in only -- no headers are captured or propagated by default).
    pub transport_headers: Option<TransportHeadersPolicy>,
    /// Authorized identity claim projection policy.
    pub authorized_identity: Option<AuthorizedIdentityPolicy>,
    /// Context entries visible to this pipeline, merged across scopes.
    ///
    /// Names cannot shadow across scopes, so the declaring scope is not
    /// retained, and each definition's parts are in canonical order.
    pub context: ContextPolicy,
    /// Effective named pressure-aware receiver admission rate limiters.
    ///
    /// Names remain available to planning for node bindings, telemetry, and
    /// future shared or tenant-keyed limiter registries.
    pub rate_limiters: BTreeMap<String, RateLimiterPolicy>,
    /// Scope that declared the effective named limiter family.
    pub rate_limiter_scope: Option<RateLimiterDeclarationScope>,
}

/// Compares resolved policies, excluding `context` and `rate_limiter_scope`.
///
/// `context` lists every visible definition, including ones no node selects.
/// Live-control planning compares each pipeline's context declarations and
/// selected definitions instead, so only changes to selected definitions
/// replace a pipeline.
/// `rate_limiter_scope` records declaration placement, not runtime shape.
impl PartialEq for ResolvedPolicies {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            channel_capacity,
            health,
            telemetry,
            runtime_recovery,
            resources,
            transport_headers,
            authorized_identity,
            context: _,
            rate_limiters,
            rate_limiter_scope: _,
        } = self;
        let Self {
            channel_capacity: other_channel_capacity,
            health: other_health,
            telemetry: other_telemetry,
            runtime_recovery: other_runtime_recovery,
            resources: other_resources,
            transport_headers: other_transport_headers,
            authorized_identity: other_authorized_identity,
            context: _,
            rate_limiters: other_rate_limiters,
            rate_limiter_scope: _,
        } = other;

        channel_capacity == other_channel_capacity
            && health == other_health
            && telemetry == other_telemetry
            && runtime_recovery == other_runtime_recovery
            && resources == other_resources
            && transport_headers == other_transport_headers
            && authorized_identity == other_authorized_identity
            && rate_limiters == other_rate_limiters
        // Context declarations are retained for future node bindings but have
        // no V1 runtime effect. Include them when bindings consume them.
        // Declaration scope is retained for future shared-state planning but
        // has no V1 runtime effect. Include it when scope changes runtime shape.
    }
}

impl Eq for ResolvedPolicies {}

/// Configuration scope that declared an effective named limiter family.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RateLimiterDeclarationScope {
    /// Top-level engine policy scope.
    Engine,
    /// Pipeline-group policy scope.
    PipelineGroup(crate::PipelineGroupId),
    /// Individual pipeline policy scope.
    Pipeline(crate::PipelineGroupId, crate::PipelineId),
}

/// Fully-resolved resource policy used by runtime planning.
///
/// Named rate-limiter declarations remain on [`ResolvedPolicies`] because they
/// affect runtime admission shape rather than placement.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedResourcesPolicy {
    /// Effective CPU core allocation strategy.
    pub core_allocation: CoreAllocation,
    /// Effective process-wide memory limiter configuration.
    pub memory_limiter: Option<MemoryLimiterPolicy>,
}

impl ResolvedPolicies {
    /// Compares resolved policies while intentionally ignoring the resources
    /// policy, which controls placement and scaling rather than runtime shape.
    #[must_use]
    pub fn eq_ignoring_resources(&self, other: &Self) -> bool {
        let Self {
            channel_capacity: self_channel_capacity,
            health: self_health,
            telemetry: self_telemetry,
            runtime_recovery: self_runtime_recovery,
            resources: _,
            transport_headers: self_transport_headers,
            authorized_identity: self_authorized_identity,
            context: _,
            rate_limiters: self_rate_limiters,
            rate_limiter_scope: _,
        } = self;
        let Self {
            channel_capacity: other_channel_capacity,
            health: other_health,
            telemetry: other_telemetry,
            runtime_recovery: other_runtime_recovery,
            resources: _,
            transport_headers: other_transport_headers,
            authorized_identity: other_authorized_identity,
            context: _,
            rate_limiters: other_rate_limiters,
            rate_limiter_scope: _,
        } = other;

        self_channel_capacity == other_channel_capacity
            && self_health == other_health
            && self_telemetry == other_telemetry
            && self_runtime_recovery == other_runtime_recovery
            && self_transport_headers == other_transport_headers
            && self_authorized_identity == other_authorized_identity
            // Context declarations are retained for future node bindings but
            // have no V1 runtime effect. Include them when bindings consume them.
            // Declaration scope is preserved for future shared-state planning,
            // but has no V1 runtime effect. Re-add it when scope changes runtime shape.
            && self_rate_limiters == other_rate_limiters
    }
}

/// Pressure-aware receiver admission rate limiter policy.
#[derive(Debug, Clone, Copy, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RateLimiterPolicy {
    /// Runtime behavior applied when the scoped rate gate would throttle.
    pub enforcement: RateLimitEnforcement,
    /// Runtime aggregation scope. V1 supports only `receiver_instance`.
    pub aggregation: RateLimitAggregation,
    /// Rate unit measured by the receiver admission point, such as OTLP request
    /// bytes or Syslog/CEF messages.
    pub unit: RateLimitUnit,
    /// Process pressure gate. V1 supports only `soft`.
    pub pressure: RateLimitPressure,
    /// Token-bucket implementation settings.
    pub token_bucket: TokenBucketPolicy,
}

/// Token-bucket-specific rate limiter settings.
#[derive(Debug, Clone, Copy, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TokenBucketPolicy {
    /// Number of configured units allowed per interval.
    #[schemars(with = "U64OrString")]
    pub allow: u64,
    /// Token refill interval for `allow`.
    #[serde(with = "humantime_serde")]
    #[schemars(with = "String")]
    pub interval: Duration,
    /// Burst capacity in configured units. Defaults to `allow`.
    #[schemars(with = "Option<U64OrString>")]
    pub burst: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
enum U64OrString {
    Number(u64),
    String(String),
}

impl U64OrString {
    fn parse_for_unit<E>(self, field: &str, unit: RateLimitUnit) -> Result<u64, E>
    where
        E: de::Error,
    {
        match self {
            Self::Number(value) => Ok(value),
            Self::String(text) => match unit {
                RateLimitUnit::RequestBytes => parse_byte_count_string(&text),
                RateLimitUnit::Messages => text.trim().parse::<u64>().map_err(|_| {
                    E::custom(format!(
                        "{field} for messages must be a number without byte units"
                    ))
                }),
            },
        }
    }
}

fn parse_byte_count_string<E>(text: &str) -> Result<u64, E>
where
    E: de::Error,
{
    if let Ok(value) = text.trim().parse::<u64>() {
        return Ok(value);
    }
    text.parse::<byte_unit::Byte>()
        .map(|byte| byte.as_u64())
        .map_err(|err| E::custom(err.to_string()))
}

impl<'de> Deserialize<'de> for RateLimiterPolicy {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct RawRateLimiterPolicy {
            #[serde(alias = "mode")]
            enforcement: RateLimitEnforcement,
            aggregation: RateLimitAggregation,
            unit: RateLimitUnit,
            pressure: RateLimitPressure,
            token_bucket: RawTokenBucketPolicy,
        }

        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct RawTokenBucketPolicy {
            allow: U64OrString,
            #[serde(with = "humantime_serde")]
            interval: Duration,
            #[serde(default)]
            burst: Option<U64OrString>,
        }

        let raw = RawRateLimiterPolicy::deserialize(deserializer)?;
        Ok(Self {
            enforcement: raw.enforcement,
            aggregation: raw.aggregation,
            unit: raw.unit,
            pressure: raw.pressure,
            token_bucket: TokenBucketPolicy {
                allow: raw.token_bucket.allow.parse_for_unit("allow", raw.unit)?,
                interval: raw.token_bucket.interval,
                burst: raw
                    .token_bucket
                    .burst
                    .map(|burst| burst.parse_for_unit("burst", raw.unit))
                    .transpose()?,
            },
        })
    }
}

impl RateLimiterPolicy {
    /// Returns validation errors for explicitly configured rate-limit fields.
    #[must_use]
    pub fn validation_errors(&self, path_prefix: &str) -> Vec<String> {
        let mut errors = Vec::new();
        if self.token_bucket.allow == 0 {
            errors.push(format!(
                "{path_prefix}.token_bucket.allow must be greater than 0"
            ));
        }
        if self.token_bucket.interval.is_zero() {
            errors.push(format!(
                "{path_prefix}.token_bucket.interval must be greater than 0"
            ));
        }
        if matches!(self.token_bucket.burst, Some(0)) {
            errors.push(format!(
                "{path_prefix}.token_bucket.burst must be greater than 0"
            ));
        }
        errors
    }

    /// Returns the configured burst capacity, defaulting to `allow`.
    #[must_use]
    pub fn burst_or_allow(&self) -> u64 {
        self.token_bucket
            .burst
            .unwrap_or(self.token_bucket.allow)
            .max(1)
    }
}

/// Enforcement behavior for scoped rate throttling.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RateLimitEnforcement {
    /// Reject scoped traffic while process pressure is active and the bucket is over limit.
    Enforce,
    /// Record would-throttle decisions but continue admitting traffic.
    ObserveOnly,
}

/// Runtime aggregation scope for rate-limit state.
///
/// Future versions may add broader shared scopes or keyed partitions, such as
/// tenant-aware limits, after their config and hot-path implementation are
/// designed.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RateLimitAggregation {
    /// Rate state is local to one receiver instance.
    ReceiverInstance,
}

/// Weight dimensions supported by receiver rate-limit policies.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub enum RateLimitUnit {
    /// Request body bytes per configured interval.
    #[serde(rename = "request_bytes", alias = "request_bytes/second")]
    RequestBytes,
    /// Framed messages per configured interval.
    #[serde(rename = "messages", alias = "messages/second")]
    Messages,
}

impl RateLimitUnit {
    /// Returns the configuration spelling for this rate-limit unit.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RequestBytes => "request_bytes",
            Self::Messages => "messages",
        }
    }
}

/// Process pressure threshold that activates the scoped gate.
///
/// V1 supports `soft`, which activates at soft pressure and remains active at
/// harder levels. Future versions may add additional thresholds after their
/// interaction with memory-pressure recovery is designed.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RateLimitPressure {
    /// Activate at soft pressure and remain active at harder levels.
    Soft,
}

impl RateLimitPressure {
    /// Returns the configuration spelling for this pressure threshold.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Soft => "soft",
        }
    }
}

/// Controller-managed recovery policy for failed regular pipeline runtimes.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RuntimeRecoveryPolicy {
    /// Whether unexpected runtime failures are recovered in-process.
    ///
    /// When false, an unexpected runtime failure is fatal and requests
    /// coordinated engine shutdown instead of launching a replacement.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Maximum replacement launches allowed in one failure streak.
    #[serde(default = "default_runtime_recovery_max_restarts")]
    pub max_restarts: usize,
    /// Delay before the first replacement attempt.
    #[serde(
        default = "default_runtime_recovery_initial_backoff",
        with = "humantime_serde"
    )]
    #[schemars(with = "String")]
    pub initial_backoff: Duration,
    /// Upper bound for exponential replacement backoff.
    #[serde(
        default = "default_runtime_recovery_max_backoff",
        with = "humantime_serde"
    )]
    #[schemars(with = "String")]
    pub max_backoff: Duration,
    /// Maximum time a replacement may take to report admitted and ready.
    #[serde(
        default = "default_runtime_recovery_startup_timeout",
        with = "humantime_serde"
    )]
    #[schemars(with = "String")]
    pub startup_timeout: Duration,
    /// Ready-runtime duration after which the restart streak resets.
    #[serde(
        default = "default_runtime_recovery_reset_after",
        with = "humantime_serde"
    )]
    #[schemars(with = "String")]
    pub reset_after: Duration,
}

impl Default for RuntimeRecoveryPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            max_restarts: default_runtime_recovery_max_restarts(),
            initial_backoff: default_runtime_recovery_initial_backoff(),
            max_backoff: default_runtime_recovery_max_backoff(),
            startup_timeout: default_runtime_recovery_startup_timeout(),
            reset_after: default_runtime_recovery_reset_after(),
        }
    }
}

impl RuntimeRecoveryPolicy {
    /// Returns validation errors for the recovery policy.
    #[must_use]
    pub fn validation_errors(&self, path_prefix: &str) -> Vec<String> {
        let mut errors = Vec::new();
        if self.max_restarts == 0 {
            errors.push(format!("{path_prefix}.max_restarts must be greater than 0"));
        }
        if self.initial_backoff.is_zero() {
            errors.push(format!(
                "{path_prefix}.initial_backoff must be greater than 0"
            ));
        }
        if self.max_backoff.is_zero() {
            errors.push(format!("{path_prefix}.max_backoff must be greater than 0"));
        }
        if self.initial_backoff > self.max_backoff {
            errors.push(format!(
                "{path_prefix}.initial_backoff must not exceed {path_prefix}.max_backoff"
            ));
        }
        if self.startup_timeout.is_zero() {
            errors.push(format!(
                "{path_prefix}.startup_timeout must be greater than 0"
            ));
        }
        if self.reset_after.is_zero() {
            errors.push(format!("{path_prefix}.reset_after must be greater than 0"));
        }
        errors
    }
}

const fn default_runtime_recovery_max_restarts() -> usize {
    5
}

const fn default_runtime_recovery_initial_backoff() -> Duration {
    Duration::from_millis(250)
}

const fn default_runtime_recovery_max_backoff() -> Duration {
    Duration::from_secs(30)
}

const fn default_runtime_recovery_startup_timeout() -> Duration {
    Duration::from_secs(30)
}

const fn default_runtime_recovery_reset_after() -> Duration {
    Duration::from_secs(60)
}
/// instrumentation overhead.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum MetricLevel {
    /// No instrumentation.
    #[default]
    None,
    /// Channel transport metrics plus shared control-plane state gauges.
    Basic,
    /// Adds per-node produced/consumed outcome metrics (success, failure,
    /// refused) and shared control-plane message/phase counters.
    Normal,
    /// Adds pipeline latency measurement (entry timestamps), shared drain
    /// durations, and completion unwind-depth summaries.
    Detailed,
}

/// Aggregation fidelity for distribution instruments.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DistributionTier {
    /// Preserve summary statistics without buckets.
    Basic,
    /// Preserve normal-resolution histogram buckets.
    #[default]
    Normal,
    /// Preserve detailed-resolution histogram buckets.
    Detailed,
}

/// Runtime telemetry policy declarations.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TelemetryPolicy {
    /// Enable capture of per-pipeline internal metrics.
    #[serde(default = "default_true")]
    pub pipeline_metrics: bool,
    /// Enable capture of Tokio runtime internal metrics.
    #[serde(default = "default_true")]
    pub tokio_metrics: bool,
    /// Runtime metric detail level for channel transport, node outcomes, and
    /// shared control-plane telemetry.
    #[serde(default = "default_metric_level_basic")]
    pub runtime_metrics: MetricLevel,
    /// Distributed flow_metrics that sum per-message compute duration across
    /// a range of processor nodes.
    #[serde(default)]
    pub flow_metrics: Vec<FlowMetricConfig>,
}

/// Configuration for flow metrics across a contiguous range of processor nodes.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FlowMetricConfig {
    /// User-facing identifier for this flow metric, used as a metric attribute.
    pub id: String,
    /// Processor node bounds for this flow metric.
    pub bounds: FlowBounds,
    /// Metrics to enable. Omitted means all metrics are enabled.
    #[serde(default)]
    pub metrics: Option<Vec<FlowMetric>>,
    /// Aggregation fidelity used by `compute_duration`.
    ///
    /// Basic preserves count, sum, min, and max without buckets. Normal and
    /// detailed use exponential histograms with increasing resolution. The
    /// default is normal.
    #[serde(default)]
    pub duration_distribution: DistributionTier,
    /// Optional per-flow purpose differentiator, emitted as the `flow.purpose`
    /// scope attribute on every metric this flow produces. Lets OTel View
    /// selectors target distinct flavors of processor work (e.g. `filter`
    /// flows that keep/drop records vs `transform` flows that enrich and
    /// reshape them) even though all flows share the single `flow`
    /// instrumentation scope. When omitted, `flow.purpose` is still emitted
    /// but carries an empty value (no purpose differentiation).
    #[serde(default)]
    pub purpose: Option<String>,
}

impl FlowMetricConfig {
    /// Returns whether the given metric is enabled for this flow.
    #[must_use]
    pub fn has(&self, metric: FlowMetric) -> bool {
        match &self.metrics {
            None => true,
            Some(metrics) => metrics.contains(&metric),
        }
    }
}

/// Start/end node bounds for a flow metric.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FlowBounds {
    /// Processor node name where the flow metric range begins (inclusive).
    pub start_node: String,
    /// Processor node name where the flow metric range ends (inclusive).
    pub end_node: String,
}

/// Individual metrics that can be enabled for a flow.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum FlowMetric {
    /// Aggregate processor compute duration across the flow.
    ComputeDuration,
    /// Message count entering the start of the flow.
    InputMessages,
    /// Item count entering the start of the flow.
    InputItems,
    /// Logical payload size entering the start of the flow.
    InputSize,
    /// Message count leaving the end of the flow.
    OutputMessages,
    /// Item count leaving the end of the flow.
    OutputItems,
    /// Logical payload size leaving the end of the flow.
    OutputSize,
    /// Item count a decision node chose to drop.
    DroppedItems,
}

impl TelemetryPolicy {
    /// Returns validation errors for the telemetry policy.
    #[must_use]
    pub fn validation_errors(&self, path_prefix: &str) -> Vec<String> {
        let mut errors = Vec::new();
        for (idx, flow) in self.flow_metrics.iter().enumerate() {
            let path = format!("{path_prefix}.flow_metrics[{idx}].metrics");
            if let Some(metrics) = &flow.metrics {
                if metrics.is_empty() {
                    errors.push(format!(
                        "{path} must not be empty when explicitly configured"
                    ));
                }
                let mut seen = HashSet::new();
                for metric in metrics {
                    if !seen.insert(*metric) {
                        errors.push(format!("{path} must not contain duplicate entries"));
                        break;
                    }
                }
            }
        }
        errors
    }
}

impl Default for TelemetryPolicy {
    fn default() -> Self {
        Self {
            pipeline_metrics: true,
            tokio_metrics: true,
            runtime_metrics: MetricLevel::Basic,
            flow_metrics: Vec::new(),
        }
    }
}

const fn default_metric_level_basic() -> MetricLevel {
    MetricLevel::Basic
}

const fn default_true() -> bool {
    true
}

const fn default_false() -> bool {
    false
}

/// Resource-related policy declarations.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub struct ResourcesPolicy {
    /// CPU core allocation strategy for this pipeline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_allocation: Option<CoreAllocation>,
    /// Fixed-size shared CPU sets declared under unique names at the root policy scope.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_cpu_pools"
    )]
    pub cpu_pools: Option<BTreeMap<String, CpuPool>>,
    /// Optional process-wide memory limiter configuration.
    ///
    /// This is currently supported only at the top-level `policies.resources`
    /// scope. Group and pipeline overrides are rejected during engine validation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_limiter: Option<MemoryLimiterPolicy>,
    /// Named pressure-aware receiver admission rate limiters.
    ///
    /// V1 accepts multiple declarations but binds at most one limiter to each
    /// participating node. Keeping resolution named avoids choosing a limiter
    /// by map order and leaves later composition as an explicit design choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limiters: Option<BTreeMap<String, RateLimiterPolicy>>,
}

/// An exact-size CPU pool shared by the regular pipelines that select it.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CpuPool {
    /// Exact number of process-visible CPUs to reserve.
    pub size: std::num::NonZeroUsize,
}

fn deserialize_cpu_pools<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<BTreeMap<String, CpuPool>>, D::Error> {
    struct CpuPoolsVisitor;

    impl<'de> de::Visitor<'de> for CpuPoolsVisitor {
        type Value = Option<BTreeMap<String, CpuPool>>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a map of distinct CPU pool names")
        }

        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D: Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            deserializer.deserialize_map(self)
        }

        fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut pools = BTreeMap::new();
            while let Some(name) = map.next_key::<String>()? {
                if pools.contains_key(&name) {
                    return Err(de::Error::custom(format!("duplicate CPU pool `{name}`")));
                }
                _ = pools.insert(name, map.next_value()?);
            }
            Ok(Some(pools))
        }
    }

    deserializer.deserialize_option(CpuPoolsVisitor)
}

/// Built-in CPU pool containing the unreserved remainder.
pub const AUTO_CPU_POOL: &str = "auto";

/// Process-wide memory limiter declarations.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MemoryLimiterPolicy {
    /// Runtime behavior applied when the limiter classifies `Hard` pressure.
    pub mode: MemoryLimiterMode,
    /// Preferred memory source used by the limiter.
    #[serde(default)]
    pub source: MemoryLimiterSource,
    /// Period between memory samples.
    #[serde(
        default = "default_memory_limiter_check_interval",
        with = "humantime_serde"
    )]
    #[schemars(with = "String")]
    pub check_interval: Duration,
    /// Soft limit in bytes. When omitted with `source: auto`, the runtime derives a value
    /// from the detected cgroup memory limit.
    #[serde(default, deserialize_with = "byte_units::deserialize_u64")]
    #[schemars(with = "Option<String>")]
    pub soft_limit: Option<u64>,
    /// Hard limit in bytes. When omitted with `source: auto`, the runtime derives a value
    /// from the detected cgroup memory limit.
    #[serde(default, deserialize_with = "byte_units::deserialize_u64")]
    #[schemars(with = "Option<String>")]
    pub hard_limit: Option<u64>,
    /// Bytes below the soft limit required to leave `Soft` pressure.
    ///
    /// When omitted, defaults to the smaller of the soft-to-hard gap and 10% of
    /// the soft limit (`min(hard_limit - soft_limit, soft_limit / 10)`), a
    /// narrow recovery band so pressure leaves `Soft` once usage falls modestly
    /// below `soft_limit`.
    #[serde(default, deserialize_with = "byte_units::deserialize_u64")]
    #[schemars(with = "Option<String>")]
    pub hysteresis: Option<u64>,
    /// Retry-After header value returned by HTTP receivers while shedding ingress in
    /// `enforce` mode.
    #[serde(default = "default_memory_limiter_retry_after_secs")]
    pub retry_after_secs: u32,
    /// Whether the admin readiness endpoint should fail while in `Hard` pressure in
    /// `enforce` mode.
    #[serde(default = "default_true")]
    pub fail_readiness_on_hard: bool,
    /// Whether the limiter should force a jemalloc purge when a tick's pre-purge sample
    /// classifies as `Hard`.
    #[serde(default = "default_false")]
    pub purge_on_hard: bool,
    /// Minimum interval between forced jemalloc purges.
    #[serde(
        default = "default_memory_limiter_purge_min_interval",
        with = "humantime_serde"
    )]
    #[schemars(with = "String")]
    pub purge_min_interval: Duration,
}

/// Enforcement behavior for the process-wide limiter.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MemoryLimiterMode {
    /// Update metrics/logs and reject ingress at `Hard`.
    Enforce,
    /// Update metrics/logs only; `Hard` remains advisory.
    ObserveOnly,
}

const fn default_memory_limiter_check_interval() -> Duration {
    Duration::from_secs(1)
}

const fn default_memory_limiter_retry_after_secs() -> u32 {
    1
}

const fn default_memory_limiter_purge_min_interval() -> Duration {
    Duration::from_secs(5)
}

/// Preferred memory source for the process-wide limiter.
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MemoryLimiterSource {
    /// Prefer cgroup memory if available, otherwise fall back to RSS and then jemalloc resident.
    #[default]
    Auto,
    /// Use cgroup memory accounting only.
    Cgroup,
    /// Use process RSS only.
    Rss,
    /// Use jemalloc resident bytes only.
    JemallocResident,
}

/// Defines how CPU cores should be allocated for pipeline execution.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct CoreAllocation {
    /// Allocation strategy: "all_cores", "core_count", or "core_set"
    #[serde(default = "default_strategy", alias = "type")]
    pub strategy: CoreAllocationStrategy,

    /// Number of cores to use (required for "core_count", invalid for other strategies).
    /// If 0, uses all unreserved visible cores and cannot coexist with an
    /// active `auto` pool. `core_count` placement is
    /// controller-selected and exclusive across pipelines using `core_count` or
    /// `core_set`; it fails when enough unreserved visible cores are not
    /// available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,

    /// Core set defined as a set of ranges (only valid when strategy is "core_set").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set: Option<Vec<CoreRange>>,
    /// Named CPU pool or `auto`, instead of explicit `core_set` ranges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
}

/// Defines how CPU cores should be allocated for pipeline execution.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum CoreAllocationStrategy {
    /// Use all available CPU cores. This strategy is shared and does not reserve
    /// cores away from other pipelines.
    #[default]
    AllCores,
    /// Use a controller-selected number of CPU cores exclusively.
    /// Placement fails if the requested number exceeds the unreserved visible cores.
    CoreCount,
    /// Run one worker on each CPU in explicit ranges or in a shared pool.
    CoreSet,
}

fn default_strategy() -> CoreAllocationStrategy {
    CoreAllocationStrategy::AllCores
}

impl Default for CoreAllocation {
    fn default() -> Self {
        CoreAllocation {
            strategy: CoreAllocationStrategy::AllCores,
            count: None,
            set: None,
            pool: None,
        }
    }
}

impl CoreAllocation {
    /// Creates an `AllCores` allocation (use all available CPU cores).
    #[must_use]
    pub fn all_cores() -> Self {
        Self::default()
    }

    /// Creates a `CoreCount` allocation with the given number of cores.
    #[must_use]
    pub fn core_count(count: usize) -> Self {
        Self {
            strategy: CoreAllocationStrategy::CoreCount,
            count: Some(count),
            set: None,
            pool: None,
        }
    }

    /// Creates a `CoreSet` allocation with the given core ranges.
    #[must_use]
    pub fn core_set(set: Vec<CoreRange>) -> Self {
        Self {
            strategy: CoreAllocationStrategy::CoreSet,
            count: None,
            set: Some(set),
            pool: None,
        }
    }

    /// Creates a `CoreSet` allocation using a shared CPU pool.
    #[must_use]
    pub fn core_pool(pool: impl Into<String>) -> Self {
        Self {
            strategy: CoreAllocationStrategy::CoreSet,
            pool: Some(pool.into()),
            ..Self::default()
        }
    }

    /// Validates that the fields are consistent with the selected strategy.
    ///
    /// A `core_set` uses exactly one of explicit ranges or a pool reference.
    pub fn validate(&self) -> Result<(), String> {
        if self.pool.is_some() && self.strategy != CoreAllocationStrategy::CoreSet {
            return Err("'pool' is only valid when strategy is 'core_set'".to_owned());
        }
        match self.strategy {
            CoreAllocationStrategy::AllCores => {
                if self.count.is_some() {
                    return Err("'count' must not be set when strategy is 'all_cores'".to_string());
                }
                if self.set.is_some() {
                    return Err("'set' must not be set when strategy is 'all_cores'".to_string());
                }
            }
            CoreAllocationStrategy::CoreCount => {
                if self.count.is_none() {
                    return Err("'count' is required when strategy is 'core_count'".to_string());
                }
                if self.set.is_some() {
                    return Err("'set' must not be set when strategy is 'core_count'".to_string());
                }
            }
            CoreAllocationStrategy::CoreSet => {
                if self.count.is_some() {
                    return Err("'count' must not be set when strategy is 'core_set'".to_string());
                }
                match (&self.set, &self.pool) {
                    (None, None) | (Some(_), Some(_)) => {
                        return Err("exactly one of 'set' or 'pool' is required when strategy is 'core_set'".to_owned());
                    }
                    (Some(set), _) if set.is_empty() => {
                        return Err(
                            "'set' must not be empty when strategy is 'core_set'".to_string()
                        );
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

impl Display for CoreAllocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.strategy {
            CoreAllocationStrategy::AllCores => write!(f, "*"),
            CoreAllocationStrategy::CoreCount => {
                let count = self.count.unwrap_or(0);
                write!(f, "[{count} cores]")
            }
            CoreAllocationStrategy::CoreSet => {
                if let Some(pool) = &self.pool {
                    return write!(f, "[pool: {pool}]");
                }
                let mut first = true;
                if let Some(set) = &self.set {
                    for item in set {
                        if !first {
                            write!(f, ",")?;
                        }
                        write!(f, "{item}")?;
                        first = false;
                    }
                }
                Ok(())
            }
        }
    }
}

/// Defines a range of CPU cores should be allocated for pipeline execution.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CoreRange {
    /// Start core ID (inclusive).
    pub start: usize,
    /// End core ID (inclusive).
    pub end: usize,
}

impl Display for CoreRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.start == self.end {
            write!(f, "{}", self.start)
        } else {
            write!(f, "{}-{}", self.start, self.end)
        }
    }
}

/// Channel capacities used by control and pdata channels.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ChannelCapacityPolicy {
    /// Capacities for control channels.
    #[serde(default)]
    pub control: ControlChannelCapacityPolicy,
    /// Capacity for pdata channels.
    #[serde(default = "default_pdata_channel_capacity")]
    pub pdata: usize,
}

impl Default for ChannelCapacityPolicy {
    fn default() -> Self {
        Self {
            control: ControlChannelCapacityPolicy::default(),
            pdata: default_pdata_channel_capacity(),
        }
    }
}

/// Control channel capacities.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ControlChannelCapacityPolicy {
    /// Capacity used for node control channels.
    #[serde(default = "default_node_control_channel_capacity")]
    pub node: usize,
    /// Capacity used for the shared pipeline-runtime orchestration control channel.
    #[serde(default = "default_pipeline_control_channel_capacity")]
    pub pipeline: usize,
    /// Capacity used for the shared Ack/Nack completion control channel.
    #[serde(default = "default_completion_control_channel_capacity")]
    pub completion: usize,
}

impl Default for ControlChannelCapacityPolicy {
    fn default() -> Self {
        Self {
            node: default_node_control_channel_capacity(),
            pipeline: default_pipeline_control_channel_capacity(),
            completion: default_completion_control_channel_capacity(),
        }
    }
}

const fn default_node_control_channel_capacity() -> usize {
    256
}

const fn default_pipeline_control_channel_capacity() -> usize {
    256
}

const fn default_completion_control_channel_capacity() -> usize {
    512
}

const fn default_pdata_channel_capacity() -> usize {
    128
}

#[cfg(test)]
mod tests {
    use super::{
        MemoryLimiterMode, MemoryLimiterPolicy, MemoryLimiterSource, Policies,
        RuntimeRecoveryPolicy,
    };
    use std::collections::BTreeMap;
    use std::time::Duration;

    fn test_rate_limiter(allow: u64) -> super::RateLimiterPolicy {
        super::RateLimiterPolicy {
            enforcement: super::RateLimitEnforcement::Enforce,
            aggregation: super::RateLimitAggregation::ReceiverInstance,
            unit: super::RateLimitUnit::Messages,
            pressure: super::RateLimitPressure::Soft,
            token_bucket: super::TokenBucketPolicy {
                allow,
                interval: Duration::from_secs(1),
                burst: Some(allow),
            },
        }
    }

    #[test]
    fn resolved_policies_eq_ignoring_resources_ignores_resource_only_changes() {
        let current = super::ResolvedPolicies {
            resources: super::ResolvedResourcesPolicy {
                core_allocation: super::CoreAllocation::core_count(1),
                memory_limiter: None,
            },
            ..super::ResolvedPolicies::default()
        };
        let candidate = super::ResolvedPolicies {
            resources: super::ResolvedResourcesPolicy {
                core_allocation: super::CoreAllocation::core_count(2),
                memory_limiter: None,
            },
            ..super::ResolvedPolicies::default()
        };

        assert_ne!(current, candidate);
        assert!(current.eq_ignoring_resources(&candidate));
    }

    #[test]
    fn resolved_policies_eq_ignoring_resources_detects_runtime_policy_change() {
        let current = super::ResolvedPolicies::default();
        let candidate = super::ResolvedPolicies {
            telemetry: super::TelemetryPolicy {
                pipeline_metrics: false,
                ..super::TelemetryPolicy::default()
            },
            ..super::ResolvedPolicies::default()
        };

        assert!(!current.eq_ignoring_resources(&candidate));
    }

    /// Scenario: an identical effective limiter map moves between declaration scopes.
    /// Guarantees: V1 runtime equality does not trigger a redeploy for a scope-only change.
    #[test]
    fn resolved_policies_equality_ignores_rate_limiter_declaration_scope() {
        let rate_limiters = BTreeMap::from([("ingress".to_owned(), test_rate_limiter(100))]);
        let current = super::ResolvedPolicies {
            rate_limiters: rate_limiters.clone(),
            rate_limiter_scope: Some(super::RateLimiterDeclarationScope::Engine),
            ..super::ResolvedPolicies::default()
        };
        let candidate = super::ResolvedPolicies {
            rate_limiters,
            rate_limiter_scope: Some(super::RateLimiterDeclarationScope::PipelineGroup(
                crate::PipelineGroupId::from("default"),
            )),
            ..super::ResolvedPolicies::default()
        };

        assert_eq!(current, candidate);
        assert!(current.eq_ignoring_resources(&candidate));
    }

    /// Scenario: all policy families are omitted from configuration.
    /// Guarantees: runtime recovery defaults to five enabled attempts with balanced timing.
    #[test]
    fn defaults_match_expected_values() {
        let defaults = Policies::resolve([&Policies::default()]);
        assert_eq!(defaults.channel_capacity.control.node, 256);
        assert_eq!(defaults.channel_capacity.control.pipeline, 256);
        assert_eq!(defaults.channel_capacity.control.completion, 512);
        assert_eq!(defaults.channel_capacity.pdata, 128);
        assert!(defaults.telemetry.pipeline_metrics);
        assert!(defaults.telemetry.tokio_metrics);
        assert_eq!(
            defaults.telemetry.runtime_metrics,
            super::MetricLevel::Basic
        );
        assert_eq!(
            defaults.resources.core_allocation,
            super::CoreAllocation::all_cores()
        );
        assert_eq!(defaults.health, crate::health::HealthPolicy::default());
        assert_eq!(
            defaults.runtime_recovery,
            RuntimeRecoveryPolicy {
                enabled: true,
                max_restarts: 5,
                initial_backoff: Duration::from_millis(250),
                max_backoff: Duration::from_secs(30),
                startup_timeout: Duration::from_secs(30),
                reset_after: Duration::from_secs(60),
            }
        );
    }

    /// Scenario: a pipeline-level authorized identity policy overrides an
    /// engine-level policy.
    /// Guarantees: policy resolution uses the same nearest-scope precedence as
    /// the other optional context policy families.
    #[test]
    fn authorized_identity_policy_resolves_by_scope() {
        let engine: Policies = serde_yaml::from_str(
            r#"
authorized_identity:
  - claim: sub
    store_as: engine_tenant
"#,
        )
        .expect("valid engine policy");
        let pipeline: Policies = serde_yaml::from_str(
            r#"
authorized_identity:
  - claim: groups
    store_as: pipeline_groups
"#,
        )
        .expect("valid pipeline policy");

        let resolved = Policies::resolve([&pipeline, &engine]);
        let policy = resolved
            .authorized_identity
            .expect("authorized identity policy resolved");
        let entries = policy
            .iter()
            .map(|entry| (entry.claim.as_ref(), entry.store_as.as_str()))
            .collect::<Vec<_>>();

        assert_eq!(entries, vec![("groups", "pipeline_groups")]);
    }

    /// Scenario: pipeline and parent scopes specify different runtime recovery policies.
    /// Guarantees: policy resolution selects the complete lower-scope policy family.
    #[test]
    fn runtime_recovery_policy_resolves_by_scope_precedence() {
        let parent = Policies {
            runtime_recovery: Some(RuntimeRecoveryPolicy::default()),
            ..Policies::default()
        };
        let child_policy = RuntimeRecoveryPolicy {
            enabled: false,
            max_restarts: 2,
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(2),
            startup_timeout: Duration::from_secs(3),
            reset_after: Duration::from_secs(4),
        };
        let child = Policies {
            runtime_recovery: Some(child_policy.clone()),
            ..Policies::default()
        };

        let resolved = Policies::resolve([&child, &parent]);

        assert_eq!(resolved.runtime_recovery, child_policy);
    }

    /// Scenario: a runtime recovery policy uses human-readable duration values.
    /// Guarantees: YAML parsing accepts every public recovery field with exact values.
    #[test]
    fn runtime_recovery_policy_parses_human_readable_durations() {
        let policy: RuntimeRecoveryPolicy = serde_yaml::from_str(
            r#"
enabled: false
max_restarts: 7
initial_backoff: 125ms
max_backoff: 12s
startup_timeout: 45s
reset_after: 2m
"#,
        )
        .expect("runtime recovery policy should parse");

        assert!(!policy.enabled);
        assert_eq!(policy.max_restarts, 7);
        assert_eq!(policy.initial_backoff, Duration::from_millis(125));
        assert_eq!(policy.max_backoff, Duration::from_secs(12));
        assert_eq!(policy.startup_timeout, Duration::from_secs(45));
        assert_eq!(policy.reset_after, Duration::from_secs(120));
    }

    /// Scenario: a runtime recovery policy contains an unsupported field.
    /// Guarantees: strict deserialization rejects typos instead of silently ignoring them.
    #[test]
    fn runtime_recovery_policy_rejects_unknown_fields() {
        let error = serde_yaml::from_str::<RuntimeRecoveryPolicy>(
            r#"
max_restarts: 5
unknown_recovery_option: true
"#,
        )
        .expect_err("unknown runtime recovery fields should be rejected");

        assert!(error.to_string().contains("unknown_recovery_option"));
    }

    /// Scenario: every bounded recovery duration and count is invalid.
    /// Guarantees: validation reports all unsafe zero values and inverted backoff bounds.
    #[test]
    fn runtime_recovery_policy_validates_bounds() {
        let policies = Policies {
            runtime_recovery: Some(RuntimeRecoveryPolicy {
                enabled: true,
                max_restarts: 0,
                initial_backoff: Duration::from_secs(2),
                max_backoff: Duration::ZERO,
                startup_timeout: Duration::ZERO,
                reset_after: Duration::ZERO,
            }),
            ..Policies::default()
        };

        let errors = policies.validation_errors("policies");

        assert_eq!(errors.len(), 5);
        assert!(errors.iter().any(|error| error.contains("max_restarts")));
        assert!(errors.iter().any(|error| error.contains("max_backoff")));
        assert!(errors.iter().any(|error| error.contains("must not exceed")));
        assert!(errors.iter().any(|error| error.contains("startup_timeout")));
        assert!(errors.iter().any(|error| error.contains("reset_after")));
    }

    #[test]
    fn validates_non_zero_capacities() {
        let policies = Policies {
            channel_capacity: Some(super::ChannelCapacityPolicy {
                control: super::ControlChannelCapacityPolicy {
                    node: 0,
                    pipeline: 0,
                    completion: 0,
                },
                pdata: 0,
            }),
            ..Default::default()
        };

        let errors = policies.validation_errors("policies");
        assert_eq!(errors.len(), 4);
        assert!(errors.iter().any(|e| e.contains("control.node")));
        assert!(errors.iter().any(|e| e.contains("control.pipeline")));
        assert!(errors.iter().any(|e| e.contains("control.completion")));
        assert!(errors.iter().any(|e| e.contains(".pdata")));
    }

    /// Scenario: rate-limit allow and burst are provided as numeric YAML scalars.
    /// Guarantees: the config parser accepts the same number-or-string shape exposed by the schema.
    #[test]
    fn rate_limit_accepts_numeric_allow_and_burst() {
        let yaml = r#"
enforcement: enforce
aggregation: receiver_instance
unit: messages
pressure: soft
token_bucket:
  allow: 1000
  interval: 1s
  burst: 2000
"#;
        let policy: super::RateLimiterPolicy =
            serde_yaml::from_str(yaml).expect("numeric rate-limit values should parse");

        assert_eq!(policy.token_bucket.allow, 1000);
        assert_eq!(policy.token_bucket.burst, Some(2000));
    }

    /// Scenario: a message-rate policy uses byte-unit suffixes for count fields.
    /// Guarantees: dimensional byte units are rejected for `messages` limits.
    #[test]
    fn rate_limit_rejects_byte_units_for_message_counts() {
        let yaml = r#"
enforcement: enforce
aggregation: receiver_instance
unit: messages
pressure: soft
token_bucket:
  allow: "1 KiB"
  interval: 1s
  burst: "2 KiB"
"#;
        let err = serde_yaml::from_str::<super::RateLimiterPolicy>(yaml)
            .expect_err("byte units should not parse for message counts");

        assert!(
            err.to_string().contains("without byte units"),
            "unexpected error: {err}"
        );
    }

    /// Scenario: a byte-rate policy uses byte-unit suffixes for count fields.
    /// Guarantees: byte units remain accepted for `request_bytes` limits.
    #[test]
    fn rate_limit_accepts_byte_units_for_request_bytes() {
        let yaml = r#"
enforcement: enforce
aggregation: receiver_instance
unit: request_bytes
pressure: soft
token_bucket:
  allow: "1 KiB"
  interval: 1s
  burst: "2 KiB"
"#;
        let policy: super::RateLimiterPolicy =
            serde_yaml::from_str(yaml).expect("byte units should parse for byte limits");

        assert_eq!(policy.token_bucket.allow, 1024);
        assert_eq!(policy.token_bucket.burst, Some(2048));
    }

    /// Scenario: the rate-limit schema is generated for fields parsed by byte-unit helpers.
    /// Guarantees: CRD validation permits both numeric and string values for allow and burst.
    #[test]
    fn rate_limit_schema_exposes_allow_and_burst_as_number_or_string() {
        let schema = schemars::schema_for!(super::RateLimiterPolicy);
        let json = serde_json::to_value(schema).expect("schema should serialize");

        let allow_schema = json["$defs"]["U64OrString"].to_string();
        assert!(
            allow_schema.contains("integer") && allow_schema.contains("string"),
            "allow should allow integer or string values: {allow_schema}"
        );

        let burst_schema = json["properties"]["token_bucket"]["$ref"]
            .as_str()
            .and_then(|reference| reference.rsplit('/').next())
            .and_then(|name| json["$defs"].get(name))
            .map(|schema| schema["properties"]["burst"].to_string())
            .expect("token_bucket schema should be defined");
        assert!(
            burst_schema.contains("U64OrString"),
            "burst should reference the number-or-string schema: {burst_schema}"
        );
    }

    /// Scenario: a dimension-only rate-limit unit is configured with a longer refill interval.
    /// Guarantees: the interval independently defines the refill period and validates successfully.
    #[test]
    fn validates_rate_limit_with_independent_interval() {
        let policies = Policies {
            resources: Some(super::ResourcesPolicy {
                rate_limiters: Some(BTreeMap::from([(
                    "default".to_owned(),
                    super::RateLimiterPolicy {
                        enforcement: super::RateLimitEnforcement::Enforce,
                        aggregation: super::RateLimitAggregation::ReceiverInstance,
                        unit: super::RateLimitUnit::Messages,
                        pressure: super::RateLimitPressure::Soft,
                        token_bucket: super::TokenBucketPolicy {
                            allow: 100,
                            interval: Duration::from_secs(10),
                            burst: Some(100),
                        },
                    },
                )])),
                ..super::ResourcesPolicy::default()
            }),
            ..Policies::default()
        };

        let errors = policies.validation_errors("policies");
        assert!(errors.is_empty(), "unexpected validation error: {errors:?}");
    }

    /// Scenario: a policy scope declares two named rate limiters for explicit node selection.
    /// Guarantees: policy validation preserves both valid declarations for later node binding.
    #[test]
    fn validates_multiple_named_rate_limiters() {
        let policies = Policies {
            resources: Some(super::ResourcesPolicy {
                rate_limiters: Some(BTreeMap::from([
                    ("first".to_owned(), test_rate_limiter(100)),
                    ("second".to_owned(), test_rate_limiter(200)),
                ])),
                ..super::ResourcesPolicy::default()
            }),
            ..Policies::default()
        };

        let errors = policies.validation_errors("policies");

        assert!(errors.is_empty(), "unexpected validation error: {errors:?}");
    }

    /// Scenario: a narrower scope explicitly declares an empty named limiter collection.
    /// Guarantees: the empty collection disables an inherited limiter without changing other resources.
    #[test]
    fn empty_rate_limiter_collection_disables_inheritance() {
        let parent = Policies {
            resources: Some(super::ResourcesPolicy {
                rate_limiters: Some(BTreeMap::from([(
                    "ingress".to_owned(),
                    test_rate_limiter(100),
                )])),
                ..super::ResourcesPolicy::default()
            }),
            ..Policies::default()
        };
        let child = Policies {
            resources: Some(super::ResourcesPolicy {
                core_allocation: Some(super::CoreAllocation::core_count(2)),
                rate_limiters: Some(BTreeMap::new()),
                ..super::ResourcesPolicy::default()
            }),
            ..Policies::default()
        };

        let resolved = Policies::resolve([&child, &parent]);

        assert!(resolved.rate_limiters.is_empty());
        assert_eq!(
            resolved.resources.core_allocation,
            super::CoreAllocation::core_count(2)
        );
    }

    /// Scenario: a child scope declares only a rate limiter while its parent declares core allocation.
    /// Guarantees: resource members resolve independently and retain both effective declarations.
    #[test]
    fn rate_limiter_override_preserves_parent_core_allocation() {
        let parent = Policies {
            resources: Some(super::ResourcesPolicy {
                core_allocation: Some(super::CoreAllocation::core_count(4)),
                rate_limiters: Some(BTreeMap::from([(
                    "parent".to_owned(),
                    test_rate_limiter(100),
                )])),
                ..super::ResourcesPolicy::default()
            }),
            ..Policies::default()
        };
        let child = Policies {
            resources: Some(super::ResourcesPolicy {
                rate_limiters: Some(BTreeMap::from([(
                    "child".to_owned(),
                    test_rate_limiter(200),
                )])),
                ..super::ResourcesPolicy::default()
            }),
            ..Policies::default()
        };

        let resolved = Policies::resolve([&child, &parent]);

        assert_eq!(
            resolved.resources.core_allocation,
            super::CoreAllocation::core_count(4)
        );
        assert_eq!(
            resolved.rate_limiters.get("child"),
            Some(&test_rate_limiter(200))
        );
    }

    /// Scenario: a child scope declares only core allocation while its parent declares a rate limiter.
    /// Guarantees: core allocation does not suppress the independently inherited limiter.
    #[test]
    fn core_allocation_override_preserves_parent_rate_limiter() {
        let parent = Policies {
            resources: Some(super::ResourcesPolicy {
                rate_limiters: Some(BTreeMap::from([(
                    "parent".to_owned(),
                    test_rate_limiter(100),
                )])),
                ..super::ResourcesPolicy::default()
            }),
            ..Policies::default()
        };
        let child = Policies {
            resources: Some(super::ResourcesPolicy {
                core_allocation: Some(super::CoreAllocation::core_count(2)),
                ..super::ResourcesPolicy::default()
            }),
            ..Policies::default()
        };

        let resolved = Policies::resolve([&child, &parent]);

        assert_eq!(
            resolved.resources.core_allocation,
            super::CoreAllocation::core_count(2)
        );
        assert_eq!(
            resolved.rate_limiters.get("parent"),
            Some(&test_rate_limiter(100))
        );
    }

    /// Scenario: a child scope overrides core allocation while its parent configures memory limits.
    /// Guarantees: resource members resolve independently, so the child retains the process-wide
    /// memory limiter instead of suppressing it with an unrelated resource override.
    #[test]
    fn core_allocation_override_preserves_parent_memory_limiter() {
        let memory_limiter: MemoryLimiterPolicy = serde_yaml::from_str(
            r#"
mode: enforce
source: auto
soft_limit: 1 GiB
hard_limit: 2 GiB
"#,
        )
        .expect("valid memory limiter policy");
        let parent = Policies {
            resources: Some(super::ResourcesPolicy {
                memory_limiter: Some(memory_limiter.clone()),
                ..super::ResourcesPolicy::default()
            }),
            ..Policies::default()
        };
        let child = Policies {
            resources: Some(super::ResourcesPolicy {
                core_allocation: Some(super::CoreAllocation::core_count(2)),
                ..super::ResourcesPolicy::default()
            }),
            ..Policies::default()
        };

        let resolved = Policies::resolve([&child, &parent]);

        assert_eq!(
            resolved.resources.core_allocation,
            super::CoreAllocation::core_count(2)
        );
        assert_eq!(resolved.resources.memory_limiter, Some(memory_limiter));
    }

    #[test]
    fn core_allocation_display_all_cores() {
        assert_eq!(super::CoreAllocation::all_cores().to_string(), "*");
    }

    #[test]
    fn core_allocation_display_core_count() {
        assert_eq!(
            super::CoreAllocation::core_count(4).to_string(),
            "[4 cores]"
        );
    }

    #[test]
    fn core_allocation_display_core_set_single_range() {
        assert_eq!(
            super::CoreAllocation::core_set(vec![super::CoreRange { start: 0, end: 3 }])
                .to_string(),
            "0-3"
        );
    }

    /// Scenario: an embedder constructs a pool selector rather than supplying CPU ranges.
    /// Guarantees: serializing the config retains the shared-set selection and diagnostics identify its pool.
    #[test]
    fn cpu_pool_selector_roundtrips_and_names_the_pool_in_diagnostics() {
        let selector = super::CoreAllocation::core_pool("telemetry");
        let encoded = serde_json::to_string(&selector).unwrap();
        let decoded: super::CoreAllocation = serde_json::from_str(&encoded).unwrap();
        decoded.validate().unwrap();
        assert_eq!(decoded.strategy, super::CoreAllocationStrategy::CoreSet);
        assert_eq!(decoded.pool.as_deref(), Some("telemetry"));
        assert!(decoded.to_string().contains("telemetry"));
    }

    #[test]
    fn core_allocation_display_core_set_multiple_ranges() {
        assert_eq!(
            super::CoreAllocation::core_set(vec![
                super::CoreRange { start: 0, end: 3 },
                super::CoreRange { start: 8, end: 11 },
                super::CoreRange { start: 16, end: 16 },
            ])
            .to_string(),
            "0-3,8-11,16"
        );
    }

    #[test]
    fn metric_level_ordering() {
        use super::MetricLevel;
        assert!(MetricLevel::None < MetricLevel::Basic);
        assert!(MetricLevel::Basic < MetricLevel::Normal);
        assert!(MetricLevel::Normal < MetricLevel::Detailed);
        assert!(MetricLevel::Detailed >= MetricLevel::Basic);
    }

    #[test]
    fn metric_level_serde_roundtrip() {
        use super::MetricLevel;
        for (level, expected_str) in [
            (MetricLevel::None, "\"none\""),
            (MetricLevel::Basic, "\"basic\""),
            (MetricLevel::Normal, "\"normal\""),
            (MetricLevel::Detailed, "\"detailed\""),
        ] {
            let json = serde_json::to_string(&level).expect("serialize");
            assert_eq!(json, expected_str);
            let back: MetricLevel = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(back, level);
        }
    }

    #[test]
    fn telemetry_policy_with_runtime_metrics_level() {
        let yaml = r#"
            pipeline_metrics: true
            tokio_metrics: false
            runtime_metrics: detailed
        "#;
        let policy: super::TelemetryPolicy = serde_yaml::from_str(yaml).expect("parse");
        assert_eq!(policy.runtime_metrics, super::MetricLevel::Detailed);
        assert!(!policy.tokio_metrics);
    }

    #[test]
    fn telemetry_policy_defaults_runtime_metrics_to_basic() {
        let yaml = r#"
            pipeline_metrics: true
        "#;
        let policy: super::TelemetryPolicy = serde_yaml::from_str(yaml).expect("parse");
        assert_eq!(policy.runtime_metrics, super::MetricLevel::Basic);
    }

    #[test]
    fn flow_metrics_omitted_metrics_enable_all() {
        let yaml = r#"
            flow_metrics:
              - id: flow1
                bounds: { start_node: a, end_node: b }
        "#;
        let policy: super::TelemetryPolicy = serde_yaml::from_str(yaml).expect("parse");
        let flow = &policy.flow_metrics[0];
        assert!(flow.metrics.is_none());
        assert!(flow.has(super::FlowMetric::ComputeDuration));
        assert!(flow.has(super::FlowMetric::InputMessages));
        assert!(flow.has(super::FlowMetric::InputItems));
        assert!(flow.has(super::FlowMetric::InputSize));
        assert!(flow.has(super::FlowMetric::OutputMessages));
        assert!(flow.has(super::FlowMetric::OutputItems));
        assert!(flow.has(super::FlowMetric::OutputSize));
        assert!(flow.has(super::FlowMetric::DroppedItems));
    }

    #[test]
    fn flow_metrics_explicit_subset_is_honored() {
        let yaml = r#"
            flow_metrics:
              - id: flow1
                bounds: { start_node: a, end_node: b }
                metrics: [compute_duration]
        "#;
        let policy: super::TelemetryPolicy = serde_yaml::from_str(yaml).expect("parse");
        let flow = &policy.flow_metrics[0];
        assert!(flow.has(super::FlowMetric::ComputeDuration));
        assert!(!flow.has(super::FlowMetric::InputMessages));
        assert!(!flow.has(super::FlowMetric::InputItems));
        assert!(!flow.has(super::FlowMetric::InputSize));
        assert!(!flow.has(super::FlowMetric::OutputMessages));
        assert!(!flow.has(super::FlowMetric::OutputItems));
        assert!(!flow.has(super::FlowMetric::OutputSize));
        assert!(!flow.has(super::FlowMetric::DroppedItems));
    }

    #[test]
    fn flow_metrics_dropped_is_parsed() {
        let yaml = r#"
            flow_metrics:
              - id: flow1
                bounds: { start_node: a, end_node: b }
                metrics: [dropped_items]
        "#;
        let policy: super::TelemetryPolicy = serde_yaml::from_str(yaml).expect("parse");
        let flow = &policy.flow_metrics[0];
        assert!(flow.has(super::FlowMetric::DroppedItems));
        assert!(!flow.has(super::FlowMetric::ComputeDuration));
    }

    /// Scenario: A flow omits its duration distribution.
    /// Guarantees: Compute duration retains the normal histogram tier by default.
    #[test]
    fn flow_metrics_duration_distribution_defaults_to_normal() {
        let yaml = r#"
            flow_metrics:
              - id: flow1
                bounds: { start_node: a, end_node: b }
        "#;
        let policy: super::TelemetryPolicy = serde_yaml::from_str(yaml).expect("parse");
        assert_eq!(
            policy.flow_metrics[0].duration_distribution,
            super::DistributionTier::Normal
        );
    }

    /// Scenario: A flow selects each supported duration distribution tier.
    /// Guarantees: Basic, normal, and detailed values deserialize without aliases or fallback.
    #[test]
    fn flow_metrics_duration_distribution_tiers_are_parsed() {
        for (name, expected) in [
            ("basic", super::DistributionTier::Basic),
            ("normal", super::DistributionTier::Normal),
            ("detailed", super::DistributionTier::Detailed),
        ] {
            let yaml = format!(
                r#"
                    flow_metrics:
                      - id: flow1
                        bounds: {{ start_node: a, end_node: b }}
                        duration_distribution: {name}
                "#
            );
            let policy: super::TelemetryPolicy = serde_yaml::from_str(&yaml).expect("parse");
            assert_eq!(policy.flow_metrics[0].duration_distribution, expected);
        }
    }

    /// Scenario: A flow selects `none` as its duration distribution tier.
    /// Guarantees: Deserialization rejects values outside basic, normal, and detailed.
    #[test]
    fn flow_metrics_duration_distribution_rejects_none() {
        let result = serde_yaml::from_str::<super::TelemetryPolicy>(
            r#"
                flow_metrics:
                  - id: flow1
                    bounds: { start_node: a, end_node: b }
                    duration_distribution: none
            "#,
        );

        assert!(result.is_err());
    }

    /// Scenario: JSON schema is generated for flow duration distribution configuration.
    /// Guarantees: The field exposes only the three distribution tiers to configuration tooling.
    #[test]
    fn flow_metrics_duration_distribution_is_in_schema() {
        let schema = schemars::schema_for!(super::FlowMetricConfig);
        let json = serde_json::to_value(schema).expect("schema should serialize");
        let property = &json["properties"]["duration_distribution"];
        assert_eq!(property["default"], "normal");
        assert_eq!(
            property["$ref"],
            serde_json::json!("#/$defs/DistributionTier")
        );
        let variants = json["$defs"]["DistributionTier"]["oneOf"]
            .as_array()
            .expect("distribution tier variants");
        let values = variants
            .iter()
            .map(|variant| variant["const"].as_str().expect("string enum value"))
            .collect::<Vec<_>>();
        assert_eq!(values, ["basic", "normal", "detailed"]);
    }

    #[test]
    fn flow_metrics_purpose_defaults_to_none() {
        let yaml = r#"
            flow_metrics:
              - id: flow1
                bounds: { start_node: a, end_node: b }
        "#;
        let policy: super::TelemetryPolicy = serde_yaml::from_str(yaml).expect("parse");
        assert_eq!(policy.flow_metrics[0].purpose, None);
    }

    #[test]
    fn flow_metrics_purpose_is_parsed() {
        let yaml = r#"
            flow_metrics:
              - id: flow1
                bounds: { start_node: a, end_node: b }
                purpose: receiver
        "#;
        let policy: super::TelemetryPolicy = serde_yaml::from_str(yaml).expect("parse");
        assert_eq!(policy.flow_metrics[0].purpose.as_deref(), Some("receiver"));
    }

    #[test]
    fn flow_metrics_rejects_empty_metrics() {
        let policies = Policies {
            telemetry: Some(super::TelemetryPolicy {
                flow_metrics: vec![super::FlowMetricConfig {
                    id: "flow1".to_string(),
                    bounds: super::FlowBounds {
                        start_node: "a".to_string(),
                        end_node: "b".to_string(),
                    },
                    metrics: Some(vec![]),
                    duration_distribution: super::DistributionTier::Normal,
                    purpose: None,
                }],
                ..super::TelemetryPolicy::default()
            }),
            ..Default::default()
        };
        let errors = policies.validation_errors("policies");
        assert!(
            errors
                .iter()
                .any(|error| error.contains("must not be empty"))
        );
    }

    #[test]
    fn flow_metrics_rejects_duplicate_metrics() {
        let policies = Policies {
            telemetry: Some(super::TelemetryPolicy {
                flow_metrics: vec![super::FlowMetricConfig {
                    id: "flow1".to_string(),
                    bounds: super::FlowBounds {
                        start_node: "a".to_string(),
                        end_node: "b".to_string(),
                    },
                    metrics: Some(vec![
                        super::FlowMetric::ComputeDuration,
                        super::FlowMetric::ComputeDuration,
                    ]),
                    duration_distribution: super::DistributionTier::Normal,
                    purpose: None,
                }],
                ..super::TelemetryPolicy::default()
            }),
            ..Default::default()
        };
        let errors = policies.validation_errors("policies");
        assert!(errors.iter().any(|error| error.contains("duplicate")));
    }

    #[test]
    fn validates_memory_limiter_settings() {
        let policies = Policies {
            resources: Some(super::ResourcesPolicy {
                core_allocation: Some(super::CoreAllocation::all_cores()),
                memory_limiter: Some(MemoryLimiterPolicy {
                    mode: MemoryLimiterMode::Enforce,
                    source: MemoryLimiterSource::Auto,
                    check_interval: Duration::from_millis(50),
                    soft_limit: Some(200),
                    hard_limit: Some(100),
                    hysteresis: Some(200),
                    retry_after_secs: 1,
                    fail_readiness_on_hard: true,
                    purge_on_hard: false,
                    purge_min_interval: Duration::from_secs(5),
                }),
                rate_limiters: None,
                ..Default::default()
            }),
            ..Policies::default()
        };

        let errors = policies.validation_errors("policies");
        assert_eq!(errors.len(), 3);
        assert!(errors.iter().any(|error| error.contains("check_interval")));
        assert!(errors.iter().any(|error| error.contains("hard_limit")));
        assert!(errors.iter().any(|error| error.contains("hysteresis")));
    }

    #[test]
    fn validates_memory_limiter_requires_both_limits_when_explicit() {
        let policies = Policies {
            resources: Some(super::ResourcesPolicy {
                core_allocation: Some(super::CoreAllocation::all_cores()),
                memory_limiter: Some(MemoryLimiterPolicy {
                    mode: MemoryLimiterMode::Enforce,
                    source: MemoryLimiterSource::Rss,
                    check_interval: Duration::from_secs(1),
                    soft_limit: Some(100),
                    hard_limit: None,
                    hysteresis: None,
                    retry_after_secs: 1,
                    fail_readiness_on_hard: true,
                    purge_on_hard: false,
                    purge_min_interval: Duration::from_secs(5),
                }),
                rate_limiters: None,
                ..Default::default()
            }),
            ..Policies::default()
        };

        let errors = policies.validation_errors("policies");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("must either both be set or both be omitted"));
    }

    #[test]
    fn validates_memory_limiter_rejects_zero_soft_limit() {
        let policies = Policies {
            resources: Some(super::ResourcesPolicy {
                core_allocation: Some(super::CoreAllocation::all_cores()),
                memory_limiter: Some(MemoryLimiterPolicy {
                    mode: MemoryLimiterMode::Enforce,
                    source: MemoryLimiterSource::Rss,
                    check_interval: Duration::from_secs(1),
                    soft_limit: Some(0),
                    hard_limit: Some(100),
                    hysteresis: None,
                    retry_after_secs: 1,
                    fail_readiness_on_hard: true,
                    purge_on_hard: false,
                    purge_min_interval: Duration::from_secs(5),
                }),
                rate_limiters: None,
                ..Default::default()
            }),
            ..Policies::default()
        };

        let errors = policies.validation_errors("policies");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("soft_limit must be greater than 0"));
    }

    #[test]
    fn validates_memory_limiter_requires_limits_for_non_auto_sources() {
        let policies = Policies {
            resources: Some(super::ResourcesPolicy {
                core_allocation: Some(super::CoreAllocation::all_cores()),
                memory_limiter: Some(MemoryLimiterPolicy {
                    mode: MemoryLimiterMode::Enforce,
                    source: MemoryLimiterSource::Rss,
                    check_interval: Duration::from_secs(1),
                    soft_limit: None,
                    hard_limit: None,
                    hysteresis: None,
                    retry_after_secs: 1,
                    fail_readiness_on_hard: true,
                    purge_on_hard: false,
                    purge_min_interval: Duration::from_secs(5),
                }),
                rate_limiters: None,
                ..Default::default()
            }),
            ..Policies::default()
        };

        let errors = policies.validation_errors("policies");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("source is not auto"));
    }

    #[test]
    fn validates_memory_limiter_rejects_zero_retry_after_secs() {
        let policies = Policies {
            resources: Some(super::ResourcesPolicy {
                core_allocation: Some(super::CoreAllocation::all_cores()),
                memory_limiter: Some(MemoryLimiterPolicy {
                    mode: MemoryLimiterMode::Enforce,
                    source: MemoryLimiterSource::Auto,
                    check_interval: Duration::from_secs(1),
                    soft_limit: Some(100),
                    hard_limit: Some(200),
                    hysteresis: None,
                    retry_after_secs: 0,
                    fail_readiness_on_hard: true,
                    purge_on_hard: false,
                    purge_min_interval: Duration::from_secs(5),
                }),
                rate_limiters: None,
                ..Default::default()
            }),
            ..Policies::default()
        };

        let errors = policies.validation_errors("policies");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("retry_after_secs must be greater than 0"));
    }

    #[test]
    fn validates_memory_limiter_rejects_zero_purge_min_interval() {
        let policies = Policies {
            resources: Some(super::ResourcesPolicy {
                core_allocation: Some(super::CoreAllocation::all_cores()),
                memory_limiter: Some(MemoryLimiterPolicy {
                    mode: MemoryLimiterMode::Enforce,
                    source: MemoryLimiterSource::Auto,
                    check_interval: Duration::from_secs(1),
                    soft_limit: Some(100),
                    hard_limit: Some(200),
                    hysteresis: None,
                    retry_after_secs: 1,
                    fail_readiness_on_hard: true,
                    purge_on_hard: true,
                    purge_min_interval: Duration::ZERO,
                }),
                rate_limiters: None,
                ..Default::default()
            }),
            ..Policies::default()
        };

        let errors = policies.validation_errors("policies");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("purge_min_interval must be greater than 0"));
    }

    #[test]
    fn validates_transport_headers_selector() {
        use crate::context::transport_policy::{
            HeaderPropagationPolicy, PropagationDefault, PropagationSelector,
            PropagationSelectorType, TransportHeadersPolicy,
        };

        let policies = Policies {
            transport_headers: Some(TransportHeadersPolicy {
                header_propagation: HeaderPropagationPolicy::new(
                    PropagationDefault {
                        selector: PropagationSelector {
                            selector_type: PropagationSelectorType::Named,
                            named: None, // Invalid: named type requires named list
                        },
                        ..Default::default()
                    },
                    vec![],
                ),
                ..Default::default()
            }),
            ..Default::default()
        };
        let errors = policies.validation_errors("policies");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("transport_headers.header_propagation.default.selector"));
        assert!(errors[0].contains("'named' list is required"));
    }

    /// Scenario: an authorized identity policy contains duplicate destination names.
    /// Guarantees: policy validation reports the error with the authorized identity path.
    #[test]
    fn validates_authorized_identity_policy() {
        let authorized_identity = serde_json::from_value(serde_json::json!([
            {"claim": "sub", "store_as": "tenant"},
            {"claim": "groups", "store_as": "tenant"}
        ]))
        .expect("policy parses before semantic validation");
        let policies = Policies {
            authorized_identity: Some(authorized_identity),
            ..Default::default()
        };

        let errors = policies.validation_errors("policies");

        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("policies.authorized_identity"));
        assert!(errors[0].contains("destination `tenant` is configured more than once"));
    }

    #[test]
    fn core_allocation_validate_all_cores_valid() {
        assert!(super::CoreAllocation::all_cores().validate().is_ok());
    }

    #[test]
    fn core_allocation_validate_core_count_valid() {
        assert!(super::CoreAllocation::core_count(4).validate().is_ok());
    }

    #[test]
    fn core_allocation_validate_core_set_valid() {
        assert!(
            super::CoreAllocation::core_set(vec![super::CoreRange { start: 0, end: 3 }])
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn core_allocation_validate_all_cores_with_count() {
        let alloc = super::CoreAllocation {
            strategy: super::CoreAllocationStrategy::AllCores,
            count: Some(4),
            set: None,
            pool: None,
        };
        let err = alloc.validate().unwrap_err();
        assert!(err.contains("'count' must not be set"));
    }

    #[test]
    fn core_allocation_validate_all_cores_with_set() {
        let alloc = super::CoreAllocation {
            strategy: super::CoreAllocationStrategy::AllCores,
            count: None,
            set: Some(vec![super::CoreRange { start: 0, end: 3 }]),
            pool: None,
        };
        let err = alloc.validate().unwrap_err();
        assert!(err.contains("'set' must not be set"));
    }

    #[test]
    fn core_allocation_validate_core_count_missing_count() {
        let alloc = super::CoreAllocation {
            strategy: super::CoreAllocationStrategy::CoreCount,
            count: None,
            set: None,
            pool: None,
        };
        let err = alloc.validate().unwrap_err();
        assert!(err.contains("'count' is required"));
    }

    #[test]
    fn core_allocation_validate_core_count_with_set() {
        let alloc = super::CoreAllocation {
            strategy: super::CoreAllocationStrategy::CoreCount,
            count: Some(4),
            set: Some(vec![super::CoreRange { start: 0, end: 3 }]),
            pool: None,
        };
        let err = alloc.validate().unwrap_err();
        assert!(err.contains("'set' must not be set"));
    }

    #[test]
    fn core_allocation_validate_core_set_missing_set() {
        let alloc = super::CoreAllocation {
            strategy: super::CoreAllocationStrategy::CoreSet,
            count: None,
            set: None,
            pool: None,
        };
        let err = alloc.validate().unwrap_err();
        assert!(err.contains("exactly one of 'set' or 'pool'"));
    }

    #[test]
    fn core_allocation_validate_core_set_empty_set() {
        let alloc = super::CoreAllocation {
            strategy: super::CoreAllocationStrategy::CoreSet,
            count: None,
            set: Some(vec![]),
            pool: None,
        };
        let err = alloc.validate().unwrap_err();
        assert!(err.contains("'set' must not be empty"));
    }

    #[test]
    fn core_allocation_validate_core_set_with_count() {
        let alloc = super::CoreAllocation {
            strategy: super::CoreAllocationStrategy::CoreSet,
            count: Some(4),
            set: Some(vec![super::CoreRange { start: 0, end: 3 }]),
            pool: None,
        };
        let err = alloc.validate().unwrap_err();
        assert!(err.contains("'count' must not be set"));
    }

    #[test]
    fn validates_core_allocation_in_policies() {
        let policies = Policies {
            resources: Some(super::ResourcesPolicy {
                core_allocation: Some(super::CoreAllocation {
                    strategy: super::CoreAllocationStrategy::CoreCount,
                    count: None,
                    set: None,
                    pool: None,
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let errors = policies.validation_errors("policies");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("resources.core_allocation"));
        assert!(errors[0].contains("'count' is required"));
    }
}
