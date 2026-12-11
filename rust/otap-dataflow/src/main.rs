// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Create and run a multi-core pipeline

use clap::Parser;
use otel_arrow_dfe_config::config_provider::{
    ConfigFormat, RemoteConfigOptions, redact_config_source, resolve_config_with_options,
};
use otel_arrow_dfe_config::engine::OtelDataflowSpec;
use otel_arrow_dfe_config::policy::{CoreAllocation, CoreRange};
use otel_arrow_dfe_config::settings::telemetry::logs::LogLevel;
// Keep these side-effect imports so the crates are linked and their `linkme`
// distributed-slice registrations (contrib nodes and extensions) are visible
// in `OTAP_PIPELINE_FACTORY` at runtime.
use otel_arrow_dfe_contrib_extensions as _;
use otel_arrow_dfe_contrib_nodes as _;
use otel_arrow_dfe_controller::startup;
use otel_arrow_dfe_controller::{BuildInfo, Controller, ControllerRunOptions};
// This item import also links the crate so its `linkme` registrations are visible.
use otel_arrow_dfe_core_nodes::exporters::console_exporter::claim_structured_stdout;
// Development nodes are omitted from builds that disable `dev-tools`.
#[cfg(feature = "dev-tools")]
use otel_arrow_dfe_dev_nodes as _;
use otel_arrow_dfe_otap::OTAP_PIPELINE_FACTORY;
use otel_arrow_dfe_telemetry::self_tracing::LogContext;
use otel_arrow_dfe_telemetry::tracing_init::ProviderSetup;
use otel_arrow_dfe_telemetry::{TracingSetup, otel_warn};
use std::num::{NonZeroU64, NonZeroUsize};
// Keep this side-effect import so the experimental wasm-host crate is linked
// and its `linkme` distributed-slice registration (the `wasm_processor`
// factory) is visible in `OTAP_PIPELINE_FACTORY` at runtime. Off by default;
// only present when the `wasm` cargo feature is enabled.
#[cfg(feature = "wasm")]
use otel_arrow_dfe_wasm_host as _;

/// Project license text (Apache-2.0), embedded at compile time.
const LICENSE_TEXT: &str = include_str!("../LICENSE");

/// Third-party notices, embedded at compile time from the repository root.
const THIRD_PARTY_NOTICES: &str = include_str!("../../../THIRD_PARTY_NOTICES.txt");

fn memory_allocator_name() -> &'static str {
    if cfg!(feature = "mimalloc") {
        "mimalloc"
    } else if cfg!(all(feature = "jemalloc", not(windows))) {
        "jemalloc"
    } else {
        "system"
    }
}

// -----------------------------------------------------------------------------
// Feature guard: jemalloc + mimalloc + dhat-heap any two together should fail.
// -----------------------------------------------------------------------------
#[cfg(all(
    not(any(test, doc)),
    not(clippy),
    any(
        all(feature = "dhat-heap", feature = "mimalloc"),
        all(feature = "dhat-heap", feature = "jemalloc"),
        all(feature = "jemalloc", feature = "mimalloc"),
    )
))]
compile_error!(
    "Allocator features are mutually exclusive. Enable only one allocator: `dhat-heap`, `mimalloc`, `jemalloc`. \
    Example: \
        (mimalloc): cargo build --release --no-default-features --features mimalloc. \
        (jemalloc): cargo build --release --no-default-features --features jemalloc. \
        (dhat): cargo build --profile profiling --no-default-features --features dhat-heap."
);

#[cfg(feature = "dhat-heap")]
use {
    dhat::Profiler,
    std::sync::{LazyLock, Mutex},
};

#[cfg(all(windows, not(feature = "dhat-heap"), feature = "mimalloc"))]
use mimalloc::MiMalloc;

#[cfg(all(not(windows), not(feature = "dhat-heap"), feature = "jemalloc"))]
use tikv_jemallocator::Jemalloc;

