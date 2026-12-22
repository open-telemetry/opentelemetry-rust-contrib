//! Common HTTP attribute helpers.

use std::borrow::Cow;

use http::StatusCode;
use opentelemetry::KeyValue;
use opentelemetry_semantic_conventions as semconv;
use opentelemetry_semantic_conventions::attribute::ERROR_TYPE;

/// Maps common HTTP methods to a `&'static str` so the resulting `KeyValue`
/// stores the method as a static string (no heap allocation, allocation-free
/// `KeyValue::clone()`). Returns `None` for custom/extension methods, which
/// fall back to an owned `String`.
#[inline]
pub(crate) fn method_as_static(m: &http::Method) -> Option<&'static str> {
    match *m {
        http::Method::GET => Some("GET"),
        http::Method::POST => Some("POST"),
        http::Method::PUT => Some("PUT"),
        http::Method::DELETE => Some("DELETE"),
        http::Method::HEAD => Some("HEAD"),
        http::Method::OPTIONS => Some("OPTIONS"),
        http::Method::PATCH => Some("PATCH"),
        http::Method::CONNECT => Some("CONNECT"),
        http::Method::TRACE => Some("TRACE"),
        _ => None,
    }
}

/// Builds the `http.request.method` [`KeyValue`], promoting well-known methods
/// to a `&'static str` for an allocation-free clone in the hot path.
#[inline]
pub(crate) fn method_kv(method: &http::Method) -> KeyValue {
    match method_as_static(method) {
        Some(s) => KeyValue::new(semconv::attribute::HTTP_REQUEST_METHOD, s),
        None => KeyValue::new(
            semconv::attribute::HTTP_REQUEST_METHOD,
            method.as_str().to_owned(),
        ),
    }
}

/// Builds the `url.scheme` [`KeyValue`], promoting the common `http`/`https`
/// schemes to a `&'static str`.
#[inline]
pub(crate) fn url_scheme_kv(uri: &http::Uri) -> KeyValue {
    match uri.scheme_str() {
        Some("http") => KeyValue::new(semconv::attribute::URL_SCHEME, "http"),
        Some("https") => KeyValue::new(semconv::attribute::URL_SCHEME, "https"),
        Some(other) => KeyValue::new(semconv::attribute::URL_SCHEME, other.to_owned()),
        None => KeyValue::new(semconv::attribute::URL_SCHEME, ""),
    }
}

/// Splits an HTTP version into its `network.protocol.name` and
/// `network.protocol.version` values.
///
/// The version is `None` when it is unknown, because the conventions say the
/// attribute SHOULD NOT be set then.
#[inline]
pub(crate) fn split_and_format_protocol_version(
    http_version: http::Version,
) -> (&'static str, Option<&'static str>) {
    let version_str = match http_version {
        http::Version::HTTP_09 => Some("0.9"),
        http::Version::HTTP_10 => Some("1.0"),
        http::Version::HTTP_11 => Some("1.1"),
        http::Version::HTTP_2 => Some("2"),
        http::Version::HTTP_3 => Some("3"),
        _ => None,
    };
    ("http", version_str)
}

/// Builds the `error.type` [`KeyValue`] for a response whose status code the
/// HTTP conventions treat as an error.
///
/// Promotes common 4xx and 5xx codes to a `&'static str` for an
/// allocation-free clone in the hot path, and falls back to an owned `String`
/// for every other status code.
#[inline]
pub(crate) fn error_type_kv(status: http::StatusCode) -> KeyValue {
    // From the semantic convention: once a status code exists and indicates an
    // error, `error.type` should be "the status code number (represented as a
    // string)".
    match status {
        StatusCode::BAD_REQUEST => KeyValue::new(ERROR_TYPE, "400"),
        StatusCode::UNAUTHORIZED => KeyValue::new(ERROR_TYPE, "401"),
        StatusCode::FORBIDDEN => KeyValue::new(ERROR_TYPE, "403"),
        StatusCode::NOT_FOUND => KeyValue::new(ERROR_TYPE, "404"),
        StatusCode::CONFLICT => KeyValue::new(ERROR_TYPE, "409"),
        StatusCode::TOO_MANY_REQUESTS => KeyValue::new(ERROR_TYPE, "429"),
        StatusCode::INTERNAL_SERVER_ERROR => KeyValue::new(ERROR_TYPE, "500"),
        StatusCode::NOT_IMPLEMENTED => KeyValue::new(ERROR_TYPE, "501"),
        StatusCode::BAD_GATEWAY => KeyValue::new(ERROR_TYPE, "502"),
        StatusCode::SERVICE_UNAVAILABLE => KeyValue::new(ERROR_TYPE, "503"),
        StatusCode::GATEWAY_TIMEOUT => KeyValue::new(ERROR_TYPE, "504"),
        StatusCode::HTTP_VERSION_NOT_SUPPORTED => KeyValue::new(ERROR_TYPE, "505"),
        _ => KeyValue::new(ERROR_TYPE, status.as_str().to_owned()),
    }
}

