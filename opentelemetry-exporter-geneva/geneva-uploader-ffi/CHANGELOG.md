# Changelog

## Unreleased

## [0.10.1] - 2026-12-30

### Changed

- Update `geneva-uploader` to 0.10.1 to limit each log or span upload to
  31 distinct schemas. The C API is unchanged.

## [0.10.0] - 2026-12-04

### Changed

- Update `geneva-uploader` to 0.10.0. The C API is unchanged.

## [0.9.0] - 2026-10-27

### Changed

- Update `geneva-uploader` to 0.9.0.
- Update `opentelemetry-proto` to 0.33.1.

## [0.8.1] - 2026-10-05

### Changed

- Update `geneva-uploader` to 0.8.1.

## [0.8.0] - 2026-09-22

### Changed

- Update `geneva-uploader` to 0.8.0 and `opentelemetry-proto` to 0.33.

## [0.7.1] - 2026-09-07

### Changed
- Update `geneva-uploader` to 0.7.1.

## [0.7.0] - 2026-09-03

### Changed
- Update `geneva-uploader`, `otel-arrow-dfe-pdata`, and
  `otel-arrow-dfe-pdata-views` to 0.7.0, 0.54.1, and 0.54.1 respectively.

## [0.6.0] - 2026-09-03

### Added
- Forwarded `tls-native` (default) and `tls-rustls` feature flags from `geneva-uploader`. Build with `--no-default-features --features tls-rustls` to use the pure-Rust TLS backend (required for FIPS / OpenSSL-free deployments that install a custom `rustls::crypto::CryptoProvider`).
- Forwarded the opt-in `certificate-auth` feature from `geneva-uploader`.
- Attribute-based event/table-name routing for logs and spans exposed over the C ABI. `GenevaConfig` gained `logs_default_event_name`, `logs_event_name_mapping`, `spans_default_event_name`, and `spans_event_name_mapping` fields (appended after `obo_map`). The `GenevaLogsEventNameMapping` / `GenevaSpansEventNameMapping` structs describe a `routing_key_kind` (+ optional `routing_key_name`) and a source→destination `entries` table. A null mapping pointer disables routing; a non-null mapping is fully validated (routing-kind/name consistency, non-null entries with `count > 0`, non-blank routing-key names and source values).

### Changed
- Bump opentelemetry-proto version to 0.32.
- Replace the Git-pinned `otap-df-pdata` and `otap-df-pdata-views`
  dependencies with the published `otel-arrow-dfe-pdata` and
  `otel-arrow-dfe-pdata-views` 0.53.0 crates.

## [0.5.0] - 2026-04-13

### Changed
- `geneva_upload_batch_sync` now takes two additional optional out-parameters: `out_http_status` (`uint16_t*`) and `out_retry_after_secs` (`int64_t*`). Callers should use these to implement retry logic based on the HTTP status code and server-requested backoff delay.
- Bump geneva-uploader version to 0.5.0

## [0.4.0] - 2025-11-12

### Changed
- Bump geneva-uploader version to 0.4.0

## [0.3.0] - 2025-10-17

### Added
- Error message parameters to FFI functions for better diagnostics

## [0.2.0] - 2025-09-24

### Added
- FFI bindings for spans upload functionality

### Changed
- Bump opentelemetry-proto version to 0.31
- Bump prost version to 0.14

## [0.1.0] - 2025-08-18

### Added
- Initial release of geneva-uploader-ffi