// -----------------------------------------------------------------------------
// Global allocator selection.
// -----------------------------------------------------------------------------
cfg_select! {
    // dhat (profiling) -- wins everywhere when enabled
    all(not(tarpaulin_include), feature = "dhat-heap") => {
        #[global_allocator]
        static GLOBAL: dhat::Alloc = dhat::Alloc;
        static DHAT_PROFILER: LazyLock<Mutex<Option<Profiler>>> = LazyLock::new(|| Mutex::new(None));

        fn dhat_start() {
                let mut profiler = DHAT_PROFILER.lock().unwrap();
                *profiler = Some(dhat::Profiler::new_heap());
        }

        fn dhat_finish() {
                let mut profiler = DHAT_PROFILER.lock().unwrap();
                let _ = profiler.take();
        }
    }

    // Windows default: mimalloc
    all(windows, feature = "mimalloc") => {
        #[global_allocator]
        static GLOBAL: MiMalloc = MiMalloc;
    }

    // Linux default: jemalloc
    all(not(windows), feature = "jemalloc") => {
        #[global_allocator]
        static GLOBAL: Jemalloc = Jemalloc;
    }

    _ => {}
}

// Crypto provider features are mutually exclusive.
// The `not(any(test, doc))` and `not(clippy)` guards mirror the jemalloc/mimalloc
// pattern so that `cargo test --all-features` (used in CI) does not fail.
// When all features are enabled (e.g. --all-features), crypto.rs uses a
// priority order (ring > aws-lc > openssl > symcrypt) so the binary still works.
#[cfg(all(not(any(test, doc)), not(clippy)))]
const _: () = {
    // Turn features into 0/1 at compile time.
    const SYMCRYPT: u8 = if cfg!(feature = "crypto-symcrypt") {
        1
    } else {
        0
    };
    const OPENSSL: u8 = if cfg!(feature = "crypto-openssl") {
        1
    } else {
        0
    };
    const AWS_LC: u8 = if cfg!(feature = "crypto-aws-lc") {
        1
    } else {
        0
    };
    const RING: u8 = if cfg!(feature = "crypto-ring") { 1 } else { 0 };

    const COUNT: u8 = SYMCRYPT + OPENSSL + AWS_LC + RING;

    // Exactly one should be enabled (or change to `> 1` if "zero is allowed").
    if COUNT > 1 {
        panic!(
            "Crypto provider features are mutually exclusive. \
             Enable exactly one of: crypto-symcrypt, crypto-openssl, crypto-aws-lc, crypto-ring. \
             Use --no-default-features to disable the default crypto provider, then enable exactly one."
        );
    }
};

#[cfg(all(
    feature = "crypto-symcrypt",
    not(any(target_os = "linux", target_os = "windows")),
    not(any(test, doc)),
    not(clippy)
))]
compile_error!(
    "Feature `crypto-symcrypt` is only supported on Linux and Windows targets. \
     Use a different crypto provider on this platform (e.g., crypto-ring)."
);

#[derive(Parser, Debug)]
#[command(
    author,
    version,
    about,
    long_about = None,
    after_help = startup::system_info(&OTAP_PIPELINE_FACTORY, memory_allocator_name()),
    after_long_help = concat!(
        "EXAMPLES:\n",
        "  ", env!("CARGO_BIN_NAME"), " --config file:/etc/config.yaml\n",
        "  ", env!("CARGO_BIN_NAME"), " --config env:MY_CONFIG_VAR\n",
        "  ", env!("CARGO_BIN_NAME"), " --config https://config.example.com/pipeline.yaml\n",
        "  ", env!("CARGO_BIN_NAME"), " --config /path/to/config.yaml\n",
    )
)]
struct Args {
    /// Configuration URI (file:/path, env:VAR, yaml:content, http://host/path, https://host/path, or bare path).
    /// If omitted, config.yaml in the current directory is tried.
    #[arg(short = 'c', long, value_name = "URI")]
    config: Option<String>,

    /// Maximum HTTP(S) fetch attempts (default: unlimited; one with --validate-and-exit).
    #[arg(long, value_name = "COUNT")]
    config_max_attempts: Option<NonZeroU64>,

    /// Maximum HTTP(S) configuration response size in bytes.
    #[arg(long, value_name = "BYTES", default_value_t = NonZeroUsize::new(RemoteConfigOptions::default().max_bytes).expect("default limit is nonzero"))]
    config_max_bytes: NonZeroUsize,

    /// Number of cores to use (0 for all available cores)
    #[arg(long, conflicts_with = "core_id_range")]
    num_cores: Option<usize>,

    /// Inclusive range of CPU core IDs to pin threads to (e.g. "0-3", "0..3,5", "0..=3,6-7")
    #[arg(long, value_name = "START..END", value_parser = parse_core_id_allocation, conflicts_with = "num_cores")]
    core_id_range: Option<CoreAllocation>,