/// Extracts the first entry of an `X-Forwarded-For` or `X-Forwarded-Host`
/// header.
///
/// The conventions ask for the original client and the original host behind
/// all proxies. When a chain of proxies has forwarded the request, the first
/// entry of the header comes from the first proxy, and every following entry
/// was added by a later intermediary. RFC 9110 combines the lines of a
/// repeated header into one list, in order, and ignores empty entries.
fn first_list_entry<'a>(lines: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    lines
        .flat_map(|line| line.split(','))
        .map(str::trim)
        .find(|entry| !entry.is_empty())
}

/// Reads the values of a header as text. A test passes `&[&str]`, an extractor
/// passes the text values of `HeaderMap::get_all`.
fn header_lines<'a, T>(values: impl IntoIterator<Item = &'a T>) -> impl Iterator<Item = &'a str>
where
    T: AsRef<str> + ?Sized + 'a,
{
    values.into_iter().map(AsRef::as_ref)
}

/// Finds the host and port of the original client in the forwarded headers.
///
/// `X-Forwarded-For` wins over `Forwarded`. The port belongs to the same header
/// entry as the host, and an obfuscated `Forwarded` port is not a number, so it
/// gives no port.
pub(crate) fn forwarded_client_node<'a, F, G>(
    forwarded_for: impl IntoIterator<Item = &'a F>,
    forwarded: impl IntoIterator<Item = &'a G>,
) -> Option<(String, Option<u16>)>
where
    F: AsRef<str> + ?Sized + 'a,
    G: AsRef<str> + ?Sized + 'a,
{
    let client_node = |node: &str| {
        let (host, port) = split_host_port(node);
        (!host.is_empty()).then(|| (host.to_owned(), port.and_then(|port| port.parse().ok())))
    };
    first_list_entry(header_lines(forwarded_for))
        .and_then(client_node)
        .or_else(|| {
            first_forwarded_parameter(header_lines(forwarded), "for")
                .and_then(|node| client_node(&node))
        })
}

/// Finds the host and port of the server that the client addressed.
///
/// The conventions take them from the request target when it is in absolute
/// form, and from the `Host` header otherwise. Hyper puts the HTTP/2 and HTTP/3
/// `:authority` pseudo-header into the request target, so the same rule covers
/// all versions. The host of an IPv6 address has no brackets, the same as
/// `client.address`.
pub(crate) fn server_host_port<B>(req: &http::Request<B>) -> Option<(String, Option<u16>)> {
    match req.uri().authority() {
        Some(authority) => authority_host_port(authority),
        None => req
            .headers()
            .get(http::header::HOST)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_host_port),
    }
}

/// Finds the original host and port in the forwarded headers.
///
/// The conventions list the `host` directive of `Forwarded` before
/// `X-Forwarded-Host`, so `Forwarded` wins. A value that is not a valid
/// authority gives nothing, the same as an invalid `Host` header.
pub(crate) fn forwarded_server_host_port<'a, F, G>(
    forwarded: impl IntoIterator<Item = &'a F>,
    forwarded_host: impl IntoIterator<Item = &'a G>,
) -> Option<(String, Option<u16>)>
where
    F: AsRef<str> + ?Sized + 'a,
    G: AsRef<str> + ?Sized + 'a,
{
    first_forwarded_parameter(header_lines(forwarded), "host")
        .and_then(|host| parse_host_port(&host))
        .or_else(|| first_list_entry(header_lines(forwarded_host)).and_then(parse_host_port))
}

fn parse_host_port(value: &str) -> Option<(String, Option<u16>)> {
    authority_host_port(&value.parse::<http::uri::Authority>().ok()?)
}

fn authority_host_port(authority: &http::uri::Authority) -> Option<(String, Option<u16>)> {
    let host = authority.host();
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    (!host.is_empty()).then(|| (host.to_owned(), authority.port_u16()))
}

/// Extracts the value of the first `name` directive from the lines of an
/// RFC 7239 `Forwarded` header.
///
/// A directive such as `for` or `host` can appear several times, one per proxy
/// hop, and the first one describes the original request. The value may be a
/// quoted string, which can escape any character with `\`. The result has no
/// quotes and no escapes. A `for` node name may carry an obfuscated
/// identifier, which the conventions accept as `client.address`.
///
/// RFC 7239 separates the elements of each hop with `,`, separates the pairs
/// of an element with `;`, and treats parameter names case-insensitively. A
/// quoted value can contain both separators. RFC 9110 combines the lines of a
/// repeated header into one list, in order, so a later line can hold the first
/// `name` directive.
fn first_forwarded_parameter<'a>(
    lines: impl Iterator<Item = &'a str>,
    name: &str,
) -> Option<Cow<'a, str>> {
    lines
        .flat_map(|line| split_unquoted(line, b','))
        .flat_map(|element| split_unquoted(element, b';'))
        .find_map(|pair| {
            let (parameter, value) = pair.trim().split_once('=')?;
            if !parameter.eq_ignore_ascii_case(name) {
                return None;
            }
            match value.strip_prefix('"') {
                Some(quoted) => quoted.strip_suffix('"').map(unescape_quoted_pairs),
                None => Some(Cow::Borrowed(value)),
            }
        })
}

