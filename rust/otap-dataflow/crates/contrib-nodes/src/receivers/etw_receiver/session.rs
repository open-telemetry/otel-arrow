// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! ETW session management using the `one_collect` library.
//!
//! ## One session per `session_name` with round-robin fan-out
//!
//! Windows allows only **one** real-time ETW trace session per session name.
//! The OTAP engine, however, may create multiple receiver replicas (one per
//! allocated core).  To reconcile these two models this module maintains one
//! session per `session_name` and pre-creates N consumer channels (one per
//! core).  Each factory call pops one receiver from the pool.
//!
//! ```text
//! ProcessTrace OS thread  (lazily spawned on first factory call)
//! callback: txs[next].try_send(data); next = (next + 1) % N
//!       |          |          |
//!     tx[0]      tx[1]      tx[2]
//!       v          v          v
//!      mpsc       mpsc       mpsc
//!       v          v          v
//!  +--------+ +--------+ +--------+
//!  | core 0 | | core 1 | | core 2 |
//!  | rx[0]  | | rx[1]  | | rx[2]  |
//!  +--------+ +--------+ +--------+
//! ```
//!
//! ## Integration with `one_collect`
//!
//! Instead of using the low-level `set_raw_event_callback` (which bypasses
//! `one_collect`'s event routing), we register a catch-all `Event` per
//! provider via [`EtwSession::add_event`].  This fires for every event from
//! a given provider GUID, regardless of event ID.  Header metadata (PID,
//! TID, timestamp, etc.) is read from the session's [`AncillaryData`] which
//! `one_collect` populates before each dispatch.
//!
//! ## TDH Decoding
//!
//! The callback uses [`one_collect::etw::tdh::TdhDecoder`] to discover each
//! event's schema at runtime: TraceLogging / TraceLoggingDynamic events from
//! their inline metadata, OS-registered manifest events via the Windows TDH
//! APIs, and .NET `EventSource` (manifest mode) events from the manifest the
//! provider emits in-band.  The decoder maintains a schema cache so that
//! repeated events with the same layout avoid kernel transitions.
//! Each field's bytes are interpreted into a typed [`EtwAttributeValue`]
//! (see [`interpret_field_value`]) and stored in a [`DecodedField`], which is
//! sent across the channel alongside the event header metadata.
//!
//! EventSource in-band manifest chunk events are schema metadata: they are
//! consumed by the decoder, counted in `receiver.etw.decode.manifest.chunks`,
//! and never forwarded as log records.  Because decoding happens here on the
//! single `ProcessTrace` thread before the per-core fan-out, the manifest
//! state is shared by every core.
//!
//! ## Lifecycle
//!
//! The receiver never stops its session.  The session thread runs until the
//! process exits, and Windows keeps the session running after that, until the
//! next start with the same `session_name` replaces it or the machine restarts.
//! Dropping individual receivers only closes their channel; the `ProcessTrace`
//! thread continues delivering events to the remaining senders.  When **all**
//! senders have been dropped (i.e. no receivers remain) the callback becomes a
//! no-op.

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::Entry;
use std::ops::ControlFlow;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use one_collect::etw::tdh::{TdhDecodeError, TdhDecoder};
use one_collect::etw::{
    self, EtwSession, ProviderSchemaSource, RegisteredProvider, for_each_registered_provider,
};
use one_collect::{Guid, guid_from_provider_name};
use otel_arrow_dfe_engine::error::Error;
use tokio::sync::mpsc;

use super::{Config, ProviderConfig, ProviderKind, TraceLevel};

// -- QPC -> Unix epoch conversion ----------------------------------------------

/// Reference point captured once at session start to convert QPC ticks to
/// Unix epoch nanoseconds.  All three values are sampled on the session
/// thread before `parse_until` enters the `ProcessTrace` loop.
#[derive(Debug, Clone, Copy)]
struct QpcReference {
    /// QPC tick value at reference time.
    qpc_at_ref: u64,
    /// QPC frequency (ticks per second).
    qpc_frequency: u64,
    /// Unix epoch nanoseconds at reference time.
    unix_ns_at_ref: i64,
}

impl QpcReference {
    /// Capture a QPC reference point using Win32 APIs.
    ///
    /// # Safety
    ///
    /// Calls `QueryPerformanceCounter` and `QueryPerformanceFrequency`,
    /// which are always safe to call on Windows.
    #[allow(unsafe_code)]
    fn capture() -> Self {
        // Use windows-sys types for QPC
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn QueryPerformanceCounter(lp: *mut i64) -> i32;
            fn QueryPerformanceFrequency(lp: *mut i64) -> i32;
        }

        let mut qpc: i64 = 0;
        let mut freq: i64 = 0;

        // SAFETY: These Win32 APIs are always safe to call; they write to
        // valid stack-allocated i64 pointers.
        unsafe {
            let _ = QueryPerformanceCounter(&mut qpc);
            let _ = QueryPerformanceFrequency(&mut freq);
        }

        let unix_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as i64;

        Self {
            qpc_at_ref: qpc as u64,
            qpc_frequency: freq.max(1) as u64,
            unix_ns_at_ref: unix_ns,
        }
    }

    /// Convert a QPC tick value to Unix epoch nanoseconds.
    fn qpc_to_unix_ns(self, qpc_ticks: u64) -> i64 {
        // delta_ticks can be negative if the event was captured slightly
        // before our reference point (race between QPC and wall clock).
        let delta_ticks = qpc_ticks as i128 - self.qpc_at_ref as i128;
        let delta_ns = delta_ticks * 1_000_000_000 / self.qpc_frequency as i128;
        self.unix_ns_at_ref.saturating_add(delta_ns as i64)
    }
}

/// Channel capacity for ETW events sent from the blocking session thread to
/// each per-core async receiver loop.  A bounded channel provides implicit
/// backpressure: when the target core's channel is full the event is dropped
/// from the pipeline entirely.  The round-robin index still advances, so the
/// next event continues to the following core (no retry on another core).
const EVENT_CHANNEL_CAPACITY: usize = 4096;

// -- Event data transferred across the channel --------------------------------

/// Typed value of a single TDH-decoded ETW field.
///
/// The decoder interprets each field's raw bytes **once** (on the
/// `ProcessTrace` thread) into one of these variants, instead of deferring
/// interpretation to the encoder via a `(type_name, len)` string match.  This
/// gives compile-time exhaustiveness at every consumer match site (adding a
/// variant is a compile error rather than a silent fall-through) and avoids
/// the redundant `type_name: String` allocation plus consumer-side byte
/// re-parsing.  Modeled on the Linux `user_events_receiver`'s
/// `DecodedAttrValue`.
#[derive(Debug, Clone, PartialEq)]
pub enum EtwAttributeValue {
    /// UTF-8 / UTF-16-decoded string value.
    Str(String),
    /// Signed/unsigned integer widened to `i64`.
    Int(i64),
    /// Floating-point value widened to `f64`.
    Double(f64),
    /// Boolean value.  Note: the `one_collect` TDH decoder maps a Win32
    /// `BOOL` (`TDH_INTYPE_BOOLEAN`, TraceLogging `Bool32`) to a 4-byte
    /// `"u32"` and a 1-byte boolean (`TDH_INTYPE_UINT8` + `OutType::Boolean`)
    /// to `"u8"`.  Both currently surface as [`Int`](Self::Int); this variant
    /// is reserved for a future path that emits a distinct boolean type name.
    Bool(bool),
    /// GUID in canonical (display) byte order.  The encoder renders it as the
    /// standard dashed string, so the decoder neither allocates nor formats
    /// text for it on the `ProcessTrace` thread.
    Guid(CanonicalGuid),
    /// Genuinely unsupported / opaque field bytes.  The encoder renders these
    /// as a hex string.  Empty for zero-length fields.
    Bytes(Vec<u8>),
}

/// A single decoded field from a TDH-decoded TraceLogging event.
///
/// During the `ProcessTrace` callback the raw `EVENT_RECORD` is still valid,
/// so we interpret each field's bytes into an owned [`EtwAttributeValue`]
/// before sending the event across the channel.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedField {
    /// Field name (e.g. `"ProcessId"`, or `"Parent.ChildField"` for nested structs).
    pub name: String,
    /// Typed field value, interpreted from the raw payload bytes by the decoder.
    pub value: EtwAttributeValue,
}

/// Lowercase hex digits for rendering bytes as text. Shared with the encoder,
/// which renders opaque payload bytes as a hex string.
pub(super) const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// A GUID in canonical (big-endian display) byte order.
///
/// The 16 bytes are stored in the exact order they appear in the standard
/// `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx` string form: the first three groups
/// (`Data1`/`Data2`/`Data3`) are big-endian and the trailing eight bytes
/// (`Data4`) are kept as-is.
///
/// Windows stores `Data1`/`Data2`/`Data3` little-endian in memory, so the byte
/// swap into display order is applied **once**, here at the session boundary
/// (see [`CanonicalGuid::from_guid_parts`] and [`From<Guid>`]). Formatting
/// (see [`CanonicalGuid::to_ascii_bytes`]) therefore only renders hex digits
/// and dashes and never needs to know the source byte order, so a value that
/// is already canonical cannot be silently byte-swapped a second time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct CanonicalGuid(pub [u8; 16]);

impl CanonicalGuid {
    /// Assemble canonical bytes from the standard GUID struct fields
    /// (`Data1: u32`, `Data2: u16`, `Data3: u16`, `Data4: [u8; 8]`),
    /// byte-swapping the three numeric fields into big-endian display order.
    ///
    /// Both [`one_collect::Guid`] and the Windows `EVENT_RECORD` activity GUID
    /// share this field layout, as do GUID fields in an event payload, so this
    /// is the single conversion point for provider, activity, and payload
    /// GUIDs alike.
    fn from_guid_parts(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> Self {
        let mut bytes = [0u8; 16];
        bytes[0..4].copy_from_slice(&data1.to_be_bytes());
        bytes[4..6].copy_from_slice(&data2.to_be_bytes());
        bytes[6..8].copy_from_slice(&data3.to_be_bytes());
        bytes[8..16].copy_from_slice(&data4);
        Self(bytes)
    }

    /// Whether this is the all-zero GUID (e.g. no activity ID was set).
    #[must_use]
    pub fn is_zero(&self) -> bool {
        self.0 == [0u8; 16]
    }

    /// Render the GUID as lowercase `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx` in
    /// a fixed 36-byte stack buffer, avoiding a heap allocation.
    ///
    /// This is the only GUID formatter: the encoder appends the returned bytes
    /// directly as string bytes, and [`Display`](std::fmt::Display) writes the
    /// same text. The output is always ASCII.
    #[must_use]
    pub fn to_ascii_bytes(&self) -> [u8; 36] {
        // Positions of the four '-' separators in the canonical GUID layout.
        const DASH_AT: [usize; 4] = [8, 13, 18, 23];

        let bytes = &self.0;
        let mut out = [b'-'; 36];
        let mut src_idx = 0;
        let mut out_idx = 0;
        while out_idx < out.len() {
            if DASH_AT.contains(&out_idx) {
                // Leave the pre-filled '-' in place and advance past it.
                out_idx += 1;
                continue;
            }
            let byte = bytes[src_idx];
            out[out_idx] = HEX_DIGITS[(byte >> 4) as usize];
            out[out_idx + 1] = HEX_DIGITS[(byte & 0x0f) as usize];
            src_idx += 1;
            out_idx += 2;
        }
        out
    }
}

impl From<Guid> for CanonicalGuid {
    fn from(g: Guid) -> Self {
        Self::from_guid_parts(g.data1, g.data2, g.data3, g.data4)
    }
}

impl std::fmt::Display for CanonicalGuid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ascii = self.to_ascii_bytes();
        // `to_ascii_bytes` only writes hex digits and '-', so this cannot fail.
        f.write_str(std::str::from_utf8(&ascii).expect("GUID text is ASCII"))
    }
}

/// Lightweight snapshot of an ETW event captured in the `ProcessTrace` callback.
///
/// Because the `EVENT_RECORD` pointer is only valid for the duration of the
/// callback, we copy the fields we need into this owned struct before sending
/// it across the channel to the async world.
#[derive(Debug, Clone)]
pub struct EtwEventData {
    /// Provider GUID that produced the event, in canonical byte order.
    pub provider_id: CanonicalGuid,
    /// Name decoded for this event, falling back to the configured or
    /// registered name resolved at startup. `None` if neither is available.
    ///
    /// The owned string avoids a shared cross-core reference count at the
    /// cost of one allocation and copy per named event.
    pub provider_name: Option<String>,
    /// ETW event timestamp converted to Unix epoch nanoseconds.
    ///
    /// Derived from `EVENT_HEADER.TimeStamp` (QPC ticks) using a reference
    /// point captured at session start via `QueryPerformanceCounter` and
    /// `SystemTime::now()`.
    pub timestamp: u64,
    /// Process ID from the event header.
    pub process_id: u32,
    /// Thread ID from the event header.
    pub thread_id: u32,
    /// Event ID from the event descriptor.
    pub event_id: u16,
    /// Opcode from the event descriptor.
    pub opcode: u8,
    /// Version from the event descriptor.
    pub version: u8,
    /// ETW level from the event descriptor.
    pub level: u8,
    /// Keywords from the event descriptor.
    pub keywords: u64,
    /// Event name from TDH or the in-band manifest, empty if unavailable.
    pub event_name: String,
    /// Activity ID from the event header for correlating related events, in
    /// canonical byte order.
    ///
    /// All zeros when the provider does not set an activity ID.
    pub activity_id: CanonicalGuid,
    /// Value of the `EVENT_HEADER_EXT_TYPE_CONTAINER_ID` extended data item, if
    /// present. This is not the containerd/CRI container ID.
    pub source_container_id: Option<String>,
    /// Payload fields decoded via TDH or the in-band manifest, empty on failure.
    pub decoded_fields: Vec<DecodedField>,
}

// -- GUID parsing -------------------------------------------------------------

/// Parse a GUID string in the standard `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`
/// format into a [`one_collect::Guid`].
///
/// Only hex digits and hyphens in the canonical positions are accepted.
fn parse_guid(s: &str) -> Result<Guid, Error> {
    let s = s.trim();

    // Validate the exact format: 8-4-4-4-12 hex digits separated by hyphens.
    let parts: Vec<&str> = s.split('-').collect();
    let expected_lengths = [8, 4, 4, 4, 12];

    if parts.len() != 5
        || !parts
            .iter()
            .zip(expected_lengths.iter())
            .all(|(part, &len)| part.len() == len && part.chars().all(|c| c.is_ascii_hexdigit()))
    {
        return Err(Error::ConfigError(Box::new(
            otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                error: format!(
                    "invalid GUID '{s}': expected format xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx"
                ),
            },
        )));
    }

    // Concatenate hex parts and parse.
    let hex: String = parts.concat();
    let val = u128::from_str_radix(&hex, 16).map_err(|e| {
        Error::ConfigError(Box::new(
            otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                error: format!("invalid GUID '{s}': {e}"),
            },
        ))
    })?;

    Ok(Guid::from_u128(val))
}

/// Map the receiver's [`TraceLevel`] to the `one_collect` ETW level constant.
const fn trace_level_to_etw(level: &TraceLevel) -> u8 {
    match level {
        TraceLevel::Critical => etw::LEVEL_CRITICAL,
        TraceLevel::Error => etw::LEVEL_ERROR,
        TraceLevel::Warning => etw::LEVEL_WARNING,
        TraceLevel::Information => etw::LEVEL_INFORMATION,
        TraceLevel::Verbose => etw::LEVEL_VERBOSE,
    }
}

const fn provider_enable_properties(cfg: &ProviderConfig) -> u32 {
    if cfg.enable_in_containers {
        etw::PROPERTY_ENABLE_SILOS | etw::PROPERTY_SOURCE_CONTAINER_TRACKING
    } else {
        0
    }
}

/// Maximum accepted length of a source container ID. Observed values are
/// 36 bytes; the extended data item size field allows up to 65535.
pub(super) const MAX_SOURCE_CONTAINER_ID_LEN: usize = 256;