    /// Address to bind the HTTP admin server to (e.g., "127.0.0.1:8080", "0.0.0.0:8080")
    #[arg(long)]
    http_admin_bind: Option<String>,

    /// Validate the provided configuration and exit without starting the engine.
    ///
    /// Checks performed:
    /// - Configuration file parsing (YAML/JSON schema)
    /// - Structural validation (version, policies, connections, node references)
    /// - Component existence (every node URN maps to a registered component in this binary)
    /// - Component-specific config validation (when supported by the component)
    /// - Controller extension existence and extension-specific config validation
    #[arg(long)]
    validate_and_exit: bool,

    /// Print the project license (Apache-2.0) and third-party notices, then exit.
    #[arg(long)]
    license: bool,
}

impl Args {
    fn remote_config_options(&self) -> RemoteConfigOptions {
        RemoteConfigOptions {
            max_attempts: self.config_max_attempts.map_or(
                if self.validate_and_exit { 1 } else { u64::MAX },
                NonZeroU64::get,
            ),
            max_bytes: self.config_max_bytes.get(),
        }
    }
}

fn parse_core_id_allocation(s: &str) -> Result<CoreAllocation, String> {
    // Accept format (EBNF):
    //  S -> digit | CoreRange | S,",",S
    //  CoreRange -> digit,"..",digit | digit,"..=",digit | digit,"-",digit
    //  digit -> [0-9]+
    Ok(CoreAllocation::core_set(
        s.split(',')
            .map(|part| {
                part.trim()
                    .parse::<usize>()
                    // A single ID is a range with the same start and end.
                    .map(|n| CoreRange { start: n, end: n })
                    .or_else(|_| parse_core_id_range(part))
            })
            .collect::<Result<Vec<CoreRange>, String>>()?,
    ))
}

fn parse_core_id_range(s: &str) -> Result<CoreRange, String> {
    // Accept formats: "a..=b", "a..b", "a-b"
    let normalized = s.replace("..=", "-").replace("..", "-");
    let mut parts: std::str::Split<'_, char> = normalized.split('-');
    let start: usize = parts
        .next()
        .ok_or_else(|| "missing start of core id range".to_string())?
        .trim()
        .parse::<usize>()
        .map_err(|_| "invalid start (expected unsigned integer)".to_string())?;
    let end = parts
        .next()
        .ok_or_else(|| "missing end of core id range".to_string())?
        .trim()
        .parse::<usize>()
        .map_err(|_| "invalid end (expected unsigned integer)".to_string())?;
    if parts.next().is_some() {
        return Err("unexpected extra data after end of range".to_string());
    }
    Ok(CoreRange { start, end })
}

