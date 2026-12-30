# Changelog

## Unreleased

## [0.10.1] - 2026-12-30

### Changed

- Update `geneva-uploader` to 0.10.1 to limit each log or span upload to
  31 distinct schemas.

## [0.10.0] - 2026-12-04

### Changed

- Update `geneva-uploader` to 0.10.0. When constructing `GenevaClientConfig`,
  set `identity_components: Vec::new()` to preserve the previous upload identity.

## [0.9.0] - 2026-10-27

### Changed

- Update `geneva-uploader` to 0.9.0.
- Update OpenTelemetry dependencies to 0.33.1.

## [0.8.1] - 2026-10-02

### Changed

- Update `geneva-uploader` to 0.8.1.

## [0.8.0] - 2026-09-22

### Changed

- Update OpenTelemetry dependencies to 0.33 and `geneva-uploader` to 0.8.0. Applications using the exporter must upgrade their OpenTelemetry API and SDK dependencies to 0.33.

## [0.7.1] - 2026-09-07

### Changed
- Update `geneva-uploader` to 0.7.1.

## [0.7.0] - 2026-09-03

### Changed
- Update `geneva-uploader` to 0.7.0 and `otel-arrow-dfe-pdata-views` to 0.54.1.

## [0.6.0] - 2026-09-03

### Added
- Forwarded `tls-native` (default) and `tls-rustls` feature flags from `geneva-uploader`. Build with `--no-default-features --features tls-rustls` to use the pure-Rust TLS backend (required for FIPS / OpenSSL-free deployments that install a custom `rustls::crypto::CryptoProvider`).
- Forwarded the opt-in `certificate-auth` feature from `geneva-uploader`.

### Changed
- Bump opentelemetry, opentelemetry_sdk, and opentelemetry-proto versions to 0.32.
- Replace the Git-pinned `otap-df-pdata-views` dependency with the published
  `otel-arrow-dfe-pdata-views` 0.53.0 crate.

## [0.5.0] - 2026-04-13

### Changed
- Bump geneva-uploader version to 0.5.0

## [0.4.0] - 2025-11-12

### Changed
- Bump geneva-uploader version to 0.4.0

## [0.3.0] - 2025-10-17

### Changed
- Bump geneva-uploader version to 0.3.0

## [0.2.0] - 2025-09-24

### Added
- Spans upload functionality

### Changed
- Bump opentelemetry and opentelemetry_sdk versions to 0.31
- Bump opentelemetry-proto version to 0.31

## [0.1.0] - 2025-08-18

### Added
- Initial release of opentelemetry-exporter-geneva