/// Parse the payload of an `EVENT_HEADER_EXT_TYPE_CONTAINER_ID` item.
///
/// The format is undocumented. TraceEvent reads it as an ANSI string, and
/// Windows Server 2025 sends a GUID string. Copy it verbatim instead of parsing
/// it as a GUID, so a different format still works.
fn parse_source_container_id(bytes: &[u8]) -> Result<Option<String>, &'static str> {
    let bytes = bytes.strip_suffix(&[0]).unwrap_or(bytes);
    if bytes.is_empty() {
        return Ok(None);
    }
    if bytes.len() > MAX_SOURCE_CONTAINER_ID_LEN {
        return Err("source-container identifier exceeds the length limit");
    }
    if !bytes.iter().all(|b| (0x20..=0x7e).contains(b)) {
        return Err("source-container identifier is not printable ASCII");
    }
    Ok(Some(
        std::str::from_utf8(bytes)
            .expect("ASCII container identifier is valid UTF-8")
            .to_owned(),
    ))
}

/// Read the current event's source container ID, if Windows attached one.
fn source_container_id(ancillary: &etw::AncillaryData) -> Result<Option<String>, &'static str> {
    ancillary
        .container_id()
        .map_or(Ok(None), parse_source_container_id)
}

struct ResolvedProvider {
    guid: Guid,
    provider_name: Option<String>,
    level: u8,
    keywords: Option<u64>,
    event_ids: Vec<u16>,
    enable_properties: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProviderGuidResolution {
    ExplicitGuid,
    Registered(ProviderSchemaSource),
    NameHash,
}

/// Resolve a [`ProviderConfig`] to a [`Guid`], parameterized over the
/// registered-provider `lookup` so the `kind` branching, name-hash fallback,
/// and enumeration-failure handling can be tested without a live TDH call.
///
/// If the provider specifies a `guid` string it is parsed directly and
/// `lookup` is never called.
///
/// If it specifies a `name`, resolution is driven by the provider's optional
/// [`ProviderKind`] and handles the two provider models the receiver decodes:
///
/// * `kind` omitted (automatic; the default): look the name up in the
///   OS-registered provider database first (authoritative for manifest-based
///   and classic MOF providers, whose GUID is *not* derivable from the name,
///   e.g. `Microsoft-Windows-Kernel-Process` is `22fb2cd6-...`), and fall back
///   to the EventSource/TraceLogging name hash when the name is absent *or*
///   when the provider database cannot be enumerated, so TraceLogging providers
///   still resolve even if the TDH lookup fails.
///
///   TRADEOFF: on enumeration failure the hash fallback is applied *without*
///   knowing whether the provider is manifest/MOF or self-describing. For a
///   manifest/MOF provider this yields the *wrong* control GUID (the name hash
///   is not its real GUID), so the session subscribes to a GUID that emits no
///   events. This is deliberate -- it keeps TraceLogging providers working when
///   TDH is unavailable -- and is surfaced as a `WARN`
///   (`etw_receiver.provider_name_hashed_after_enumeration_error`). Configure
///   `kind: manifest` (which errors instead of hashing) or a literal `guid` to
///   opt out of this best-effort behavior for a known manifest provider.
/// * [`ProviderKind::Manifest`]: require a registered provider; error if the
///   name is not in the database (never hashes).
/// * [`ProviderKind::Tracelogging`]: derive the GUID from the name via the
///   EventSource/TraceLogging hash with no OS lookup.
///
/// `lookup` maps an already-lowercased provider name to `Ok(Some(provider))`
/// (registered), `Ok(None)` (not registered), or `Err` (the provider database
/// could not be enumerated). It is invoked at most once, and only for the
/// automatic (omitted-kind) and `Manifest` name paths, so a `guid` or
/// `tracelogging` provider incurs no OS lookup. The caller
/// ([`spawn_etw_session`]) builds `lookup` from a single targeted
/// [`collect_wanted_providers`] pass shared across all providers.
///
// TODO(extended-provider-sources): When the receiver grows support for
// additional provider source types (e.g. WPP/TMF software-trace providers),
// extend [`ProviderKind`] with the new variants and branch on them here.
///
/// # Panics
///
/// Panics (debug builds only) if both `name` and `guid` are set, or if
/// neither is set.  These cases are prevented by [`Config::validate`],
/// which must be called before this function.
fn resolve_provider_guid_with(
    cfg: &ProviderConfig,
    lookup: impl FnOnce(&str) -> Result<Option<RegisteredProvider>, Error>,
) -> Result<(Guid, ProviderGuidResolution), Error> {
    debug_assert!(
        cfg.name.is_some() != cfg.guid.is_some(),
        "Config::validate must be called before resolve_provider_guid; \
         expected exactly one of 'name' or 'guid', got name={:?}, guid={:?}",
        cfg.name,
        cfg.guid
    );

    if let Some(guid_str) = &cfg.guid {
        return parse_guid(guid_str).map(|guid| (guid, ProviderGuidResolution::ExplicitGuid));
    }

    let name = cfg
        .name
        .as_deref()
        .expect("validated upstream: provider must specify either 'name' or 'guid'");

    // `kind` is `None` when unspecified, which selects automatic resolution.
    match cfg.kind {
        None => {
            // Automatic: registered database first (authoritative), else name
            // hash. If the database itself cannot be enumerated, fall back to
            // the hash rather than erroring so EventSource/TraceLogging
            // providers still resolve.
            match lookup(&name.to_ascii_lowercase()) {
                Ok(Some(provider)) => {
                    log_name_resolved(name, &provider);
                    Ok((
                        provider.guid,
                        ProviderGuidResolution::Registered(provider.schema_source),
                    ))
                }
                Ok(None) => {
                    log_name_hashed(name);
                    Ok((
                        guid_from_provider_name(name),
                        ProviderGuidResolution::NameHash,
                    ))
                }
                Err(err) => {
                    // Best-effort: the database is unavailable, so we cannot
                    // tell a manifest/MOF provider from a self-describing one.
                    // Hashing a manifest/MOF name yields the wrong control GUID
                    // (events will not arrive); this is deliberately preferred
                    // over failing so TraceLogging providers still resolve, and
                    // is WARN-logged for the operator. `kind: manifest` or an
                    // explicit `guid` avoids this ambiguity.
                    log_name_hashed_after_enumeration_error(name, &err);
                    Ok((
                        guid_from_provider_name(name),
                        ProviderGuidResolution::NameHash,
                    ))
                }
            }
        }
        Some(ProviderKind::Manifest) => {
            // Explicit: must be a registered provider; do not hash-fallback.
            match lookup(&name.to_ascii_lowercase())? {
                Some(provider) => {
                    log_name_resolved(name, &provider);
                    Ok((
                        provider.guid,
                        ProviderGuidResolution::Registered(provider.schema_source),
                    ))
                }
                None => Err(manifest_not_registered_error(name)),
            }
        }
        Some(ProviderKind::Tracelogging) => {
            // Explicit: derive the GUID from the name, no OS lookup.
            log_name_hashed(name);
            Ok((
                guid_from_provider_name(name),
                ProviderGuidResolution::NameHash,
            ))
        }
    }
}

/// Collect the lowercased provider names that require an OS registered-database
/// lookup: automatic (omitted-kind) and `manifest` providers.
///
/// `guid` providers carry their GUID directly and `tracelogging` providers
/// derive it from the name, so neither needs the database. A configuration
/// containing only those therefore never enumerates it.
fn wanted_lookup_names(providers: &[ProviderConfig]) -> HashSet<String> {
    providers
        .iter()
        .filter_map(|p| match (p.name.as_deref(), p.kind) {
            (Some(name), None) | (Some(name), Some(ProviderKind::Manifest)) => {
                Some(name.to_ascii_lowercase())
            }
            _ => None,
        })
        .collect()
}

/// Collect GUID-only providers whose registered names should be discovered.
fn wanted_lookup_guids(providers: &[ProviderConfig]) -> Result<HashSet<CanonicalGuid>, Error> {
    providers
        .iter()
        .filter_map(|provider| provider.guid.as_deref())
        .map(parse_guid)
        .map(|result| result.map(CanonicalGuid::from))
        .collect()
}

#[derive(Default)]
struct ProviderLookup {
    by_name: HashMap<String, RegisteredProvider>,
    names_by_guid: HashMap<CanonicalGuid, String>,
}

/// Enumerate the OS provider database once, retaining only providers requested
/// by configured name or GUID and stopping as soon as every target is found.
///
/// Unlike materializing the whole database, this keeps at most the requested
/// entries. Names are lowercased for case-insensitive lookup and the first
/// entry wins for duplicate names or GUIDs, matching enumeration order.
///
/// `enumerate` is the database driver (in production,
/// [`one_collect::etw::for_each_registered_provider`]); passing it as a
/// parameter lets the collection and early-break logic be tested without a live
/// TDH call. On enumeration failure the underlying source message is returned
/// verbatim for the caller to handle according to provider kind.
fn collect_provider_lookup<E: std::fmt::Display>(
    wanted_names: &HashSet<String>,
    wanted_guids: &HashSet<CanonicalGuid>,
    enumerate: impl FnOnce(&mut dyn FnMut(&str, RegisteredProvider) -> ControlFlow<()>) -> Result<(), E>,
) -> Result<ProviderLookup, String> {
    let mut found = ProviderLookup {
        by_name: HashMap::with_capacity(wanted_names.len()),
        names_by_guid: HashMap::with_capacity(wanted_guids.len()),
    };
    enumerate(&mut |name, provider| {
        if found.by_name.len() < wanted_names.len() {
            let name_lc = name.to_ascii_lowercase();
            if wanted_names.contains(name_lc.as_str()) {
                let _ = found.by_name.entry(name_lc).or_insert(provider);
            }
        }

        let guid = CanonicalGuid::from(provider.guid);
        if wanted_guids.contains(&guid) {
            let _ = found
                .names_by_guid
                .entry(guid)
                .or_insert_with(|| name.to_owned());
        }

        if found.by_name.len() == wanted_names.len()
            && found.names_by_guid.len() == wanted_guids.len()
        {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    })
    .map_err(|source| source.to_string())?;
    Ok(found)
}

#[cfg(test)]
fn collect_wanted_providers<E: std::fmt::Display>(
    wanted: &HashSet<String>,
    enumerate: impl FnOnce(&mut dyn FnMut(&str, RegisteredProvider) -> ControlFlow<()>) -> Result<(), E>,
) -> Result<HashMap<String, RegisteredProvider>, String> {
    collect_provider_lookup(wanted, &HashSet::new(), enumerate).map(|lookup| lookup.by_name)
}

fn resolve_provider_name(
    provider: &ProviderConfig,
    guid: Guid,
    lookup: &Result<ProviderLookup, String>,
) -> Option<String> {
    provider.name.clone().or_else(|| {
        lookup.as_ref().ok().and_then(|lookup| {
            lookup
                .names_by_guid
                .get(&CanonicalGuid::from(guid))
                .cloned()
        })
    })
}

/// Provider traits belong to a registration, not to every writer of the GUID.
/// Only the startup fallback is shared across events.
fn event_provider_name(decoded: Option<String>, startup: Option<&str>) -> Option<String> {
    decoded.or_else(|| startup.map(str::to_owned))
}

/// Log that a provider name was resolved via the registered database.
fn log_name_resolved(name: &str, provider: &RegisteredProvider) {
    // Report the raw TDH `SchemaSource` for unrecognized values so an operator
    // can identify which source appeared rather than losing it to "unknown".
    let source = match provider.schema_source {
        ProviderSchemaSource::Manifest => "manifest".to_string(),
        ProviderSchemaSource::Wmi => "classic_mof".to_string(),
        ProviderSchemaSource::Unknown(raw) => format!("unknown({raw})"),
    };
    otel_info!(
        "etw_receiver.provider_name_resolved",
        message = "resolved ETW provider name to its registered GUID",
        provider_name = name,
        schema_source = source.as_str(),
    );
}

/// Log that a provider name was resolved via the EventSource/TraceLogging hash.
fn log_name_hashed(name: &str) {
    otel_info!(
        "etw_receiver.provider_name_hashed",
        message = "deriving ETW provider GUID from its name using the \
                   EventSource/TraceLogging hash",
        provider_name = name,
    );
}

/// Log that an `Auto` provider fell back to the name hash because the
/// registered-provider database could not be enumerated.
///
/// This is emitted at `WARN` because the fallback can silently mis-target a
/// manifest/MOF provider: without the database the resolver cannot tell a
/// self-describing (TraceLogging) provider from a manifest one, so it hashes
/// the name unconditionally. For a manifest/MOF provider the hash is *not* its
/// real control GUID, so the session subscribes to a GUID that emits no events.
fn log_name_hashed_after_enumeration_error(name: &str, error: &Error) {
    otel_warn!(
        "etw_receiver.provider_name_hashed_after_enumeration_error",
        message = "could not enumerate the ETW provider database; falling back \
                   to the EventSource/TraceLogging name hash for this 'auto' \
                   provider. If this provider is manifest/MOF-based the hashed \
                   GUID will be wrong and no events will arrive; configure \
                   'kind: manifest' or an explicit 'guid' to avoid this.",
        provider_name = name,
        error = error.to_string(),
    );
}

/// Log a failed optional reverse lookup without preventing GUID-based capture.
fn log_guid_name_lookup_failed(error: &str) {
    otel_warn!(
        "etw_receiver.provider_guid_name_lookup_failed",
        message = "could not enumerate the ETW provider database; GUID-based \
                   capture will use event metadata for etw.provider.name when available",
        error = error,
    );
}

// -- Registered provider lookup (TDH) -----------------------------------------
//
// The `TdhEnumerateProviders` enumeration itself lives in `one_collect`
// alongside the rest of the TDH code, exposed as
// [`one_collect::etw::for_each_registered_provider`].  The
// EventSource/TraceLogging name-hash likewise lives in `one_collect` as
// [`one_collect::guid_from_provider_name`].  Only the receiver-specific
// resolution policy (kind branching, name-hash fallback, config diagnostics)
// stays here.

/// Build the error returned when a `kind: manifest` provider name is not in the
/// registered provider database.
fn manifest_not_registered_error(name: &str) -> Error {
    Error::ConfigError(Box::new(
        otel_arrow_dfe_config::error::Error::InvalidUserConfig {
            error: format!(
                "ETW provider '{name}' is configured with kind 'manifest' but is not \
             registered in the system provider database. Register its manifest \
             (`wevtutil im`), set kind to 'tracelogging' if it is an \
             EventSource/TraceLogging provider, or specify a GUID directly. You \
             can list registered providers via `logman query providers`."
            ),
        },
    ))
}

/// Build the error returned when [`for_each_registered_provider`] fails
/// unexpectedly.
///
/// Accepts any `Display` source (the underlying `one_collect` error) so the
/// receiver does not need to depend on `anyhow` directly.
fn tdh_enumerate_error(source: impl std::fmt::Display) -> Error {
    Error::ConfigError(Box::new(
        otel_arrow_dfe_config::error::Error::InvalidUserConfig {
            error: format!(
                "failed to enumerate registered ETW providers: {source}. Specify a \
             GUID directly, or set kind to 'tracelogging' for \
             EventSource/TraceLogging providers."
            ),
        },
    ))
}

/// Reject `event_ids` unless the provider is positively identified as a
/// registered manifest provider.
///
/// ETW silently ignores `EVENT_FILTER_TYPE_EVENT_ID` for TraceLogging providers
/// (which do not have static event IDs) and cannot apply additional routing or
/// filtering for classic MOF/WMI providers because they use legacy enablement.
/// A literal GUID is also ambiguous: the GUID alone does not prove whether the
/// provider is manifest, TraceLogging, or classic MOF. Keeping the accepted
/// surface to registered manifest names guarantees that an accepted
/// configuration receives the server-side filtering it requested.
fn require_event_ids_registered_manifest(
    provider_index: usize,
    resolution: ProviderGuidResolution,
) -> Result<(), Error> {
    if matches!(
        resolution,
        ProviderGuidResolution::Registered(ProviderSchemaSource::Manifest)
    ) {
        return Ok(());
    }

    Err(Error::ConfigError(Box::new(
        otel_arrow_dfe_config::error::Error::InvalidUserConfig {
            error: format!(
                "provider[{provider_index}]: 'event_ids' requires a named provider \
                 that resolves to a registered ETW manifest provider"
            ),
        },
    )))
}

// -- TDH field extraction -----------------------------------------------------

/// Number of 100-nanosecond ticks between the Windows `FILETIME` epoch
/// (1601-01-01 UTC) and the Unix epoch (1970-01-01 UTC).
const FILETIME_TICKS_TO_UNIX_EPOCH: i64 = 116_444_736_000_000_000;

/// Interpret a TDH-decoded field's raw bytes as a typed [`EtwAttributeValue`].
///
/// The `type_name` strings come from `one_collect`'s TDH decoder
/// (`intype_to_field_info`) and follow the same naming conventions as the
/// user_events tracefs decoder.  Doing this interpretation here, next to the
/// decoder, keeps TDH type knowledge in one place and lets the encoder
/// collapse to an exhaustive match over [`EtwAttributeValue`] with no silent
/// `(type_name, len)` fall-throughs.
///
/// Type-name reference (from `one_collect::etw::tdh::intype_to_field_info`):
/// `s8`/`s16`/`s32`/`s64` (signed, with `HEXINT*` folded into `s32`/`s64`),
/// `u8`/`u16`/`u32`/`u64` (unsigned, with a Win32 `BOOL` / TraceLogging
/// `Bool32` (`TDH_INTYPE_BOOLEAN`) mapped to a 4-byte `u32`, and a 1-byte
/// boolean (`TDH_INTYPE_UINT8` + `OutType::Boolean`) mapped to `u8`),
/// `float`/`double`, `string`/`wstring`/`counted_string`/`counted_wstring`
/// (text), `pointer` (4 or 8 bytes), `filetime` (8 bytes), `guid` (16),
/// `systemtime` (16), `binary` (SID / opaque), and `unsupported`.
///
/// A 16-byte `guid` becomes [`EtwAttributeValue::Guid`] in canonical byte
/// order (see [`CanonicalGuid`]); the encoder renders it as the standard dashed
/// GUID string.  Genuinely opaque types (`systemtime`, `binary`,
/// `unsupported`), a `guid` of any other length, and any length mismatch fall
/// back to [`EtwAttributeValue::Bytes`], which the encoder renders as a hex
/// string.  Numeric conversions use the host byte order, matching the live
/// same-host capture model.
fn interpret_field_value(type_name: &str, data: &[u8]) -> EtwAttributeValue {
    match (type_name, data.len()) {
        // Signed integers (HEXINT32/64 are surfaced by one_collect as s32/s64).
        ("s8", 1) => EtwAttributeValue::Int(i64::from(data[0] as i8)),
        ("s16" | "short", 2) => EtwAttributeValue::Int(i64::from(i16::from_ne_bytes(
            data.try_into().expect("matched len==2"),
        ))),
        ("s32" | "int", 4) => EtwAttributeValue::Int(i64::from(i32::from_ne_bytes(
            data.try_into().expect("matched len==4"),
        ))),
        ("s64" | "long", 8) => {
            EtwAttributeValue::Int(i64::from_ne_bytes(data.try_into().expect("matched len==8")))
        }

        // Unsigned integers.  Note: one_collect maps a 1-byte boolean
        // (TDH_INTYPE_UINT8 + OutType::Boolean) to "u8", so 1-byte boolean
        // fields arrive here as a 0/1 integer.  A Win32 BOOL / TraceLogging
        // Bool32 (TDH_INTYPE_BOOLEAN) is a 4-byte value and arrives as "u32"
        // (see the "u32" arm below).
        ("u8", 1) => EtwAttributeValue::Int(i64::from(data[0])),
        ("u16" | "unsigned short", 2) => EtwAttributeValue::Int(i64::from(u16::from_ne_bytes(
            data.try_into().expect("matched len==2"),
        ))),
        ("u32" | "unsigned int", 4) => EtwAttributeValue::Int(i64::from(u32::from_ne_bytes(
            data.try_into().expect("matched len==4"),
        ))),
        ("u64" | "unsigned long", 8) => {
            // u64 may overflow i64; saturate to i64::MAX for observability.
            let v = u64::from_ne_bytes(data.try_into().expect("matched len==8"));
            EtwAttributeValue::Int(v.min(i64::MAX as u64) as i64)
        }

        // Explicit boolean spellings, kept for forward-compatibility in case a
        // future decoder emits a distinct "bool"/"boolean" type name.  With the
        // current one_collect decoder these are unreachable: a 1-byte boolean
        // surfaces as "u8" and a Win32 BOOL / TraceLogging Bool32 surfaces as
        // "u32".
        ("bool" | "boolean", 1) => EtwAttributeValue::Bool(data[0] != 0),
        ("bool" | "boolean", 4) => EtwAttributeValue::Bool(
            u32::from_ne_bytes(data.try_into().expect("matched len==4")) != 0,
        ),

        // Pointer (4 bytes on 32-bit payloads, 8 on 64-bit).  Surface as an
        // unsigned integer (saturating to i64::MAX) rather than opaque bytes.
        ("pointer", 4) => EtwAttributeValue::Int(i64::from(u32::from_ne_bytes(
            data.try_into().expect("matched len==4"),
        ))),
        ("pointer", 8) => {
            let v = u64::from_ne_bytes(data.try_into().expect("matched len==8"));
            EtwAttributeValue::Int(v.min(i64::MAX as u64) as i64)
        }

        // FILETIME: 8-byte count of 100-ns ticks since 1601-01-01 UTC.
        // Convert to Unix-epoch nanoseconds so it is a usable timestamp
        // instead of an opaque hex blob.
        ("filetime", 8) => {
            let ticks = i64::from_ne_bytes(data.try_into().expect("matched len==8"));
            let unix_ns = ticks
                .saturating_sub(FILETIME_TICKS_TO_UNIX_EPOCH)
                .saturating_mul(100);
            EtwAttributeValue::Int(unix_ns)
        }

        // Floating point
        ("float", 4) => EtwAttributeValue::Double(f64::from(f32::from_ne_bytes(
            data.try_into().expect("matched len==4"),
        ))),
        ("double", 8) => {
            EtwAttributeValue::Double(f64::from_ne_bytes(data.try_into().expect("matched len==8")))
        }

        // ANSI/UTF-8 strings (null-terminated or not) and counted ANSI/UTF-8
        // strings (TDH_INTYPE_COUNTEDANSISTRING, in_type 301).  For the
        // counted form the u16 byte-count prefix has already been consumed by
        // the framework's StaticLenPrefixArray, so `data` is just the content
        // bytes in both cases.
        ("string" | "counted_string", _) => EtwAttributeValue::Str(decode_ansi(data)),
        // Counted UTF-16 strings (TDH_INTYPE_COUNTEDSTRING, in_type 300).
        ("counted_wstring", _) if data.len() >= 2 => EtwAttributeValue::Str(decode_utf16le(data)),
        ("counted_wstring", _) => EtwAttributeValue::Str(String::new()),
        // UTF-16LE strings, trim null terminator.
        ("wstring", _) if data.len() >= 2 => EtwAttributeValue::Str(decode_utf16le(data)),

        // GUID (TraceLogging and manifest events alike): the payload holds a
        // Windows `GUID` struct whose Data1/Data2/Data3 fields are host-order
        // integers.  Only convert to canonical byte order here; the encoder
        // renders the standard dashed form (e.g.
        // "fb66daf4-b995-48fe-b7da-1a7d724a3036") with the same
        // allocation-free helper as the provider and activity IDs, so the
        // value matches what the producer logged and can be searched for.
        ("guid", 16) => EtwAttributeValue::Guid(CanonicalGuid::from_guid_parts(
            u32::from_ne_bytes(data[0..4].try_into().expect("matched len==16")),
            u16::from_ne_bytes(data[4..6].try_into().expect("matched len==16")),
            u16::from_ne_bytes(data[6..8].try_into().expect("matched len==16")),
            data[8..16].try_into().expect("matched len==16"),
        )),

        // Opaque fixed/variable-length types that have no scalar
        // representation: SYSTEMTIME, SID/BINARY, the decoder's "unsupported"
        // sentinel, and a GUID that is not 16 bytes (e.g. a truncated
        // payload).  Preserved as raw bytes (hex downstream) rather than
        // dropped.  Listed explicitly so the intent is documented and the
        // catch-all below only ever sees truly unknown names.
        ("guid" | "systemtime" | "binary" | "unsupported", _) => {
            EtwAttributeValue::Bytes(data.to_vec())
        }

        // Empty payloads carry no value.
        _ if data.is_empty() => EtwAttributeValue::Str(String::new()),
        // Unknown type name or length mismatch: preserve the raw bytes so the
        // encoder can surface them (as a hex string) rather than dropping them.
        _ => EtwAttributeValue::Bytes(data.to_vec()),
    }
}

/// Decode an ANSI/UTF-8 byte slice into a `String`, stopping at the first NUL
/// byte and substituting U+FFFD for invalid UTF-8 sequences.
///
/// The NUL is trimmed from the byte slice *before* the lossy UTF-8 conversion
/// so the invalid-input path allocates only once (`into_owned`) instead of
/// twice (a `from_utf8_lossy` `String` followed by a `to_owned` of the trimmed
/// slice).  The valid-ASCII path is unchanged at a single allocation.
fn decode_ansi(data: &[u8]) -> String {
    let trimmed = data.split(|&b| b == 0).next().unwrap_or(data);
    String::from_utf8_lossy(trimmed).into_owned()
}

/// Decode a UTF-16LE byte slice into a `String`, stopping at the first NUL
/// code unit and substituting U+FFFD for invalid surrogate pairs.
///
/// This runs on the `ProcessTrace` hot path, so it is tuned for the common
/// case: most ETW string fields (paths, identifiers, English log lines) are
/// pure ASCII, where every high byte is zero.  An initial scan detects that
/// case and copies the low bytes directly, skipping the surrogate-decode
/// state machine and pre-sizing the output to avoid reallocation.
fn decode_utf16le(data: &[u8]) -> String {
    // Round down to whole 16-bit code units; ignore a trailing odd byte.
    let len = data.len() & !1;
    let bytes = &data[..len];

    // ASCII fast path: find the first NUL or first non-ASCII code unit.
    let ascii_end = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .position(|c| c[0] == 0 || c[1] != 0)
        .map(|i| i * 2)
        .unwrap_or(len);

    if ascii_end == len {
        // Entirely ASCII up to the end (or a terminating NUL): copy the low
        // bytes directly, no surrogate logic needed.
        let mut out = String::with_capacity(ascii_end / 2);
        for chunk in bytes[..ascii_end].as_chunks::<2>().0 {
            out.push(chunk[0] as char);
        }
        return out;
    }

    // Mixed / non-ASCII: full UTF-16 decode, stopping at the first NUL and
    // substituting U+FFFD for invalid surrogate pairs.
    let mut out = String::with_capacity(len / 2);
    let u16_iter = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&c| c != 0);
    out.extend(char::decode_utf16(u16_iter).map(|r| r.unwrap_or('\u{FFFD}')));
    out
}

/// Decode an event's fields into owned [`DecodedField`]s.
///
/// Uses [`one_collect::event::EventFormat::fields_with_data`], which walks the
/// payload exactly once (carrying a running offset) and yields each field
/// paired with its bytes. Variable-length fields (strings / counted arrays)
/// are therefore scanned a single time, making extraction an O(n) pass rather
/// than the O(n^2) cost of resolving each field independently. The single pass
/// also needs no per-schema reader cache: there are no boxed closures to build
/// or reuse.
///
/// Each field's bytes are interpreted into a typed [`EtwAttributeValue`]
/// straight from the borrowed slice, with no intermediate copy. Numeric and
/// 16-byte GUID fields allocate nothing; string and bytes fields allocate only
/// their owned value.
///
/// Stops at the first field that cannot be read, because the fields after it
/// cannot be located either: a SID, an array or variable-length binary data
/// that `one_collect` cannot size, or a fixed-size field past the end of a
/// short payload. This avoids emitting, for example, an empty string for a
/// number. Empty strings and zero-length `byte[]` values are kept.
///
/// # Safety
///
/// Called during the `ProcessTrace` callback while the `EVENT_RECORD` (and its
/// `UserData`) is still valid. `fields_with_data` reads only within the payload
/// slice and yields an empty slice for any field (and all following) whose
/// length can't be resolved, so a malformed payload cannot panic in this
/// `extern "system"` callback and no `catch_unwind` is needed.
fn extract_decoded_fields(
    format: &one_collect::event::EventFormat,
    event_data: &[u8],
) -> Vec<DecodedField> {
    format
        .fields_with_data(event_data)
        // A readable `Static` field always has bytes. Strings and
        // length-prefixed arrays, which can be empty, use other locations.
        .take_while(|(field, bytes)| {
            field.location != one_collect::event::LocationType::Static || !bytes.is_empty()
        })
        .map(|(field, bytes)| DecodedField {
            name: field.name.clone(),
            value: interpret_field_value(&field.type_name, bytes),
        })
        .collect()
}

// -- Per-session telemetry bridge ---------------------------------------------

/// Counters written by the `!Send` `ProcessTrace` callback and read by the
/// async per-core receivers.
///
/// One instance exists per `session_name`, shared by `Arc`. The producer (the
/// blocking `ProcessTrace` OS thread) cannot touch the async `MetricSet`, so it
/// only ever `fetch_add`s into these atomics. The async receiver side
/// `swap(0)`s the running totals on each `CollectTelemetry` tick (and before
/// any terminal snapshot) and folds the delta into the `MetricSet`.
///
/// `Relaxed` ordering is sufficient: each field is an independent running
/// total with no happens-before relationship to other state.
#[derive(Debug, Default)]
pub(super) struct SessionWideMetrics {
    /// Events observed by `ProcessTrace` excluding EventSource manifest chunks,
    /// counted before any per-core channel send is attempted.
    /// Published as `events.received` (`receiver.etw.events.received`) in the metric set.
    ///
    /// This is the producer-side ingress denominator. The slow-worker drop
    /// rate is computable as `dropped_slow_worker / total`. See the
    /// counter-algebra note on `EtwReceiverMetrics` for the exact relationships.
    pub total: AtomicU64,
    /// Events dropped because a per-core channel was full (internal backpressure).
    /// Published as `events` with `reason="slow_worker"` (`receiver.etw.drops.events`) in the metric set.
    pub dropped_slow_worker: AtomicU64,
    /// Events whose TDH decode failed (`receiver.etw.decode.errors`).
    pub decode_failed: AtomicU64,
    /// EventSource in-band manifest chunk events consumed as schema metadata
    /// and therefore *not* forwarded (`receiver.etw.decode.manifest.chunks`).
    /// Not part of `total`.
    pub manifest_chunks: AtomicU64,
    /// Kernel-side ETW events lost (buffer overrun) before `one_collect` ever
    /// saw them, from `TraceStats::events_lost`. A background poller converts
    /// the cumulative session counter into per-interval deltas and
    /// `fetch_add`s them here. Published as `events.lost` (`receiver.etw.session.events.lost`).
    /// Distinct from `dropped_slow_worker`, which is our own downstream loss.
    pub kernel_events_lost: AtomicU64,
    /// Real-time delivery buffers lost (consumer too slow to drain the ETW
    /// real-time buffers), from `TraceStats::real_time_buffers_lost`.
    /// Published as `buffers.lost` with `delivery="real_time"` (scope `receiver.etw.session`, instrument `buffers.lost`).
    pub kernel_real_time_buffers_lost: AtomicU64,
    /// Log buffers that could not be flushed, from
    /// `TraceStats::log_buffers_lost`. Published as `buffers.lost` with `delivery="log_file"` (scope `receiver.etw.session`, instrument `buffers.lost`).
    pub kernel_log_buffers_lost: AtomicU64,
    /// Total ETW buffers written by the session, from
    /// `TraceStats::buffers_written`. A throughput/health denominator rather
    /// than a loss signal. Published as `buffers.written` (scope `receiver.etw.session`, instrument `buffers.written`).
    pub kernel_buffers_written: AtomicU64,
}

// -- Per-session state --------------------------------------------------------

/// State for a single ETW session keyed by `session_name`.
struct SessionEntry {
    /// The config used to create this session.  Subsequent `subscribe()`
    /// calls for the same `session_name` must present an identical config;
    /// a mismatch indicates a misconfigured pipeline (two different
    /// `receiver:etw` nodes accidentally sharing a `session_name`).
    config: Config,
    /// Pre-allocated consumer channels, one per core.  Popped one at a time
    /// as each per-core receiver factory call arrives.
    pool: Vec<mpsc::Receiver<EtwEventData>>,
    /// Shared atomic counters bridging the `!Send` `ProcessTrace` callback to
    /// the async receivers. Cloned to every per-core subscriber.
    telemetry: Arc<SessionWideMetrics>,
}

/// Snapshot of ETW cumulative trace counters returned by `query_stats`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct TraceStatsSnapshot {
    events_lost: u64,
    real_time_buffers_lost: u64,
    log_buffers_lost: u64,
    buffers_written: u64,
}