/// Removes the `\` of every quoted-pair in the content of a quoted string.
///
/// RFC 9110 lets a quoted string escape any character with `\`, so
/// `"example.com\:8443"` means `example.com:8443`.
fn unescape_quoted_pairs(content: &str) -> Cow<'_, str> {
    if !content.contains('\\') {
        return Cow::Borrowed(content);
    }
    let mut unescaped = String::with_capacity(content.len());
    let mut chars = content.chars();
    while let Some(character) = chars.next() {
        match character {
            '\\' => unescaped.extend(chars.next()),
            _ => unescaped.push(character),
        }
    }
    Cow::Owned(unescaped)
}

/// Splits `value` at every `separator` that is outside a quoted string.
///
/// The separator must be an ASCII byte, so every split lands on a UTF-8
/// character boundary.
fn split_unquoted(value: &str, separator: u8) -> impl Iterator<Item = &str> {
    let mut rest = Some(value);
    std::iter::from_fn(move || {
        let current = rest?;
        let mut quoted = false;
        let mut escaped = false;
        for (index, byte) in current.bytes().enumerate() {
            if escaped {
                escaped = false;
            } else if quoted && byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                quoted = !quoted;
            } else if !quoted && byte == separator {
                rest = Some(&current[index + 1..]);
                return Some(&current[..index]);
            }
        }
        rest = None;
        Some(current)
    })
}

/// Splits a node into its host and port, for example `"192.0.2.43:4711"`,
/// `"[2001:db8::1]:4711"` or `"[2001:db8::1]"`.
///
/// A port after an IPv6 address needs brackets around the address, so a bare
/// IPv6 address such as `"2001:db8::1"` has no port. RFC 7239 also allows an
/// obfuscated port that starts with `_`.
fn split_host_port(node: &str) -> (&str, Option<&str>) {
    let is_port = |port: &str| {
        let digits = !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit());
        let obfuscated = port.len() > 1 && port.starts_with('_');
        digits || obfuscated
    };
    if let Some(bracketed) = node.strip_prefix('[') {
        return match bracketed.split_once(']') {
            Some((host, "")) => (host, None),
            Some((host, rest)) => match rest.strip_prefix(':') {
                Some(port) if is_port(port) => (host, Some(port)),
                _ => (node, None),
            },
            None => (node, None),
        };
    }
    match node.split_once(':') {
        Some((host, port)) if is_port(port) => (host, Some(port)),
        _ => (node, None),
    }
}

/// Query parameter keys whose values the conventions ask instrumentations to
/// redact by default.
///
/// See the note on
/// [`URL_QUERY`](https://opentelemetry.io/docs/specs/semconv/registry/attributes/url/#url-query).
/// The conventions state that the list changes over time, and they ask for a
/// case-sensitive match.
pub(crate) const DEFAULT_SENSITIVE_QUERY_PARAMETERS: &[&str] = &[
    "X-Amz-Signature",
    "X-Amz-Credential",
    "X-Amz-Security-Token",
    "AWSAccessKeyId",
    "Signature",
    "sig",
    "X-Goog-Signature",
];

/// Value that replaces the value of a sensitive query parameter.
const REDACTED: &str = "REDACTED";

/// Replaces the value of every sensitive query parameter with `REDACTED`, and
/// keeps the key.
pub(crate) fn redact_query<'q, S>(query: &'q str, sensitive: &[S]) -> Cow<'q, str>
where
    S: AsRef<str>,
{
    let mut redacted: Option<String> = None;
    // Byte offset up to which `query` has been copied into `redacted`.
    let mut copied = 0;
    // Byte offset of the parameter under inspection.
    let mut pair_start = 0;

    for pair in query.split('&') {
        let key = pair.split('=').next().unwrap_or(pair);

        if sensitive.iter().any(|parameter| parameter.as_ref() == key) {
            let redacted =
                redacted.get_or_insert_with(|| String::with_capacity(query.len() + REDACTED.len()));
            // Everything up to and including the key stays as it arrived.
            redacted.push_str(&query[copied..pair_start + key.len()]);
            redacted.push('=');
            redacted.push_str(REDACTED);
            copied = pair_start + pair.len();
        }

        pair_start += pair.len() + '&'.len_utf8();
    }

    match redacted {
        Some(mut redacted) => {
            redacted.push_str(&query[copied..]);
            Cow::Owned(redacted)
        }
        None => Cow::Borrowed(query),
    }
}