fn validate_engine_config_for_startup(
    engine_cfg: &OtelDataflowSpec,
    run_options: &ControllerRunOptions,
) -> Result<(), Box<dyn std::error::Error>> {
    Controller::new(&OTAP_PIPELINE_FACTORY).validate_engine_components(engine_cfg)?;
    startup::validate_controller_extensions(engine_cfg, &run_options.extensions)?;
    _ = OTAP_PIPELINE_FACTORY.compile_initial_context(&engine_cfg.resolve())?;
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(all(not(tarpaulin_include), feature = "dhat-heap"))]
    {
        dhat_start();
    }

    // Install the rustls crypto provider selected by the crypto-* feature flag.
    // This must happen before any TLS connections (reqwest, tonic, etc.).
    otel_arrow_dfe_otap::crypto::install_crypto_provider()
        .map_err(|e| format!("Failed to install rustls crypto provider: {e}"))?;

    let args = Args::parse();
    let config_options = args.remote_config_options();
    let Args {
        config,
        config_max_attempts: _,
        config_max_bytes: _,
        num_cores,
        core_id_range,
        http_admin_bind,
        validate_and_exit,
        license,
    } = args;

    if license {
        println!("{LICENSE_TEXT}");
        println!("\n--- Third-Party Notices ---\n");
        println!("{THIRD_PARTY_NOTICES}");
        std::process::exit(0);
    }

    // Emitted before the stdout claim is known, so it cannot use stdout: a
    // record_json run must not find prose ahead of its first record.
    eprintln!(
        "{}",
        startup::system_info(&OTAP_PIPELINE_FACTORY, memory_allocator_name())
    );

    // Resolution precedes controller telemetry setup; keep its subscriber scoped
    // so the controller can still install its configured logging providers.
    let config_logging = TracingSetup::new(
        ProviderSetup::ConsoleDirect,
        LogLevel::try_from("warn".to_string())?,
        LogContext::new,
    );
    let resolved = config_logging.with_subscriber(|| {
        resolve_config_with_options(
            config.as_deref(),
            config_options,
            Some(&|error| {
                otel_warn!(
                    "config.fetch.retry",
                    error = %error,
                    message = "Remote configuration fetch failed; retrying with exponential backoff"
                );
            }),
        )
    })?;
    let mut engine_cfg = match resolved.format {
        ConfigFormat::Json => OtelDataflowSpec::from_json(&resolved.content)?,
        ConfigFormat::Yaml => OtelDataflowSpec::from_yaml(&resolved.content)?,
    };
    startup::apply_cli_overrides(&mut engine_cfg, num_cores, core_id_range, http_admin_bind);

    let run_options = ControllerRunOptions {
        build_info: BuildInfo {
            service_name: Some(env!("CARGO_BIN_NAME").to_string()),
            service_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        },
        handle_os_signals: true,
        ..Default::default()
    };
    validate_engine_config_for_startup(&engine_cfg, &run_options)?;

    if validate_and_exit {
        println!(
            "Configuration '{}' is valid.",
            redact_config_source(&resolved.source)
        );
        std::process::exit(0);
    }

    // Applied to the accepted configuration before any pipeline starts, so a
    // `pretty` console exporter never reaches a stdout that carries records.
    claim_structured_stdout(&engine_cfg);

    let controller = Controller::new(&OTAP_PIPELINE_FACTORY);
    let result = controller.run_forever_with_options(engine_cfg, run_options);
    #[cfg(all(not(tarpaulin_include), feature = "dhat-heap"))]
    {
        dhat_finish();
    }

    // This process owns the console writers, so it stops them before reporting the
    // final status: the controller only drains, because another run may follow it.
    startup::shutdown_console_and_exit(&result)
}

#[cfg(all(
    test,
    target_os = "linux",
    feature = "experimental-filelog",
    any(feature = "topic", feature = "core-nodes")
))]
mod filelog_validate_topic;

#[cfg(test)]
mod tests {
    use super::*;

    /// Scenario: startup and validation parse remote-source limits with or without overrides.
    /// Guarantees: validation defaults to one attempt, startup keeps retries, and overrides reach resolution.
    #[test]
    fn remote_config_cli_limits() {
        let startup = Args::try_parse_from(["df_engine"]).unwrap();
        assert_eq!(startup.remote_config_options().max_attempts, u64::MAX);
        assert_eq!(startup.remote_config_options().max_bytes, 5 * 1024 * 1024);
        let validation = Args::try_parse_from(["df_engine", "--validate-and-exit"]).unwrap();
        assert_eq!(validation.remote_config_options().max_attempts, 1);
        for validate in [false, true] {
            let mut args = vec![
                "df_engine",
                "--config-max-attempts",
                "3",
                "--config-max-bytes",
                "1024",
            ];
            if validate {
                args.push("--validate-and-exit");
            }
            let options = Args::try_parse_from(args).unwrap().remote_config_options();
            assert_eq!(options.max_attempts, 3);
            assert_eq!(options.max_bytes, 1024);
        }
    }

    /// Scenario: a caller supplies zero, a negative number, or malformed remote limits.
    /// Guarantees: invalid retry and size limits fail argument parsing before any fetch.
    #[test]
    fn remote_config_cli_rejects_invalid_limits() {
        for flag in ["--config-max-attempts", "--config-max-bytes"] {
            for value in ["0", "-1", "invalid"] {
                assert!(Args::try_parse_from(["df_engine", flag, value]).is_err());
            }
        }
    }

    #[test]
    fn parse_core_range_ok() {
        assert_eq!(
            parse_core_id_range("0..=4"),
            Ok(CoreRange { start: 0, end: 4 })
        );
        assert_eq!(
            parse_core_id_range("0..4"),
            Ok(CoreRange { start: 0, end: 4 })
        );
        assert_eq!(
            parse_core_id_range("0-4"),
            Ok(CoreRange { start: 0, end: 4 })
        );
    }