/// Per-poller baseline state used to compute monotonic deltas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct PollerBaselines {
    last: TraceStatsSnapshot,
    query_failed_logged: bool,
}

impl PollerBaselines {
    /// Mark a query failure and report whether the caller should emit a warn.
    fn on_query_failed(&mut self) -> bool {
        if self.query_failed_logged {
            return false;
        }
        self.query_failed_logged = true;
        true
    }

    /// Mark a successful query and report whether the caller should emit
    /// a single recovery info log.
    fn on_query_recovered(&mut self) -> bool {
        if !self.query_failed_logged {
            return false;
        }
        self.query_failed_logged = false;
        true
    }
}

/// Convert cumulative ETW stats into per-interval deltas and publish to the
/// shared session atomics.
fn publish_trace_stats_delta(
    telemetry: &SessionWideMetrics,
    baselines: &mut PollerBaselines,
    stats: TraceStatsSnapshot,
) {
    /// Compute the delta against the stored baseline, advance the baseline to
    /// the new cumulative value, and add the delta to the shared atomic.
    fn accumulate(atomic: &AtomicU64, baseline: &mut u64, current: u64) {
        let delta = current.saturating_sub(*baseline);
        *baseline = current;
        if delta > 0 {
            let _ = atomic.fetch_add(delta, Ordering::Relaxed);
        }
    }

    accumulate(
        &telemetry.kernel_events_lost,
        &mut baselines.last.events_lost,
        stats.events_lost,
    );
    accumulate(
        &telemetry.kernel_real_time_buffers_lost,
        &mut baselines.last.real_time_buffers_lost,
        stats.real_time_buffers_lost,
    );
    accumulate(
        &telemetry.kernel_log_buffers_lost,
        &mut baselines.last.log_buffers_lost,
        stats.log_buffers_lost,
    );
    accumulate(
        &telemetry.kernel_buffers_written,
        &mut baselines.last.buffers_written,
        stats.buffers_written,
    );
}

