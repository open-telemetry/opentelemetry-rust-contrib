# Changelog

## Unreleased

### Added

- **Breaking:** Add `LogsConfig::row_layout` to choose how log records become
  Geneva rows. `LogsRowLayout::CommonSchema`, the default, keeps the current
  columns. `LogsRowLayout::Attributes` writes only a `TIMESTAMP` column (the log
  record's `Timestamp`, else its `ObservedTimestamp`) followed by the log
  record attributes: no Common Schema, `Tenant`/`Role`/`RoleInstance`, resource
  or instrumentation scope columns, matching the columns the Geneva Monitoring
  Agent writes. `LogsConfig` now implements `Default`, so
  existing struct literals can add `..Default::default()`.

## [0.10.0] - 2026-12-04

### Added

- **Breaking:** Add `GenevaClientConfig::identity_components`, additional
  identity components appended in order after `Tenant`/`Role`/`RoleInstance`
  to the upload's source identity and the blob metadata, as `/Name=Value`.
  Geneva exposes each component as a scoping field, matching the extra
  `<IdentityComponent>`s of the Geneva Monitoring Agent. `GenevaClient::new`
  rejects empty names, `/`, `=`, or control characters in a name or value,
  repeated names, and the names `Tenant`, `Role`, `RoleInstance`, `namespace`,
  `eventVersion`, `tenant`, `role`, `roleinstance`, `d`, `h`, `m`, `s`, `p`,
  and `i`. Names are compared case-sensitively, as Geneva does. Set it to
  `Vec::new()` to keep the previous behavior.

## [0.9.0] - 2026-10-27

### Added

- **Breaking:** Add external Entra token providers for GCS authentication
  through `GcsTokenProvider` and `AuthMethod::ExternalToken`. `AuthMethod` is
  now non-exhaustive so future authentication modes can be added compatibly.
  Applications can own identity selection, acquisition, caching, and refresh
  while the uploader continues to manage the GCS exchange and Geneva ingestion
  credentials.

### Changed

- Update `opentelemetry-proto` to 0.33.1.
- Update reqwest to 0.13 and use its renamed TLS features. Ordinary rustls clients now use the platform certificate verifier; rustls certificate authentication continues to load native roots explicitly and use the caller-installed crypto provider.

## [0.8.1] - 2026-10-02

### Fixed

- Name log and span Bond schemas `MdsContainer`, instead of `telemetry.OtlpLogRecord` and `telemetry.OtlpSpanRecord`. Geneva On Behalf Of (OBO) processing prefixes every field with any other struct name, so OBO resource logs could not resolve top-level fields such as `category`, and Azure Monitor delivered them nested and unrouted.

## [0.8.0] - 2026-09-22

### Changed

- Update `opentelemetry-proto` to 0.33. Applications passing OTLP protobuf types to the uploader must use the same version.

## [0.7.1] - 2026-09-07

### Fixed
- Emit compatible Common Schema metadata for OTLP logs and spans, including `env_ver=4.0`, event-based `env_name`, uppercase `TIMESTAMP`, canonical log severity field casing, and a default Part B log name.
- Include OTLP resource and instrumentation-scope attributes in log payloads. Log-record attributes take precedence over scope attributes, which take precedence over resource attributes, while fixed Common Schema fields remain authoritative. Resource `service.name` and `service.instance.id` remain represented by `Role` and `RoleInstance` without redundant dynamic columns.

## [0.7.0] - 2026-09-03

### Changed
- Update `otel-arrow-dfe-pdata` and `otel-arrow-dfe-pdata-views` to 0.54.1.

## [0.6.0] - 2026-09-03

### Added
- New `tls-rustls` feature flag enables a pure-Rust TLS backend as an alternative to the default `tls-native` (native-tls / OpenSSL) backend. The two flags are additive (so `--all-features` builds compile cleanly); if both are enabled simultaneously, `tls-rustls` takes precedence at runtime. No built-in crypto provider (e.g. ring) is compiled in; consumers **must** install a `rustls::crypto::CryptoProvider` (e.g. `rustls-symcrypt`) at process start. The uploader returns a clear error if no provider is found.
- New opt-in `certificate-auth` feature enables PKCS#12 client certificate authentication. With `tls-rustls`, legacy PBES1, RC2, and DES-encrypted keystores are not supported.
- Attribute-based event/table-name routing for logs and spans. `LogsConfig` and `TracesConfig` gained an optional `event_name_mapping` field (`LogsEventNameMapping` / `SpanEventNameMapping`) that routes each record to a destination event/table based on a `routing_key` (logs: event name, resource/scope/log-record attribute; spans: resource/scope/span attribute; plus the reserved `scope.name` / `scope.version` keys) and a source→destination `events` map. Unmapped source values fall back to the configured default event name; entries with an empty destination pass the source value through unchanged. Records/spans are split into one encoded batch per resolved destination. Invalid mappings (empty `events`, blank source keys, or a blank attribute routing-key name) are rejected by `GenevaClient::new`.
- Agent-fed credential source: `GenevaClient::with_agent_fed_source` builds an uploader that pulls a host-provisioned GIG token and routing snapshot (endpoint and account-group-to-moniker map) from an `AgentFedCredentialSource` on each upload, skipping the GCS config-service handshake. New public API: `AgentFedCredentialSource`, `AgentFedCredential`, `AgentFedCredentialFuture`.
- Native multi-moniker routing. `AccountRouting` defines one required default logical account group and optional exact final-event-name overrides. Encoded batches carry their resolved logical group, and uploads resolve that group through the current GCS snapshot to the corresponding primary physical moniker.

### Fixed
- Corrected a misleading startup log message: when `logs.default_event_name` is set without an `event_name_mapping`, `GenevaClient::new` now logs `Configured logs event name routing [default_event_name=...]` instead of `Logs config not initialized; using default values for log events`. The default was always applied correctly; only the log line was wrong. This makes the logs message symmetric with the equivalent spans message.
- Resolve every GCS logical account group to exactly one primary physical
  moniker instead of inspecting physical moniker names for `diag` or depending
  on response ordering. Empty group sets and zero or multiple primaries fail
  explicitly.

### Changed
- Certificate authentication is disabled by default. Enable `certificate-auth` explicitly, or use managed identity, workload identity, or agent-fed authentication.
- Minimize GIG ingestion bearer-token memory remanence by storing resolved
  credentials in zeroizing secret containers and backing sensitive
  `Authorization` headers with application-owned memory that is zeroized when
  released.
- **Breaking:** `GenevaClientConfig.account_group` was replaced by required
  `account_routing: AccountRouting`. The C `GenevaConfig.account_group` is now
  required and `account_group_mapping` supplies optional final-event-name
  overrides.
- Bump opentelemetry-proto version to 0.32.
- Replace the Git-pinned `otap-df-pdata` and `otap-df-pdata-views`
  dependencies with the published `otel-arrow-dfe-pdata` and
  `otel-arrow-dfe-pdata-views` 0.53.0 crates.
- `GenevaClientConfig` now applies signal-specific defaults consistently on emitted batches: when `logs.default_event_name` / `spans.default_event_name` is set, encoded batches use that value as `event_name`; when unset, they fall back to `Log` and `Span` respectively.
- **Breaking:** `GenevaClientConfig.logs` and `.spans` changed from `LogsConfig` / `TracesConfig` to `Option<LogsConfig>` / `Option<TracesConfig>`. Pass `None` to use the default `Log` / `Span` table names.

## [0.5.0] - 2026-04-13

### Changed

- `GenevaClient::upload_batch` now returns `Result<(), UploadError>` instead of `Result<(), String>`. The new `UploadError` enum exposes the HTTP status code, parsed `Retry-After` duration, and error category so callers can implement retry strategies without string parsing.
- Replaced `md5` crate with RustCrypto `md-5` crate
- Bump version to 0.5.0

## [0.4.0] - 2025-11-12

### Changed
- Updated `azure_core` dependency from 0.27.0 to 0.29.0
- Updated `azure_identity` dependency from 0.27.0 to 0.29.0

## [0.3.0] - 2025-10-17

### Changed
- Minor internal updates

## [0.2.0] - 2025-09-24

### Added
- HTTP/1.1 upload support with keep-alive connections
- Support for Span upload

### Changed
- Bump opentelemetry-proto version to 0.31

## [0.1.0] - 2025-08-18

### Added
- Initial release of geneva-uploader