    #[test]
    fn parse_core_allocation_ok() {
        assert_eq!(
            parse_core_id_allocation("0..=4,5,6-7"),
            Ok(CoreAllocation::core_set(vec![
                CoreRange { start: 0, end: 4 },
                CoreRange { start: 5, end: 5 },
                CoreRange { start: 6, end: 7 }
            ]))
        );
        assert_eq!(
            parse_core_id_allocation("0..4"),
            Ok(CoreAllocation::core_set(vec![CoreRange {
                start: 0,
                end: 4
            }]))
        );
    }

    #[test]
    fn parse_core_range_errors() {
        assert_eq!(
            parse_core_id_range(""),
            Err("invalid start (expected unsigned integer)".to_string())
        );
        assert_eq!(
            parse_core_id_range("a..4"),
            Err("invalid start (expected unsigned integer)".to_string())
        );
        assert_eq!(
            parse_core_id_range("-1..4"),
            Err("invalid start (expected unsigned integer)".to_string())
        );
        assert_eq!(
            parse_core_id_range("1.."),
            Err("invalid end (expected unsigned integer)".to_string())
        );
        assert_eq!(
            parse_core_id_range("1..a"),
            Err("invalid end (expected unsigned integer)".to_string())
        );
        assert_eq!(
            parse_core_id_range("1..2a"),
            Err("invalid end (expected unsigned integer)".to_string())
        );
    }

    #[test]
    fn parse_validate_and_exit_flag() {
        let args = Args::parse_from([
            "df_engine",
            "--config",
            "config.yaml",
            "--validate-and-exit",
        ]);
        assert!(args.validate_and_exit);
        assert_eq!(args.config.as_deref(), Some("config.yaml"));
    }

    /// Scenario: regular pipelines inherit competing requests for the remaining CPUs from root and group policies.
    /// Guarantees: validation-only rejects that conflict, but accepts a CLI override that replaces the root request.
    #[cfg(any(feature = "core-nodes", feature = "core-receivers", feature = "otlp"))]
    #[test]
    fn cpu_pool_validate_and_exit_checks_effective_allocations_after_overrides() {
        let mut config = OtelDataflowSpec::from_yaml(
            r#"
version: otel_dataflow/v1
policies:
  resources:
    core_allocation: {type: core_count, count: 0}
groups:
  dedicated:
    pipelines:
      first: &pipeline
        nodes:
          input:
            type: receiver:otlp
            config: {protocols: {grpc: {listening_addr: "127.0.0.1:0"}}}
          output: {type: exporter:console, config: {}}
        connections: [{from: input, to: output}]
  shared:
    policies:
      resources:
        core_allocation: {type: core_set, pool: auto}
    pipelines: {second: *pipeline}
"#,
        )
        .expect("raw configuration must load before CLI overrides are applied");
        let options = ControllerRunOptions::default();
        let without_override = validate_engine_config_for_startup(&config, &options);
        startup::apply_cli_overrides(&mut config, Some(0), None, None);
        validate_engine_config_for_startup(&config, &options)
            .expect("--num-cores 0 selects shared all_cores, not exclusive core_count 0");

        let error = without_override.expect_err("validation accepted competing remainder requests");
        let message = error.to_string();
        assert!(
            message.contains("core_count") && message.contains("auto"),
            "{message}"
        );
    }

    #[test]
    fn validate_engine_config_for_startup_rejects_invalid_controller_extension_config() {
        let engine_cfg = OtelDataflowSpec::from_yaml(&format!(
            r#"
version: otel_dataflow/v1
engine:
  controller:
    extensions:
      controller_monitor:
        type: "{}"
        config:
          interval: "0s"
groups: {{}}
"#,
            otel_arrow_dfe_controller::CONTROLLER_MONITOR_EXTENSION_URN
        ))
        .expect("config should parse");
        let run_options = ControllerRunOptions::default();

        let err = validate_engine_config_for_startup(&engine_cfg, &run_options)
            .expect_err("validate-and-exit path should reject invalid controller extension config");
        let message = err.to_string();
        assert!(message.contains("Invalid config for controller extension"));
        assert!(message.contains("greater than zero"));
    }