fn run_trace_stats_poller_loop<F>(
    handle_slot: Arc<AtomicU64>,
    telemetry: Arc<SessionWideMetrics>,
    poll_stop: Arc<AtomicBool>,
    poll_interval: Duration,
    poll_session_name: &str,
    mut query_stats: F,
) where
    F: FnMut(u64) -> Result<TraceStatsSnapshot, String>,
{
    let mut baselines = PollerBaselines::default();

    while !poll_stop.load(Ordering::Relaxed) {
        std::thread::sleep(poll_interval);
        if poll_stop.load(Ordering::Relaxed) {
            break;
        }

        let handle = handle_slot.load(Ordering::SeqCst);
        if handle == 0 {
            continue; // session not started yet
        }

        match query_stats(handle) {
            Ok(stats) => {
                if baselines.on_query_recovered() {
                    otel_info!(
                        "etw.query_stats.recovered",
                        session_name = poll_session_name,
                        handle = handle,
                        message = "ETW trace-stats polling recovered",
                    );
                }

                publish_trace_stats_delta(&telemetry, &mut baselines, stats);
            }
            Err(e) => {
                if baselines.on_query_failed() {
                    otel_warn!(
                        "etw.query_stats.failed",
                        session_name = poll_session_name,
                        handle = handle,
                        error = %e,
                        message = "Failed to query ETW trace stats; kernel loss metrics will stall until polling recovers",
                    );
                }
            }
        }
    }
}

/// Process-global session registry.  Keyed by `session_name` so that:
///
/// - Two `receiver:etw` nodes with **different** `session_name`s each get
///   their own independent kernel session.
/// - Two nodes with the **same** `session_name` produce a clear
///   `InvalidUserConfig` error instead of silently sharing or failing with
///   a misleading "pool exhausted" message.
///
/// We use `Mutex<HashMap<...>>` rather than `OnceLock` / `LazyLock` because:
/// - Initialization is fallible (GUID parsing, thread spawn).
/// - We need post-init mutation (`Vec::pop`).
static SESSIONS: Mutex<Option<HashMap<String, SessionEntry>>> = Mutex::new(None);

/// Spawn the ETW session and block on `parse_until`.
///
/// This function:
/// 1. Creates an `EtwSession`.
/// 2. Enables each configured provider.
/// 3. Registers a **provider-wide event** (catch-all) per provider that uses
///    `AncillaryData` to extract header fields and round-robins the resulting
///    `EtwEventData` across the N senders.
/// 4. Creates a shared [`TdhDecoder`] for runtime schema discovery of
///    TraceLogging events.
/// 5. Calls `parse_until` which blocks until the process exits.
#[allow(unsafe_code)]
fn spawn_etw_session(
    config: &Config,
    txs: Vec<mpsc::Sender<EtwEventData>>,
    telemetry: Arc<SessionWideMetrics>,
) -> Result<(), Error> {
    // Resolve all provider GUIDs up-front so configuration errors are
    // reported synchronously (before the session thread is spawned).
    //
    // Automatic and `manifest` names need the OS provider database to resolve
    // their GUIDs. GUID-only providers use the same enumeration to discover a
    // best-effort name. Retain only requested names and GUIDs, and stop once
    // all are found instead of materializing the whole provider list.
    let wanted_names = wanted_lookup_names(&config.providers);
    let wanted_guids = wanted_lookup_guids(&config.providers)?;
    let lookup: Result<ProviderLookup, String> =
        if wanted_names.is_empty() && wanted_guids.is_empty() {
            Ok(ProviderLookup::default())
        } else {
            collect_provider_lookup(&wanted_names, &wanted_guids, |visit| {
                for_each_registered_provider(visit)
            })
        };
    if !wanted_guids.is_empty()
        && let Err(source) = &lookup
    {
        log_guid_name_lookup_failed(source);
    }

    let resolved_providers: Vec<ResolvedProvider> = config
        .providers
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let (guid, resolution) = resolve_provider_guid_with(p, |name_lc| match &lookup {
                Ok(lookup) => Ok(lookup.by_name.get(name_lc).copied()),
                Err(source) => Err(tdh_enumerate_error(source)),
            })?;

            if p.event_ids.is_some() {
                require_event_ids_registered_manifest(i, resolution)?;
            }

            let provider_name = resolve_provider_name(p, guid, &lookup);
            Ok(ResolvedProvider {
                guid,
                provider_name,
                level: trace_level_to_etw(&p.level),
                keywords: p.keywords,
                event_ids: p.event_ids.iter().flatten().copied().collect(),
                enable_properties: provider_enable_properties(p),
            })
        })
        .collect::<Result<Vec<_>, Error>>()?;

    // Reject configurations where two providers resolve to the same control
    // GUID. Duplicates are only knowable after resolution (identical specs, a
    // name that hashes to an explicitly configured GUID, or two distinct names
    // that hash-collide), so this cannot live in `Config::validate`. Left
    // unchecked, `enable_provider` would merge the entries silently, dropping
    // one entry's level/keywords and double-registering its wide event. The
    // intended dual-capture case (the same name under `kind: manifest` vs
    // `kind: tracelogging`) resolves to two different GUIDs and is unaffected.
    let mut seen: HashSet<[u8; 16]> = HashSet::with_capacity(resolved_providers.len());
    for ResolvedProvider { guid, .. } in &resolved_providers {
        if !seen.insert(guid.to_bytes()) {
            return Err(Error::ConfigError(Box::new(
                otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                    error: format!(
                        "multiple ETW providers resolve to the same GUID {}; \
                         remove the duplicate provider entry",
                        CanonicalGuid::from(*guid)
                    ),
                },
            )));
        }
    }

    let session_name = config.session_name.clone();
    let (ready_tx, ready_rx) = std_mpsc::sync_channel(1);

    // Detach the session thread; it runs for the lifetime of the process.
    let _ = std::thread::Builder::new()
        .name(format!("etw-session-{session_name}"))
        .spawn(move || {
            let mut session = EtwSession::new();

            // Enable each configured provider.
            for ResolvedProvider {
                guid,
                level,
                keywords,
                event_ids,
                enable_properties,
                ..
            } in &resolved_providers
            {
                let enabler = session.enable_provider(*guid);
                enabler.ensure_level(*level);
                if let Some(kw) = keywords {
                    enabler.ensure_keyword(*kw);
                }
                for id in event_ids {
                    enabler.add_event(*id, false);
                }

                if *enable_properties != 0 {
                    enabler.ensure_property(*enable_properties);
                }
            }

            // Obtain the ancillary data handle.  `one_collect` populates this
            // with the current EVENT_RECORD's header fields (PID, TID,
            // timestamp, provider GUID, etc.) before dispatching each event.
            let ancillary = session.ancillary_data();

            // Shared round-robin counter and sender list.  All provider
            // callbacks run on the single `ProcessTrace` thread, so `Cell` is
            // safe - no atomics or locking needed.  Sharing the counter ensures
            // uniform core distribution even at startup when multiple providers
            // would otherwise all start at index 0.  Drop accounting lives in
            // the shared `SessionWideMetrics` atomics so the async side can
            // surface it as a metric.
            let next: Rc<Cell<usize>> = Rc::new(Cell::new(0));
            let closed_logged: Rc<Vec<Cell<bool>>> =
                Rc::new((0..txs.len()).map(|_| Cell::new(false)).collect());
            let txs: Rc<Vec<mpsc::Sender<EtwEventData>>> = Rc::new(txs);

            // TDH decoder shared across all provider callbacks.
            // All callbacks run on the single ProcessTrace thread, so
            // Rc<RefCell<>> is safe (no cross-thread access).
            let decoder: Rc<RefCell<TdhDecoder>> = Rc::new(RefCell::new(TdhDecoder::new()));

            // Capture QPC reference point for timestamp conversion.
            // This is done on the session thread just before parse_until
            // enters the ProcessTrace loop.
            let qpc_ref = QpcReference::capture();

            // Register a provider-wide event for each configured provider.
            // A "wide event" fires for ALL event IDs from the provider,
            // unlike `add_event` which only fires for a specific event ID.
            for ResolvedProvider {
                guid,
                provider_name,
                level,
                keywords,
                enable_properties,
                ..
            } in &resolved_providers
            {
                let mut wide_event = one_collect::event::Event::new(0, "otap_wide".to_string());
                // Mark as a wildcard event so the callback fires for ALL
                // event IDs from this provider, not just event ID 0.
                wide_event.set_id_wild_card_flag();
                {
                    let ext = wide_event.extension_mut();
                    *ext.provider_mut() = *guid;
                    *ext.level_mut() = *level;
                    *ext.keyword_mut() = keywords.unwrap_or(0);
                }

                let ancillary = ancillary.clone();
                let next = Rc::clone(&next);
                let closed_logged = Rc::clone(&closed_logged);
                let txs = Rc::clone(&txs);
                let decoder = Rc::clone(&decoder);
                let telemetry = Arc::clone(&telemetry);
                let startup_provider_name = provider_name.clone();
                let tracking = enable_properties & etw::PROPERTY_SOURCE_CONTAINER_TRACKING != 0;

                wide_event.add_callback(move |_event_data| {
                    // Read header metadata from AncillaryData (populated
                    // by one_collect before each dispatch).
                    let anc = ancillary.borrow();

                    // Extract event descriptor fields from the raw EVENT_RECORD.
                    // AncillaryData exposes id/opcode/version directly; for
                    // level and keywords we read from the EVENT_RECORD pointer.
                    let event_id = anc.id();
                    let opcode = anc.op_code();
                    let version = anc.version();

                    // All EVENT_RECORD-derived fields are read in a single
                    // `if let Some(record)` below; `anc.record()` returns the
                    // same `Option<&EVENT_RECORD>` each call, so folding the
                    // reads together avoids redundant lookups and the tuple
                    // shuffle.  When the record is absent every field keeps its
                    // default value declared here.
                    let mut level = 0u8;
                    let mut keywords = 0u64;
                    let mut activity_id = CanonicalGuid::default();
                    let mut event_name = String::new();
                    let mut decoded_provider_name = None;
                    let mut decoded_fields = Vec::new();

                    if let Some(record) = anc.record() {
                        level = record.EventHeader.EventDescriptor.Level;
                        keywords = record.EventHeader.EventDescriptor.Keyword;

                        // Extract the Activity ID from the EVENT_RECORD header
                        // and convert it into canonical (big-endian display)
                        // byte order once, here at the session boundary. The
                        // GUID fields {data1: u32, data2: u16, data3: u16,
                        // data4: [u8;8]} are stored little-endian in memory;
                        // `from_guid_parts` byte-swaps the first three so the
                        // encoder only needs to render hex/dashes.
                        let g = &record.EventHeader.ActivityId;
                        activity_id =
                            CanonicalGuid::from_guid_parts(g.data1, g.data2, g.data3, g.data4);

                        // A TDH decode failure increments `receiver.etw.decode.errors`
                        // but does not drop the event: its header metadata is still
                        // forwarded with empty `decoded_fields`.
                        match decoder.borrow_mut().decode(record) {
                            Ok(result) => {
                                decoded_provider_name = result.provider_name.map(str::to_owned);
                                event_name = result.event_name.unwrap_or("").to_owned();
                                decoded_fields = extract_decoded_fields(
                                    result.event_data.format(),
                                    result.event_data.event_data(),
                                );
                            }
                            // An EventSource manifest chunk is schema metadata,
                            // not a log record or a decode failure.
                            Err(TdhDecodeError::InbandManifest) => {
                                let _ = telemetry.manifest_chunks.fetch_add(1, Ordering::Relaxed);
                                return Ok(());
                            }
                            Err(e) => {
                                let _ = telemetry.decode_failed.fetch_add(1, Ordering::Relaxed);
                                // Per-event diagnostic at DEBUG (suppressed at the
                                // default `info` log level). `NotFound` is expected
                                // for unregistered-manifest events, EventSource events
                                // that precede their in-band manifest, and opaque
                                // events (e.g. EventWriteString);
                                // `Malformed`/`Win32` signal a truncated payload or a
                                // real TDH failure.
                                otel_debug!(
                                    "etw.event.decode_failed",
                                    provider = %CanonicalGuid::from(anc.provider()),
                                    event_id = event_id,
                                    opcode = opcode,
                                    version = version,
                                    error = %e,
                                );
                            }
                        }
                    }

                    // Read after decoding, so manifest chunks skip the allocation.
                    let source_container_id = if tracking {
                        match source_container_id(&anc) {
                            Ok(id) => id,
                            Err(error) => {
                                otel_debug!(
                                    "etw.event.container_metadata_invalid",
                                    provider = %CanonicalGuid::from(anc.provider()),
                                    event_id = event_id,
                                    error = error,
                                );
                                None
                            }
                        }
                    } else {
                        None
                    };

                    // Build EtwEventData with all available metadata.
                    // Convert QPC ticks to Unix epoch nanoseconds.
                    let qpc_ticks = anc.time();
                    let unix_ns = qpc_ref.qpc_to_unix_ns(qpc_ticks);
                    let data = EtwEventData {
                        provider_id: CanonicalGuid::from(anc.provider()),
                        provider_name: event_provider_name(
                            decoded_provider_name,
                            startup_provider_name.as_deref(),
                        ),
                        timestamp: unix_ns as u64,
                        process_id: anc.pid(),
                        thread_id: anc.tid(),
                        event_id,
                        opcode,
                        version,
                        level,
                        keywords,
                        event_name,
                        activity_id,
                        source_container_id,
                        decoded_fields,
                    };

                    // Drop the borrow before sending.
                    drop(anc);

                    let i = next.get();
                    next.set(i.wrapping_add(1));

                    // Count every event the session produced, *before* the
                    // send is attempted. This is the producer-side ingress
                    // denominator (`receiver.etw.events.received` in the metric set).
                    // The slow-worker drop rate is therefore
                    // `dropped_slow_worker / total`.
                    let _ = telemetry.total.fetch_add(1, Ordering::Relaxed);

                    // Best-effort send; if this core's channel is full the
                    // event is dropped from the pipeline entirely (each event
                    // is assigned to exactly one core via round-robin).
                    match txs[i % txs.len()].try_send(data) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            // Bump the shared atomic so the async receiver can
                            // surface it as `receiver.etw.drops.events{reason="slow_worker"}`
                            // on the next `CollectTelemetry`.
                            let _ = telemetry
                                .dropped_slow_worker
                                .fetch_add(1, Ordering::Relaxed);
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            // The receiver for this core has been dropped
                            // (shutdown).  Log once per core so we can
                            // distinguish an early single-core failure from
                            // a normal full-shutdown sequence.
                            let core = i % txs.len();
                            if !closed_logged[core].get() {
                                closed_logged[core].set(true);
                                otel_info!("etw.event.channel_closed", core = core);
                            }
                        }
                    }

                    Ok(())
                });

                session.add_event(wide_event, None);
            }

            // Capture the live ETW session handle so a background poller can
            // query kernel-side loss counters while `parse_until` blocks. The
            // handle is only valid for the running session; 0 means the
            // session has not started yet.
            //
            // The started_callback fires when the ETW session is ACTUALLY
            // started (inside parse_until), not when the thread is initialized.
            // This is where we signal readiness to the caller: the session is
            // now live, the handle is valid, and event delivery is beginning.
            let handle_slot = Arc::new(AtomicU64::new(0));
            {
                let handle_slot = handle_slot.clone();
                let ready_tx_for_started = ready_tx.clone();
                session.add_started_callback(move |ctx| {
                    handle_slot.store(ctx.handle(), Ordering::SeqCst);

                    // Signal to the caller that the ETW session is actually
                    // ready: the handle is now populated, the poller can
                    // query stats, and event callbacks are active.
                    let _ = ready_tx_for_started.send(Ok(()));
                });
            }

            // Background poller: `query_stats` returns cumulative, monotonic
            // counters for the running session. We convert each into a
            // per-interval delta and `fetch_add` into the shared atomics, which
            // the async side then claims via the existing `swap(0)` model. The
            // poller lives for the duration of `parse_until` and is stopped and
            // joined immediately after it returns.
            let poll_stop = Arc::new(AtomicBool::new(false));
            let poller = {
                let handle_slot = handle_slot.clone();
                let telemetry = Arc::clone(&telemetry);
                let poll_stop = poll_stop.clone();
                let poll_session_name = session_name.clone();
                match std::thread::Builder::new()
                    .name("etw-drop-poller".into())
                    .spawn(move || {
                        run_trace_stats_poller_loop(
                            handle_slot,
                            telemetry,
                            poll_stop,
                            Duration::from_secs(1),
                            poll_session_name.as_str(),
                            |handle| {
                                // `one_collect` exposes the native ETW counters
                                // as `u32`; widen to `u64` here at the consumer
                                // boundary so the shared atomics can accumulate
                                // deltas without overflow.
                                etw::query_stats(handle)
                                    .map(|stats| TraceStatsSnapshot {
                                        events_lost: u64::from(stats.events_lost),
                                        real_time_buffers_lost: u64::from(
                                            stats.real_time_buffers_lost,
                                        ),
                                        log_buffers_lost: u64::from(stats.log_buffers_lost),
                                        buffers_written: u64::from(stats.buffers_written),
                                    })
                                    .map_err(|e| e.to_string())
                            },
                        );
                    }) {
                    Ok(handle) => Some(handle),
                    Err(e) => {
                        let _ = ready_tx
                            .send(Err(format!("failed to spawn ETW trace-stats poller: {e}")));
                        return;
                    }
                }
            };

            // `parse_until` runs the started callback, which signals readiness,
            // and blocks on `ProcessTrace`. We never signal stop, so it returns
            // only on failure.
            // TODO: Return the startup error to the caller. It is only logged
            // today, and the caller just sees the readiness channel close.
            let result = session.parse_until(&session_name, || false);

            // Session ended: stop the poller and join it so the thread is torn
            // down within one poll interval.
            poll_stop.store(true, Ordering::Relaxed);
            if let Some(poller) = poller {
                let _ = poller.join();
            }

            if let Err(ref e) = result {
                otel_error!(
                    "etw.parse_until.failed",
                    session_name = session_name.as_str(),
                    error = %e,
                );
            }

            // The session thread exits only on unrecoverable ETW errors or
            // process shutdown.  When it exits, all senders are dropped,
            // closing the channels and signalling the async receiver loops.
        })
        .map_err(|e| Error::InternalError {
            message: format!("failed to spawn ETW session thread: {e}"),
        })?;

    ready_rx
        .recv()
        .map_err(|e| Error::InternalError {
            message: format!("ETW session startup signal failed: {e}"),
        })?
        .map_err(|message| Error::InternalError { message })?;

    Ok(())
}