/// Formats `uri` for `url.full`. The user information becomes
/// `REDACTED:REDACTED`, and the query goes through [`redact_query`].
#[cfg(feature = "http-client")]
pub(crate) fn redact_url_full<S>(uri: &http::Uri, sensitive: &[S]) -> String
where
    S: AsRef<str>,
{
    let mut full = String::new();
    if let Some(scheme) = uri.scheme_str() {
        full.push_str(scheme);
        full.push_str("://");
    }
    if let Some(authority) = uri.authority() {
        match authority.as_str().rsplit_once('@') {
            Some((_, host)) => {
                full.push_str("REDACTED:REDACTED@");
                full.push_str(host);
            }
            None => full.push_str(authority.as_str()),
        }
    }
    full.push_str(uri.path());
    if let Some(query) = uri.query() {
        full.push('?');
        full.push_str(&redact_query(query, sensitive));
    }
    full
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_and_format_protocol_version_follows_the_conventions() {
        struct TestCase {
            name: &'static str,
            http_version: http::Version,
            expected: (&'static str, Option<&'static str>),
        }

        let test_cases = [
            TestCase {
                name: "HTTP/0.9",
                http_version: http::Version::HTTP_09,
                expected: ("http", Some("0.9")),
            },
            TestCase {
                name: "HTTP/1.0",
                http_version: http::Version::HTTP_10,
                expected: ("http", Some("1.0")),
            },
            TestCase {
                name: "HTTP/1.1",
                http_version: http::Version::HTTP_11,
                expected: ("http", Some("1.1")),
            },
            TestCase {
                name: "HTTP/2 has no minor version",
                http_version: http::Version::HTTP_2,
                expected: ("http", Some("2")),
            },
            TestCase {
                name: "HTTP/3 has no minor version",
                http_version: http::Version::HTTP_3,
                expected: ("http", Some("3")),
            },
        ];

        for test_case in test_cases {
            assert_eq!(
                split_and_format_protocol_version(test_case.http_version),
                test_case.expected,
                "{}",
                test_case.name
            );
        }
    }

    #[test]
    fn server_host_port_finds_the_addressed_server() {
        struct TestCase {
            name: &'static str,
            target: &'static str,
            host_header: Option<&'static str>,
            expected: Option<(String, Option<u16>)>,
        }

        let test_cases = [
            TestCase {
                name: "a Host header gives host and port",
                target: "/api/users",
                host_header: Some("example.com:8080"),
                expected: Some(("example.com".to_owned(), Some(8080))),
            },
            TestCase {
                name: "a Host header without a port gives no port",
                target: "/api/users",
                host_header: Some("example.com"),
                expected: Some(("example.com".to_owned(), None)),
            },
            TestCase {
                name: "an IPv6 Host header loses its brackets",
                target: "/api/users",
                host_header: Some("[2001:db8::1]:8443"),
                expected: Some(("2001:db8::1".to_owned(), Some(8443))),
            },
            TestCase {
                name: "a request target in absolute form wins over the Host header",
                target: "http://example.com:8080/api/users",
                host_header: Some("proxy.internal"),
                expected: Some(("example.com".to_owned(), Some(8080))),
            },
            TestCase {
                name: "a request target in absolute form is enough without a Host header",
                target: "https://example.com/api/users",
                host_header: None,
                expected: Some(("example.com".to_owned(), None)),
            },
            TestCase {
                name: "an invalid Host header gives nothing",
                target: "/api/users",
                host_header: Some("exa mple.com"),
                expected: None,
            },
            TestCase {
                name: "an empty Host header gives nothing",
                target: "/api/users",
                host_header: Some(""),
                expected: None,
            },
            TestCase {
                name: "no Host header and an origin-form target give nothing",
                target: "/api/users",
                host_header: None,
                expected: None,
            },
        ];

        for test_case in test_cases {
            let mut builder = http::Request::builder().uri(test_case.target);
            if let Some(host) = test_case.host_header {
                builder = builder.header(http::header::HOST, host);
            }
            let request = builder.body(()).unwrap();

            assert_eq!(
                server_host_port(&request),
                test_case.expected,
                "{}",
                test_case.name
            );
        }
    }

    #[test]
    fn forwarded_server_host_port_finds_the_original_host() {
        struct TestCase {
            name: &'static str,
            forwarded: &'static [&'static str],
            forwarded_host: &'static [&'static str],
            expected: Option<(String, Option<u16>)>,
        }

        let test_cases = [
            TestCase {
                name: "a Forwarded host directive gives host and port",
                forwarded: &[r#"for=192.0.2.43;host="example.com:8080";proto=https"#],
                forwarded_host: &[],
                expected: Some(("example.com".to_owned(), Some(8080))),
            },
            TestCase {
                name: "the first Forwarded host directive is the original host",
                forwarded: &["host=example.com, host=proxy.internal"],
                forwarded_host: &[],
                expected: Some(("example.com".to_owned(), None)),
            },
            TestCase {
                name: "a Forwarded host directive name is case-insensitive",
                forwarded: &["Host=example.com"],
                forwarded_host: &[],
                expected: Some(("example.com".to_owned(), None)),
            },
            TestCase {
                name: "a Forwarded IPv6 host loses its brackets",
                forwarded: &[r#"host="[2001:db8::1]:8443""#],
                forwarded_host: &[],
                expected: Some(("2001:db8::1".to_owned(), Some(8443))),
            },
            TestCase {
                name: "a quoted Forwarded host loses its escapes",
                forwarded: &[r#"host="example.com\:8443""#],
                forwarded_host: &[],
                expected: Some(("example.com".to_owned(), Some(8443))),
            },
            TestCase {
                name: "a host directive in a later Forwarded line wins over X-Forwarded-Host",
                forwarded: &["for=192.0.2.43", "host=example.com:8443"],
                forwarded_host: &["example.org"],
                expected: Some(("example.com".to_owned(), Some(8443))),
            },
            TestCase {
                name: "an empty first X-Forwarded-Host line falls through to the next line",
                forwarded: &[],
                forwarded_host: &["", "example.org"],
                expected: Some(("example.org".to_owned(), None)),
            },
            TestCase {
                name: "Forwarded wins over X-Forwarded-Host",
                forwarded: &["host=example.com"],
                forwarded_host: &["example.org"],
                expected: Some(("example.com".to_owned(), None)),
            },
            TestCase {
                name: "a Forwarded header without a host directive falls back to X-Forwarded-Host",
                forwarded: &["for=192.0.2.43"],
                forwarded_host: &["example.org:8443"],
                expected: Some(("example.org".to_owned(), Some(8443))),
            },
            TestCase {
                name: "an invalid Forwarded host falls back to X-Forwarded-Host",
                forwarded: &[r#"host="exa mple.com""#],
                forwarded_host: &["example.org"],
                expected: Some(("example.org".to_owned(), None)),
            },
            TestCase {
                name: "the first X-Forwarded-Host entry is the original host",
                forwarded: &[],
                forwarded_host: &[" example.org , proxy.internal"],
                expected: Some(("example.org".to_owned(), None)),
            },
            TestCase {
                name: "an empty X-Forwarded-Host header gives nothing",
                forwarded: &[],
                forwarded_host: &[""],
                expected: None,
            },
            TestCase {
                name: "no forwarded headers give nothing",
                forwarded: &[],
                forwarded_host: &[],
                expected: None,
            },
        ];

        for test_case in test_cases {
            assert_eq!(
                forwarded_server_host_port(test_case.forwarded, test_case.forwarded_host),
                test_case.expected,
                "{}",
                test_case.name
            );
        }
    }

    #[test]
    fn forwarded_client_node_finds_the_original_client() {
        struct TestCase {
            name: &'static str,
            forwarded_for: &'static [&'static str],
            forwarded: &'static [&'static str],
            expected: Option<(String, Option<u16>)>,
        }

        let test_cases = [
            TestCase {
                name: "the first entry of a forwarded chain is the original client",
                forwarded_for: &["203.0.113.195, 70.41.3.18, 150.172.238.178"],
                forwarded: &[],
                expected: Some(("203.0.113.195".to_owned(), None)),
            },
            TestCase {
                name: "a value with spaces around it is trimmed",
                forwarded_for: &[" 203.0.113.195 , 70.41.3.18"],
                forwarded: &[],
                expected: Some(("203.0.113.195".to_owned(), None)),
            },
            TestCase {
                name: "an empty X-Forwarded-For header falls back to Forwarded",
                forwarded_for: &[""],
                forwarded: &["for=192.0.2.43"],
                expected: Some(("192.0.2.43".to_owned(), None)),
            },
            TestCase {
                name: "X-Forwarded-For wins over Forwarded",
                forwarded_for: &["203.0.113.195"],
                forwarded: &["for=192.0.2.43"],
                expected: Some(("203.0.113.195".to_owned(), None)),
            },
            TestCase {
                name: "an X-Forwarded-For IPv4 entry loses its port",
                forwarded_for: &["203.0.113.195:4711, 70.41.3.18"],
                forwarded: &[],
                expected: Some(("203.0.113.195".to_owned(), Some(4711))),
            },
            TestCase {
                name: "an X-Forwarded-For IPv6 entry loses its brackets and port",
                forwarded_for: &["[2001:db8::1]:4711"],
                forwarded: &[],
                expected: Some(("2001:db8::1".to_owned(), Some(4711))),
            },
            TestCase {
                name: "a bare X-Forwarded-For IPv6 entry is kept whole",
                forwarded_for: &["2001:db8::1, 70.41.3.18"],
                forwarded: &[],
                expected: Some(("2001:db8::1".to_owned(), None)),
            },
            TestCase {
                name: "an X-Forwarded-For entry with only a port is no client",
                forwarded_for: &[":4711"],
                forwarded: &[],
                expected: None,
            },
            TestCase {
                name: "a port above the port range is not a port",
                forwarded_for: &["203.0.113.195:65536"],
                forwarded: &[],
                expected: Some(("203.0.113.195".to_owned(), None)),
            },
            TestCase {
                name: "the first for directive of a Forwarded header is the original client",
                forwarded_for: &[],
                forwarded: &["for=192.0.2.43;by=203.0.113.60, for=198.51.100.17"],
                expected: Some(("192.0.2.43".to_owned(), None)),
            },
            TestCase {
                name: "the first of several Forwarded elements is the original client",
                forwarded_for: &[],
                forwarded: &["for=192.0.2.43, for=198.51.100.17"],
                expected: Some(("192.0.2.43".to_owned(), None)),
            },
            TestCase {
                name: "a Forwarded parameter name is matched case-insensitively",
                forwarded_for: &[],
                forwarded: &["For=192.0.2.43"],
                expected: Some(("192.0.2.43".to_owned(), None)),
            },
            TestCase {
                name: "a for directive after other pairs of the element is found",
                forwarded_for: &[],
                forwarded: &["by=203.0.113.60; for=192.0.2.43"],
                expected: Some(("192.0.2.43".to_owned(), None)),
            },
            TestCase {
                name: "a parameter name that ends with for is not the for directive",
                forwarded_for: &[],
                forwarded: &["xfor=192.0.2.1;for=192.0.2.43"],
                expected: Some(("192.0.2.43".to_owned(), None)),
            },
            TestCase {
                name: "separators inside a quoted value do not end the value",
                forwarded_for: &[],
                forwarded: &["by=\"a,b;c\";for=_hidden, for=198.51.100.17"],
                expected: Some(("_hidden".to_owned(), None)),
            },
            TestCase {
                name: "an unterminated quoted value is no client",
                forwarded_for: &[],
                forwarded: &["for=\"192.0.2.43"],
                expected: None,
            },
            TestCase {
                name: "a quoted Forwarded IPv6 node loses its brackets and port",
                forwarded_for: &[],
                forwarded: &["for=\"[2001:db8::1]:4711\""],
                expected: Some(("2001:db8::1".to_owned(), Some(4711))),
            },
            TestCase {
                name: "a quoted Forwarded IPv6 node without a port loses its brackets",
                forwarded_for: &[],
                forwarded: &["for=\"[2001:db8::1]\""],
                expected: Some(("2001:db8::1".to_owned(), None)),
            },
            TestCase {
                name: "a Forwarded IPv4 node loses its port",
                forwarded_for: &[],
                forwarded: &["for=\"192.0.2.43:4711\""],
                expected: Some(("192.0.2.43".to_owned(), Some(4711))),
            },
            TestCase {
                name: "an obfuscated Forwarded identifier is accepted as an address",
                forwarded_for: &[],
                forwarded: &["for=_hidden"],
                expected: Some(("_hidden".to_owned(), None)),
            },
            TestCase {
                name: "an obfuscated Forwarded port is no port",
                forwarded_for: &[],
                forwarded: &["for=\"_hidden:_port\""],
                expected: Some(("_hidden".to_owned(), None)),
            },
            TestCase {
                name: "a for directive in a later Forwarded line is the client",
                forwarded_for: &[],
                forwarded: &["by=203.0.113.60", "for=192.0.2.43"],
                expected: Some(("192.0.2.43".to_owned(), None)),
            },
            TestCase {
                name: "the first X-Forwarded-For line holds the original client",
                forwarded_for: &["203.0.113.195", "70.41.3.18"],
                forwarded: &[],
                expected: Some(("203.0.113.195".to_owned(), None)),
            },
            TestCase {
                name: "a quoted Forwarded node loses its escapes",
                forwarded_for: &[],
                forwarded: &[r#"for="[2001:db8::1]\:4711""#],
                expected: Some(("2001:db8::1".to_owned(), Some(4711))),
            },
            TestCase {
                name: "a Forwarded header without a for directive is no client",
                forwarded_for: &[],
                forwarded: &["by=203.0.113.60;host=example.com"],
                expected: None,
            },
            TestCase {
                name: "no header at all is no client",
                forwarded_for: &[],
                forwarded: &[],
                expected: None,
            },
        ];

        for test_case in test_cases {
            let result = forwarded_client_node(test_case.forwarded_for, test_case.forwarded);

            assert_eq!(result, test_case.expected, "{}", test_case.name);
        }
    }

    #[test]
    fn redact_query_replaces_sensitive_values() {
        struct TestCase {
            name: &'static str,
            query: &'static str,
            sensitive: &'static [&'static str],
            expected: Cow<'static, str>,
            expected_borrowed: bool,
        }

        let test_cases = [
            TestCase {
                name: "no sensitive parameter borrows the query",
                query: "fields=name&verbose=true",
                sensitive: DEFAULT_SENSITIVE_QUERY_PARAMETERS,
                expected: Cow::Borrowed("fields=name&verbose=true"),
                expected_borrowed: true,
            },
            TestCase {
                name: "empty query",
                query: "",
                sensitive: DEFAULT_SENSITIVE_QUERY_PARAMETERS,
                expected: Cow::Borrowed(""),
                expected_borrowed: true,
            },
            TestCase {
                name: "single sensitive parameter",
                query: "sig=abc123",
                sensitive: DEFAULT_SENSITIVE_QUERY_PARAMETERS,
                expected: Cow::Owned(String::from("sig=REDACTED")),
                expected_borrowed: false,
            },
            TestCase {
                name: "sensitive parameter keeps its position",
                query: "q=OpenTelemetry&sig=abc123",
                sensitive: DEFAULT_SENSITIVE_QUERY_PARAMETERS,
                expected: Cow::Owned(String::from("q=OpenTelemetry&sig=REDACTED")),
                expected_borrowed: false,
            },
            TestCase {
                name: "several sensitive parameters",
                query: "X-Amz-Credential=key&X-Amz-Date=today&X-Amz-Signature=abc",
                sensitive: DEFAULT_SENSITIVE_QUERY_PARAMETERS,
                expected: Cow::Owned(String::from(
                    "X-Amz-Credential=REDACTED&X-Amz-Date=today&X-Amz-Signature=REDACTED",
                )),
                expected_borrowed: false,
            },
            TestCase {
                name: "matching is case sensitive",
                query: "SIG=abc123",
                sensitive: DEFAULT_SENSITIVE_QUERY_PARAMETERS,
                expected: Cow::Borrowed("SIG=abc123"),
                expected_borrowed: true,
            },
            TestCase {
                name: "a key that only contains a sensitive key is kept",
                query: "design=modern",
                sensitive: DEFAULT_SENSITIVE_QUERY_PARAMETERS,
                expected: Cow::Borrowed("design=modern"),
                expected_borrowed: true,
            },
            TestCase {
                name: "sensitive key without a value",
                query: "q=OpenTelemetry&sig",
                sensitive: DEFAULT_SENSITIVE_QUERY_PARAMETERS,
                expected: Cow::Owned(String::from("q=OpenTelemetry&sig=REDACTED")),
                expected_borrowed: false,
            },
            TestCase {
                name: "sensitive key with an empty value",
                query: "sig=",
                sensitive: DEFAULT_SENSITIVE_QUERY_PARAMETERS,
                expected: Cow::Owned(String::from("sig=REDACTED")),
                expected_borrowed: false,
            },
            TestCase {
                name: "a value that contains an equals sign",
                query: "sig=abc==&q=OpenTelemetry",
                sensitive: DEFAULT_SENSITIVE_QUERY_PARAMETERS,
                expected: Cow::Owned(String::from("sig=REDACTED&q=OpenTelemetry")),
                expected_borrowed: false,
            },
            TestCase {
                name: "consecutive separators",
                query: "a=1&&sig=abc",
                sensitive: DEFAULT_SENSITIVE_QUERY_PARAMETERS,
                expected: Cow::Owned(String::from("a=1&&sig=REDACTED")),
                expected_borrowed: false,
            },
            TestCase {
                name: "trailing separator",
                query: "sig=abc&",
                sensitive: DEFAULT_SENSITIVE_QUERY_PARAMETERS,
                expected: Cow::Owned(String::from("sig=REDACTED&")),
                expected_borrowed: false,
            },
            TestCase {
                name: "several parameters between two sensitive ones",
                query: "X-Amz-Credential=key&a=1&b=2&X-Amz-Signature=abc",
                sensitive: DEFAULT_SENSITIVE_QUERY_PARAMETERS,
                expected: Cow::Owned(String::from(
                    "X-Amz-Credential=REDACTED&a=1&b=2&X-Amz-Signature=REDACTED",
                )),
                expected_borrowed: false,
            },
            TestCase {
                name: "an empty list redacts nothing",
                query: "sig=abc123",
                sensitive: &[],
                expected: Cow::Borrowed("sig=abc123"),
                expected_borrowed: true,
            },
            TestCase {
                name: "a custom list replaces the default one",
                query: "token=abc123&sig=abc123",
                sensitive: &["token"],
                expected: Cow::Owned(String::from("token=REDACTED&sig=abc123")),
                expected_borrowed: false,
            },
        ];

        for test_case in test_cases {
            let result = redact_query(test_case.query, test_case.sensitive);

            assert_eq!(
                (matches!(result, Cow::Borrowed(_)), result),
                (test_case.expected_borrowed, test_case.expected),
                "{}",
                test_case.name
            );
        }
    }

    #[cfg(feature = "http-client")]
    #[test]
    fn redact_url_full_redacts_credentials() {
        struct TestCase {
            name: &'static str,
            uri: &'static str,
            expected: &'static str,
        }

        let test_cases = [
            TestCase {
                name: "plain URL",
                uri: "https://example.com/search?q=OpenTelemetry",
                expected: "https://example.com/search?q=OpenTelemetry",
            },
            TestCase {
                name: "URL with a port",
                uri: "http://example.com:8080/",
                expected: "http://example.com:8080/",
            },
            TestCase {
                name: "URL without a path",
                uri: "http://example.com",
                expected: "http://example.com/",
            },
            TestCase {
                name: "user information",
                uri: "https://user:password@example.com/",
                expected: "https://REDACTED:REDACTED@example.com/",
            },
            TestCase {
                name: "user name only",
                uri: "https://user@example.com/",
                expected: "https://REDACTED:REDACTED@example.com/",
            },
            TestCase {
                name: "sensitive query parameter",
                uri: "https://example.com/path?q=OpenTelemetry&sig=abc123",
                expected: "https://example.com/path?q=OpenTelemetry&sig=REDACTED",
            },
            TestCase {
                name: "empty query",
                uri: "https://example.com/path?",
                expected: "https://example.com/path?",
            },
            TestCase {
                name: "origin form",
                uri: "/path?sig=abc123",
                expected: "/path?sig=REDACTED",
            },
        ];

        for test_case in test_cases {
            let uri: http::Uri = test_case.uri.parse().unwrap();

            let result = redact_url_full(&uri, DEFAULT_SENSITIVE_QUERY_PARAMETERS);

            assert_eq!(result, test_case.expected, "{}", test_case.name);
        }
    }

    #[test]
    fn error_type_kv_builds_the_error_type_attribute() {
        struct TestCase {
            name: &'static str,
            status: http::StatusCode,
            expected: KeyValue,
        }

        let test_cases = [
            TestCase {
                name: "400 uses the static path",
                status: http::StatusCode::BAD_REQUEST,
                expected: KeyValue::new(semconv::attribute::ERROR_TYPE, "400"),
            },
            TestCase {
                name: "401 uses the static path",
                status: http::StatusCode::UNAUTHORIZED,
                expected: KeyValue::new(semconv::attribute::ERROR_TYPE, "401"),
            },
            TestCase {
                name: "403 uses the static path",
                status: http::StatusCode::FORBIDDEN,
                expected: KeyValue::new(semconv::attribute::ERROR_TYPE, "403"),
            },
            TestCase {
                name: "404 uses the static path",
                status: http::StatusCode::NOT_FOUND,
                expected: KeyValue::new(semconv::attribute::ERROR_TYPE, "404"),
            },
            TestCase {
                name: "409 uses the static path",
                status: http::StatusCode::CONFLICT,
                expected: KeyValue::new(semconv::attribute::ERROR_TYPE, "409"),
            },
            TestCase {
                name: "429 uses the static path",
                status: http::StatusCode::TOO_MANY_REQUESTS,
                expected: KeyValue::new(semconv::attribute::ERROR_TYPE, "429"),
            },
            TestCase {
                name: "500 uses the static path",
                status: http::StatusCode::INTERNAL_SERVER_ERROR,
                expected: KeyValue::new(semconv::attribute::ERROR_TYPE, "500"),
            },
            TestCase {
                name: "501 uses the static path",
                status: http::StatusCode::NOT_IMPLEMENTED,
                expected: KeyValue::new(semconv::attribute::ERROR_TYPE, "501"),
            },
            TestCase {
                name: "502 uses the static path",
                status: http::StatusCode::BAD_GATEWAY,
                expected: KeyValue::new(semconv::attribute::ERROR_TYPE, "502"),
            },
            TestCase {
                name: "503 uses the static path",
                status: http::StatusCode::SERVICE_UNAVAILABLE,
                expected: KeyValue::new(semconv::attribute::ERROR_TYPE, "503"),
            },
            TestCase {
                name: "504 uses the static path",
                status: http::StatusCode::GATEWAY_TIMEOUT,
                expected: KeyValue::new(semconv::attribute::ERROR_TYPE, "504"),
            },
            TestCase {
                name: "505 uses the static path",
                status: http::StatusCode::HTTP_VERSION_NOT_SUPPORTED,
                expected: KeyValue::new(semconv::attribute::ERROR_TYPE, "505"),
            },
            TestCase {
                name: "an uncommon status code uses the owned path",
                status: http::StatusCode::from_u16(599).unwrap(),
                expected: KeyValue::new(semconv::attribute::ERROR_TYPE, "599".to_string()),
            },
        ];

        for test_case in test_cases {
            let result = error_type_kv(test_case.status);

            assert_eq!(result, test_case.expected, "{}", test_case.name);
        }
    }
}