    /// Scenario: validate-and-exit encounters a qualified selector for an unknown composite.
    /// Guarantees: startup validation resolves context bindings and rejects the selector.
    #[test]
    fn validate_engine_config_for_startup_rejects_invalid_qualified_selector() {
        let engine_cfg = OtelDataflowSpec::from_yaml(
            r#"
version: otel_dataflow/v1
engine: {}
groups:
  default:
    pipelines:
      main:
        nodes:
          receiver:
            type: receiver:otlp
            config:
              protocols:
                grpc:
                  listening_addr: "127.0.0.1:4317"
          exporter:
            type: exporter:noop
            config: {}
            header_propagation:
              default:
                selector:
                  type: named
                  named: [missing:workspace_id]
        connections:
          - from: receiver
            to: exporter
"#,
        )
        .expect("config should parse");

        let error =
            validate_engine_config_for_startup(&engine_cfg, &ControllerRunOptions::default())
                .expect_err("validate-and-exit path should resolve qualified selectors");

        assert!(
            error
                .to_string()
                .contains("unknown composite context entry `missing`")
        );
    }

    #[test]
    fn config_is_optional() {
        let args = Args::parse_from(["df_engine", "--validate-and-exit"]);
        assert!(args.config.is_none());
        assert!(args.validate_and_exit);
    }

    /// Scenario: validation encounters a receiver URN absent from the binary inventory.
    /// Guarantees: semantic startup validation rejects the pipeline before runtime construction.
    #[test]
    fn validate_unknown_component_rejected() {
        use otel_arrow_dfe_config::pipeline::PipelineConfig;
        use otel_arrow_dfe_config::{PipelineGroupId, PipelineId};

        let pipeline_group_id: PipelineGroupId = "test_group".into();
        let pipeline_id: PipelineId = "test_pipeline".into();
        let yaml = r#"
nodes:
  receiver:
    type: "urn:fake:receiver:unknown"
    config: {}
  exporter:
    type: exporter:noop
    config: {}
connections:
  - from: receiver
    to: exporter
"#;

        let pipeline_cfg =
            PipelineConfig::from_yaml(pipeline_group_id.clone(), pipeline_id.clone(), yaml)
                .expect("pipeline YAML should parse");

        let err = startup::validate_pipeline_components(
            &pipeline_group_id,
            &pipeline_id,
            &pipeline_cfg,
            &OTAP_PIPELINE_FACTORY,
        )
        .expect_err("semantic component validation should fail");
        assert!(err.to_string().contains("Unknown receiver component"));
    }

    #[test]
    fn parse_license_flag() {
        let args = Args::parse_from(["df_engine", "--license"]);
        assert!(args.license);
    }

    #[test]
    fn license_flag_is_false_by_default() {
        let args = Args::parse_from(["df_engine", "--validate-and-exit"]);
        assert!(!args.license);
    }

    #[test]
    #[allow(clippy::const_is_empty)]
    fn license_text_is_embedded() {
        assert!(
            !LICENSE_TEXT.is_empty(),
            "LICENSE should be embedded at compile time"
        );
        assert!(
            LICENSE_TEXT.contains("Apache License"),
            "LICENSE should contain Apache License text"
        );
    }

    #[test]
    #[allow(clippy::const_is_empty)]
    fn third_party_notices_are_embedded() {
        assert!(
            !THIRD_PARTY_NOTICES.is_empty(),
            "THIRD_PARTY_NOTICES should be embedded at compile time"
        );
    }

    #[test]
    fn args_reject_conflicting_core_allocation_flags() {
        let err = Args::try_parse_from([
            "df_engine",
            "--config",
            "config.yaml",
            "--num-cores",
            "2",
            "--core-id-range",
            "0-3",
        ])
        .expect_err("clap should reject conflicting options");
        let msg = err.to_string();
        assert!(msg.contains("--num-cores"));
        assert!(msg.contains("--core-id-range"));
    }

    #[test]
    fn args_accept_num_cores_and_http_admin_bind() {
        let args = Args::try_parse_from([
            "df_engine",
            "--config",
            "config.yaml",
            "--num-cores",
            "2",
            "--http-admin-bind",
            "0.0.0.0:28080",
        ])
        .expect("args should parse");
        assert_eq!(args.num_cores, Some(2));
        assert!(args.core_id_range.is_none());
        assert_eq!(args.http_admin_bind.as_deref(), Some("0.0.0.0:28080"));
    }

    #[test]
    fn args_accept_core_id_range() {
        let args = Args::try_parse_from([
            "df_engine",
            "--config",
            "config.yaml",
            "--core-id-range",
            "1..=3,7",
        ])
        .expect("args should parse");
        assert_eq!(
            args.core_id_range,
            Some(CoreAllocation::core_set(vec![
                CoreRange { start: 1, end: 3 },
                CoreRange { start: 7, end: 7 }
            ]))
        );
        assert_eq!(args.num_cores, None);
    }
}