// -- Public API ---------------------------------------------------------------

/// Acquire one consumer channel from the ETW session for the given
/// `session_name`.
///
/// On the **first** call for a given `session_name`, this function:
/// 1. Creates `num_cores` bounded MPSC channels.
/// 2. Spawns the ETW session thread with round-robin fan-out across all
///    senders.
/// 3. Stores the receivers in the session registry.
///
/// On each call (including the first) it pops one receiver from the pool and
/// returns it.  The engine calls the receiver factory once per allocated core,
/// so exactly `num_cores` calls are expected per `session_name`.
///
/// # Errors
///
/// Returns an error if:
/// - Provider GUID parsing fails (first call for this `session_name` only).
/// - The ETW session thread cannot be spawned (first call only).
/// - The `session_name` is already in use by another `receiver:etw` node
///   with a **different** provider configuration (config mismatch).
/// - The `session_name` pool is exhausted (all consumers for that session
///   have already been handed out).
/// - The session lock is poisoned (indicates a prior panic).
pub(super) fn subscribe(
    config: &Config,
    num_cores: usize,
) -> Result<(mpsc::Receiver<EtwEventData>, Arc<SessionWideMetrics>), Error> {
    let mut guard = SESSIONS.lock().map_err(|e| Error::InternalError {
        message: format!("ETW sessions lock poisoned: {e}"),
    })?;

    let sessions = guard.get_or_insert_with(HashMap::new);

    let entry = match sessions.entry(config.session_name.clone()) {
        Entry::Vacant(v) => {
            // First call for this session_name: initialize the session.
            let (txs, rxs): (Vec<_>, Vec<_>) = (0..num_cores)
                .map(|_| mpsc::channel(EVENT_CHANNEL_CAPACITY))
                .unzip();

            // Shared telemetry bridge for this session_name, cloned into the
            // ProcessTrace callback and into every per-core subscriber.
            let telemetry = Arc::new(SessionWideMetrics::default());

            spawn_etw_session(config, txs, Arc::clone(&telemetry))?;

            v.insert(SessionEntry {
                config: config.clone(),
                pool: rxs,
                telemetry,
            })
        }
        Entry::Occupied(o) => {
            let existing = o.into_mut();
            // Guard against two different receiver:etw nodes accidentally
            // sharing the same session_name with different provider configs.
            // Without this check, node B would silently consume channels
            // from node A's session and receive the wrong events.
            if existing.config != *config {
                return Err(Error::ConfigError(Box::new(
                    otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                        error: format!(
                            "ETW session_name '{}' is already in use with a different \
                             provider configuration; each receiver:etw node must use a \
                             distinct session_name or an identical config",
                            config.session_name,
                        ),
                    },
                )));
            }
            existing
        }
    };

    let telemetry = Arc::clone(&entry.telemetry);
    let rx = entry.pool.pop().ok_or_else(|| {
        Error::ConfigError(Box::new(
            otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                error: format!(
                    "ETW session_name '{}' is already in use; \
                     each receiver:etw node must specify a distinct session_name",
                    config.session_name,
                ),
            },
        ))
    })?;

    Ok((rx, telemetry))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper: insert a pre-built `SessionEntry` into the global registry
    /// for testing.  Returns a guard-like struct that removes the entry on
    /// drop to avoid leaking test state between tests.
    struct TestSession {
        name: String,
    }

    impl TestSession {
        fn insert(name: &str, pool: Vec<mpsc::Receiver<EtwEventData>>) -> Self {
            Self::insert_with_config(name, pool, test_config(name))
        }

        fn insert_with_config(
            name: &str,
            pool: Vec<mpsc::Receiver<EtwEventData>>,
            config: Config,
        ) -> Self {
            let mut guard = SESSIONS.lock().expect("lock not poisoned");
            let sessions = guard.get_or_insert_with(HashMap::new);
            let _ = sessions.insert(
                name.to_string(),
                SessionEntry {
                    config,
                    pool,
                    telemetry: Arc::new(SessionWideMetrics::default()),
                },
            );
            Self {
                name: name.to_string(),
            }
        }
    }

    impl Drop for TestSession {
        fn drop(&mut self) {
            if let Ok(mut guard) = SESSIONS.lock()
                && let Some(sessions) = guard.as_mut()
            {
                let _ = sessions.remove(&self.name);
            }
        }
    }

    fn test_config(session_name: &str) -> Config {
        Config {
            session_name: session_name.to_string(),
            providers: vec![ProviderConfig {
                name: None,
                guid: Some("22fb2cd6-0e7b-422b-a0c7-2fad1fd0e716".to_string()),
                kind: None,
                level: TraceLevel::default(),
                keywords: None,
                event_ids: None,
                enable_in_containers: false,
            }],
            batching: None,
        }
    }

    // -- Session registry -----------------------------

    #[test]
    fn subscribe_rejects_exhausted_session_name() {
        // Pre-populate the registry with an empty pool to simulate
        // a session whose channels have all been handed out.
        let _guard = TestSession::insert("test-exhausted", vec![]);

        let config = test_config("test-exhausted");
        let err = subscribe(&config, 1).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("already in use"),
            "expected 'already in use' error, got: {msg}"
        );
        assert!(
            msg.contains("test-exhausted"),
            "error should mention the session name, got: {msg}"
        );
    }

    #[test]
    fn subscribe_pops_from_existing_pool() {
        // Pre-populate with a pool of 2 receivers.
        let (_tx1, rx1) = mpsc::channel::<EtwEventData>(1);
        let (_tx2, rx2) = mpsc::channel::<EtwEventData>(1);
        let _guard = TestSession::insert("test-pool-pop", vec![rx1, rx2]);

        let config = test_config("test-pool-pop");

        // First pop should succeed.
        let result1 = subscribe(&config, 2);
        assert!(result1.is_ok(), "first subscribe should succeed");

        // Second pop should succeed.
        let result2 = subscribe(&config, 2);
        assert!(result2.is_ok(), "second subscribe should succeed");

        // Third pop, pool exhausted, should return InvalidUserConfig.
        let err = subscribe(&config, 2).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("already in use"),
            "expected 'already in use' error on exhausted pool, got: {msg}"
        );
    }

    #[test]
    fn subscribe_different_session_names_are_independent() {
        // Pre-populate two different session names, each with their own pool.
        let (_tx_a, rx_a) = mpsc::channel::<EtwEventData>(1);
        let (_tx_b, rx_b) = mpsc::channel::<EtwEventData>(1);
        let _guard_a = TestSession::insert("test-session-a", vec![rx_a]);
        let _guard_b = TestSession::insert("test-session-b", vec![rx_b]);

        let config_a = test_config("test-session-a");
        let config_b = test_config("test-session-b");

        // Both should succeed independently.
        let result_a = subscribe(&config_a, 1);
        assert!(result_a.is_ok(), "session-a subscribe should succeed");

        let result_b = subscribe(&config_b, 1);
        assert!(result_b.is_ok(), "session-b subscribe should succeed");

        // Exhausting one doesn't affect the other (both are now empty,
        // so both should fail independently with their own session name).
        let err_a = subscribe(&config_a, 1).unwrap_err();
        assert!(
            err_a.to_string().contains("test-session-a"),
            "error should mention session-a"
        );

        let err_b = subscribe(&config_b, 1).unwrap_err();
        assert!(
            err_b.to_string().contains("test-session-b"),
            "error should mention session-b"
        );
    }

    #[test]
    fn subscribe_rejects_config_mismatch() {
        // Pre-populate with a session that has one provider config.
        let (_tx, rx) = mpsc::channel::<EtwEventData>(1);
        let original_config = test_config("test-mismatch");
        let _guard = TestSession::insert_with_config("test-mismatch", vec![rx], original_config);

        // Attempt to subscribe with a different provider config but the
        // same session_name; this should be rejected.
        let different_config = Config {
            session_name: "test-mismatch".to_string(),
            providers: vec![ProviderConfig {
                name: None,
                guid: Some("a0c1853b-5c40-4b15-8766-3cf1c58f985a".to_string()),
                kind: None,
                level: TraceLevel::Verbose,
                keywords: None,
                event_ids: None,
                enable_in_containers: false,
            }],
            batching: None,
        };

        let err = subscribe(&different_config, 1).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("different provider configuration"),
            "expected config mismatch error, got: {msg}"
        );
        assert!(
            msg.contains("test-mismatch"),
            "error should mention the session name, got: {msg}"
        );
    }

    /// Scenario: A second receiver reuses a live session_name with a provider
    /// config that is identical except for `enable_in_containers`.
    /// Guarantees: `subscribe` rejects it as a config mismatch, while the
    /// otherwise-identical original config is accepted by the same session, so
    /// the rejection is caused by `enable_in_containers` alone.
    #[test]
    fn subscribe_rejects_enable_in_containers_mismatch() {
        let (_tx, rx) = mpsc::channel::<EtwEventData>(1);
        let original_config = test_config("test-container-mismatch");
        let mut container_config = original_config.clone();
        container_config.providers[0].enable_in_containers = true;
        let _guard = TestSession::insert_with_config(
            "test-container-mismatch",
            vec![rx],
            original_config.clone(),
        );

        let msg = subscribe(&container_config, 1).unwrap_err().to_string();
        assert!(
            msg.contains("different provider configuration"),
            "expected config mismatch error, got: {msg}"
        );

        assert!(
            subscribe(&original_config, 1).is_ok(),
            "original config must still be accepted by the same session"
        );
    }

    /// Scenario: A provider enables or disables container collection.
    /// Guarantees: Enabling collection requests both silos and source-container
    /// tracking; host-only collection requests neither property.
    #[test]
    fn provider_enable_properties_tracks_container_collection() {
        let mut provider = test_config("unused").providers.remove(0);
        for collection in [false, true] {
            provider.enable_in_containers = collection;
            let expected = if collection {
                etw::PROPERTY_ENABLE_SILOS | etw::PROPERTY_SOURCE_CONTAINER_TRACKING
            } else {
                0
            };
            assert_eq!(
                provider_enable_properties(&provider),
                expected,
                "collection={collection}"
            );
        }
    }

    /// Scenario: The container ID payload is an uppercase GUID string, a
    /// lowercase or braced GUID, a non-GUID string, or a maximum-length string,
    /// each with and without a trailing NUL; or it is empty; or the event has
    /// no record.
    /// Guarantees: Values are returned unchanged (minus the NUL), the result
    /// does not borrow the input buffer, and an empty payload or a missing
    /// record yields `None`.
    #[test]
    fn source_container_metadata_preserves_identifier() {
        let max_len = "a".repeat(MAX_SOURCE_CONTAINER_ID_LEN);
        for expected in [
            "EFF73D44-44E9-5C45-B432-7F67133D3923",
            "eff73d44-44e9-5c45-b432-7f67133d3923",
            "{EFF73D44-44E9-5C45-B432-7F67133D3923}",
            "container-123",
            max_len.as_str(),
        ] {
            let mut with_nul = expected.as_bytes().to_vec();
            with_nul.push(0);
            for input in [expected.as_bytes(), with_nul.as_slice()] {
                assert_eq!(
                    parse_source_container_id(input),
                    Ok(Some(expected.to_owned()))
                );
            }
        }
        for input in [b"".as_slice(), b"\0"] {
            assert_eq!(parse_source_container_id(input), Ok(None));
        }
        let mut callback_bytes = b"container-123".to_vec();
        let owned_id = parse_source_container_id(&callback_bytes).unwrap();
        callback_bytes.fill(b'x');
        assert_eq!(owned_id.as_deref(), Some("container-123"));
        assert_eq!(
            source_container_id(&etw::AncillaryData::default()),
            Ok(None)
        );
    }

    /// Scenario: The container ID payload contains non-ASCII bytes, an
    /// embedded NUL, control characters, or is longer than the limit.
    /// Guarantees: Each case returns an error rather than `Ok(None)` or a
    /// truncated value.
    #[test]
    fn source_container_metadata_rejects_malformed_identifier() {
        let too_long = vec![b'a'; MAX_SOURCE_CONTAINER_ID_LEN + 1];
        for input in [
            b"container\0suffix".as_slice(),
            b"\xff",
            b"\0\0",
            b"container\nid",
            b"container\tid",
            b"\x7f",
            too_long.as_slice(),
        ] {
            assert!(parse_source_container_id(input).is_err(), "{input:?}");
        }
    }

    /// Scenario: Two provider entries resolve to the same control GUID (here,
    /// the same GUID written in different letter casing, which textual
    /// comparison would miss but resolution normalizes).
    /// Guarantees: `spawn_etw_session` rejects the config before the session
    /// thread is spawned, so duplicate providers surface as a config error
    /// instead of being silently merged (and their level/keywords dropped) by
    /// `enable_provider`.
    #[test]
    fn spawn_rejects_duplicate_resolved_guids() {
        let config = Config {
            session_name: "test-dup-guid".to_string(),
            providers: vec![
                ProviderConfig {
                    name: None,
                    guid: Some("22fb2cd6-0e7b-422b-a0c7-2fad1fd0e716".to_string()),
                    kind: None,
                    level: TraceLevel::default(),
                    keywords: None,
                    event_ids: None,
                    enable_in_containers: false,
                },
                ProviderConfig {
                    name: None,
                    guid: Some("22FB2CD6-0E7B-422B-A0C7-2FAD1FD0E716".to_string()),
                    kind: None,
                    level: TraceLevel::Verbose,
                    keywords: None,
                    event_ids: None,
                    enable_in_containers: false,
                },
            ],
            batching: None,
        };
        let (tx, _rx) = mpsc::channel::<EtwEventData>(1);
        let telemetry = Arc::new(SessionWideMetrics::default());
        let err = spawn_etw_session(&config, vec![tx], telemetry).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("resolve to the same GUID"),
            "expected a duplicate-GUID config error, got: {msg}"
        );
    }

    /// Scenario: A name-based provider that resolves by hash (explicit
    /// `tracelogging`) configures `event_ids`.
    /// Guarantees: `spawn_etw_session` rejects the config before the session
    /// thread is spawned, because hash-resolved providers cannot be filtered
    /// by `EventDescriptor.Id`.
    #[test]
    fn spawn_rejects_event_ids_for_hash_resolved_provider() {
        let config = Config {
            session_name: "test-hashed-event-ids".to_string(),
            providers: vec![ProviderConfig {
                name: Some("My-Custom-EventSource".to_string()),
                guid: None,
                kind: Some(ProviderKind::Tracelogging),
                level: TraceLevel::default(),
                keywords: None,
                event_ids: Some([1, 2].into_iter().collect()),
                enable_in_containers: false,
            }],
            batching: None,
        };
        let (tx, _rx) = mpsc::channel::<EtwEventData>(1);
        let telemetry = Arc::new(SessionWideMetrics::default());
        let err = spawn_etw_session(&config, vec![tx], telemetry).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("'event_ids' requires a named provider"),
            "expected hash-resolution event_ids rejection, got: {msg}"
        );
    }

    /// Scenario: `event_ids` are configured for providers with each possible
    /// resolution source.
    /// Guarantees: The receiver only accepts event-ID filters for providers
    /// positively identified as registered manifests, avoiding silent filter
    /// drops for explicit GUIDs, TraceLogging name hashes, classic MOF/WMI, and
    /// unknown registered-provider source types.
    #[test]
    fn event_ids_require_registered_manifest_resolution() {
        assert!(
            require_event_ids_registered_manifest(
                0,
                ProviderGuidResolution::Registered(ProviderSchemaSource::Manifest)
            )
            .is_ok()
        );

        for resolution in [
            ProviderGuidResolution::ExplicitGuid,
            ProviderGuidResolution::NameHash,
            ProviderGuidResolution::Registered(ProviderSchemaSource::Wmi),
            ProviderGuidResolution::Registered(ProviderSchemaSource::Unknown(99)),
        ] {
            let msg = require_event_ids_registered_manifest(7, resolution)
                .unwrap_err()
                .to_string();
            assert!(
                msg.contains("provider[7]") && msg.contains("registered ETW manifest provider"),
                "unexpected event_ids rejection for {resolution:?}: {msg}"
            );
        }
    }

    // -- GUID parsing ---------------------------------

    #[test]
    fn parse_guid_standard_format() {
        let guid = parse_guid("22fb2cd6-0e7b-422b-a0c7-2fad1fd0e716").expect("valid GUID");
        assert_eq!(guid.data1, 0x22fb2cd6);
        assert_eq!(guid.data2, 0x0e7b);
        assert_eq!(guid.data3, 0x422b);
        assert_eq!(guid.data4, [0xa0, 0xc7, 0x2f, 0xad, 0x1f, 0xd0, 0xe7, 0x16]);
    }

    #[test]
    fn parse_guid_rejects_braces() {
        let result = parse_guid("{22fb2cd6-0e7b-422b-a0c7-2fad1fd0e716}");
        assert!(result.is_err());
    }

    #[test]
    fn parse_guid_uppercase() {
        let guid = parse_guid("22FB2CD6-0E7B-422B-A0C7-2FAD1FD0E716").expect("valid GUID");
        assert_eq!(guid.data1, 0x22fb2cd6);
        assert_eq!(guid.data2, 0x0e7b);
        assert_eq!(guid.data3, 0x422b);
        assert_eq!(guid.data4, [0xa0, 0xc7, 0x2f, 0xad, 0x1f, 0xd0, 0xe7, 0x16]);
    }

    #[test]
    fn parse_guid_invalid_length() {
        let result = parse_guid("22fb2cd6-0e7b");
        assert!(result.is_err());
    }

    /// Scenario: A canonical GUID is formatted for diagnostics.
    /// Guarantees: Display renders the canonical dashed-lower-hex form used by
    /// ETW and Arrow records, so error messages match emitted provider IDs.
    #[test]
    fn canonical_guid_display_renders_standard_hyphenated_form() {
        let guid = Guid::from_u128(0x22fb2cd6_0e7b_422b_a0c7_2fad1fd0e716);
        assert_eq!(
            CanonicalGuid::from(guid).to_string(),
            "22fb2cd6-0e7b-422b-a0c7-2fad1fd0e716"
        );
    }

    /// Scenario: A typed GUID is converted at the session boundary via
    /// `CanonicalGuid::from(Guid::from_u128(..))` and rendered with
    /// `to_ascii_bytes`, as the encoder does for GUID attributes.
    /// Guarantees: The typed value flows through to the canonical dashed hex
    /// string unchanged (dashes at positions 8/13/18/23), pinning the
    /// typed-value -> canonical-string contract so a future canonical-byte
    /// producer cannot be silently byte-swapped again.
    #[test]
    fn to_ascii_bytes_renders_canonical_from_typed_guid() {
        // `Guid::from_u128` maps the u128's big-endian bits into the GUID
        // fields, so `CanonicalGuid::from` yields exactly the u128's
        // big-endian bytes -- the canonical display order.
        let guid = CanonicalGuid::from(Guid::from_u128(0x1c95126e_7eea_49a9_a3fe_a378b03ddb4d));
        let formatted = guid.to_ascii_bytes();
        let s = std::str::from_utf8(&formatted).expect("to_ascii_bytes emits ASCII");

        assert_eq!(s, "1c95126e-7eea-49a9-a3fe-a378b03ddb4d");
    }

    /// Scenario: The all-zero canonical GUID is rendered with
    /// `to_ascii_bytes`.
    /// Guarantees: Every hex digit is '0' and the four dashes remain at their
    /// canonical positions, covering the zero/edge case.
    #[test]
    fn to_ascii_bytes_all_zero() {
        let formatted = CanonicalGuid([0u8; 16]).to_ascii_bytes();
        let s = std::str::from_utf8(&formatted).expect("to_ascii_bytes emits ASCII");
        assert_eq!(s, "00000000-0000-0000-0000-000000000000");
    }

    // -- Provider name -> GUID resolution --

    /// Scenario: A provider name is hashed with the EventSource/TraceLogging
    /// algorithm (the fallback for providers absent from the manifest/MOF
    /// database), via the shared `one_collect::guid_from_provider_name`.
    /// Guarantees: The derived GUID matches the canonical documented vector
    /// for `"MyProvider"`, so TraceLogging providers are reached under the same
    /// GUID they emit under. This also guards the consumed `one_collect` hash
    /// against regressing its namespace seed, uppercasing, or UTF-16BE encoding.
    #[test]
    fn eventsource_guid_from_name_matches_known_vector() {
        // `MyProvider` is the canonical example from the TraceLogging docs.
        let guid = guid_from_provider_name("MyProvider");
        assert_eq!(guid.data1, 0xb386_4c38);
        assert_eq!(guid.data2, 0x4273);
        assert_eq!(guid.data3, 0x58c5);
        assert_eq!(guid.data4, [0x54, 0x5b, 0x8b, 0x36, 0x08, 0x34, 0x34, 0x71]);
    }

    /// Scenario: The same provider name is supplied with different letter
    /// casing.
    /// Guarantees: Resolution uppercases the name before hashing, so casing
    /// does not change the derived GUID (EventSource is case-insensitive on the
    /// provider name).
    #[test]
    fn eventsource_guid_from_name_is_case_insensitive() {
        assert_eq!(
            guid_from_provider_name("MyProvider").to_bytes(),
            guid_from_provider_name("myprovider").to_bytes(),
        );
    }

    /// Builds a name-based provider config with the given resolution kind
    /// (`None` selects automatic resolution).
    fn name_provider(name: &str, kind: Option<ProviderKind>) -> ProviderConfig {
        ProviderConfig {
            name: Some(name.to_string()),
            guid: None,
            kind,
            level: TraceLevel::default(),
            keywords: None,
            event_ids: None,
            enable_in_containers: false,
        }
    }

    /// Builds a registered-provider map entry for hermetic resolution tests.
    fn registered(
        name: &str,
        guid: Guid,
        schema_source: ProviderSchemaSource,
    ) -> HashMap<String, RegisteredProvider> {
        let mut map = HashMap::new();
        let _ = map.insert(
            name.to_ascii_lowercase(),
            RegisteredProvider {
                guid,
                schema_source,
            },
        );
        map
    }

    /// Builds an infallible `lookup` closure backed by an in-memory registered
    /// map, mirroring the map query the production caller performs against the
    /// targeted `collect_wanted_providers` result.
    fn lookup_in(
        map: &HashMap<String, RegisteredProvider>,
    ) -> impl Fn(&str) -> Result<Option<RegisteredProvider>, Error> + '_ {
        move |name_lc| Ok(map.get(name_lc).copied())
    }

    /// Scenario: A provider is configured with a `guid`.
    /// Guarantees: The GUID is parsed directly and the `lookup` is never
    /// invoked for GUID resolution; startup metadata discovery still includes
    /// the GUID so its registered name can be cached.
    #[test]
    fn resolve_guid_provider_ignores_registry() {
        let cfg = ProviderConfig {
            name: None,
            guid: Some("22fb2cd6-0e7b-422b-a0c7-2fad1fd0e716".to_string()),
            kind: None,
            level: TraceLevel::default(),
            keywords: None,
            event_ids: None,
            enable_in_containers: false,
        };
        let guid = resolve_provider_guid_with(&cfg, |_| {
            unreachable!("a GUID provider must not consult the registered database")
        })
        .expect("valid GUID parses");
        let expected = Guid::from_u128(0x22fb2cd6_0e7b_422b_a0c7_2fad1fd0e716);
        assert_eq!(guid.0.to_bytes(), expected.to_bytes());
        assert_eq!(guid.1, ProviderGuidResolution::ExplicitGuid);
        assert!(
            wanted_lookup_names(std::slice::from_ref(&cfg)).is_empty(),
            "a GUID provider must not contribute a configured name"
        );
        assert_eq!(
            wanted_lookup_guids(std::slice::from_ref(&cfg))
                .expect("valid GUID")
                .len(),
            1,
            "a GUID provider must be included in reverse-name discovery"
        );
    }

    /// Scenario: An automatic (omitted-kind) name provider is present in the
    /// registered database.
    /// Guarantees: Resolution returns the registered GUID (not the name hash),
    /// so manifest/MOF providers are reached under their real control GUID.
    #[test]
    fn resolve_auto_uses_registered_guid() {
        let expected = Guid::from_u128(0x1111_2222_3333_4444_5555_6666_7777_8888);
        let map = registered("MyProvider", expected, ProviderSchemaSource::Manifest);
        let cfg = name_provider("MyProvider", None);
        let guid = resolve_provider_guid_with(&cfg, lookup_in(&map)).expect("resolves");
        assert_eq!(guid.0.to_bytes(), expected.to_bytes());
        assert_eq!(
            guid.1,
            ProviderGuidResolution::Registered(ProviderSchemaSource::Manifest)
        );
    }

    /// Scenario: An automatic (omitted-kind) name provider is absent from the
    /// registered database.
    /// Guarantees: Resolution falls back to the EventSource/TraceLogging name
    /// hash so self-describing providers are still reachable.
    #[test]
    fn resolve_auto_falls_back_to_hash() {
        let map = HashMap::new(); // empty DB
        let cfg = name_provider("MyProvider", None);
        let guid = resolve_provider_guid_with(&cfg, lookup_in(&map)).expect("resolves");
        assert_eq!(
            guid.0.to_bytes(),
            guid_from_provider_name("MyProvider").to_bytes()
        );
        assert_eq!(guid.1, ProviderGuidResolution::NameHash);
    }

    /// Scenario: A `tracelogging` name provider is configured while a matching
    /// entry also exists in the registered database.
    /// Guarantees: Resolution ignores the database and always hashes the name,
    /// so the explicit kind is honored even when a same-named manifest provider
    /// exists.
    #[test]
    fn resolve_tracelogging_kind_always_hashes() {
        let cfg = name_provider("MyProvider", Some(ProviderKind::Tracelogging));
        let guid = resolve_provider_guid_with(&cfg, |_| {
            unreachable!("tracelogging kind must not consult the registered database")
        })
        .expect("resolves");
        assert_eq!(
            guid.0.to_bytes(),
            guid_from_provider_name("MyProvider").to_bytes()
        );
        assert_eq!(guid.1, ProviderGuidResolution::NameHash);
    }

    /// Scenario: A `manifest` name provider is not registered in the database.
    /// Guarantees: Resolution errors instead of silently hashing, so a
    /// misconfigured manifest provider is surfaced rather than subscribed under
    /// a wrong (hashed) GUID.
    #[test]
    fn resolve_manifest_kind_errors_when_unregistered() {
        let map = HashMap::new(); // empty DB
        let cfg = name_provider("MyProvider", Some(ProviderKind::Manifest));
        let msg = match resolve_provider_guid_with(&cfg, lookup_in(&map)) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("expected an error for an unregistered manifest provider"),
        };
        assert!(
            msg.contains("kind 'manifest'") && msg.contains("MyProvider"),
            "unexpected error: {msg}"
        );
    }

    /// Scenario: A `manifest` name provider is present in the registered
    /// database.
    /// Guarantees: Resolution returns the registered control GUID, so the
    /// explicit manifest kind reaches manifest/MOF providers by their real GUID.
    #[test]
    fn resolve_manifest_kind_uses_registered_guid() {
        let expected = Guid::from_u128(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef);
        let map = registered("MyProvider", expected, ProviderSchemaSource::Manifest);
        let cfg = name_provider("MyProvider", Some(ProviderKind::Manifest));
        let guid = resolve_provider_guid_with(&cfg, lookup_in(&map)).expect("resolves");
        assert_eq!(guid.0.to_bytes(), expected.to_bytes());
        assert_eq!(
            guid.1,
            ProviderGuidResolution::Registered(ProviderSchemaSource::Manifest)
        );
    }

    /// Scenario: A provider name resolves to a registered classic MOF/WMI
    /// provider.
    /// Guarantees: Resolution preserves the provider schema source instead of
    /// collapsing it with manifests, so later validation can reject `event_ids`
    /// for providers where ETW cannot apply additional filters.
    #[test]
    fn resolve_registered_provider_preserves_wmi_schema_source() {
        let expected = Guid::from_u128(0x1111_2222_3333_4444_5555_6666_7777_8888);
        let map = registered("ClassicProvider", expected, ProviderSchemaSource::Wmi);
        let cfg = name_provider("ClassicProvider", None);
        let guid = resolve_provider_guid_with(&cfg, lookup_in(&map)).expect("resolves");
        assert_eq!(guid.0.to_bytes(), expected.to_bytes());
        assert_eq!(
            guid.1,
            ProviderGuidResolution::Registered(ProviderSchemaSource::Wmi)
        );
    }

    /// Scenario: An automatic (omitted-kind) name provider is resolved while the
    /// registered provider database cannot be enumerated (the `lookup` returns
    /// `Err`, as it would when `TdhEnumerateProviders` fails).
    /// Guarantees: Resolution falls back to the EventSource/TraceLogging name
    /// hash rather than propagating the error, so TraceLogging providers still
    /// resolve when the OS lookup is unavailable.
    #[test]
    fn resolve_auto_falls_back_to_hash_on_enumeration_error() {
        let cfg = name_provider("MyProvider", None);
        let guid =
            resolve_provider_guid_with(&cfg, |_| Err(tdh_enumerate_error("simulated failure")))
                .expect("auto must not error when enumeration fails");
        assert_eq!(
            guid.0.to_bytes(),
            guid_from_provider_name("MyProvider").to_bytes(),
            "auto must hash-fall-back when the provider database cannot be enumerated"
        );
        assert_eq!(guid.1, ProviderGuidResolution::NameHash);
    }

    /// Scenario: A `manifest` name provider is resolved while the registered
    /// provider database cannot be enumerated (the `lookup` returns `Err`).
    /// Guarantees: Resolution propagates the enumeration error instead of
    /// hashing, so a manifest provider is never silently subscribed under a
    /// wrong (hashed) GUID when the database is unavailable.
    #[test]
    fn resolve_manifest_kind_propagates_enumeration_error() {
        let cfg = name_provider("MyProvider", Some(ProviderKind::Manifest));
        let msg = match resolve_provider_guid_with(&cfg, |_| {
            Err(tdh_enumerate_error("simulated failure"))
        }) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("manifest must surface enumeration failure"),
        };
        assert!(msg.contains("simulated failure"), "unexpected error: {msg}");
    }

    /// Drives [`collect_wanted_providers`] from an in-memory provider list,
    /// recording how many entries were visited so tests can assert early-break
    /// behavior. Honors the visitor's `ControlFlow::Break` exactly as the live
    /// `for_each_registered_provider` does.
    fn drive<'a>(
        entries: &'a [(&'a str, Guid, ProviderSchemaSource)],
        visited: &'a Cell<usize>,
    ) -> impl FnOnce(
        &mut dyn FnMut(&str, RegisteredProvider) -> ControlFlow<()>,
    ) -> Result<(), String>
    + 'a {
        move |visit| {
            for (name, guid, schema_source) in entries {
                visited.set(visited.get() + 1);
                let provider = RegisteredProvider {
                    guid: *guid,
                    schema_source: *schema_source,
                };
                if visit(name, provider).is_break() {
                    break;
                }
            }
            Ok(())
        }
    }

    /// Scenario: The configured name set is a subset of the registered database
    /// and the wanted name appears before the end of the enumeration.
    /// Guarantees: `collect_wanted_providers` stops as soon as every wanted name
    /// is found, so a small configured set never scans the whole provider list.
    #[test]
    fn collect_wanted_providers_breaks_early_once_all_found() {
        let g = |n: u128| Guid::from_u128(n);
        let entries = [
            ("Alpha", g(1), ProviderSchemaSource::Manifest),
            ("Beta", g(2), ProviderSchemaSource::Wmi),
            ("Gamma", g(3), ProviderSchemaSource::Manifest),
        ];
        let wanted: HashSet<String> = ["alpha".to_string()].into_iter().collect();
        let visited = Cell::new(0);
        let lookup =
            collect_wanted_providers(&wanted, drive(&entries, &visited)).expect("enumerates");
        assert_eq!(lookup.len(), 1);
        assert!(lookup.contains_key("alpha"));
        assert_eq!(
            visited.get(),
            1,
            "enumeration must stop after the only wanted name is found"
        );
    }

    /// Scenario: Multiple names are wanted and the last one sits at the end of
    /// the database.
    /// Guarantees: Only the wanted names are retained (unwanted ones are
    /// skipped, not materialized), and enumeration continues until the final
    /// wanted name is found.
    #[test]
    fn collect_wanted_providers_retains_only_wanted_names() {
        let g = |n: u128| Guid::from_u128(n);
        let entries = [
            ("Alpha", g(1), ProviderSchemaSource::Manifest),
            ("Beta", g(2), ProviderSchemaSource::Wmi),
            ("Gamma", g(3), ProviderSchemaSource::Manifest),
        ];
        let wanted: HashSet<String> = ["alpha".to_string(), "gamma".to_string()]
            .into_iter()
            .collect();
        let visited = Cell::new(0);
        let lookup =
            collect_wanted_providers(&wanted, drive(&entries, &visited)).expect("enumerates");
        assert_eq!(lookup.len(), 2);
        assert!(lookup.contains_key("alpha") && lookup.contains_key("gamma"));
        assert!(
            !lookup.contains_key("beta"),
            "unwanted names must not be retained"
        );
        assert_eq!(visited.get(), 3, "must scan through the last wanted name");
    }

    /// Scenario: The database reports two entries with the same (case-folded)
    /// name.
    /// Guarantees: The first entry wins and enumeration stops once the wanted
    /// name is satisfied, matching `for_each_registered_provider`'s documented
    /// first-in-enumeration-order semantics.
    #[test]
    fn collect_wanted_providers_keeps_first_duplicate() {
        let first = Guid::from_u128(0x1111_1111_1111_1111_1111_1111_1111_1111);
        let second = Guid::from_u128(0x2222_2222_2222_2222_2222_2222_2222_2222);
        let entries = [
            ("Dup", first, ProviderSchemaSource::Manifest),
            ("dup", second, ProviderSchemaSource::Wmi),
        ];
        let wanted: HashSet<String> = ["dup".to_string()].into_iter().collect();
        let visited = Cell::new(0);
        let lookup =
            collect_wanted_providers(&wanted, drive(&entries, &visited)).expect("enumerates");
        assert_eq!(lookup["dup"].guid.to_bytes(), first.to_bytes());
        assert_eq!(visited.get(), 1, "first match satisfies the wanted set");
    }

    /// Scenario: A GUID-only provider appears in the registered-provider
    /// database after an unrelated entry.
    /// Guarantees: Its registered name is retained by GUID and enumeration
    /// stops as soon as the requested GUID is found.
    #[test]
    fn collect_provider_lookup_discovers_guid_name() {
        let wanted_guid = Guid::from_u128(2);
        let entries = [
            (
                "Unrelated",
                Guid::from_u128(1),
                ProviderSchemaSource::Manifest,
            ),
            (
                "Registered.By.Guid",
                wanted_guid,
                ProviderSchemaSource::Manifest,
            ),
            ("After", Guid::from_u128(3), ProviderSchemaSource::Wmi),
        ];
        let wanted_guids = [CanonicalGuid::from(wanted_guid)].into_iter().collect();
        let visited = Cell::new(0);
        let lookup =
            collect_provider_lookup(&HashSet::new(), &wanted_guids, drive(&entries, &visited))
                .expect("enumerates");

        assert_eq!(
            lookup.names_by_guid.get(&CanonicalGuid::from(wanted_guid)),
            Some(&"Registered.By.Guid".to_string())
        );
        assert_eq!(visited.get(), 2);
    }

    /// Scenario: A GUID-only subscription identifies the registered Windows
    /// kernel-process provider in the real TDH provider database.
    /// Guarantees: Startup enumeration discovers its registered name without
    /// a configured name, an event-metadata lookup, or an elevated ETW session.
    #[test]
    fn registered_guid_name_discovery_uses_windows_provider_database() {
        let provider = ProviderConfig {
            name: None,
            guid: Some("22fb2cd6-0e7b-422b-a0c7-2fad1fd0e716".to_string()),
            kind: None,
            level: TraceLevel::default(),
            keywords: None,
            event_ids: None,
            enable_in_containers: false,
        };
        let wanted_guids =
            wanted_lookup_guids(std::slice::from_ref(&provider)).expect("valid GUID");
        let lookup = collect_provider_lookup(&HashSet::new(), &wanted_guids, |visit| {
            for_each_registered_provider(visit)
        });
        assert!(
            lookup.is_ok(),
            "Windows provider database enumeration must succeed"
        );
        let guid =
            parse_guid(provider.guid.as_deref().expect("GUID configured")).expect("valid GUID");
        assert_eq!(
            resolve_provider_name(&provider, guid, &lookup).as_deref(),
            Some("Microsoft-Windows-Kernel-Process")
        );
    }

    /// Scenario: A configured provider name differs from the registered name
    /// associated with the same GUID.
    /// Guarantees: The configured name takes precedence in the startup fallback.
    #[test]
    fn resolve_provider_name_prefers_configured_name() {
        let guid = Guid::from_u128(1);
        let provider = name_provider("Configured.Name", Some(ProviderKind::Tracelogging));
        let mut lookup = ProviderLookup::default();
        let _ = lookup
            .names_by_guid
            .insert(CanonicalGuid::from(guid), "Registered.Name".to_string());

        assert_eq!(
            resolve_provider_name(&provider, guid, &Ok(lookup)).as_deref(),
            Some("Configured.Name")
        );
    }

    /// Scenario: Events for one GUID alternate between absent and conflicting
    /// provider names, with and without a name resolved at startup.
    /// Guarantees: Each event uses its own name or the unchanged startup
    /// fallback; a previous event's name is never reused.
    #[test]
    fn provider_name_is_selected_for_each_event() {
        let events = [None, Some("Alpha"), Some("Beta"), None];
        for fallback in [None, Some("Startup")] {
            let names = events.map(|name| event_provider_name(name.map(str::to_owned), fallback));
            assert_eq!(
                names.each_ref().map(|name| name.as_deref()),
                [fallback, Some("Alpha"), Some("Beta"), fallback]
            );
        }
    }

    /// Scenario: Registered-provider enumeration fails for a GUID-only
    /// subscription.
    /// Guarantees: Capture remains valid without a startup fallback name.
    #[test]
    fn resolve_provider_name_omits_guid_name_on_lookup_failure() {
        let guid = Guid::from_u128(1);
        let provider = ProviderConfig {
            name: None,
            guid: Some(CanonicalGuid::from(guid).to_string()),
            kind: None,
            level: TraceLevel::default(),
            keywords: None,
            event_ids: None,
            enable_in_containers: false,
        };

        assert_eq!(
            resolve_provider_name(&provider, guid, &Err("simulated failure".to_string())),
            None
        );
    }

    /// Scenario: The enumeration driver itself fails (as a live
    /// `TdhEnumerateProviders` call could).
    /// Guarantees: `collect_wanted_providers` surfaces the underlying source
    /// message verbatim so the caller can wrap it via `tdh_enumerate_error`.
    #[test]
    fn collect_wanted_providers_surfaces_enumeration_failure() {
        let wanted: HashSet<String> = ["alpha".to_string()].into_iter().collect();
        // Map the `Ok` map to `()` so `expect_err` does not require
        // `RegisteredProvider: Debug` (which `one_collect` does not implement).
        let msg =
            collect_wanted_providers(&wanted, |_| Result::<(), &str>::Err("simulated failure"))
                .map(|_| ())
                .expect_err("driver failure must propagate");
        assert_eq!(msg, "simulated failure");
    }

    /// Scenario: A mixed provider list contains guid, tracelogging, automatic,
    /// and manifest entries.
    /// Guarantees: Only automatic (omitted-kind) and `manifest` names are
    /// collected for the OS lookup, lowercased; `guid` and `tracelogging`
    /// providers contribute nothing, so they never drive an enumeration.
    #[test]
    fn wanted_lookup_names_selects_only_db_backed_kinds() {
        let providers = vec![
            ProviderConfig {
                name: None,
                guid: Some("22fb2cd6-0e7b-422b-a0c7-2fad1fd0e716".to_string()),
                kind: None,
                level: TraceLevel::default(),
                keywords: None,
                event_ids: None,
                enable_in_containers: false,
            },
            name_provider("AutoName", None),
            name_provider("ManifestName", Some(ProviderKind::Manifest)),
            name_provider("TraceLoggingName", Some(ProviderKind::Tracelogging)),
        ];
        let wanted = wanted_lookup_names(&providers);
        assert_eq!(wanted.len(), 2);
        assert!(wanted.contains("autoname"));
        assert!(wanted.contains("manifestname"));
        assert!(!wanted.contains("traceloggingname"));
    }

    // -- Field value interpretation --

    #[test]
    fn interpret_signed_integers() {
        assert_eq!(
            interpret_field_value("s8", &[0xFF]),
            EtwAttributeValue::Int(-1)
        );
        assert_eq!(
            interpret_field_value("s16", &(-2i16).to_ne_bytes()),
            EtwAttributeValue::Int(-2)
        );
        assert_eq!(
            interpret_field_value("int", &(-3i32).to_ne_bytes()),
            EtwAttributeValue::Int(-3)
        );
        assert_eq!(
            interpret_field_value("long", &(-4i64).to_ne_bytes()),
            EtwAttributeValue::Int(-4)
        );
    }

    #[test]
    fn interpret_unsigned_integers() {
        assert_eq!(
            interpret_field_value("u8", &[200]),
            EtwAttributeValue::Int(200)
        );
        assert_eq!(
            interpret_field_value("unsigned short", &40000u16.to_ne_bytes()),
            EtwAttributeValue::Int(40000)
        );
        assert_eq!(
            interpret_field_value("u32", &1234u32.to_ne_bytes()),
            EtwAttributeValue::Int(1234)
        );
        // u64 above i64::MAX saturates to i64::MAX.
        assert_eq!(
            interpret_field_value("unsigned long", &u64::MAX.to_ne_bytes()),
            EtwAttributeValue::Int(i64::MAX)
        );
    }

    #[test]
    fn interpret_boolean() {
        assert_eq!(
            interpret_field_value("boolean", &[0]),
            EtwAttributeValue::Bool(false)
        );
        assert_eq!(
            interpret_field_value("boolean", &[1]),
            EtwAttributeValue::Bool(true)
        );
        // 4-byte Win32 BOOL form.
        assert_eq!(
            interpret_field_value("bool", &0u32.to_ne_bytes()),
            EtwAttributeValue::Bool(false)
        );
        assert_eq!(
            interpret_field_value("bool", &1u32.to_ne_bytes()),
            EtwAttributeValue::Bool(true)
        );
    }

    #[test]
    fn interpret_floating_point() {
        assert_eq!(
            interpret_field_value("float", &1.5f32.to_ne_bytes()),
            EtwAttributeValue::Double(1.5)
        );
        assert_eq!(
            interpret_field_value("double", &2.5f64.to_ne_bytes()),
            EtwAttributeValue::Double(2.5)
        );
    }

    #[test]
    fn interpret_strings() {
        assert_eq!(
            interpret_field_value("string", b"hello\0"),
            EtwAttributeValue::Str("hello".to_string())
        );
        assert_eq!(
            interpret_field_value("counted_string", b"world"),
            EtwAttributeValue::Str("world".to_string())
        );
        // UTF-16LE "Hi" with NUL terminator.
        let wide: Vec<u8> = "Hi\0".encode_utf16().flat_map(u16::to_ne_bytes).collect();
        assert_eq!(
            interpret_field_value("wstring", &wide),
            EtwAttributeValue::Str("Hi".to_string())
        );
    }

    #[test]
    fn interpret_pointer() {
        // 32-bit pointer.
        assert_eq!(
            interpret_field_value("pointer", &0x1234_5678u32.to_ne_bytes()),
            EtwAttributeValue::Int(0x1234_5678)
        );
        // 64-bit pointer above i64::MAX saturates to i64::MAX.
        assert_eq!(
            interpret_field_value("pointer", &u64::MAX.to_ne_bytes()),
            EtwAttributeValue::Int(i64::MAX)
        );
    }

    #[test]
    fn interpret_filetime_converts_to_unix_nanos() {
        // The FILETIME epoch tick count itself maps to Unix epoch (0 ns).
        assert_eq!(
            interpret_field_value("filetime", &FILETIME_TICKS_TO_UNIX_EPOCH.to_ne_bytes()),
            EtwAttributeValue::Int(0)
        );
        // One second (10,000,000 ticks) past the Unix epoch -> 1e9 ns.
        let one_sec_after = FILETIME_TICKS_TO_UNIX_EPOCH + 10_000_000;
        assert_eq!(
            interpret_field_value("filetime", &one_sec_after.to_ne_bytes()),
            EtwAttributeValue::Int(1_000_000_000)
        );
    }

    /// Scenario: A `guid` payload field holds the 16 in-memory bytes of
    /// `fb66daf4-b995-48fe-b7da-1a7d724a3036` (Data1/Data2/Data3
    /// little-endian), the exact bytes of a correlation ID that was previously
    /// emitted as the undashed hex string `f4da66fb95b9fe48b7da1a7d724a3036`.
    /// Guarantees: The field decodes to a typed `Guid` in display byte order
    /// (Data1/Data2/Data3 byte-swapped, Data4 unchanged), not to raw bytes or
    /// an eagerly formatted string, so the encoder renders exactly the GUID
    /// the producer logged.
    #[test]
    fn interpret_guid_yields_canonical_guid() {
        let incident_bytes = [
            0xf4, 0xda, 0x66, 0xfb, 0x95, 0xb9, 0xfe, 0x48, 0xb7, 0xda, 0x1a, 0x7d, 0x72, 0x4a,
            0x30, 0x36,
        ];
        // Display order is the big-endian bytes of the GUID read as one
        // 128-bit number.
        assert_eq!(
            interpret_field_value("guid", &incident_bytes),
            EtwAttributeValue::Guid(CanonicalGuid(
                0xfb66daf4_b995_48fe_b7da_1a7d724a3036_u128.to_be_bytes()
            ))
        );
    }

    #[test]
    fn interpret_opaque_types_fall_back_to_bytes() {
        // A GUID that is not 16 bytes, systemtime, binary, and the decoder's
        // "unsupported" sentinel are preserved as raw bytes (rendered as hex
        // downstream) rather than silently dropped.
        let data = vec![0xDE, 0xAD, 0xBE, 0xEF];
        for type_name in ["guid", "systemtime", "binary", "unsupported"] {
            assert_eq!(
                interpret_field_value(type_name, &data),
                EtwAttributeValue::Bytes(data.clone()),
                "type_name={type_name} should fall back to Bytes"
            );
        }
    }

    #[test]
    fn interpret_empty_payload_is_empty_string() {
        assert_eq!(
            interpret_field_value("u32", &[]),
            EtwAttributeValue::Str(String::new())
        );
    }

    #[test]
    fn interpret_length_mismatch_falls_back_to_bytes() {
        // A "u32" with the wrong length must not panic; it falls through to
        // the opaque Bytes path instead of the fixed-width integer arm.
        let data = vec![1, 2, 3];
        assert_eq!(
            interpret_field_value("u32", &data),
            EtwAttributeValue::Bytes(data)
        );
    }

    // -- Trace level mapping --------------------------

    #[test]
    fn trace_level_mapping() {
        assert_eq!(
            trace_level_to_etw(&TraceLevel::Critical),
            etw::LEVEL_CRITICAL
        );
        assert_eq!(trace_level_to_etw(&TraceLevel::Error), etw::LEVEL_ERROR);
        assert_eq!(trace_level_to_etw(&TraceLevel::Warning), etw::LEVEL_WARNING);
        assert_eq!(
            trace_level_to_etw(&TraceLevel::Information),
            etw::LEVEL_INFORMATION
        );
        assert_eq!(trace_level_to_etw(&TraceLevel::Verbose), etw::LEVEL_VERBOSE);
    }

    // -- Single-pass field extraction -----------------

    /// Builds an all-fixed-size `u32` schema with the given field names.
    fn u32_schema(names: &[&str]) -> one_collect::event::EventFormat {
        use one_collect::event::{EventField, EventFormat, LocationType};
        let mut format = EventFormat::new();
        for (i, name) in names.iter().enumerate() {
            format.add_field(EventField::new(
                (*name).to_string(),
                "u32".to_string(),
                LocationType::Static,
                i * 4,
                4,
            ));
        }
        format
    }

    #[test]
    fn extract_decodes_all_fixed_fields_in_order() {
        // A single forward pass yields every field, in schema order, with its
        // interpreted value.
        let format = u32_schema(&["a", "b"]);
        let mut data = Vec::new();
        data.extend_from_slice(&1u32.to_ne_bytes());
        data.extend_from_slice(&2u32.to_ne_bytes());

        let fields = extract_decoded_fields(&format, &data);

        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].name, "a");
        assert_eq!(fields[0].value, EtwAttributeValue::Int(1));
        assert_eq!(fields[1].name, "b");
        assert_eq!(fields[1].value, EtwAttributeValue::Int(2));
    }

    #[test]
    fn extract_is_deterministic_across_calls() {
        // The extraction owns no per-schema state, so repeated calls on the
        // same schema and payload produce identical output.
        let format = u32_schema(&["x"]);
        let data = 9u32.to_ne_bytes();

        let first = extract_decoded_fields(&format, &data);
        let second = extract_decoded_fields(&format, &data);

        assert_eq!(first, second);
        assert_eq!(first[0].value, EtwAttributeValue::Int(9));
    }

    #[test]
    fn extract_handles_variable_length_prefix() {
        // A leading NUL-terminated string shifts the fixed field that follows;
        // the single pass carries the running offset so the trailing u64 is
        // read from the correct position.
        use one_collect::event::{EventField, EventFormat, LocationType};

        let mut format = EventFormat::new();
        format.add_field(EventField::new(
            "s".to_string(),
            "string".to_string(),
            LocationType::StaticString,
            0,
            0,
        ));
        format.add_field(EventField::new(
            "n".to_string(),
            "u64".to_string(),
            LocationType::Static,
            0,
            8,
        ));

        let mut data = Vec::new();
        data.extend_from_slice(b"hello\0");
        data.extend_from_slice(&123u64.to_ne_bytes());

        let fields = extract_decoded_fields(&format, &data);

        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].name, "s");
        assert_eq!(fields[0].value, EtwAttributeValue::Str("hello".to_string()));
        assert_eq!(fields[1].name, "n");
        assert_eq!(fields[1].value, EtwAttributeValue::Int(123));
    }

    /// Scenario: An EventSource `byte[]` argument, which one_collect's in-band
    /// manifest path describes as a `binary` field with a u32 length prefix,
    /// sits between two fixed-size fields.
    /// Guarantees: The length prefix is consumed rather than surfaced, the
    /// bytes become `EtwAttributeValue::Bytes`, and the field after them stays
    /// aligned.
    #[test]
    fn extract_handles_eventsource_byte_array() {
        use one_collect::event::{EventField, EventFormat, LocationType};

        let mut format = EventFormat::new();
        format.add_field(EventField::new(
            "before".to_string(),
            "s32".to_string(),
            LocationType::Static,
            0,
            4,
        ));
        format.add_field(EventField::new(
            "data".to_string(),
            "binary".to_string(),
            LocationType::StaticLenPrefix32Array,
            4,
            0,
        ));
        format.add_field(EventField::new(
            "after".to_string(),
            "s32".to_string(),
            LocationType::Static,
            0,
            4,
        ));

        let mut data = Vec::new();
        data.extend_from_slice(&7i32.to_le_bytes());
        data.extend_from_slice(&3u32.to_le_bytes());
        data.extend_from_slice(&[0xAA, 0xBB, 0xCC]);
        data.extend_from_slice(&9i32.to_le_bytes());

        let fields = extract_decoded_fields(&format, &data);

        assert_eq!(fields.len(), 3);
        assert_eq!(fields[0].value, EtwAttributeValue::Int(7));
        assert_eq!(
            fields[1].value,
            EtwAttributeValue::Bytes(vec![0xAA, 0xBB, 0xCC])
        );
        assert_eq!(fields[2].value, EtwAttributeValue::Int(9));
    }

    /// Builds a schema from `(name, type_name, location, offset, size)` rows.
    fn schema(
        rows: &[(&str, &str, one_collect::event::LocationType, usize, usize)],
    ) -> one_collect::event::EventFormat {
        use one_collect::event::{EventField, EventFormat};

        let mut format = EventFormat::new();
        for (name, type_name, location, offset, size) in rows {
            format.add_field(EventField::new(
                (*name).to_string(),
                (*type_name).to_string(),
                *location,
                *offset,
                *size,
            ));
        }
        format
    }

    /// Scenario: An EventSource event has an empty string, a zero-length
    /// `byte[]`, a field one_collect does not support, then a number and a
    /// string. one_collect gives the last three size-0 `Static` slots.
    /// Guarantees: The unsupported field and both fields after it are omitted
    /// rather than emitted as empty values, while the fields before it,
    /// including the two empty ones, are kept.
    #[test]
    fn extract_omits_unsupported_field_and_fields_after_it() {
        use one_collect::event::LocationType;

        let format = schema(&[
            ("before", "s32", LocationType::Static, 0, 4),
            (
                "empty_text",
                "wstring",
                LocationType::StaticUTF16String,
                4,
                0,
            ),
            (
                "empty_blob",
                "binary",
                LocationType::StaticLenPrefix32Array,
                0,
                0,
            ),
            ("items", "unsupported", LocationType::Static, 0, 0),
            ("after", "u32", LocationType::Static, 0, 0),
            ("tail", "wstring", LocationType::Static, 0, 0),
        ]);
        let mut data = 7i32.to_le_bytes().to_vec();
        data.extend_from_slice(&[0, 0]); // empty_text: terminator only
        data.extend_from_slice(&0u32.to_le_bytes()); // empty_blob: length prefix
        data.extend_from_slice(&[0xAA; 12]); // items
        data.extend_from_slice(&42u32.to_le_bytes()); // after

        let fields = extract_decoded_fields(&format, &data);

        let values: Vec<_> = fields.iter().map(|f| (f.name.as_str(), &f.value)).collect();
        assert_eq!(
            values,
            [
                ("before", &EtwAttributeValue::Int(7)),
                ("empty_text", &EtwAttributeValue::Str(String::new())),
                ("empty_blob", &EtwAttributeValue::Bytes(Vec::new())),
            ]
        );
    }

    /// Scenario: An event from a provider registered with Windows has
    /// variable-length binary data followed by a number and a string.
    /// one_collect gives the binary field a size-0 `Static` slot but leaves the
    /// layout of the later fields unchanged.
    /// Guarantees: The later fields are omitted along with the binary field,
    /// even though nothing in their own layout marks them as unreadable.
    #[test]
    fn extract_omits_fields_after_variable_length_binary() {
        use one_collect::event::LocationType;

        let format = schema(&[
            ("AddressLength", "u32", LocationType::Static, 0, 4),
            ("Address", "binary", LocationType::Static, 4, 0),
            ("Status", "u32", LocationType::Static, 0, 4),
            ("Message", "wstring", LocationType::StaticUTF16String, 0, 0),
        ]);
        let mut data = 4u32.to_le_bytes().to_vec();
        data.extend_from_slice(&[127, 0, 0, 1]); // Address
        data.extend_from_slice(&5u32.to_le_bytes()); // Status
        data.extend("ok\0".encode_utf16().flat_map(u16::to_le_bytes)); // Message

        let fields = extract_decoded_fields(&format, &data);

        let values: Vec<_> = fields.iter().map(|f| (f.name.as_str(), &f.value)).collect();
        assert_eq!(values, [("AddressLength", &EtwAttributeValue::Int(4))]);
    }

    /// Scenario: A payload ends before a fixed-size number that is followed by
    /// a string.
    /// Guarantees: Both fields are omitted rather than emitted as empty
    /// strings, and the field that was present is kept.
    #[test]
    fn extract_omits_fields_past_the_end_of_a_short_payload() {
        use one_collect::event::LocationType;

        let format = schema(&[
            ("before", "u32", LocationType::Static, 0, 4),
            ("after", "u32", LocationType::Static, 4, 4),
            ("tail", "wstring", LocationType::StaticUTF16String, 8, 0),
        ]);

        let fields = extract_decoded_fields(&format, &7u32.to_le_bytes());

        let values: Vec<_> = fields.iter().map(|f| (f.name.as_str(), &f.value)).collect();
        assert_eq!(values, [("before", &EtwAttributeValue::Int(7))]);
    }

    // -- Trace-stats poller edge cases --------------

    #[test]
    fn trace_stats_first_poll_after_start_publishes_full_sample() {
        let telemetry = SessionWideMetrics::default();
        let mut baselines = PollerBaselines::default();

        publish_trace_stats_delta(
            &telemetry,
            &mut baselines,
            TraceStatsSnapshot {
                events_lost: 7,
                real_time_buffers_lost: 3,
                log_buffers_lost: 2,
                buffers_written: 11,
            },
        );

        assert_eq!(telemetry.kernel_events_lost.load(Ordering::Relaxed), 7);
        assert_eq!(
            telemetry
                .kernel_real_time_buffers_lost
                .load(Ordering::Relaxed),
            3
        );
        assert_eq!(telemetry.kernel_log_buffers_lost.load(Ordering::Relaxed), 2);
        assert_eq!(telemetry.kernel_buffers_written.load(Ordering::Relaxed), 11);
    }

    #[test]
    fn trace_stats_query_failure_then_recovery_is_one_shot() {
        let mut baselines = PollerBaselines::default();

        // First failure should log.
        assert!(baselines.on_query_failed());
        // Repeated failures should be suppressed.
        assert!(!baselines.on_query_failed());
        // First success after failure should log recovery.
        assert!(baselines.on_query_recovered());
        // Repeated successes should be suppressed.
        assert!(!baselines.on_query_recovered());
    }

    #[test]
    fn trace_stats_poller_loop_stops_and_joins() {
        let handle_slot = Arc::new(AtomicU64::new(77));
        let telemetry = Arc::new(SessionWideMetrics::default());
        let poll_stop = Arc::new(AtomicBool::new(false));
        let query_calls = Arc::new(AtomicU64::new(0));

        let query_calls_clone = Arc::clone(&query_calls);
        let poller = std::thread::spawn({
            let handle_slot = Arc::clone(&handle_slot);
            let telemetry = Arc::clone(&telemetry);
            let poll_stop = Arc::clone(&poll_stop);
            move || {
                run_trace_stats_poller_loop(
                    handle_slot,
                    telemetry,
                    poll_stop,
                    Duration::from_millis(5),
                    "test-session",
                    |handle| {
                        let _ = query_calls_clone.fetch_add(1, Ordering::Relaxed);
                        Ok(TraceStatsSnapshot {
                            events_lost: handle,
                            real_time_buffers_lost: 0,
                            log_buffers_lost: 0,
                            buffers_written: 0,
                        })
                    },
                )
            }
        });

        std::thread::sleep(Duration::from_millis(25));
        poll_stop.store(true, Ordering::Relaxed);

        poller.join().expect("poller thread should join cleanly");
        assert!(
            query_calls.load(Ordering::Relaxed) > 0,
            "poller should have executed at least one query before stop",
        );
    }
}
