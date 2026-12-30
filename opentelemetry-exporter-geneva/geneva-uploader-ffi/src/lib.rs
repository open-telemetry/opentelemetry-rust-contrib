//! C-compatible FFI bindings for geneva-uploader

// Allow #[repr(C)] and other FFI attributes without wrapping in unsafe blocks (standard FFI practice)
#![allow(unsafe_attr_outside_unsafe)]

use std::ffi::CStr;
use std::marker::PhantomData;
use std::os::raw::{c_char, c_uint};
use std::ptr;
use std::sync::OnceLock;
use tokio::runtime::Runtime;

use geneva_uploader::client::{EncodedBatch, GenevaClient, GenevaClientConfig, UploadError};
use geneva_uploader::{
    AccountRouting, AuthMethod, LogsConfig, LogsEventNameMapping, LogsEventNameRoutingKey,
    SpanEventNameMapping, SpanEventNameRoutingKey, TracesConfig,
};
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use prost::Message;
use std::path::PathBuf;

/// Magic number for handle validation
const GENEVA_HANDLE_MAGIC: u64 = 0xFEED_BEEF;

/// Shared Tokio runtime for async operations
/// TODO: Consider making runtime configurable via FFI in the future:
/// - Thread count configuration (currently uses available_parallelism())
/// - Runtime type selection (multi_thread vs current_thread)
/// - Per-client runtimes vs shared global runtime
/// - External runtime integration (accept user-provided runtime handle)
/// - Runtime lifecycle management for FFI (shutdown, cleanup)
static RUNTIME: OnceLock<Runtime> = OnceLock::new(); // TODO - Consider using LazyLock once msrv is 1.80.

fn runtime() -> &'static Runtime {
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(
                std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(4),
            )
            .thread_name("geneva-ffi-worker")
            .enable_time()
            .enable_io() // Only enable time + I/O for Geneva's needs
            .build()
            .expect("Failed to create Tokio runtime for Geneva FFI")
    })
}

/// Trait for handles that support validation
trait ValidatedHandle {
    fn magic(&self) -> u64;
    fn set_magic(&mut self, magic: u64);
}

/// Generic validation function that works for any ValidatedHandle
unsafe fn validate_handle<T: ValidatedHandle>(handle: *const T) -> GenevaError {
    if handle.is_null() {
        return GenevaError::NullPointer;
    }

    let handle_ref = unsafe { handle.as_ref().unwrap() };

    if handle_ref.magic() != GENEVA_HANDLE_MAGIC {
        return GenevaError::InvalidHandle;
    }

    GenevaError::Success
}

/// Generic function to clear magic number on free
unsafe fn clear_handle_magic<T: ValidatedHandle>(handle: *mut T) {
    if !handle.is_null() {
        if let Some(h) = unsafe { handle.as_mut() } {
            h.set_magic(0);
        }
    }
}

/// Opaque handle for GenevaClient
pub struct GenevaClientHandle {
    magic: u64, // Magic number for handle validation
    client: GenevaClient,
}

impl ValidatedHandle for GenevaClientHandle {
    fn magic(&self) -> u64 {
        self.magic
    }

    fn set_magic(&mut self, magic: u64) {
        self.magic = magic;
    }
}

/// Opaque handle holding encoded batches
pub struct EncodedBatchesHandle {
    magic: u64,
    batches: Vec<EncodedBatch>,
}

impl ValidatedHandle for EncodedBatchesHandle {
    fn magic(&self) -> u64 {
        self.magic
    }

    fn set_magic(&mut self, magic: u64) {
        self.magic = magic;
    }
}

/// Configuration for certificate auth (valid only when auth_method == 1)
#[repr(C)]
#[derive(Copy, Clone)]
pub struct GenevaCertAuthConfig {
    pub cert_path: *const c_char,     // Path to certificate file
    pub cert_password: *const c_char, // Certificate password
}

/// Configuration for Workload Identity auth (valid only when auth_method == 2)
#[repr(C)]
#[derive(Copy, Clone)]
pub struct GenevaWorkloadIdentityAuthConfig {
    pub resource: *const c_char, // Azure AD resource URI (e.g., "https://monitor.azure.com")
}

/// Configuration for User-assigned Managed Identity by client ID (valid only when auth_method == 3)
#[repr(C)]
#[derive(Copy, Clone)]
pub struct GenevaUserManagedIdentityAuthConfig {
    pub client_id: *const c_char, // Azure AD client ID
}

/// Configuration for User-assigned Managed Identity by object ID (valid only when auth_method == 4)
#[repr(C)]
#[derive(Copy, Clone)]
pub struct GenevaUserManagedIdentityByObjectIdAuthConfig {
    pub object_id: *const c_char, // Azure AD object ID
}

/// Configuration for User-assigned Managed Identity by resource ID (valid only when auth_method == 5)
#[repr(C)]
#[derive(Copy, Clone)]
pub struct GenevaUserManagedIdentityByResourceIdAuthConfig {
    pub resource_id: *const c_char, // Azure resource ID
}

#[repr(C)]
pub union GenevaAuthConfig {
    pub cert: GenevaCertAuthConfig, // Valid when auth_method == 1
    pub workload_identity: GenevaWorkloadIdentityAuthConfig, // Valid when auth_method == 2
    pub user_msi: GenevaUserManagedIdentityAuthConfig, // Valid when auth_method == 3
    pub user_msi_objid: GenevaUserManagedIdentityByObjectIdAuthConfig, // Valid when auth_method == 4
    pub user_msi_resid: GenevaUserManagedIdentityByResourceIdAuthConfig, // Valid when auth_method == 5
}

/// Configuration structure for Geneva client (C-compatible, tagged union)
///
/// # Auth Methods
/// - 0 = SystemManagedIdentity (auto-detected VM/AKS system-assigned identity)
/// - 1 = Certificate (mTLS with PKCS#12 certificate)
/// - 2 = WorkloadIdentity (explicit Azure Workload Identity for AKS)
/// - 3 = UserManagedIdentity (by client ID)
/// - 4 = UserManagedIdentityByObjectId (by object ID)
/// - 5 = UserManagedIdentityByResourceId (by resource ID)
///
/// # Resource Configuration
/// Different auth methods require different resource configuration:
/// - **Auth methods 0, 3, 4, 5 (MSI variants)**: Use the `msi_resource` field to specify the Azure AD resource URI
/// - **Auth method 2 (WorkloadIdentity)**: Use `auth.workload_identity.resource` field
/// - **Auth method 1 (Certificate)**: No resource needed
///
/// The `msi_resource` field specifies the Azure AD resource URI for token acquisition
/// (e.g., <https://monitor.azure.com>). For user-assigned identities (3, 4, 5), the
/// auth union specifies WHICH identity to use, while `msi_resource` specifies WHAT
/// Azure resource to request tokens FOR. These are orthogonal concerns.
#[repr(C)]
pub struct GenevaConfig {
    pub endpoint: *const c_char,
    pub environment: *const c_char,
    pub account: *const c_char,
    pub namespace_name: *const c_char,
    pub account_group: *const c_char, // Required default logical GCS account group.
    pub account_group_mapping: *const FfiAccountGroupMapping, // Optional final event-name to account-group overrides.
    pub region: *const c_char,
    pub config_major_version: c_uint,
    pub auth_method: c_uint,
    pub tenant: *const c_char,
    pub role_name: *const c_char,
    pub role_instance: *const c_char,
    pub auth: GenevaAuthConfig, // Active member selected by auth_method
    pub msi_resource: *const c_char, // Azure AD resource URI for MSI auth (auth methods 0, 3, 4, 5). Not used for auth methods 1, 2. Nullable.
    pub obo_map: *const FfiOboEventMap, // Optional OBO event map. Nullable.
    pub logs_default_event_name: *const c_char, // Optional default destination table for logs. Nullable.
    pub logs_event_name_mapping: *const FfiLogsEventNameMapping, // Optional logs routing map. Nullable.
    pub spans_default_event_name: *const c_char, // Optional default destination table for spans. Nullable.
    pub spans_event_name_mapping: *const FfiSpansEventNameMapping, // Optional spans routing map. Nullable.
}

/// Maps one final Geneva event name to one logical GCS account group.
#[repr(C)]
pub struct FfiAccountGroupMapEntry {
    pub event_name: *const c_char,
    pub account_group: *const c_char,
}

#[repr(C)]
pub struct FfiAccountGroupMapping {
    pub entries: *const FfiAccountGroupMapEntry,
    pub count: usize,
}

/// FFI-safe logs event-name mapping routing kinds.
///
/// - 0 = EventName
/// - 1 = ResourceAttribute
/// - 2 = ScopeAttribute
/// - 3 = LogRecordAttribute
pub type FfiLogsRoutingKeyKind = c_uint;

/// FFI-safe logs event-name mapping entry.
#[repr(C)]
pub struct FfiLogsEventNameMapEntry {
    /// Source value from the selected routing key.
    pub source_value: *const c_char,
    /// Destination event name; when null or empty, source value is reused.
    pub destination_event_name: *const c_char,
}

/// FFI-safe logs event-name mapping config.
#[repr(C)]
pub struct FfiLogsEventNameMapping {
    /// One of FfiLogsRoutingKeyKind values.
    pub routing_key_kind: FfiLogsRoutingKeyKind,
    /// Attribute key for kinds 1/2/3; ignored for kind 0.
    pub routing_key_name: *const c_char,
    /// Pointer to array of mapping entries.
    pub entries: *const FfiLogsEventNameMapEntry,
    /// Number of entries in `entries`.
    pub count: usize,
}

/// FFI-safe spans routing kinds.
///
/// - 1 = ResourceAttribute
/// - 2 = ScopeAttribute
/// - 3 = SpanAttribute
pub type FfiSpansRoutingKeyKind = c_uint;

/// FFI-safe spans event-name mapping entry.
#[repr(C)]
pub struct FfiSpansEventNameMapEntry {
    /// Source value from the selected routing key.
    pub source_value: *const c_char,
    /// Destination event name; when null or empty, source value is reused.
    pub destination_event_name: *const c_char,
}

/// FFI-safe spans event-name mapping config.
#[repr(C)]
pub struct FfiSpansEventNameMapping {
    /// One of FfiSpansRoutingKeyKind values.
    pub routing_key_kind: FfiSpansRoutingKeyKind,
    /// Attribute key for kinds 1/2/3.
    pub routing_key_name: *const c_char,
    /// Pointer to array of mapping entries.
    pub entries: *const FfiSpansEventNameMapEntry,
    /// Number of entries in `entries`.
    pub count: usize,
}

/// FFI-safe OBO event configuration
#[repr(C)]
pub struct FfiOboEventConfig {
    /// Event name (null-terminated UTF-8 string)
    pub event_name: *const c_char,
    /// OBO identity (null-terminated UTF-8 string)
    pub identity: *const c_char,
    /// OBO annotations (null-terminated UTF-8 string, can be null)
    pub annotations: *const c_char,
}

/// FFI-safe OBO event map (array of configs)
#[repr(C)]
pub struct FfiOboEventMap {
    /// Pointer to array of FfiOboEventConfig
    pub entries: *const FfiOboEventConfig,
    /// Number of entries
    pub count: usize,
}

/// Error codes returned by FFI functions
/// TODO: Use cbindgen to auto-generate geneva_errors.h from this enum to eliminate duplication
#[repr(C)]
#[derive(PartialEq)]
pub enum GenevaError {
    // Base codes (stable)
    Success = 0,
    InvalidConfig = 1,
    InitializationFailed = 2,
    UploadFailed = 3,
    InvalidData = 4,
    InternalError = 5,

    // Granular argument/data errors (used)
    NullPointer = 100,
    EmptyInput = 101,
    DecodeFailed = 102,
    IndexOutOfRange = 103,
    InvalidHandle = 104,

    // Granular config/auth errors (used)
    InvalidAuthMethod = 110,
    InvalidCertConfig = 111,
    InvalidWorkloadIdentityConfig = 112,
    InvalidUserMsiConfig = 113,
    InvalidUserMsiByObjectIdConfig = 114,
    InvalidUserMsiByResourceIdConfig = 115,

    // Missing required config (granular INVALID_CONFIG)
    MissingEndpoint = 130,
    MissingEnvironment = 131,
    MissingAccount = 132,
    MissingNamespace = 133,
    MissingRegion = 134,
    MissingTenant = 135,
    MissingRoleName = 136,
    MissingRoleInstance = 137,
}

/// Safely converts a C string to Rust String
unsafe fn c_str_to_string(ptr: *const c_char, field_name: &str) -> Result<String, String> {
    if ptr.is_null() {
        return Err(format!("Field '{field_name}' is null"));
    }

    match unsafe { CStr::from_ptr(ptr) }.to_str() {
        Ok(s) => Ok(s.to_string()),
        Err(_) => Err(format!("Invalid UTF-8 in field '{field_name}'")),
    }
}

/// Converts a C string to a Rust String, rejecting null, invalid UTF-8, and blank
/// (empty or whitespace-only) values. Used for routing fields where a blank value
/// would be silently unroutable.
unsafe fn c_str_to_non_blank_string(
    ptr: *const c_char,
    field_name: &str,
) -> Result<String, String> {
    let value = unsafe { c_str_to_string(ptr, field_name)? };
    if value.trim().is_empty() {
        return Err(format!("Field '{field_name}' must not be blank"));
    }
    Ok(value)
}

/// Writes error message to caller-provided buffer if available
///
/// This function has zero allocation cost when err_msg_out is NULL or err_msg_len is 0.
/// Only allocates (via Display::to_string) when caller requests error details.
unsafe fn write_error_if_provided(
    err_msg_out: *mut c_char,
    err_msg_len: usize,
    error: &impl std::fmt::Display,
) {
    if !err_msg_out.is_null() && err_msg_len > 0 {
        let error_string = error.to_string();
        let bytes_to_copy = error_string.len().min(err_msg_len - 1);
        if bytes_to_copy > 0 {
            unsafe {
                std::ptr::copy_nonoverlapping(
                    error_string.as_ptr() as *const c_char,
                    err_msg_out,
                    bytes_to_copy,
                );
            }
        }
        // Always null-terminate if we have space
        unsafe {
            *err_msg_out.add(bytes_to_copy) = 0;
        }
    }
}

/// Converts an FFI OBO event map to the Rust-side `OboEventMap`.
///
/// Returns `Ok(None)` when the pointer is null, the entries pointer is null,
/// or the count is zero. Individual entries with null `event_name` or
/// `identity` are silently skipped.
///
/// Returns `Err` if any non-null string pointer contains invalid UTF-8,
/// matching the validation behavior used for the other config fields in
/// `geneva_client_new`.
///
/// # Safety
/// - `ffi_map` must be null or point to a valid `FfiOboEventMap`
/// - All non-null string pointers inside entries must be valid null-terminated C strings
unsafe fn convert_obo_event_map(
    ffi_map: *const FfiOboEventMap,
) -> Result<Option<geneva_uploader::client::OboEventMap>, String> {
    if ffi_map.is_null() {
        return Ok(None);
    }
    let map_ref = unsafe { &*ffi_map };
    if map_ref.entries.is_null() || map_ref.count == 0 {
        return Ok(None);
    }

    let mut obo_map = std::collections::HashMap::new();
    let entries = unsafe { std::slice::from_raw_parts(map_ref.entries, map_ref.count) };

    for entry in entries {
        if entry.event_name.is_null() || entry.identity.is_null() {
            continue;
        }
        let event_name = unsafe { c_str_to_string(entry.event_name, "obo_event_map.event_name") }?;
        let identity = unsafe { c_str_to_string(entry.identity, "obo_event_map.identity") }?;
        let annotations = if entry.annotations.is_null() {
            None
        } else {
            Some(unsafe { c_str_to_string(entry.annotations, "obo_event_map.annotations") }?)
        };

        obo_map.insert(
            event_name,
            geneva_uploader::client::OboEventConfig {
                identity,
                annotations,
            },
        );
    }

    if obo_map.is_empty() {
        Ok(None)
    } else {
        Ok(Some(obo_map))
    }
}

unsafe fn convert_account_group_mapping(
    ffi_map: *const FfiAccountGroupMapping,
) -> Result<std::collections::HashMap<String, String>, String> {
    if ffi_map.is_null() {
        return Ok(std::collections::HashMap::new());
    }
    let map_ref = unsafe { &*ffi_map };
    if map_ref.count == 0 {
        return Ok(std::collections::HashMap::new());
    }
    if map_ref.entries.is_null() {
        return Err("account_group_mapping.entries must not be null when count is non-zero".into());
    }

    let entries = unsafe { std::slice::from_raw_parts(map_ref.entries, map_ref.count) };
    let mut result = std::collections::HashMap::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let event_name = unsafe {
            c_str_to_string(
                entry.event_name,
                &format!("account_group_mapping.entries[{index}].event_name"),
            )
        }?;
        let account_group = unsafe {
            c_str_to_string(
                entry.account_group,
                &format!("account_group_mapping.entries[{index}].account_group"),
            )
        }?;
        if result.insert(event_name.clone(), account_group).is_some() {
            return Err(format!(
                "duplicate event name '{event_name}' in account_group_mapping"
            ));
        }
    }
    Ok(result)
}

/// Shared accessor over the identically-shaped logs/spans mapping entry structs
/// so the entry-conversion loop can be written once.
trait FfiMapEntry {
    fn source_value(&self) -> *const c_char;
    fn destination_event_name(&self) -> *const c_char;
}

impl FfiMapEntry for FfiLogsEventNameMapEntry {
    fn source_value(&self) -> *const c_char {
        self.source_value
    }
    fn destination_event_name(&self) -> *const c_char {
        self.destination_event_name
    }
}

impl FfiMapEntry for FfiSpansEventNameMapEntry {
    fn source_value(&self) -> *const c_char {
        self.source_value
    }
    fn destination_event_name(&self) -> *const c_char {
        self.destination_event_name
    }
}

/// Reads a routing key name that is required for the given `kind`, sharing the
/// null-check and non-blank validation across logs and spans conversion.
///
/// `ctx` is the mapping's field prefix (e.g. `"logs_event_name_mapping"`).
///
/// # Safety
/// - `ptr` must be null or a valid null-terminated C string.
unsafe fn required_routing_key_name(
    ptr: *const c_char,
    kind: c_uint,
    ctx: &str,
) -> Result<String, String> {
    if ptr.is_null() {
        return Err(format!(
            "{ctx}.routing_key_name is required for routing_key_kind={kind}"
        ));
    }
    unsafe { c_str_to_non_blank_string(ptr, &format!("{ctx}.routing_key_name")) }
}

/// Converts an FFI mapping-entry array into the Rust-side `events` map, sharing
/// the validation and string-decoding loop across logs and spans conversion.
///
/// `ctx` is the mapping's field prefix (e.g. `"logs_event_name_mapping"`).
///
/// # Safety
/// - `entries_ptr` must be null or valid for reads of `count` elements.
/// - All non-null string pointers inside each entry must be valid
///   null-terminated C strings.
unsafe fn convert_mapping_entries<E: FfiMapEntry>(
    entries_ptr: *const E,
    count: usize,
    ctx: &str,
) -> Result<std::collections::HashMap<String, Option<String>>, String> {
    if entries_ptr.is_null() || count == 0 {
        return Err(format!(
            "{ctx}.entries must be non-null with count > 0 when a mapping is provided"
        ));
    }

    let entries = unsafe { std::slice::from_raw_parts(entries_ptr, count) };
    let mut events = std::collections::HashMap::with_capacity(entries.len());

    for (i, entry) in entries.iter().enumerate() {
        if entry.source_value().is_null() {
            return Err(format!("{ctx}.entries[{i}].source_value is null"));
        }
        let source_value = unsafe {
            c_str_to_non_blank_string(
                entry.source_value(),
                &format!("{ctx}.entries[{i}].source_value"),
            )?
        };

        let destination_event_name = if entry.destination_event_name().is_null() {
            None
        } else {
            Some(unsafe {
                c_str_to_string(
                    entry.destination_event_name(),
                    &format!("{ctx}.entries[{i}].destination_event_name"),
                )?
            })
        };

        match events.entry(source_value) {
            std::collections::hash_map::Entry::Occupied(occupied) => {
                return Err(format!(
                    "{ctx}.entries[{i}].source_value is a duplicate of an earlier entry: '{}'",
                    occupied.key()
                ));
            }
            std::collections::hash_map::Entry::Vacant(vacant) => {
                vacant.insert(destination_event_name);
            }
        }
    }

    Ok(events)
}

/// Converts an FFI logs event-name mapping to the Rust-side `LogsEventNameMapping`.
///
/// Returns `Ok(None)` only when `ffi_mapping` is null (routing not configured).
/// A non-null mapping is fully validated: the routing kind and key name must be
/// consistent, and `entries` must be non-null with `count > 0`.
///
/// # Safety
/// - `ffi_mapping` must be null or point to a valid `FfiLogsEventNameMapping`
/// - All non-null string pointers inside the mapping must be valid null-terminated C strings
unsafe fn convert_logs_event_name_mapping(
    ffi_mapping: *const FfiLogsEventNameMapping,
) -> Result<Option<LogsEventNameMapping>, String> {
    if ffi_mapping.is_null() {
        return Ok(None);
    }

    let mapping_ref = unsafe { &*ffi_mapping };

    let routing_key = match mapping_ref.routing_key_kind {
        0 => {
            if !mapping_ref.routing_key_name.is_null() {
                return Err(
                    "logs_event_name_mapping.routing_key_name must not be provided when routing_key_kind=0"
                        .to_string(),
                );
            }
            LogsEventNameRoutingKey::EventName
        }
        1 => LogsEventNameRoutingKey::ResourceAttribute(unsafe {
            required_routing_key_name(mapping_ref.routing_key_name, 1, "logs_event_name_mapping")?
        }),
        2 => LogsEventNameRoutingKey::ScopeAttribute(unsafe {
            required_routing_key_name(mapping_ref.routing_key_name, 2, "logs_event_name_mapping")?
        }),
        3 => LogsEventNameRoutingKey::LogRecordAttribute(unsafe {
            required_routing_key_name(mapping_ref.routing_key_name, 3, "logs_event_name_mapping")?
        }),
        other => {
            return Err(format!(
                "logs_event_name_mapping.routing_key_kind has invalid value: {other}"
            ));
        }
    };

    let events = unsafe {
        convert_mapping_entries(
            mapping_ref.entries,
            mapping_ref.count,
            "logs_event_name_mapping",
        )?
    };

    Ok(Some(LogsEventNameMapping {
        routing_key,
        events,
    }))
}

/// Converts an FFI spans event-name mapping to the Rust-side `SpanEventNameMapping`.
///
/// Returns `Ok(None)` only when `ffi_mapping` is null (routing not configured).
/// A non-null mapping is fully validated: the routing kind and key name must be
/// consistent, and `entries` must be non-null with `count > 0`.
///
/// # Safety
/// - `ffi_mapping` must be null or point to a valid `FfiSpansEventNameMapping`
/// - All non-null string pointers inside the mapping must be valid null-terminated C strings
unsafe fn convert_spans_event_name_mapping(
    ffi_mapping: *const FfiSpansEventNameMapping,
) -> Result<Option<SpanEventNameMapping>, String> {
    if ffi_mapping.is_null() {
        return Ok(None);
    }

    let mapping_ref = unsafe { &*ffi_mapping };

    let routing_key = match mapping_ref.routing_key_kind {
        1 => SpanEventNameRoutingKey::ResourceAttribute(unsafe {
            required_routing_key_name(mapping_ref.routing_key_name, 1, "spans_event_name_mapping")?
        }),
        2 => SpanEventNameRoutingKey::ScopeAttribute(unsafe {
            required_routing_key_name(mapping_ref.routing_key_name, 2, "spans_event_name_mapping")?
        }),
        3 => SpanEventNameRoutingKey::SpanAttribute(unsafe {
            required_routing_key_name(mapping_ref.routing_key_name, 3, "spans_event_name_mapping")?
        }),
        other => {
            return Err(format!(
                "spans_event_name_mapping.routing_key_kind has invalid value: {other}"
            ));
        }
    };

    let events = unsafe {
        convert_mapping_entries(
            mapping_ref.entries,
            mapping_ref.count,
            "spans_event_name_mapping",
        )?
    };

    Ok(Some(SpanEventNameMapping {
        routing_key,
        events,
    }))
}

/// Creates a new Geneva client with explicit result semantics (no TLS needed).
///
/// On success: returns GenevaError::Success and writes a non-null handle into *out_handle.
/// On failure: returns an error code and writes a diagnostic message into err_msg_out if provided.
///
/// # Safety
/// - config must be a valid pointer to a GenevaConfig struct
/// - out_handle must be a valid pointer to receive the client handle
/// - err_msg_out: optional buffer to receive error message (can be NULL)
/// - err_msg_len: size of err_msg_out buffer
/// - caller must eventually call geneva_client_free on the returned handle
#[no_mangle]
pub unsafe extern "C" fn geneva_client_new(
    config: *const GenevaConfig,
    out_handle: *mut *mut GenevaClientHandle,
    err_msg_out: *mut c_char,
    err_msg_len: usize,
) -> GenevaError {
    // Validate pointers
    if config.is_null() || out_handle.is_null() {
        return GenevaError::NullPointer;
    }
    unsafe { *out_handle = ptr::null_mut() };

    let config = unsafe { config.as_ref().unwrap() };

    // Validate required fields with granular error codes
    if config.endpoint.is_null() {
        return GenevaError::MissingEndpoint;
    }
    if config.environment.is_null() {
        return GenevaError::MissingEnvironment;
    }
    if config.account.is_null() {
        return GenevaError::MissingAccount;
    }
    if config.namespace_name.is_null() {
        return GenevaError::MissingNamespace;
    }
    if config.region.is_null() {
        return GenevaError::MissingRegion;
    }
    if config.tenant.is_null() {
        return GenevaError::MissingTenant;
    }
    if config.role_name.is_null() {
        return GenevaError::MissingRoleName;
    }
    if config.role_instance.is_null() {
        return GenevaError::MissingRoleInstance;
    }

    // Convert C strings to Rust strings
    let endpoint = match unsafe { c_str_to_string(config.endpoint, "endpoint") } {
        Ok(s) => s,
        Err(e) => {
            unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
            return GenevaError::InvalidConfig;
        }
    };
    let environment = match unsafe { c_str_to_string(config.environment, "environment") } {
        Ok(s) => s,
        Err(e) => {
            unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
            return GenevaError::InvalidConfig;
        }
    };
    let account = match unsafe { c_str_to_string(config.account, "account") } {
        Ok(s) => s,
        Err(e) => {
            unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
            return GenevaError::InvalidConfig;
        }
    };
    let namespace = match unsafe { c_str_to_string(config.namespace_name, "namespace_name") } {
        Ok(s) => s,
        Err(e) => {
            unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
            return GenevaError::InvalidConfig;
        }
    };
    let account_group = match unsafe { c_str_to_string(config.account_group, "account_group") } {
        Ok(s) => s,
        Err(e) => {
            unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
            return GenevaError::InvalidConfig;
        }
    };
    let account_group_mapping =
        match unsafe { convert_account_group_mapping(config.account_group_mapping) } {
            Ok(mapping) => mapping,
            Err(e) => {
                unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
                return GenevaError::InvalidConfig;
            }
        };
    let region = match unsafe { c_str_to_string(config.region, "region") } {
        Ok(s) => s,
        Err(e) => {
            unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
            return GenevaError::InvalidConfig;
        }
    };
    let tenant = match unsafe { c_str_to_string(config.tenant, "tenant") } {
        Ok(s) => s,
        Err(e) => {
            unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
            return GenevaError::InvalidConfig;
        }
    };
    let role_name = match unsafe { c_str_to_string(config.role_name, "role_name") } {
        Ok(s) => s,
        Err(e) => {
            unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
            return GenevaError::InvalidConfig;
        }
    };
    let role_instance = match unsafe { c_str_to_string(config.role_instance, "role_instance") } {
        Ok(s) => s,
        Err(e) => {
            unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
            return GenevaError::InvalidConfig;
        }
    };

    // Auth method conversion
    let auth_method = match config.auth_method {
        0 => {
            // System-assigned Managed Identity
            AuthMethod::SystemManagedIdentity
        }

        1 => {
            // Certificate authentication: read fields from tagged union
            let cert = unsafe { config.auth.cert };
            if cert.cert_path.is_null() {
                return GenevaError::InvalidCertConfig;
            }
            if cert.cert_password.is_null() {
                return GenevaError::InvalidCertConfig;
            }
            let cert_path = match unsafe { c_str_to_string(cert.cert_path, "cert_path") } {
                Ok(s) => PathBuf::from(s),
                Err(e) => {
                    unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
                    return GenevaError::InvalidConfig;
                }
            };
            let cert_password =
                match unsafe { c_str_to_string(cert.cert_password, "cert_password") } {
                    Ok(s) => s,
                    Err(e) => {
                        unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
                        return GenevaError::InvalidConfig;
                    }
                };
            AuthMethod::Certificate {
                path: cert_path,
                password: cert_password,
            }
        }

        2 => {
            // Workload Identity authentication
            let workload_identity = unsafe { config.auth.workload_identity };
            if workload_identity.resource.is_null() {
                return GenevaError::InvalidWorkloadIdentityConfig;
            }
            let resource = match unsafe { c_str_to_string(workload_identity.resource, "resource") }
            {
                Ok(s) => s,
                Err(e) => {
                    unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
                    return GenevaError::InvalidConfig;
                }
            };
            AuthMethod::WorkloadIdentity { resource }
        }

        3 => {
            // User-assigned Managed Identity by client ID
            let user_msi = unsafe { config.auth.user_msi };
            if user_msi.client_id.is_null() {
                return GenevaError::InvalidUserMsiConfig;
            }
            let client_id = match unsafe { c_str_to_string(user_msi.client_id, "client_id") } {
                Ok(s) => s,
                Err(e) => {
                    unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
                    return GenevaError::InvalidConfig;
                }
            };
            AuthMethod::UserManagedIdentity { client_id }
        }

        4 => {
            // User-assigned Managed Identity by object ID
            let user_msi_objid = unsafe { config.auth.user_msi_objid };
            if user_msi_objid.object_id.is_null() {
                return GenevaError::InvalidUserMsiByObjectIdConfig;
            }
            let object_id = match unsafe { c_str_to_string(user_msi_objid.object_id, "object_id") }
            {
                Ok(s) => s,
                Err(e) => {
                    unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
                    return GenevaError::InvalidConfig;
                }
            };
            AuthMethod::UserManagedIdentityByObjectId { object_id }
        }

        5 => {
            // User-assigned Managed Identity by resource ID
            let user_msi_resid = unsafe { config.auth.user_msi_resid };
            if user_msi_resid.resource_id.is_null() {
                return GenevaError::InvalidUserMsiByResourceIdConfig;
            }
            let resource_id =
                match unsafe { c_str_to_string(user_msi_resid.resource_id, "resource_id") } {
                    Ok(s) => s,
                    Err(e) => {
                        unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
                        return GenevaError::InvalidConfig;
                    }
                };
            AuthMethod::UserManagedIdentityByResourceId { resource_id }
        }

        _ => {
            return GenevaError::InvalidAuthMethod;
        }
    };

    // Parse optional MSI resource
    let msi_resource = if !config.msi_resource.is_null() {
        match unsafe { c_str_to_string(config.msi_resource, "msi_resource") } {
            Ok(s) => Some(s),
            Err(e) => {
                unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
                return GenevaError::InvalidConfig;
            }
        }
    } else {
        None
    };

    let logs_default_event_name = if !config.logs_default_event_name.is_null() {
        match unsafe { c_str_to_string(config.logs_default_event_name, "logs_default_event_name") }
        {
            Ok(s) => Some(s),
            Err(e) => {
                unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
                return GenevaError::InvalidConfig;
            }
        }
    } else {
        None
    };

    let logs_event_name_mapping =
        match unsafe { convert_logs_event_name_mapping(config.logs_event_name_mapping) } {
            Ok(mapping) => mapping,
            Err(e) => {
                unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
                return GenevaError::InvalidConfig;
            }
        };

    let spans_default_event_name = if !config.spans_default_event_name.is_null() {
        match unsafe {
            c_str_to_string(config.spans_default_event_name, "spans_default_event_name")
        } {
            Ok(s) => Some(s),
            Err(e) => {
                unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
                return GenevaError::InvalidConfig;
            }
        }
    } else {
        None
    };

    let spans_event_name_mapping =
        match unsafe { convert_spans_event_name_mapping(config.spans_event_name_mapping) } {
            Ok(mapping) => mapping,
            Err(e) => {
                unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
                return GenevaError::InvalidConfig;
            }
        };

    // Validate and convert the optional OBO event map (UTF-8 checked per-field).
    let obo_event_map = match unsafe { convert_obo_event_map(config.obo_map) } {
        Ok(map) => map,
        Err(e) => {
            unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
            return GenevaError::InvalidConfig;
        }
    };

    // Build client config
    let geneva_config = GenevaClientConfig {
        endpoint,
        environment,
        account,
        namespace,
        account_routing: AccountRouting::new(account_group)
            .with_event_groups(account_group_mapping),
        region,
        config_major_version: config.config_major_version,
        auth_method,
        tenant,
        role_name,
        role_instance,
        identity_components: Vec::new(),
        msi_resource,
        logs: Some(LogsConfig {
            default_event_name: logs_default_event_name,
            event_name_mapping: logs_event_name_mapping,
            ..Default::default()
        }),
        spans: Some(TracesConfig {
            default_event_name: spans_default_event_name,
            event_name_mapping: spans_event_name_mapping,
        }),
        obo_event_map,
    };

    // Create client
    let client = match GenevaClient::new(geneva_config) {
        Ok(client) => client,
        Err(e) => {
            unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
            return GenevaError::InitializationFailed;
        }
    };

    let handle = GenevaClientHandle {
        magic: GENEVA_HANDLE_MAGIC,
        client,
    };
    unsafe { *out_handle = Box::into_raw(Box::new(handle)) };
    GenevaError::Success
}

/// Encode and compress logs into batches (synchronous).
///
/// Available only when the `otlp_bytes` feature is enabled.
///
/// # Safety
/// - handle must be a valid pointer returned by geneva_client_new
/// - data must be a valid pointer to protobuf-encoded ExportLogsServiceRequest
/// - data_len must be the correct length of the data
/// - out_batches must be non-null; on success it receives a non-null pointer the caller must free with geneva_batches_free
/// - err_msg_out: optional buffer to receive error message (can be NULL)
/// - err_msg_len: size of err_msg_out buffer
#[cfg(feature = "otlp_bytes")]
#[no_mangle]
pub unsafe extern "C" fn geneva_encode_and_compress_logs(
    handle: *mut GenevaClientHandle,
    data: *const u8,
    data_len: usize,
    out_batches: *mut *mut EncodedBatchesHandle,
    err_msg_out: *mut c_char,
    err_msg_len: usize,
) -> GenevaError {
    if out_batches.is_null() {
        return GenevaError::NullPointer;
    }
    unsafe { *out_batches = ptr::null_mut() };

    if handle.is_null() {
        return GenevaError::NullPointer;
    }
    if data.is_null() {
        return GenevaError::NullPointer;
    }
    if data_len == 0 {
        return GenevaError::EmptyInput;
    }

    // Validate handle first
    let validation_result = unsafe { validate_handle(handle) };
    if validation_result != GenevaError::Success {
        return validation_result;
    }

    let handle_ref = unsafe { handle.as_ref().unwrap() };
    let data_slice = unsafe { std::slice::from_raw_parts(data, data_len) };

    // TODO: If preserving DecodeFailed semantics matters more than avoiding
    // an upfront parse pass, add fallible OTLP validation before RawLogsData.
    let view = otap_df_pdata::views::otlp::bytes::logs::RawLogsData::new(data_slice);
    match handle_ref.client.encode_and_compress_logs(&view) {
        Ok(batches) => {
            let h = EncodedBatchesHandle {
                magic: GENEVA_HANDLE_MAGIC,
                batches,
            };
            unsafe { *out_batches = Box::into_raw(Box::new(h)) };
            GenevaError::Success
        }
        Err(e) => {
            unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
            GenevaError::InternalError
        }
    }
}

/// Encode and compress spans into batches (synchronous)
///
/// # Safety
/// - handle must be a valid pointer returned by geneva_client_new
/// - data must be a valid pointer to protobuf-encoded ExportTraceServiceRequest
/// - data_len must be the correct length of the data
/// - out_batches must be non-null; on success it receives a non-null pointer the caller must free with geneva_batches_free
/// - err_msg_out: optional buffer to receive error message (can be NULL)
/// - err_msg_len: size of err_msg_out buffer
#[no_mangle]
pub unsafe extern "C" fn geneva_encode_and_compress_spans(
    handle: *mut GenevaClientHandle,
    data: *const u8,
    data_len: usize,
    out_batches: *mut *mut EncodedBatchesHandle,
    err_msg_out: *mut c_char,
    err_msg_len: usize,
) -> GenevaError {
    if out_batches.is_null() {
        return GenevaError::NullPointer;
    }
    unsafe { *out_batches = ptr::null_mut() };

    if handle.is_null() {
        return GenevaError::NullPointer;
    }
    if data.is_null() {
        return GenevaError::NullPointer;
    }
    if data_len == 0 {
        return GenevaError::EmptyInput;
    }

    // Validate handle first
    let validation_result = unsafe { validate_handle(handle) };
    if validation_result != GenevaError::Success {
        return validation_result;
    }

    let handle_ref = unsafe { handle.as_ref().unwrap() };
    let data_slice = unsafe { std::slice::from_raw_parts(data, data_len) };

    let spans_data: ExportTraceServiceRequest = match Message::decode(data_slice) {
        Ok(data) => data,
        Err(e) => {
            unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
            return GenevaError::DecodeFailed;
        }
    };

    let resource_spans = spans_data.resource_spans;
    match handle_ref.client.encode_and_compress_spans(&resource_spans) {
        Ok(batches) => {
            let h = EncodedBatchesHandle {
                magic: GENEVA_HANDLE_MAGIC,
                batches,
            };
            unsafe { *out_batches = Box::into_raw(Box::new(h)) };
            GenevaError::Success
        }
        Err(e) => {
            unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
            GenevaError::InternalError
        }
    }
}

/// Returns the number of batches in the encoded batches handle
///
/// # Safety
/// - batches must be a valid pointer returned by geneva_encode_and_compress_logs, or null
#[no_mangle]
pub unsafe extern "C" fn geneva_batches_len(batches: *const EncodedBatchesHandle) -> usize {
    // Validate batches
    match unsafe { validate_handle(batches) } {
        GenevaError::Success => {
            // Safe to dereference after validation
            let batches_ref = unsafe { batches.as_ref().unwrap() };
            batches_ref.batches.len()
        }
        _ => 0, // Return 0 for invalid handles
    }
}

/// Uploads a specific batch synchronously
///
/// # Safety
/// - handle must be a valid pointer returned by geneva_client_new
/// - batches must be a valid pointer returned by geneva_encode_and_compress_logs
/// - index must be less than the value returned by geneva_batches_len
/// - err_msg_out: optional buffer to receive error message (can be NULL)
/// - err_msg_len: size of err_msg_out buffer
/// - out_http_status: optional pointer to receive the HTTP status code on failure (can be NULL).
///   Set to 0 if the failure was not an HTTP status error.
/// - out_retry_after_secs: optional pointer to receive the Retry-After delay in seconds (can be NULL).
///   Set to -1 if the server did not send a Retry-After header.
#[no_mangle]
pub unsafe extern "C" fn geneva_upload_batch_sync(
    handle: *mut GenevaClientHandle,
    batches: *const EncodedBatchesHandle,
    index: usize,
    err_msg_out: *mut c_char,
    err_msg_len: usize,
    out_http_status: *mut u16,
    out_retry_after_secs: *mut i64,
) -> GenevaError {
    // Zero out optional output fields
    if !out_http_status.is_null() {
        unsafe { *out_http_status = 0 };
    }
    if !out_retry_after_secs.is_null() {
        unsafe { *out_retry_after_secs = -1 };
    }

    // Validate client handle
    match unsafe { validate_handle(handle) } {
        GenevaError::Success => {}
        error => return error,
    }
    // validate batches
    match unsafe { validate_handle(batches) } {
        GenevaError::Success => {}
        error => return error,
    }

    // Now we know both handles are valid, safe to dereference
    let handle_ref = unsafe { handle.as_ref().unwrap() };
    let batches_ref = unsafe { batches.as_ref().unwrap() };

    if index >= batches_ref.batches.len() {
        return GenevaError::IndexOutOfRange;
    }

    let batch = &batches_ref.batches[index];
    let client = &handle_ref.client;
    let res = runtime().block_on(async move { client.upload_batch(batch).await });
    match res {
        Ok(_) => GenevaError::Success,
        Err(
            ref e @ UploadError::HttpStatus {
                status,
                ref retry_after,
                ..
            },
        ) => {
            if !out_http_status.is_null() {
                unsafe { *out_http_status = status };
            }
            if !out_retry_after_secs.is_null() {
                if let Some(d) = retry_after {
                    unsafe { *out_retry_after_secs = d.as_secs() as i64 };
                }
            }
            unsafe { write_error_if_provided(err_msg_out, err_msg_len, e) };
            GenevaError::UploadFailed
        }
        Err(ref e) => {
            unsafe { write_error_if_provided(err_msg_out, err_msg_len, e) };
            GenevaError::UploadFailed
        }
    }
}

/// Frees encoded batches handle
///
/// # Safety
/// - batches must be a valid pointer returned by geneva_encode_and_compress_logs, or null
/// - batches must not be used after calling this function
#[no_mangle]
pub unsafe extern "C" fn geneva_batches_free(batches: *mut EncodedBatchesHandle) {
    if !batches.is_null() {
        unsafe { clear_handle_magic(batches) };
        let _ = unsafe { Box::from_raw(batches) };
    }
}

// Frees a Geneva client handle
///
/// # Safety
/// - client handle must be a valid pointer returned by geneva_client_new
/// - client handle must not be used after calling this function
#[no_mangle]
pub unsafe extern "C" fn geneva_client_free(handle: *mut GenevaClientHandle) {
    if !handle.is_null() {
        unsafe { clear_handle_magic(handle) };
        let _ = unsafe { Box::from_raw(handle) };
    }
}

// ============================================================
// Zero-copy log record FFI (no intermediate OTLP conversion)
// ============================================================

// Layout assertions — catch accidental ABI breakage if either the Rust struct
// or the C header is modified independently.  Values are 64-bit specific; the
// assertions are guarded so they only fire on 64-bit targets.
#[cfg(target_pointer_width = "64")]
const _: () = {
    use std::mem::{offset_of, size_of};
    assert!(size_of::<GenevaAttrValueC>() == 16);
    assert!(size_of::<GenevaLogRecordC>() == 112);
    assert!(offset_of!(GenevaLogRecordC, attr_count) == 104);
};

use otap_df_pdata_views::views::{
    common::{AnyValueView, AttributeView, InstrumentationScopeView, ValueType},
    logs::{LogRecordView, LogsDataView, ResourceLogsView, ScopeLogsView},
    resource::ResourceView,
};

/// Attribute value type tag for [`GenevaAttrValueC`].
///
/// Maps to Geneva Bond scalar types. Use the constants below to populate the
/// `tag` field before setting the active union member in `data`.
#[repr(u8)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum GenevaAttrType {
    String = 0,
    Int64 = 1,
    Double = 2,
    Bool = 3,
}

/// Attribute value data union.
///
/// The active member is selected by [`GenevaAttrValueC::tag`].
/// Initialise only the member that corresponds to the chosen tag;
/// the other members are ignored.
#[repr(C)]
#[derive(Copy, Clone)]
pub union GenevaAttrData {
    /// Valid when `tag == GenevaAttrType::String`. Null-terminated UTF-8 string.
    pub str_val: *const c_char,
    /// Valid when `tag == GenevaAttrType::Int64`.
    pub int64_val: i64,
    /// Valid when `tag == GenevaAttrType::Double`.
    pub double_val: f64,
    /// Valid when `tag == GenevaAttrType::Bool`. 0 = false, anything else = true.
    pub bool_val: u8,
}

/// Tagged attribute value for [`GenevaLogRecordC`].
///
/// Set `tag` to the desired [`GenevaAttrType`] and populate the matching
/// field inside `data`.
#[repr(C)]
#[derive(Copy, Clone)]
pub struct GenevaAttrValueC {
    /// Discriminant — one of the [`GenevaAttrType`] constants.
    pub tag: u8,
    pub data: GenevaAttrData,
}

/// A single log record in C-compatible layout for zero-copy ingestion.
///
/// # Memory ownership
///
/// **Rust never takes ownership of any C memory.**  All pointer fields are
/// borrowed for the duration of the call to
/// [`geneva_encode_and_compress_log_records`] only.  After the call returns the
/// caller may free or reuse every buffer immediately.
///
/// # What is zero-copy
///
/// Every field accessed through a pointer (`event_name`, `body`, `severity_text`,
/// attribute keys and string values) is read directly from C memory — no
/// intermediate heap copy is made of the *input* data.  Fixed-size fields
/// (`trace_id`, `span_id`, `flags`, numeric timestamps/severity) are copied by
/// value as part of normal struct access (a few bytes each, on the stack).
///
/// # What does allocate
///
/// The *output* (Bond-encoded + LZ4-compressed bytes) necessarily allocates:
/// - One `Vec<u8>` per record for the Bond row encoding.
/// - One `String` per unique `event_name` value (amortised via `Arc`).
/// - One `Vec<u8>` per distinct event-name batch for the LZ4 output.
///
/// These allocations are owned by the returned [`EncodedBatchesHandle`] and
/// freed when that handle is passed to [`geneva_batches_free`].
///
/// # String fields
/// String fields use null-terminated C strings (`*const c_char`).
/// Pass `NULL` for any optional field that is absent.
///
/// # Attribute arrays
/// `attr_keys` and `attr_values` are parallel arrays of length `attr_count`.
/// Pass `NULL` for both (and set `attr_count = 0`) when there are no attributes.
#[repr(C)]
pub struct GenevaLogRecordC {
    /// Event name (null-terminated). `NULL` or empty string → default `"Log"`.
    pub event_name: *const c_char,

    /// Primary timestamp (nanoseconds since Unix epoch). `0` = absent.
    pub time_unix_nano: u64,

    /// Observation timestamp (nanoseconds since Unix epoch). `0` = absent.
    pub observed_time_unix_nano: u64,

    /// OTLP severity number (`0` = unspecified/unknown).
    pub severity_number: i32,

    /// Severity text (null-terminated). `NULL` = absent.
    pub severity_text: *const c_char,

    /// Log body as a null-terminated UTF-8 string. `NULL` = absent.
    pub body: *const c_char,

    /// 16-byte trace ID. Only read when `trace_id_present != 0`.
    pub trace_id: [u8; 16],
    /// Non-zero if `trace_id` carries a valid trace ID.
    pub trace_id_present: u8,

    /// 8-byte span ID. Only read when `span_id_present != 0`.
    pub span_id: [u8; 8],
    /// Non-zero if `span_id` carries a valid span ID.
    pub span_id_present: u8,

    /// Trace flags. Only used when `flags_present != 0`.
    pub flags: u32,
    /// Non-zero if `flags` is meaningful.
    pub flags_present: u8,

    /// Parallel array of null-terminated attribute keys (`attr_count` elements).
    /// `NULL` when `attr_count == 0`.
    pub attr_keys: *const *const c_char,

    /// Parallel array of attribute values (`attr_count` elements, one per key).
    /// `NULL` when `attr_count == 0`.
    pub attr_values: *const GenevaAttrValueC,

    /// Number of entries in `attr_keys` / `attr_values`.
    pub attr_count: usize,
}

// ---------------------------------------------------------------------------
// Stub view types (no resource/scope metadata required from C callers)
// ---------------------------------------------------------------------------

struct NoView;

impl ResourceView for NoView {
    type Attribute<'a>
        = NoAttrView
    where
        Self: 'a;
    type AttributesIter<'a>
        = std::iter::Empty<NoAttrView>
    where
        Self: 'a;
    fn attributes(&self) -> Self::AttributesIter<'_> {
        std::iter::empty()
    }
    fn dropped_attributes_count(&self) -> u32 {
        0
    }
}

impl InstrumentationScopeView for NoView {
    type Attribute<'a>
        = NoAttrView
    where
        Self: 'a;
    type AttributeIter<'a>
        = std::iter::Empty<NoAttrView>
    where
        Self: 'a;
    fn name(&self) -> Option<&[u8]> {
        None
    }
    fn version(&self) -> Option<&[u8]> {
        None
    }
    fn attributes(&self) -> Self::AttributeIter<'_> {
        std::iter::empty()
    }
    fn dropped_attributes_count(&self) -> u32 {
        0
    }
}

struct NoAttrView;

impl AttributeView for NoAttrView {
    type Val<'v>
        = NoAnyValue
    where
        Self: 'v;
    fn key(&self) -> &[u8] {
        b""
    }
    fn value(&self) -> Option<Self::Val<'_>> {
        None
    }
}

struct NoAnyValue;

impl<'a> AnyValueView<'a> for NoAnyValue {
    type KeyValue = NoAttrView;
    type ArrayIter<'arr>
        = std::iter::Empty<Self>
    where
        Self: 'arr;
    type KeyValueIter<'kv>
        = std::iter::Empty<NoAttrView>
    where
        Self: 'kv;
    fn value_type(&self) -> ValueType {
        ValueType::Empty
    }
    fn as_string(&self) -> Option<&[u8]> {
        None
    }
    fn as_bool(&self) -> Option<bool> {
        None
    }
    fn as_int64(&self) -> Option<i64> {
        None
    }
    fn as_double(&self) -> Option<f64> {
        None
    }
    fn as_bytes(&self) -> Option<&[u8]> {
        None
    }
    fn as_array(&self) -> Option<Self::ArrayIter<'_>> {
        None
    }
    fn as_kvlist(&self) -> Option<Self::KeyValueIter<'_>> {
        None
    }
}

// ---------------------------------------------------------------------------
// Body AnyValueView (string-only; C callers pass body as *const c_char)
// ---------------------------------------------------------------------------

/// Borrows the body C string for the lifetime of the enclosing log record view.
struct GenevaBodyRef<'a> {
    ptr: *const c_char,
    _marker: PhantomData<&'a c_char>,
}

impl<'a> AnyValueView<'a> for GenevaBodyRef<'a> {
    type KeyValue = NoAttrView;
    type ArrayIter<'arr>
        = std::iter::Empty<Self>
    where
        Self: 'arr;
    type KeyValueIter<'kv>
        = std::iter::Empty<NoAttrView>
    where
        Self: 'kv;

    fn value_type(&self) -> ValueType {
        ValueType::String
    }

    fn as_string(&self) -> Option<&[u8]> {
        if self.ptr.is_null() {
            return None;
        }
        // Safety: ptr is non-null and C caller guarantees it is valid for 'a.
        Some(unsafe { CStr::from_ptr(self.ptr) }.to_bytes())
    }

    fn as_bool(&self) -> Option<bool> {
        None
    }
    fn as_int64(&self) -> Option<i64> {
        None
    }
    fn as_double(&self) -> Option<f64> {
        None
    }
    fn as_bytes(&self) -> Option<&[u8]> {
        None
    }
    fn as_array(&self) -> Option<Self::ArrayIter<'_>> {
        None
    }
    fn as_kvlist(&self) -> Option<Self::KeyValueIter<'_>> {
        None
    }
}

// ---------------------------------------------------------------------------
// Attribute AnyValueView (dispatches on GenevaAttrType tag)
// ---------------------------------------------------------------------------

/// Borrows one attribute value entry from the C arrays.
struct GenevaAttrAnyValue<'a> {
    val: *const GenevaAttrValueC,
    _marker: PhantomData<&'a GenevaAttrValueC>,
}

impl<'a> AnyValueView<'a> for GenevaAttrAnyValue<'a> {
    type KeyValue = NoAttrView;
    type ArrayIter<'arr>
        = std::iter::Empty<Self>
    where
        Self: 'arr;
    type KeyValueIter<'kv>
        = std::iter::Empty<NoAttrView>
    where
        Self: 'kv;

    fn value_type(&self) -> ValueType {
        // Safety: val is non-null (checked at GenevaAttrRef::value).
        let tag = unsafe { (*self.val).tag };
        match tag {
            t if t == GenevaAttrType::String as u8 => ValueType::String,
            t if t == GenevaAttrType::Int64 as u8 => ValueType::Int64,
            t if t == GenevaAttrType::Double as u8 => ValueType::Double,
            t if t == GenevaAttrType::Bool as u8 => ValueType::Bool,
            _ => ValueType::Empty, // unknown tag — skip; all as_* methods return None
        }
    }

    fn as_string(&self) -> Option<&[u8]> {
        // Safety: val non-null; tag/data consistent by C caller contract.
        let entry = unsafe { &*self.val };
        if entry.tag == GenevaAttrType::String as u8 {
            let ptr = unsafe { entry.data.str_val };
            if ptr.is_null() {
                return None;
            }
            Some(unsafe { CStr::from_ptr(ptr) }.to_bytes())
        } else {
            None
        }
    }

    fn as_int64(&self) -> Option<i64> {
        let entry = unsafe { &*self.val };
        if entry.tag == GenevaAttrType::Int64 as u8 {
            Some(unsafe { entry.data.int64_val })
        } else {
            None
        }
    }

    fn as_double(&self) -> Option<f64> {
        let entry = unsafe { &*self.val };
        if entry.tag == GenevaAttrType::Double as u8 {
            Some(unsafe { entry.data.double_val })
        } else {
            None
        }
    }

    fn as_bool(&self) -> Option<bool> {
        let entry = unsafe { &*self.val };
        if entry.tag == GenevaAttrType::Bool as u8 {
            Some(unsafe { entry.data.bool_val } != 0)
        } else {
            None
        }
    }

    fn as_bytes(&self) -> Option<&[u8]> {
        None
    }
    fn as_array(&self) -> Option<Self::ArrayIter<'_>> {
        None
    }
    fn as_kvlist(&self) -> Option<Self::KeyValueIter<'_>> {
        None
    }
}

// ---------------------------------------------------------------------------
// AttributeView for one (key, value) pair from the C arrays
// ---------------------------------------------------------------------------

struct GenevaAttrRef<'a> {
    key: *const c_char,
    val: *const GenevaAttrValueC,
    _marker: PhantomData<&'a GenevaLogRecordC>,
}

impl<'a> AttributeView for GenevaAttrRef<'a> {
    type Val<'v>
        = GenevaAttrAnyValue<'v>
    where
        Self: 'v;

    fn key(&self) -> &[u8] {
        if self.key.is_null() {
            return b"";
        }
        unsafe { CStr::from_ptr(self.key) }.to_bytes()
    }

    fn value(&self) -> Option<Self::Val<'_>> {
        if self.val.is_null() {
            return None;
        }
        Some(GenevaAttrAnyValue {
            val: self.val,
            _marker: PhantomData,
        })
    }
}

// ---------------------------------------------------------------------------
// Attribute iterator over the parallel C arrays
// ---------------------------------------------------------------------------

struct GenevaAttrIter<'a> {
    keys: *const *const c_char,
    values: *const GenevaAttrValueC,
    len: usize,
    pos: usize,
    _marker: PhantomData<&'a GenevaLogRecordC>,
}

impl<'a> Iterator for GenevaAttrIter<'a> {
    type Item = GenevaAttrRef<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        // Guard against a C caller setting attr_count > 0 with NULL array pointers.
        if self.pos >= self.len || self.keys.is_null() || self.values.is_null() {
            return None;
        }
        // Safety: pos < len, and both pointers are non-null (checked above).
        let key = unsafe { *self.keys.add(self.pos) };
        let val = unsafe { self.values.add(self.pos) };
        self.pos += 1;
        Some(GenevaAttrRef {
            key,
            val,
            _marker: PhantomData,
        })
    }
}

// ---------------------------------------------------------------------------
// LogRecordView impl for GenevaLogRecordC (via reference wrapper)
// ---------------------------------------------------------------------------

struct GenevaLogRecordRef<'a>(&'a GenevaLogRecordC);

impl<'a> LogRecordView for GenevaLogRecordRef<'a> {
    type Attribute<'att>
        = GenevaAttrRef<'att>
    where
        Self: 'att;
    type AttributeIter<'att>
        = GenevaAttrIter<'att>
    where
        Self: 'att;
    type Body<'bod>
        = GenevaBodyRef<'bod>
    where
        Self: 'bod;

    fn time_unix_nano(&self) -> Option<u64> {
        if self.0.time_unix_nano != 0 {
            Some(self.0.time_unix_nano)
        } else {
            None
        }
    }

    fn observed_time_unix_nano(&self) -> Option<u64> {
        if self.0.observed_time_unix_nano != 0 {
            Some(self.0.observed_time_unix_nano)
        } else {
            None
        }
    }

    fn severity_number(&self) -> Option<i32> {
        if self.0.severity_number != 0 {
            Some(self.0.severity_number)
        } else {
            None
        }
    }

    fn severity_text(&self) -> Option<&[u8]> {
        if self.0.severity_text.is_null() {
            return None;
        }
        let bytes = unsafe { CStr::from_ptr(self.0.severity_text) }.to_bytes();
        if bytes.is_empty() {
            None
        } else {
            Some(bytes)
        }
    }

    fn body(&self) -> Option<Self::Body<'_>> {
        if self.0.body.is_null() {
            return None;
        }
        Some(GenevaBodyRef {
            ptr: self.0.body,
            _marker: PhantomData,
        })
    }

    fn attributes(&self) -> Self::AttributeIter<'_> {
        GenevaAttrIter {
            keys: self.0.attr_keys,
            values: self.0.attr_values,
            len: self.0.attr_count,
            pos: 0,
            _marker: PhantomData,
        }
    }

    fn dropped_attributes_count(&self) -> u32 {
        0
    }

    fn flags(&self) -> Option<u32> {
        if self.0.flags_present != 0 {
            Some(self.0.flags)
        } else {
            None
        }
    }

    fn trace_id(&self) -> Option<&[u8; 16]> {
        if self.0.trace_id_present != 0 && self.0.trace_id != [0u8; 16] {
            Some(&self.0.trace_id)
        } else {
            None
        }
    }

    fn span_id(&self) -> Option<&[u8; 8]> {
        if self.0.span_id_present != 0 && self.0.span_id != [0u8; 8] {
            Some(&self.0.span_id)
        } else {
            None
        }
    }

    fn event_name(&self) -> Option<&[u8]> {
        if self.0.event_name.is_null() {
            return None;
        }
        let bytes = unsafe { CStr::from_ptr(self.0.event_name) }.to_bytes();
        if bytes.is_empty() {
            None
        } else {
            Some(bytes)
        }
    }
}

// ---------------------------------------------------------------------------
// View hierarchy: flat slice → single resource → single scope → records
// ---------------------------------------------------------------------------

struct FlatScopeLogs<'a>(&'a [GenevaLogRecordC]);

impl<'a> ScopeLogsView for FlatScopeLogs<'a> {
    type Scope<'s>
        = NoView
    where
        Self: 's;
    type LogRecord<'r>
        = GenevaLogRecordRef<'r>
    where
        Self: 'r;
    type LogRecordsIter<'r>
        = std::iter::Map<
        std::slice::Iter<'r, GenevaLogRecordC>,
        fn(&'r GenevaLogRecordC) -> GenevaLogRecordRef<'r>,
    >
    where
        Self: 'r;

    fn scope(&self) -> Option<Self::Scope<'_>> {
        None
    }

    fn log_records(&self) -> Self::LogRecordsIter<'_> {
        self.0.iter().map(GenevaLogRecordRef)
    }

    fn schema_url(&self) -> Option<&[u8]> {
        None
    }
}

struct FlatResourceLogs<'a>(&'a [GenevaLogRecordC]);

impl<'a> ResourceLogsView for FlatResourceLogs<'a> {
    type Resource<'r>
        = NoView
    where
        Self: 'r;
    type ScopeLogs<'s>
        = FlatScopeLogs<'s>
    where
        Self: 's;
    type ScopesIter<'s>
        = std::iter::Once<FlatScopeLogs<'s>>
    where
        Self: 's;

    fn resource(&self) -> Option<Self::Resource<'_>> {
        None
    }

    fn scopes(&self) -> Self::ScopesIter<'_> {
        std::iter::once(FlatScopeLogs(self.0))
    }

    fn schema_url(&self) -> Option<&[u8]> {
        None
    }
}

struct FlatLogsView<'a>(&'a [GenevaLogRecordC]);

impl<'a> LogsDataView for FlatLogsView<'a> {
    type ResourceLogs<'r>
        = FlatResourceLogs<'r>
    where
        Self: 'r;
    type ResourcesIter<'r>
        = std::iter::Once<FlatResourceLogs<'r>>
    where
        Self: 'r;

    fn resources(&self) -> Self::ResourcesIter<'_> {
        std::iter::once(FlatResourceLogs(self.0))
    }
}

// ---------------------------------------------------------------------------
// FFI function: encode a flat C array of log records (zero-copy, no OTLP)
// ---------------------------------------------------------------------------

/// Encode a flat C array of log records into LZ4-compressed Geneva batches.
///
/// This is the zero-copy path for C/C++ callers: records are read directly
/// from `records` without any intermediate OTLP serialisation.
///
/// # Limitations
/// Each record is treated as a standalone log entry. [`GenevaLogRecordC`] does
/// not expose resource or instrumentation scope attributes, so they cannot be
/// supplied through this path. Use the OTLP path
/// ([`geneva_encode_and_compress_logs`]) to propagate resource and scope
/// attributes into the encoded output.
///
/// # Parameters
/// - `handle`: valid client handle returned by [`geneva_client_new`].
/// - `records`: pointer to an array of `record_count` [`GenevaLogRecordC`] structs.
///   All pointers inside each struct must remain valid for the duration of this call.
/// - `record_count`: number of elements in `records`.
/// - `out_batches`: receives a non-null [`EncodedBatchesHandle`] on success.
///   Must be freed with [`geneva_batches_free`] when no longer needed.
/// - `err_msg_out`: optional caller-supplied buffer for a diagnostic message.
/// - `err_msg_len`: byte capacity of `err_msg_out` (including NUL terminator).
///
/// # Return value
/// [`GenevaError::Success`] on success; an error code otherwise.
///
/// # Safety
/// - `handle` must be a valid pointer returned by `geneva_client_new`.
/// - `records` must point to at least `record_count` initialised `GenevaLogRecordC` values.
/// - Every pointer field inside each `GenevaLogRecordC` must be valid for the duration of this call.
/// - `out_batches` must be non-null.
/// - `err_msg_out` may be `NULL`; if non-null it must point to a buffer of at least `err_msg_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn geneva_encode_and_compress_log_records(
    handle: *mut GenevaClientHandle,
    records: *const GenevaLogRecordC,
    record_count: usize,
    out_batches: *mut *mut EncodedBatchesHandle,
    err_msg_out: *mut c_char,
    err_msg_len: usize,
) -> GenevaError {
    if out_batches.is_null() {
        return GenevaError::NullPointer;
    }
    unsafe { *out_batches = ptr::null_mut() };

    if handle.is_null() {
        return GenevaError::NullPointer;
    }
    if records.is_null() {
        return GenevaError::NullPointer;
    }
    if record_count == 0 {
        return GenevaError::EmptyInput;
    }

    let validation_result = unsafe { validate_handle(handle) };
    if validation_result != GenevaError::Success {
        return validation_result;
    }

    let handle_ref = unsafe { handle.as_ref().unwrap() };

    // Safety: records is non-null and record_count elements are caller-guaranteed valid.
    let slice = unsafe { std::slice::from_raw_parts(records, record_count) };
    let view = FlatLogsView(slice);

    match handle_ref.client.encode_and_compress_logs(&view) {
        Ok(batches) => {
            let h = EncodedBatchesHandle {
                magic: GENEVA_HANDLE_MAGIC,
                batches,
            };
            unsafe { *out_batches = Box::into_raw(Box::new(h)) };
            GenevaError::Success
        }
        Err(e) => {
            unsafe { write_error_if_provided(err_msg_out, err_msg_len, &e) };
            GenevaError::InternalError
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;

    // Build a minimal unsigned JWT with the Endpoint claim and an exp. Matches what extract_endpoint_from_token expects.
    #[allow(dead_code)]
    fn generate_mock_jwt_and_expiry(endpoint: &str, ttl_secs: i64) -> (String, String) {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
        use chrono::{Duration, Utc};

        let header = r#"{"alg":"none","typ":"JWT"}"#;
        let exp = Utc::now() + Duration::seconds(ttl_secs);
        let payload = format!(r#"{{"Endpoint":"{endpoint}","exp":{}}}"#, exp.timestamp());

        let header_b64 = URL_SAFE_NO_PAD.encode(header.as_bytes());
        let payload_b64 = URL_SAFE_NO_PAD.encode(payload.as_bytes());
        let token = format!("{}.{}.{sig}", header_b64, payload_b64, sig = "dummy");

        (token, exp.to_rfc3339())
    }

    #[cfg(feature = "mock_auth")]
    fn make_mock_handle() -> Box<GenevaClientHandle> {
        make_mock_handle_with_logs(LogsConfig {
            default_event_name: None,
            event_name_mapping: None,
            ..Default::default()
        })
    }

    #[cfg(feature = "mock_auth")]
    fn make_mock_handle_with_logs(logs: LogsConfig) -> Box<GenevaClientHandle> {
        let cfg = GenevaClientConfig {
            endpoint: "https://example.invalid".to_string(),
            environment: "test".to_string(),
            account: "test".to_string(),
            namespace: "testns".to_string(),
            account_routing: AccountRouting::new("test-group"),
            region: "testregion".to_string(),
            config_major_version: 1,
            auth_method: AuthMethod::MockAuth,
            tenant: "testtenant".to_string(),
            role_name: "testrole".to_string(),
            role_instance: "testinstance".to_string(),
            identity_components: Vec::new(),
            msi_resource: None,
            logs: Some(logs),
            spans: Some(TracesConfig {
                default_event_name: None,
                event_name_mapping: None,
            }),
            obo_event_map: None,
        };
        let client = GenevaClient::new(cfg).expect("failed to create GenevaClient with MockAuth");
        Box::new(GenevaClientHandle {
            magic: GENEVA_HANDLE_MAGIC,
            client,
        })
    }

    #[cfg(feature = "mock_auth")]
    fn make_mock_handle_with_spans(spans: TracesConfig) -> Box<GenevaClientHandle> {
        let cfg = GenevaClientConfig {
            endpoint: "https://example.invalid".to_string(),
            environment: "test".to_string(),
            account: "test".to_string(),
            namespace: "testns".to_string(),
            account_routing: AccountRouting::new("test-group"),
            region: "testregion".to_string(),
            config_major_version: 1,
            auth_method: AuthMethod::MockAuth,
            tenant: "testtenant".to_string(),
            role_name: "testrole".to_string(),
            role_instance: "testinstance".to_string(),
            identity_components: Vec::new(),
            msi_resource: None,
            logs: Some(LogsConfig {
                default_event_name: None,
                event_name_mapping: None,
                ..Default::default()
            }),
            spans: Some(spans),
            obo_event_map: None,
        };
        let client = GenevaClient::new(cfg).expect("failed to create GenevaClient with MockAuth");
        Box::new(GenevaClientHandle {
            magic: GENEVA_HANDLE_MAGIC,
            client,
        })
    }

    #[test]
    fn test_geneva_client_new_with_null_config() {
        unsafe {
            let mut out: *mut GenevaClientHandle = std::ptr::null_mut();
            let rc = geneva_client_new(std::ptr::null(), &mut out, ptr::null_mut(), 0);
            assert_eq!(rc as u32, GenevaError::NullPointer as u32);
            assert!(out.is_null());
        }
    }

    #[test]
    fn test_upload_batch_sync_with_nulls() {
        unsafe {
            let result = geneva_upload_batch_sync(
                ptr::null_mut(),
                ptr::null(),
                0,
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                ptr::null_mut(),
            );
            assert_eq!(result as u32, GenevaError::NullPointer as u32);
        }
    }

    #[test]
    #[cfg(feature = "otlp_bytes")]
    fn test_encode_with_nulls() {
        unsafe {
            let mut out: *mut EncodedBatchesHandle = std::ptr::null_mut();
            let rc = geneva_encode_and_compress_logs(
                ptr::null_mut(),
                ptr::null(),
                0,
                &mut out,
                ptr::null_mut(),
                0,
            );
            assert_eq!(rc as u32, GenevaError::NullPointer as u32);
            assert!(out.is_null());
        }
    }

    #[test]
    fn test_no_any_value_reports_empty_type() {
        let value = NoAnyValue;
        assert_eq!(value.value_type(), ValueType::Empty);
        assert_eq!(value.as_string(), None);
    }

    #[test]
    fn test_encode_log_records_with_nulls() {
        unsafe {
            // null handle
            let mut out: *mut EncodedBatchesHandle = std::ptr::null_mut();
            let rc = geneva_encode_and_compress_log_records(
                ptr::null_mut(),
                ptr::null(),
                0,
                &mut out,
                ptr::null_mut(),
                0,
            );
            assert_eq!(rc as u32, GenevaError::NullPointer as u32);
            assert!(out.is_null());
        }
    }

    #[test]
    #[cfg(feature = "mock_auth")]
    fn test_encode_log_records_valid_handle_argument_checks() {
        unsafe {
            let mut out: *mut EncodedBatchesHandle = std::ptr::null_mut();
            let mut handle_box = make_mock_handle();
            let handle_ptr: *mut GenevaClientHandle = &mut *handle_box;

            let rc = geneva_encode_and_compress_log_records(
                handle_ptr,
                ptr::null(),
                1,
                &mut out,
                ptr::null_mut(),
                0,
            );
            assert_eq!(rc as u32, GenevaError::NullPointer as u32);
            assert!(out.is_null());

            let dummy_record = GenevaLogRecordC {
                event_name: ptr::null(),
                time_unix_nano: 0,
                observed_time_unix_nano: 0,
                severity_number: 0,
                severity_text: ptr::null(),
                body: ptr::null(),
                trace_id: [0u8; 16],
                trace_id_present: 0,
                span_id: [0u8; 8],
                span_id_present: 0,
                flags: 0,
                flags_present: 0,
                attr_keys: ptr::null(),
                attr_values: ptr::null(),
                attr_count: 0,
            };
            let rc = geneva_encode_and_compress_log_records(
                handle_ptr,
                &dummy_record as *const _,
                0,
                &mut out,
                ptr::null_mut(),
                0,
            );
            assert_eq!(rc as u32, GenevaError::EmptyInput as u32);
            assert!(out.is_null());
        }
    }

    #[test]
    fn test_geneva_client_free_with_null() {
        unsafe {
            // Should not crash
            geneva_client_free(ptr::null_mut());
        }
    }

    #[test]
    fn test_null_field_validation() {
        unsafe {
            // Test with missing endpoint
            let environment = CString::new("test").unwrap();
            let account = CString::new("testaccount").unwrap();
            let namespace = CString::new("testns").unwrap();
            let account_group = CString::new("testgroup").unwrap();
            let region = CString::new("testregion").unwrap();
            let tenant = CString::new("testtenant").unwrap();
            let role_name = CString::new("testrole").unwrap();
            let role_instance = CString::new("testinstance").unwrap();

            let config = GenevaConfig {
                endpoint: ptr::null(), // Missing endpoint should cause failure
                environment: environment.as_ptr(),
                account: account.as_ptr(),
                namespace_name: namespace.as_ptr(),
                account_group: account_group.as_ptr(),
                account_group_mapping: ptr::null(),
                region: region.as_ptr(),
                config_major_version: 1,
                auth_method: 0, // SystemManagedIdentity - union not used
                tenant: tenant.as_ptr(),
                role_name: role_name.as_ptr(),
                role_instance: role_instance.as_ptr(),
                // SAFETY: GenevaAuthConfig only contains raw pointers (*const c_char).
                // Zero-initializing raw pointers creates null pointers, which is valid.
                // The union is never accessed for SystemManagedIdentity (auth_method 0).
                auth: std::mem::zeroed(),
                msi_resource: ptr::null(),
                logs_default_event_name: ptr::null(),
                logs_event_name_mapping: ptr::null(),
                spans_default_event_name: ptr::null(),
                spans_event_name_mapping: ptr::null(),
                obo_map: ptr::null(),
            };

            let mut out: *mut GenevaClientHandle = std::ptr::null_mut();
            let rc = geneva_client_new(&config, &mut out, ptr::null_mut(), 0);
            assert_eq!(rc as u32, GenevaError::MissingEndpoint as u32);
            assert!(out.is_null());
        }
    }

    #[test]
    fn test_invalid_auth_method() {
        unsafe {
            let endpoint = CString::new("https://test.geneva.com").unwrap();
            let environment = CString::new("test").unwrap();
            let account = CString::new("testaccount").unwrap();
            let namespace = CString::new("testns").unwrap();
            let account_group = CString::new("testgroup").unwrap();
            let region = CString::new("testregion").unwrap();
            let tenant = CString::new("testtenant").unwrap();
            let role_name = CString::new("testrole").unwrap();
            let role_instance = CString::new("testinstance").unwrap();

            let config = GenevaConfig {
                endpoint: endpoint.as_ptr(),
                environment: environment.as_ptr(),
                account: account.as_ptr(),
                namespace_name: namespace.as_ptr(),
                account_group: account_group.as_ptr(),
                account_group_mapping: ptr::null(),
                region: region.as_ptr(),
                config_major_version: 1,
                auth_method: 99, // Invalid auth method - union not used
                tenant: tenant.as_ptr(),
                role_name: role_name.as_ptr(),
                role_instance: role_instance.as_ptr(),
                auth: std::mem::zeroed(), // Union not accessed for invalid auth method
                msi_resource: ptr::null(),
                logs_default_event_name: ptr::null(),
                logs_event_name_mapping: ptr::null(),
                spans_default_event_name: ptr::null(),
                spans_event_name_mapping: ptr::null(),
                obo_map: ptr::null(),
            };

            let mut out: *mut GenevaClientHandle = std::ptr::null_mut();
            let rc = geneva_client_new(&config, &mut out, ptr::null_mut(), 0);
            assert_eq!(rc as u32, GenevaError::InvalidAuthMethod as u32);
            assert!(out.is_null());
        }
    }

    #[test]
    fn test_certificate_auth_missing_cert_path() {
        unsafe {
            let endpoint = CString::new("https://test.geneva.com").unwrap();
            let environment = CString::new("test").unwrap();
            let account = CString::new("testaccount").unwrap();
            let namespace = CString::new("testns").unwrap();
            let account_group = CString::new("testgroup").unwrap();
            let region = CString::new("testregion").unwrap();
            let tenant = CString::new("testtenant").unwrap();
            let role_name = CString::new("testrole").unwrap();
            let role_instance = CString::new("testinstance").unwrap();

            let config = GenevaConfig {
                endpoint: endpoint.as_ptr(),
                environment: environment.as_ptr(),
                account: account.as_ptr(),
                namespace_name: namespace.as_ptr(),
                account_group: account_group.as_ptr(),
                account_group_mapping: ptr::null(),
                region: region.as_ptr(),
                config_major_version: 1,
                auth_method: 1, // Certificate auth
                tenant: tenant.as_ptr(),
                role_name: role_name.as_ptr(),
                role_instance: role_instance.as_ptr(),
                auth: GenevaAuthConfig {
                    cert: GenevaCertAuthConfig {
                        cert_path: ptr::null(),
                        cert_password: ptr::null(),
                    },
                },
                msi_resource: ptr::null(),
                logs_default_event_name: ptr::null(),
                logs_event_name_mapping: ptr::null(),
                spans_default_event_name: ptr::null(),
                spans_event_name_mapping: ptr::null(),
                obo_map: ptr::null(),
            };

            let mut out: *mut GenevaClientHandle = std::ptr::null_mut();
            let rc = geneva_client_new(&config, &mut out, ptr::null_mut(), 0);
            assert_eq!(rc as u32, GenevaError::InvalidCertConfig as u32);
            assert!(out.is_null());
        }
    }

    #[test]
    fn test_workload_identity_auth_missing_resource() {
        unsafe {
            let endpoint = CString::new("https://test.geneva.com").unwrap();
            let environment = CString::new("test").unwrap();
            let account = CString::new("testaccount").unwrap();
            let namespace = CString::new("testns").unwrap();
            let account_group = CString::new("testgroup").unwrap();
            let region = CString::new("testregion").unwrap();
            let tenant = CString::new("testtenant").unwrap();
            let role_name = CString::new("testrole").unwrap();
            let role_instance = CString::new("testinstance").unwrap();

            let config = GenevaConfig {
                endpoint: endpoint.as_ptr(),
                environment: environment.as_ptr(),
                account: account.as_ptr(),
                namespace_name: namespace.as_ptr(),
                account_group: account_group.as_ptr(),
                account_group_mapping: ptr::null(),
                region: region.as_ptr(),
                config_major_version: 1,
                auth_method: 2, // Workload Identity
                tenant: tenant.as_ptr(),
                role_name: role_name.as_ptr(),
                role_instance: role_instance.as_ptr(),
                auth: GenevaAuthConfig {
                    workload_identity: GenevaWorkloadIdentityAuthConfig {
                        resource: ptr::null(),
                    },
                },
                msi_resource: ptr::null(),
                logs_default_event_name: ptr::null(),
                logs_event_name_mapping: ptr::null(),
                spans_default_event_name: ptr::null(),
                spans_event_name_mapping: ptr::null(),
                obo_map: ptr::null(),
            };

            let mut out: *mut GenevaClientHandle = std::ptr::null_mut();
            let rc = geneva_client_new(&config, &mut out, ptr::null_mut(), 0);
            assert_eq!(rc as u32, GenevaError::InvalidWorkloadIdentityConfig as u32);
            assert!(out.is_null());
        }
    }

    #[test]
    fn test_user_msi_auth_missing_client_id() {
        unsafe {
            let endpoint = CString::new("https://test.geneva.com").unwrap();
            let environment = CString::new("test").unwrap();
            let account = CString::new("testaccount").unwrap();
            let namespace = CString::new("testns").unwrap();
            let account_group = CString::new("testgroup").unwrap();
            let region = CString::new("testregion").unwrap();
            let tenant = CString::new("testtenant").unwrap();
            let role_name = CString::new("testrole").unwrap();
            let role_instance = CString::new("testinstance").unwrap();

            let config = GenevaConfig {
                endpoint: endpoint.as_ptr(),
                environment: environment.as_ptr(),
                account: account.as_ptr(),
                namespace_name: namespace.as_ptr(),
                account_group: account_group.as_ptr(),
                account_group_mapping: ptr::null(),
                region: region.as_ptr(),
                config_major_version: 1,
                auth_method: 3, // User Managed Identity by client ID
                tenant: tenant.as_ptr(),
                role_name: role_name.as_ptr(),
                role_instance: role_instance.as_ptr(),
                auth: GenevaAuthConfig {
                    user_msi: GenevaUserManagedIdentityAuthConfig {
                        client_id: ptr::null(),
                    },
                },
                msi_resource: ptr::null(),
                logs_default_event_name: ptr::null(),
                logs_event_name_mapping: ptr::null(),
                spans_default_event_name: ptr::null(),
                spans_event_name_mapping: ptr::null(),
                obo_map: ptr::null(),
            };

            let mut out: *mut GenevaClientHandle = std::ptr::null_mut();
            let rc = geneva_client_new(&config, &mut out, ptr::null_mut(), 0);
            assert_eq!(rc as u32, GenevaError::InvalidUserMsiConfig as u32);
            assert!(out.is_null());
        }
    }

    #[test]
    fn test_user_msi_auth_by_object_id_missing() {
        unsafe {
            let endpoint = CString::new("https://test.geneva.com").unwrap();
            let environment = CString::new("test").unwrap();
            let account = CString::new("testaccount").unwrap();
            let namespace = CString::new("testns").unwrap();
            let account_group = CString::new("testgroup").unwrap();
            let region = CString::new("testregion").unwrap();
            let tenant = CString::new("testtenant").unwrap();
            let role_name = CString::new("testrole").unwrap();
            let role_instance = CString::new("testinstance").unwrap();

            let config = GenevaConfig {
                endpoint: endpoint.as_ptr(),
                environment: environment.as_ptr(),
                account: account.as_ptr(),
                namespace_name: namespace.as_ptr(),
                account_group: account_group.as_ptr(),
                account_group_mapping: ptr::null(),
                region: region.as_ptr(),
                config_major_version: 1,
                auth_method: 4, // User Managed Identity by object ID
                tenant: tenant.as_ptr(),
                role_name: role_name.as_ptr(),
                role_instance: role_instance.as_ptr(),
                auth: GenevaAuthConfig {
                    user_msi_objid: GenevaUserManagedIdentityByObjectIdAuthConfig {
                        object_id: ptr::null(),
                    },
                },
                msi_resource: ptr::null(),
                logs_default_event_name: ptr::null(),
                logs_event_name_mapping: ptr::null(),
                spans_default_event_name: ptr::null(),
                spans_event_name_mapping: ptr::null(),
                obo_map: ptr::null(),
            };

            let mut out: *mut GenevaClientHandle = std::ptr::null_mut();
            let rc = geneva_client_new(&config, &mut out, ptr::null_mut(), 0);
            assert_eq!(
                rc as u32,
                GenevaError::InvalidUserMsiByObjectIdConfig as u32
            );
            assert!(out.is_null());
        }
    }

    #[test]
    fn test_user_msi_auth_by_resource_id_missing() {
        unsafe {
            let endpoint = CString::new("https://test.geneva.com").unwrap();
            let environment = CString::new("test").unwrap();
            let account = CString::new("testaccount").unwrap();
            let namespace = CString::new("testns").unwrap();
            let account_group = CString::new("testgroup").unwrap();
            let region = CString::new("testregion").unwrap();
            let tenant = CString::new("testtenant").unwrap();
            let role_name = CString::new("testrole").unwrap();
            let role_instance = CString::new("testinstance").unwrap();

            let config = GenevaConfig {
                endpoint: endpoint.as_ptr(),
                environment: environment.as_ptr(),
                account: account.as_ptr(),
                namespace_name: namespace.as_ptr(),
                account_group: account_group.as_ptr(),
                account_group_mapping: ptr::null(),
                region: region.as_ptr(),
                config_major_version: 1,
                auth_method: 5, // User Managed Identity by resource ID
                tenant: tenant.as_ptr(),
                role_name: role_name.as_ptr(),
                role_instance: role_instance.as_ptr(),
                auth: GenevaAuthConfig {
                    user_msi_resid: GenevaUserManagedIdentityByResourceIdAuthConfig {
                        resource_id: ptr::null(),
                    },
                },
                msi_resource: ptr::null(),
                logs_default_event_name: ptr::null(),
                logs_event_name_mapping: ptr::null(),
                spans_default_event_name: ptr::null(),
                spans_event_name_mapping: ptr::null(),
                obo_map: ptr::null(),
            };

            let mut out: *mut GenevaClientHandle = std::ptr::null_mut();
            let rc = geneva_client_new(&config, &mut out, ptr::null_mut(), 0);
            assert_eq!(
                rc as u32,
                GenevaError::InvalidUserMsiByResourceIdConfig as u32
            );
            assert!(out.is_null());
        }
    }

    #[test]
    fn test_certificate_auth_missing_cert_password() {
        unsafe {
            let endpoint = CString::new("https://test.geneva.com").unwrap();
            let environment = CString::new("test").unwrap();
            let account = CString::new("testaccount").unwrap();
            let namespace = CString::new("testns").unwrap();
            let account_group = CString::new("testgroup").unwrap();
            let region = CString::new("testregion").unwrap();
            let tenant = CString::new("testtenant").unwrap();
            let role_name = CString::new("testrole").unwrap();
            let role_instance = CString::new("testinstance").unwrap();
            let cert_path = CString::new("/path/to/cert.p12").unwrap();

            let config = GenevaConfig {
                endpoint: endpoint.as_ptr(),
                environment: environment.as_ptr(),
                account: account.as_ptr(),
                namespace_name: namespace.as_ptr(),
                account_group: account_group.as_ptr(),
                account_group_mapping: ptr::null(),
                region: region.as_ptr(),
                config_major_version: 1,
                auth_method: 1, // Certificate auth
                tenant: tenant.as_ptr(),
                role_name: role_name.as_ptr(),
                role_instance: role_instance.as_ptr(),
                auth: GenevaAuthConfig {
                    cert: GenevaCertAuthConfig {
                        cert_path: cert_path.as_ptr(),
                        cert_password: ptr::null(),
                    },
                },
                msi_resource: ptr::null(),
                logs_default_event_name: ptr::null(),
                logs_event_name_mapping: ptr::null(),
                spans_default_event_name: ptr::null(),
                spans_event_name_mapping: ptr::null(),
                obo_map: ptr::null(),
            };

            let mut out: *mut GenevaClientHandle = std::ptr::null_mut();
            let rc = geneva_client_new(&config, &mut out, ptr::null_mut(), 0);
            assert_eq!(rc as u32, GenevaError::InvalidCertConfig as u32);
            assert!(out.is_null());
        }
    }

    #[test]
    fn test_batches_len_with_null() {
        unsafe {
            let n = geneva_batches_len(ptr::null());
            assert_eq!(n, 0, "batches_len should return 0 for null pointer");
        }
    }

    #[test]
    fn test_batches_free_with_null() {
        unsafe {
            geneva_batches_free(ptr::null_mut());
        }
    }

    #[test]
    fn test_convert_account_group_mapping_success() {
        let event = CString::new("SecurityEvent").unwrap();
        let group = CString::new("security").unwrap();
        let entries = [FfiAccountGroupMapEntry {
            event_name: event.as_ptr(),
            account_group: group.as_ptr(),
        }];
        let mapping = FfiAccountGroupMapping {
            entries: entries.as_ptr(),
            count: entries.len(),
        };

        let converted =
            unsafe { convert_account_group_mapping(&mapping) }.expect("conversion should succeed");
        assert_eq!(
            converted.get("SecurityEvent").map(String::as_str),
            Some("security")
        );
    }

    #[test]
    fn test_convert_account_group_mapping_rejects_duplicate_event() {
        let event = CString::new("SecurityEvent").unwrap();
        let security = CString::new("security").unwrap();
        let audit = CString::new("audit").unwrap();
        let entries = [
            FfiAccountGroupMapEntry {
                event_name: event.as_ptr(),
                account_group: security.as_ptr(),
            },
            FfiAccountGroupMapEntry {
                event_name: event.as_ptr(),
                account_group: audit.as_ptr(),
            },
        ];
        let mapping = FfiAccountGroupMapping {
            entries: entries.as_ptr(),
            count: entries.len(),
        };

        let error = unsafe { convert_account_group_mapping(&mapping) }
            .expect_err("duplicate events must be rejected");
        assert!(error.contains("duplicate event name"));
    }

    #[test]
    fn test_convert_logs_event_name_mapping_event_name_success() {
        let source_a = CString::new("EventA").unwrap();
        let source_b = CString::new("EventB").unwrap();
        let dest_a = CString::new("TableA").unwrap();

        let entries = [
            FfiLogsEventNameMapEntry {
                source_value: source_a.as_ptr(),
                destination_event_name: dest_a.as_ptr(),
            },
            FfiLogsEventNameMapEntry {
                source_value: source_b.as_ptr(),
                destination_event_name: ptr::null(),
            },
        ];
        let mapping = FfiLogsEventNameMapping {
            routing_key_kind: 0,
            routing_key_name: ptr::null(),
            entries: entries.as_ptr(),
            count: entries.len(),
        };

        let converted =
            unsafe { convert_logs_event_name_mapping(&mapping as *const FfiLogsEventNameMapping) }
                .expect("conversion should succeed")
                .expect("mapping should be present");

        match converted.routing_key {
            LogsEventNameRoutingKey::EventName => {}
            _ => panic!("expected EventName routing key"),
        }
        assert_eq!(
            converted.events.get("EventA").cloned().flatten().as_deref(),
            Some("TableA")
        );
        assert_eq!(converted.events.get("EventB").cloned().flatten(), None);
    }

    #[test]
    fn test_convert_logs_event_name_mapping_event_name_rejects_routing_key_name() {
        let source = CString::new("EventA").unwrap();
        let dest = CString::new("TableA").unwrap();
        let invalid_key_name = CString::new("scope.name").unwrap();

        let entries = [FfiLogsEventNameMapEntry {
            source_value: source.as_ptr(),
            destination_event_name: dest.as_ptr(),
        }];
        let mapping = FfiLogsEventNameMapping {
            routing_key_kind: 0,
            routing_key_name: invalid_key_name.as_ptr(),
            entries: entries.as_ptr(),
            count: entries.len(),
        };

        let result =
            unsafe { convert_logs_event_name_mapping(&mapping as *const FfiLogsEventNameMapping) };
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("must not be provided"));
    }

    #[test]
    fn test_convert_logs_event_name_mapping_rejects_zero_count_with_valid_kind() {
        let key_name = CString::new("cluster").unwrap();
        // Non-null mapping, valid attribute kind, but no entries: must be rejected
        // (not silently treated as "routing disabled").
        let mapping = FfiLogsEventNameMapping {
            routing_key_kind: 1,
            routing_key_name: key_name.as_ptr(),
            entries: ptr::null(),
            count: 0,
        };

        let result =
            unsafe { convert_logs_event_name_mapping(&mapping as *const FfiLogsEventNameMapping) };
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("entries must be non-null"));
    }

    #[test]
    fn test_convert_logs_event_name_mapping_rejects_duplicate_source_value() {
        let source_a = CString::new("clusterA").unwrap();
        let source_dup = CString::new("clusterA").unwrap();
        let dest_a = CString::new("TableA").unwrap();
        let dest_b = CString::new("TableB").unwrap();
        let routing_key_name = CString::new("cluster").unwrap();

        let entries = [
            FfiLogsEventNameMapEntry {
                source_value: source_a.as_ptr(),
                destination_event_name: dest_a.as_ptr(),
            },
            FfiLogsEventNameMapEntry {
                source_value: source_dup.as_ptr(),
                destination_event_name: dest_b.as_ptr(),
            },
        ];
        let mapping = FfiLogsEventNameMapping {
            routing_key_kind: 3,
            routing_key_name: routing_key_name.as_ptr(),
            entries: entries.as_ptr(),
            count: entries.len(),
        };

        let result =
            unsafe { convert_logs_event_name_mapping(&mapping as *const FfiLogsEventNameMapping) };
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("duplicate"));
    }

    #[test]
    fn test_convert_logs_event_name_mapping_rejects_blank_source_value() {
        let blank_source = CString::new("   ").unwrap();
        let dest = CString::new("TableA").unwrap();

        let entries = [FfiLogsEventNameMapEntry {
            source_value: blank_source.as_ptr(),
            destination_event_name: dest.as_ptr(),
        }];
        let mapping = FfiLogsEventNameMapping {
            routing_key_kind: 0,
            routing_key_name: ptr::null(),
            entries: entries.as_ptr(),
            count: entries.len(),
        };

        let result =
            unsafe { convert_logs_event_name_mapping(&mapping as *const FfiLogsEventNameMapping) };
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("must not be blank"));
    }

    #[test]
    fn test_convert_spans_event_name_mapping_rejects_blank_routing_key_name() {
        let blank_key = CString::new(" ").unwrap();
        let source = CString::new("SpanA").unwrap();
        let dest = CString::new("TableA").unwrap();

        let entries = [FfiSpansEventNameMapEntry {
            source_value: source.as_ptr(),
            destination_event_name: dest.as_ptr(),
        }];
        let mapping = FfiSpansEventNameMapping {
            routing_key_kind: 3,
            routing_key_name: blank_key.as_ptr(),
            entries: entries.as_ptr(),
            count: entries.len(),
        };

        let result = unsafe {
            convert_spans_event_name_mapping(&mapping as *const FfiSpansEventNameMapping)
        };
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("must not be blank"));
    }

    #[test]
    fn test_convert_spans_event_name_mapping_rejects_zero_count_with_valid_kind() {
        let key_name = CString::new("cluster").unwrap();
        // Non-null mapping, valid attribute kind, but no entries: must be rejected.
        let mapping = FfiSpansEventNameMapping {
            routing_key_kind: 3,
            routing_key_name: key_name.as_ptr(),
            entries: ptr::null(),
            count: 0,
        };

        let result = unsafe {
            convert_spans_event_name_mapping(&mapping as *const FfiSpansEventNameMapping)
        };
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("entries must be non-null"));
    }

    #[test]
    fn test_convert_spans_event_name_mapping_rejects_invalid_kind() {
        let source = CString::new("SpanA").unwrap();
        // routing_key_kind=0 is invalid for spans (no event-name concept).
        let entries = [FfiSpansEventNameMapEntry {
            source_value: source.as_ptr(),
            destination_event_name: ptr::null(),
        }];
        let mapping = FfiSpansEventNameMapping {
            routing_key_kind: 0,
            routing_key_name: ptr::null(),
            entries: entries.as_ptr(),
            count: entries.len(),
        };

        let result = unsafe {
            convert_spans_event_name_mapping(&mapping as *const FfiSpansEventNameMapping)
        };
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("invalid value"));
    }

    #[test]
    fn test_convert_logs_event_name_mapping_null_returns_none() {
        let result = unsafe { convert_logs_event_name_mapping(ptr::null()) }
            .expect("null mapping should be Ok");
        assert!(result.is_none());
    }

    #[test]
    fn test_convert_spans_event_name_mapping_span_attribute_success() {
        let source_a = CString::new("SpanA").unwrap();
        let source_b = CString::new("SpanB").unwrap();
        let dest_a = CString::new("TableA").unwrap();
        let routing_key = CString::new("cluster").unwrap();

        let entries = [
            FfiSpansEventNameMapEntry {
                source_value: source_a.as_ptr(),
                destination_event_name: dest_a.as_ptr(),
            },
            FfiSpansEventNameMapEntry {
                source_value: source_b.as_ptr(),
                destination_event_name: ptr::null(),
            },
        ];
        let mapping = FfiSpansEventNameMapping {
            routing_key_kind: 3,
            routing_key_name: routing_key.as_ptr(),
            entries: entries.as_ptr(),
            count: entries.len(),
        };

        let converted = unsafe {
            convert_spans_event_name_mapping(&mapping as *const FfiSpansEventNameMapping)
        }
        .expect("conversion should succeed")
        .expect("mapping should be present");

        match converted.routing_key {
            SpanEventNameRoutingKey::SpanAttribute(ref key) => assert_eq!(key, "cluster"),
            _ => panic!("expected SpanAttribute routing key"),
        }
        assert_eq!(
            converted.events.get("SpanA").cloned().flatten().as_deref(),
            Some("TableA")
        );
        assert_eq!(converted.events.get("SpanB").cloned().flatten(), None);
    }

    // Builds an `FfiLogsEventNameMapping` from owned specs (keeping the backing
    // CStrings alive for the duration of the conversion) and converts it. A `None`
    // source/destination/name is passed as a null pointer.
    fn convert_logs_with(
        kind: u32,
        name: Option<&str>,
        entries_spec: &[(Option<&str>, Option<&str>)],
    ) -> Result<Option<LogsEventNameMapping>, String> {
        let name_c = name.map(|n| CString::new(n).unwrap());
        let sources: Vec<Option<CString>> = entries_spec
            .iter()
            .map(|(s, _)| s.map(|v| CString::new(v).unwrap()))
            .collect();
        let dests: Vec<Option<CString>> = entries_spec
            .iter()
            .map(|(_, d)| d.map(|v| CString::new(v).unwrap()))
            .collect();
        let entries: Vec<FfiLogsEventNameMapEntry> = sources
            .iter()
            .zip(dests.iter())
            .map(|(s, d)| FfiLogsEventNameMapEntry {
                source_value: s.as_ref().map_or(ptr::null(), |v| v.as_ptr()),
                destination_event_name: d.as_ref().map_or(ptr::null(), |v| v.as_ptr()),
            })
            .collect();
        let mapping = FfiLogsEventNameMapping {
            routing_key_kind: kind,
            routing_key_name: name_c.as_ref().map_or(ptr::null(), |n| n.as_ptr()),
            entries: entries.as_ptr(),
            count: entries.len(),
        };
        unsafe { convert_logs_event_name_mapping(&mapping as *const FfiLogsEventNameMapping) }
    }

    fn convert_spans_with(
        kind: u32,
        name: Option<&str>,
        entries_spec: &[(Option<&str>, Option<&str>)],
    ) -> Result<Option<SpanEventNameMapping>, String> {
        let name_c = name.map(|n| CString::new(n).unwrap());
        let sources: Vec<Option<CString>> = entries_spec
            .iter()
            .map(|(s, _)| s.map(|v| CString::new(v).unwrap()))
            .collect();
        let dests: Vec<Option<CString>> = entries_spec
            .iter()
            .map(|(_, d)| d.map(|v| CString::new(v).unwrap()))
            .collect();
        let entries: Vec<FfiSpansEventNameMapEntry> = sources
            .iter()
            .zip(dests.iter())
            .map(|(s, d)| FfiSpansEventNameMapEntry {
                source_value: s.as_ref().map_or(ptr::null(), |v| v.as_ptr()),
                destination_event_name: d.as_ref().map_or(ptr::null(), |v| v.as_ptr()),
            })
            .collect();
        let mapping = FfiSpansEventNameMapping {
            routing_key_kind: kind,
            routing_key_name: name_c.as_ref().map_or(ptr::null(), |n| n.as_ptr()),
            entries: entries.as_ptr(),
            count: entries.len(),
        };
        unsafe { convert_spans_event_name_mapping(&mapping as *const FfiSpansEventNameMapping) }
    }

    #[test]
    fn test_convert_logs_event_name_mapping_attribute_kinds_success() {
        let entries = [(Some("clusterA"), Some("TableA"))];

        let r1 = convert_logs_with(1, Some("res.key"), &entries)
            .unwrap()
            .unwrap();
        assert!(
            matches!(r1.routing_key, LogsEventNameRoutingKey::ResourceAttribute(ref k) if k == "res.key")
        );

        let r2 = convert_logs_with(2, Some("scope.key"), &entries)
            .unwrap()
            .unwrap();
        assert!(
            matches!(r2.routing_key, LogsEventNameRoutingKey::ScopeAttribute(ref k) if k == "scope.key")
        );

        let r3 = convert_logs_with(3, Some("rec.key"), &entries)
            .unwrap()
            .unwrap();
        assert!(
            matches!(r3.routing_key, LogsEventNameRoutingKey::LogRecordAttribute(ref k) if k == "rec.key")
        );
        assert_eq!(
            r3.events.get("clusterA").cloned().flatten().as_deref(),
            Some("TableA")
        );
    }

    #[test]
    fn test_convert_logs_event_name_mapping_attribute_kinds_require_name() {
        let entries = [(Some("clusterA"), Some("TableA"))];
        for kind in [1u32, 2, 3] {
            let err = convert_logs_with(kind, None, &entries).unwrap_err();
            assert!(err.contains("is required"), "kind {kind}: {err}");
        }
    }

    #[test]
    fn test_convert_logs_event_name_mapping_invalid_kind() {
        let entries = [(Some("clusterA"), Some("TableA"))];
        let err = convert_logs_with(99, None, &entries).unwrap_err();
        assert!(err.contains("invalid value"), "{err}");
    }

    #[test]
    fn test_convert_logs_event_name_mapping_rejects_null_source_value() {
        let entries = [(None, Some("TableA"))];
        let err = convert_logs_with(0, None, &entries).unwrap_err();
        assert!(err.contains("is null"), "{err}");
    }

    #[test]
    fn test_convert_spans_event_name_mapping_resource_and_scope_kinds_success() {
        let entries = [(Some("clusterA"), Some("TableA"))];

        let r1 = convert_spans_with(1, Some("res.key"), &entries)
            .unwrap()
            .unwrap();
        assert!(
            matches!(r1.routing_key, SpanEventNameRoutingKey::ResourceAttribute(ref k) if k == "res.key")
        );

        let r2 = convert_spans_with(2, Some("scope.key"), &entries)
            .unwrap()
            .unwrap();
        assert!(
            matches!(r2.routing_key, SpanEventNameRoutingKey::ScopeAttribute(ref k) if k == "scope.key")
        );
    }

    #[test]
    fn test_convert_spans_event_name_mapping_attribute_kinds_require_name() {
        let entries = [(Some("clusterA"), Some("TableA"))];
        for kind in [1u32, 2, 3] {
            let err = convert_spans_with(kind, None, &entries).unwrap_err();
            assert!(err.contains("is required"), "kind {kind}: {err}");
        }
    }

    #[test]
    fn test_convert_spans_event_name_mapping_rejects_null_source_value() {
        let entries = [(None, Some("TableA"))];
        let err = convert_spans_with(3, Some("cluster"), &entries).unwrap_err();
        assert!(err.contains("is null"), "{err}");
    }

    #[test]
    #[cfg(feature = "mock_auth")]
    fn test_encode_spans_event_name_mapping_splits_batches() {
        let spans = TracesConfig {
            default_event_name: Some("AppTrace".to_string()),
            event_name_mapping: Some(SpanEventNameMapping {
                routing_key: SpanEventNameRoutingKey::SpanAttribute("cluster".to_string()),
                events: std::collections::HashMap::from([
                    ("A".to_string(), Some("TraceA".to_string())),
                    ("B".to_string(), Some("TraceB".to_string())),
                ]),
            }),
        };

        let handle_box = make_mock_handle_with_spans(spans);
        let handle_ptr: *mut GenevaClientHandle = Box::into_raw(handle_box);

        let request = ExportTraceServiceRequest {
            resource_spans: vec![opentelemetry_proto::tonic::trace::v1::ResourceSpans {
                scope_spans: vec![opentelemetry_proto::tonic::trace::v1::ScopeSpans {
                    spans: vec![
                        opentelemetry_proto::tonic::trace::v1::Span {
                            attributes: vec![opentelemetry_proto::tonic::common::v1::KeyValue {
                                key: "cluster".to_string(),
                                key_strindex: 0,
                                value: Some(opentelemetry_proto::tonic::common::v1::AnyValue {
                                    value: Some(
                                        opentelemetry_proto::tonic::common::v1::any_value::Value::StringValue(
                                            "A".to_string(),
                                        ),
                                    ),
                                }),
                            }],
                            ..Default::default()
                        },
                        opentelemetry_proto::tonic::trace::v1::Span {
                            attributes: vec![opentelemetry_proto::tonic::common::v1::KeyValue {
                                key: "cluster".to_string(),
                                key_strindex: 0,
                                value: Some(opentelemetry_proto::tonic::common::v1::AnyValue {
                                    value: Some(
                                        opentelemetry_proto::tonic::common::v1::any_value::Value::StringValue(
                                            "B".to_string(),
                                        ),
                                    ),
                                }),
                            }],
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };

        let bytes = request.encode_to_vec();
        let mut out: *mut EncodedBatchesHandle = ptr::null_mut();
        let rc = unsafe {
            geneva_encode_and_compress_spans(
                handle_ptr,
                bytes.as_ptr(),
                bytes.len(),
                &mut out,
                ptr::null_mut(),
                0,
            )
        };
        assert_eq!(rc as u32, GenevaError::Success as u32);
        assert!(!out.is_null());
        unsafe {
            assert_eq!(geneva_batches_len(out), 2);
            geneva_batches_free(out);
            let _ = Box::from_raw(handle_ptr);
        }
    }

    #[test]
    #[cfg(feature = "mock_auth")]
    fn test_encode_log_records_event_name_mapping_splits_batches() {
        unsafe {
            let mut events = std::collections::HashMap::new();
            events.insert("EventA".to_string(), Some("TableA".to_string()));
            events.insert("EventB".to_string(), Some("TableB".to_string()));

            let logs = LogsConfig {
                default_event_name: None,
                event_name_mapping: Some(LogsEventNameMapping {
                    routing_key: LogsEventNameRoutingKey::EventName,
                    events,
                }),
                ..Default::default()
            };

            let mut handle_box = make_mock_handle_with_logs(logs);
            let handle_ptr: *mut GenevaClientHandle = &mut *handle_box;

            let mut out: *mut EncodedBatchesHandle = ptr::null_mut();

            let event_a = CString::new("EventA").unwrap();
            let event_b = CString::new("EventB").unwrap();
            let mut records = Vec::new();
            for i in 0..10 {
                let event_name = if i % 2 == 0 {
                    event_a.as_ptr()
                } else {
                    event_b.as_ptr()
                };
                records.push(GenevaLogRecordC {
                    event_name,
                    time_unix_nano: 0,
                    observed_time_unix_nano: (i + 1) as u64,
                    severity_number: 9,
                    severity_text: ptr::null(),
                    body: ptr::null(),
                    trace_id: [0u8; 16],
                    trace_id_present: 0,
                    span_id: [0u8; 8],
                    span_id_present: 0,
                    flags: 0,
                    flags_present: 0,
                    attr_keys: ptr::null(),
                    attr_values: ptr::null(),
                    attr_count: 0,
                });
            }

            let rc = geneva_encode_and_compress_log_records(
                handle_ptr,
                records.as_ptr(),
                records.len(),
                &mut out,
                ptr::null_mut(),
                0,
            );
            assert_eq!(rc as u32, GenevaError::Success as u32);
            assert!(!out.is_null());
            assert_eq!(
                geneva_batches_len(out),
                2,
                "records should route into two destination tables"
            );

            geneva_batches_free(out);
        }
    }

    // Integration-style test: encode via FFI then upload via FFI using MockAuth + Wiremock server.
    // Uses otlp_builder to construct an ExportLogsServiceRequest payload.
    #[test]
    #[cfg(all(feature = "mock_auth", feature = "otlp_bytes"))]
    fn test_encode_and_upload_with_mock_server() {
        use otlp_builder::builder::build_otlp_logs_minimal;
        use wiremock::matchers::{method, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // Start mock server on the shared runtime used by the FFI code
        let mock_server = runtime().block_on(async { MockServer::start().await });
        let ingestion_endpoint = mock_server.uri();

        // Build JWT dynamically so the Endpoint claim matches the mock server, and compute a fresh expiry
        let (auth_token, auth_token_expiry) =
            generate_mock_jwt_and_expiry(&ingestion_endpoint, 24 * 3600);

        // Mock config service (GET)
        runtime().block_on(async {
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_string(format!(
                    r#"{{
                        "IngestionGatewayInfo": {{
                            "Endpoint": "{ingestion_endpoint}",
                            "AuthToken": "{auth_token}",
                            "AuthTokenExpiryTime": "{auth_token_expiry}"
                        }},
                        "StorageAccountKeys": [{{
                            "AccountMonikerName": "testdiagaccount",
                            "AccountGroupName": "test-group",
                            "IsPrimaryMoniker": true
                        }}],
                        "TagId": "test"
                    }}"#
                )))
                .mount(&mock_server)
                .await;

            // Mock ingestion service (POST)
            Mock::given(method("POST"))
                .and(query_param("moniker", "testdiagaccount"))
                .respond_with(
                    ResponseTemplate::new(202).set_body_string(r#"{"ticket":"accepted"}"#),
                )
                .expect(1)
                .mount(&mock_server)
                .await;
        });

        // Build a real GenevaClient using MockAuth (no mTLS), then wrap it in the FFI handle.
        let cfg = GenevaClientConfig {
            endpoint: mock_server.uri(),
            environment: "test".to_string(),
            account: "test".to_string(),
            namespace: "testns".to_string(),
            account_routing: AccountRouting::new("test-group"),
            region: "testregion".to_string(),
            config_major_version: 1,
            auth_method: AuthMethod::MockAuth,
            tenant: "testtenant".to_string(),
            role_name: "testrole".to_string(),
            role_instance: "testinstance".to_string(),
            identity_components: Vec::new(),
            msi_resource: None,
            logs: Some(LogsConfig {
                default_event_name: None,
                event_name_mapping: None,
                ..Default::default()
            }),
            spans: Some(TracesConfig {
                default_event_name: None,
                event_name_mapping: None,
            }),
            obo_event_map: None,
        };
        let client = GenevaClient::new(cfg).expect("failed to create GenevaClient with MockAuth");

        // Wrap into an FFI-compatible handle
        let handle = GenevaClientHandle {
            magic: GENEVA_HANDLE_MAGIC,
            client,
        };
        // Keep the boxed handle alive until we explicitly free it via FFI
        let mut handle_box = Box::new(handle);
        let handle_ptr: *mut GenevaClientHandle = &mut *handle_box;

        // Build minimal OTLP logs payload bytes using the test helper
        let bytes = build_otlp_logs_minimal("TestEvent", "hello-world", Some(("rk", "rv")));

        // Encode via FFI
        let mut batches_ptr: *mut EncodedBatchesHandle = std::ptr::null_mut();
        let rc = unsafe {
            geneva_encode_and_compress_logs(
                handle_ptr,
                bytes.as_ptr(),
                bytes.len(),
                &mut batches_ptr,
                ptr::null_mut(),
                0,
            )
        };
        assert_eq!(rc as u32, GenevaError::Success as u32, "encode failed");
        assert!(
            !batches_ptr.is_null(),
            "out_batches should be non-null on success"
        );

        // Validate number of batches and upload first batch via FFI (sync)
        let len = unsafe { geneva_batches_len(batches_ptr) };
        assert!(len >= 1, "expected at least one encoded batch");

        let upload_result = unsafe {
            geneva_upload_batch_sync(
                handle_ptr,
                batches_ptr as *const _,
                0,
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        assert_eq!(
            upload_result as u32,
            GenevaError::Success as u32,
            "upload failed"
        );
        runtime().block_on(mock_server.verify());

        // Cleanup: free batches and client
        unsafe {
            geneva_batches_free(batches_ptr);
        }
        // Transfer ownership of handle_box to the FFI free function
        let raw_handle = Box::into_raw(handle_box);
        unsafe {
            geneva_client_free(raw_handle);
        }

        // Keep mock_server in scope until end of test
        drop(mock_server);
    }

    // Verifies fixed-table routing for OTLP logs:
    // multiple different record event names coalesce into one batch, and the
    // upload uses the log table name as the event query param.
    #[test]
    #[cfg(all(feature = "mock_auth", feature = "otlp_bytes"))]
    fn test_encode_batching_by_event_name_and_upload() {
        use wiremock::http::Method;
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // Start mock server
        let mock_server = runtime().block_on(async { MockServer::start().await });
        let ingestion_endpoint = mock_server.uri();
        let (auth_token, auth_token_expiry) =
            generate_mock_jwt_and_expiry(&ingestion_endpoint, 24 * 3600);

        // Mock Geneva Config (GET) and Ingestion (POST)
        runtime().block_on(async {
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_string(format!(
                    r#"{{
                        "IngestionGatewayInfo": {{
                            "Endpoint": "{ingestion_endpoint}",
                            "AuthToken": "{auth_token}",
                            "AuthTokenExpiryTime": "{auth_token_expiry}"
                        }},
                        "StorageAccountKeys": [{{
                            "AccountMonikerName": "testdiagaccount",
                            "AccountGroupName": "test-group",
                            "IsPrimaryMoniker": true
                        }}],
                        "TagId": "test"
                    }}"#
                )))
                .mount(&mock_server)
                .await;

            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(202).set_body_string(r#"{"ticket":"accepted"}"#),
                )
                .mount(&mock_server)
                .await;
        });

        // Build client with MockAuth
        let cfg = GenevaClientConfig {
            endpoint: mock_server.uri(),
            environment: "test".to_string(),
            account: "test".to_string(),
            namespace: "testns".to_string(),
            account_routing: AccountRouting::new("test-group"),
            region: "testregion".to_string(),
            config_major_version: 1,
            auth_method: AuthMethod::MockAuth,
            tenant: "testtenant".to_string(),
            role_name: "testrole".to_string(),
            role_instance: "testinstance".to_string(),
            identity_components: Vec::new(),
            msi_resource: None,
            logs: Some(LogsConfig {
                default_event_name: None,
                event_name_mapping: None,
                ..Default::default()
            }),
            spans: Some(TracesConfig {
                default_event_name: None,
                event_name_mapping: None,
            }),
            obo_event_map: None,
        };
        let client = GenevaClient::new(cfg).expect("failed to create GenevaClient with MockAuth");

        // Wrap client into FFI handle
        let mut handle_box = Box::new(GenevaClientHandle {
            magic: GENEVA_HANDLE_MAGIC,
            client,
        });
        let handle_ptr: *mut GenevaClientHandle = &mut *handle_box;

        // Build ExportLogsServiceRequest with two different event_names
        let log1 = opentelemetry_proto::tonic::logs::v1::LogRecord {
            observed_time_unix_nano: 1_700_000_000_000_000_001,
            event_name: "EventA".to_string(),
            severity_number: 9,
            ..Default::default()
        };
        let log2 = opentelemetry_proto::tonic::logs::v1::LogRecord {
            observed_time_unix_nano: 1_700_000_000_000_000_002,
            event_name: "EventB".to_string(),
            severity_number: 10,
            ..Default::default()
        };
        let scope_logs = opentelemetry_proto::tonic::logs::v1::ScopeLogs {
            log_records: vec![log1, log2],
            ..Default::default()
        };
        let resource_logs = opentelemetry_proto::tonic::logs::v1::ResourceLogs {
            scope_logs: vec![scope_logs],
            ..Default::default()
        };
        let req = opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest {
            resource_logs: vec![resource_logs],
        };
        let bytes = req.encode_to_vec();

        // Encode via FFI
        let mut batches_ptr: *mut EncodedBatchesHandle = std::ptr::null_mut();
        let rc = unsafe {
            geneva_encode_and_compress_logs(
                handle_ptr,
                bytes.as_ptr(),
                bytes.len(),
                &mut batches_ptr,
                ptr::null_mut(),
                0,
            )
        };
        assert_eq!(rc as u32, GenevaError::Success as u32, "encode failed");
        assert!(!batches_ptr.is_null());

        // Fixed-table routing coalesces different record event names into one batch.
        let len = unsafe { geneva_batches_len(batches_ptr) };
        assert_eq!(len, 1, "expected one batch for the log table");

        // Upload all batches
        for i in 0..len {
            let mut error = [0 as c_char; 512];
            let result = unsafe {
                geneva_upload_batch_sync(
                    handle_ptr,
                    batches_ptr as *const _,
                    i,
                    error.as_mut_ptr(),
                    error.len(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            };
            let message = unsafe { CStr::from_ptr(error.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            assert_eq!(
                result as u32,
                GenevaError::Success as u32,
                "batch upload failed: {message}"
            );
        }

        // Verify requests use the fixed Log table name in their URLs.
        let (urls, has_log_event) = runtime().block_on(async {
            use tokio::time::{sleep, Duration};
            let mut last_urls: Vec<String> = Vec::new();
            for _ in 0..200 {
                let reqs = mock_server.received_requests().await.unwrap();
                let posts: Vec<String> = reqs
                    .iter()
                    .filter(|r| r.method == Method::POST)
                    .map(|r| r.url.to_string())
                    .collect();

                let has_log_event = posts.iter().any(|u| u.contains("event=Log"));
                if has_log_event {
                    return (posts, true);
                }

                if !posts.is_empty() {
                    last_urls = posts.clone();
                }

                sleep(Duration::from_millis(20)).await;
            }

            if last_urls.is_empty() {
                let reqs = mock_server.received_requests().await.unwrap();
                last_urls = reqs.into_iter().map(|r| r.url.to_string()).collect();
            }
            let has_log_event = last_urls.iter().any(|u| u.contains("event=Log"));
            (last_urls, has_log_event)
        });
        assert!(
            has_log_event,
            "Expected request containing event=Log; got: {urls:?}"
        );

        // Cleanup
        unsafe { geneva_batches_free(batches_ptr) };
        let raw_handle = Box::into_raw(handle_box);
        unsafe { geneva_client_free(raw_handle) };
        drop(mock_server);
    }

    // Success-path test for the zero-copy log record path (FlatLogsView).
    #[test]
    #[cfg(feature = "mock_auth")]
    fn test_encode_log_records_success() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock_server = runtime().block_on(async { MockServer::start().await });
        let ingestion_endpoint = mock_server.uri();
        let (auth_token, auth_token_expiry) =
            generate_mock_jwt_and_expiry(&ingestion_endpoint, 24 * 3600);

        runtime().block_on(async {
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_string(format!(
                    r#"{{
                        "IngestionGatewayInfo": {{
                            "Endpoint": "{ingestion_endpoint}",
                            "AuthToken": "{auth_token}",
                            "AuthTokenExpiryTime": "{auth_token_expiry}"
                        }},
                        "StorageAccountKeys": [{{"AccountMonikerName":"m","AccountGroupName":"g","IsPrimaryMoniker":true}}],
                        "TagId": "test"
                    }}"#
                )))
                .mount(&mock_server)
                .await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(202).set_body_string(r#"{"ticket":"accepted"}"#),
                )
                .mount(&mock_server)
                .await;
        });

        let cfg = GenevaClientConfig {
            endpoint: mock_server.uri(),
            environment: "test".to_string(),
            account: "test".to_string(),
            namespace: "testns".to_string(),
            account_routing: AccountRouting::new("test-group"),
            region: "testregion".to_string(),
            config_major_version: 1,
            auth_method: AuthMethod::MockAuth,
            tenant: "testtenant".to_string(),
            role_name: "testrole".to_string(),
            role_instance: "testinstance".to_string(),
            identity_components: Vec::new(),
            msi_resource: None,
            logs: Some(LogsConfig {
                default_event_name: None,
                event_name_mapping: None,
                ..Default::default()
            }),
            spans: Some(TracesConfig {
                default_event_name: None,
                event_name_mapping: None,
            }),
            obo_event_map: None,
        };
        let client = GenevaClient::new(cfg).expect("failed to create GenevaClient with MockAuth");
        let mut handle_box = Box::new(GenevaClientHandle {
            magic: GENEVA_HANDLE_MAGIC,
            client,
        });
        let handle_ptr: *mut GenevaClientHandle = &mut *handle_box;

        // Build two C log records with different event names and attributes.
        let key1 = std::ffi::CString::new("http.status").unwrap();
        let body1 = std::ffi::CString::new("request handled").unwrap();
        let key2 = std::ffi::CString::new("error.kind").unwrap();
        let body2 = std::ffi::CString::new("timeout").unwrap();
        let event1 = std::ffi::CString::new("HttpLog").unwrap();
        let event2 = std::ffi::CString::new("ErrorLog").unwrap();

        let attr_keys1 = [key1.as_ptr()];
        let attr_vals1 = [GenevaAttrValueC {
            tag: GenevaAttrType::Int64 as u8,
            data: GenevaAttrData { int64_val: 200 },
        }];
        let attr_keys2 = [key2.as_ptr()];
        let attr_vals2 = [GenevaAttrValueC {
            tag: GenevaAttrType::String as u8,
            data: GenevaAttrData {
                str_val: body2.as_ptr(),
            },
        }];

        let trace_id: [u8; 16] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let span_id: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];

        let records = [
            GenevaLogRecordC {
                event_name: event1.as_ptr(),
                time_unix_nano: 1_000_000_000,
                observed_time_unix_nano: 0,
                severity_number: 9,
                severity_text: std::ptr::null(),
                body: body1.as_ptr(),
                trace_id: [0u8; 16],
                trace_id_present: 0,
                span_id: [0u8; 8],
                span_id_present: 0,
                flags: 0,
                flags_present: 0,
                attr_keys: attr_keys1.as_ptr(),
                attr_values: attr_vals1.as_ptr(),
                attr_count: 1,
            },
            GenevaLogRecordC {
                event_name: event2.as_ptr(),
                time_unix_nano: 2_000_000_000,
                observed_time_unix_nano: 0,
                severity_number: 17,
                severity_text: std::ptr::null(),
                body: std::ptr::null(),
                trace_id,
                trace_id_present: 1,
                span_id,
                span_id_present: 1,
                flags: 1,
                flags_present: 1,
                attr_keys: attr_keys2.as_ptr(),
                attr_values: attr_vals2.as_ptr(),
                attr_count: 1,
            },
        ];

        let mut batches_ptr: *mut EncodedBatchesHandle = std::ptr::null_mut();
        let rc = unsafe {
            geneva_encode_and_compress_log_records(
                handle_ptr,
                records.as_ptr(),
                records.len(),
                &mut batches_ptr,
                ptr::null_mut(),
                0,
            )
        };
        assert_eq!(
            rc as u32,
            GenevaError::Success as u32,
            "encode_log_records failed"
        );
        assert!(
            !batches_ptr.is_null(),
            "expected non-null batches on success"
        );

        let len = unsafe { geneva_batches_len(batches_ptr) };
        // Fixed-table routing coalesces different record event names into one batch.
        assert_eq!(len, 1, "expected one batch for the log table");

        unsafe { geneva_batches_free(batches_ptr) };
        let raw_handle = Box::into_raw(handle_box);
        unsafe { geneva_client_free(raw_handle) };
        drop(mock_server);
    }

    #[test]
    #[cfg(all(feature = "mock_auth", feature = "otlp_bytes"))]
    fn test_encode_log_records_all_attribute_types_match_otlp() {
        use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
        use opentelemetry_proto::tonic::common::v1::{any_value, AnyValue, KeyValue};
        use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
        use otap_df_pdata::views::otlp::bytes::logs::RawLogsData;

        let cfg = GenevaClientConfig {
            endpoint: "https://example.invalid".to_string(),
            environment: "test".to_string(),
            account: "test".to_string(),
            namespace: "testns".to_string(),
            account_routing: AccountRouting::new("test-group"),
            region: "testregion".to_string(),
            config_major_version: 1,
            auth_method: AuthMethod::MockAuth,
            tenant: "testtenant".to_string(),
            role_name: "testrole".to_string(),
            role_instance: "testinstance".to_string(),
            identity_components: Vec::new(),
            msi_resource: None,
            logs: Some(LogsConfig {
                default_event_name: None,
                event_name_mapping: None,
                ..Default::default()
            }),
            spans: Some(TracesConfig {
                default_event_name: None,
                event_name_mapping: None,
            }),
            obo_event_map: None,
        };

        let ffi_client =
            GenevaClient::new(cfg.clone()).expect("failed to create GenevaClient with MockAuth");
        let expected_client =
            GenevaClient::new(cfg).expect("failed to create GenevaClient with MockAuth");

        let mut handle_box = Box::new(GenevaClientHandle {
            magic: GENEVA_HANDLE_MAGIC,
            client: ffi_client,
        });
        let handle_ptr: *mut GenevaClientHandle = &mut *handle_box;

        let event_name = std::ffi::CString::new("AttrTypes").unwrap();
        let body = std::ffi::CString::new("all attr types").unwrap();
        let severity_text = std::ffi::CString::new("INFO").unwrap();
        let string_key = std::ffi::CString::new("string.attr").unwrap();
        let int_key = std::ffi::CString::new("int.attr").unwrap();
        let double_key = std::ffi::CString::new("double.attr").unwrap();
        let bool_key = std::ffi::CString::new("bool.attr").unwrap();
        let string_val = std::ffi::CString::new("value").unwrap();

        let attr_keys = [
            string_key.as_ptr(),
            int_key.as_ptr(),
            double_key.as_ptr(),
            bool_key.as_ptr(),
        ];
        let attr_vals = [
            GenevaAttrValueC {
                tag: GenevaAttrType::String as u8,
                data: GenevaAttrData {
                    str_val: string_val.as_ptr(),
                },
            },
            GenevaAttrValueC {
                tag: GenevaAttrType::Int64 as u8,
                data: GenevaAttrData { int64_val: 42 },
            },
            GenevaAttrValueC {
                tag: GenevaAttrType::Double as u8,
                data: GenevaAttrData { double_val: 3.5 },
            },
            GenevaAttrValueC {
                tag: GenevaAttrType::Bool as u8,
                data: GenevaAttrData { bool_val: 1 },
            },
        ];

        let record = GenevaLogRecordC {
            event_name: event_name.as_ptr(),
            time_unix_nano: 1_700_000_000_000_000_000,
            observed_time_unix_nano: 0,
            severity_number: 9,
            severity_text: severity_text.as_ptr(),
            body: body.as_ptr(),
            trace_id: [0u8; 16],
            trace_id_present: 0,
            span_id: [0u8; 8],
            span_id_present: 0,
            flags: 0,
            flags_present: 0,
            attr_keys: attr_keys.as_ptr(),
            attr_values: attr_vals.as_ptr(),
            attr_count: attr_keys.len(),
        };

        let mut batches_ptr: *mut EncodedBatchesHandle = std::ptr::null_mut();
        let rc = unsafe {
            geneva_encode_and_compress_log_records(
                handle_ptr,
                &record as *const _,
                1,
                &mut batches_ptr,
                ptr::null_mut(),
                0,
            )
        };
        assert_eq!(rc as u32, GenevaError::Success as u32);
        assert!(!batches_ptr.is_null());

        let req = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: vec![LogRecord {
                        time_unix_nano: record.time_unix_nano,
                        severity_number: record.severity_number,
                        severity_text: "INFO".to_string(),
                        body: Some(AnyValue {
                            value: Some(any_value::Value::StringValue(
                                "all attr types".to_string(),
                            )),
                        }),
                        event_name: "AttrTypes".to_string(),
                        attributes: vec![
                            KeyValue {
                                key: "string.attr".to_string(),
                                key_strindex: 0,
                                value: Some(AnyValue {
                                    value: Some(any_value::Value::StringValue("value".to_string())),
                                }),
                            },
                            KeyValue {
                                key: "int.attr".to_string(),
                                key_strindex: 0,
                                value: Some(AnyValue {
                                    value: Some(any_value::Value::IntValue(42)),
                                }),
                            },
                            KeyValue {
                                key: "double.attr".to_string(),
                                key_strindex: 0,
                                value: Some(AnyValue {
                                    value: Some(any_value::Value::DoubleValue(3.5)),
                                }),
                            },
                            KeyValue {
                                key: "bool.attr".to_string(),
                                key_strindex: 0,
                                value: Some(AnyValue {
                                    value: Some(any_value::Value::BoolValue(true)),
                                }),
                            },
                        ],
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };

        let req_bytes = req.encode_to_vec();
        let expected = expected_client
            .encode_and_compress_logs(&RawLogsData::new(&req_bytes))
            .expect("expected OTLP encoding to succeed");

        let batches = unsafe { Box::from_raw(batches_ptr) };
        let actual = &batches.batches;
        assert_eq!(actual.len(), 1);
        assert_eq!(expected.len(), 1);
        assert_eq!(actual[0], expected[0]);

        drop(batches);
        drop(handle_box);
    }

    #[test]
    #[cfg(all(feature = "mock_auth", feature = "otlp_bytes"))]
    fn test_encode_log_records_unset_severity_matches_otlp() {
        use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
        use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
        use otap_df_pdata::views::otlp::bytes::logs::RawLogsData;

        let cfg = GenevaClientConfig {
            endpoint: "https://example.invalid".to_string(),
            environment: "test".to_string(),
            account: "test".to_string(),
            namespace: "testns".to_string(),
            account_routing: AccountRouting::new("test-group"),
            region: "testregion".to_string(),
            config_major_version: 1,
            auth_method: AuthMethod::MockAuth,
            tenant: "testtenant".to_string(),
            role_name: "testrole".to_string(),
            role_instance: "testinstance".to_string(),
            identity_components: Vec::new(),
            msi_resource: None,
            logs: Some(LogsConfig {
                default_event_name: None,
                event_name_mapping: None,
                ..Default::default()
            }),
            spans: Some(TracesConfig {
                default_event_name: None,
                event_name_mapping: None,
            }),
            obo_event_map: None,
        };

        let ffi_client =
            GenevaClient::new(cfg.clone()).expect("failed to create GenevaClient with MockAuth");
        let expected_client =
            GenevaClient::new(cfg).expect("failed to create GenevaClient with MockAuth");

        let mut handle_box = Box::new(GenevaClientHandle {
            magic: GENEVA_HANDLE_MAGIC,
            client: ffi_client,
        });
        let handle_ptr: *mut GenevaClientHandle = &mut *handle_box;

        let event_name = std::ffi::CString::new("UnsetSeverity").unwrap();
        let body = std::ffi::CString::new("severity omitted").unwrap();
        let record = GenevaLogRecordC {
            event_name: event_name.as_ptr(),
            time_unix_nano: 1_700_000_000_000_000_000,
            observed_time_unix_nano: 0,
            severity_number: 0,
            severity_text: std::ptr::null(),
            body: body.as_ptr(),
            trace_id: [0u8; 16],
            trace_id_present: 0,
            span_id: [0u8; 8],
            span_id_present: 0,
            flags: 0,
            flags_present: 0,
            attr_keys: std::ptr::null(),
            attr_values: std::ptr::null(),
            attr_count: 0,
        };

        let mut batches_ptr: *mut EncodedBatchesHandle = std::ptr::null_mut();
        let rc = unsafe {
            geneva_encode_and_compress_log_records(
                handle_ptr,
                &record as *const _,
                1,
                &mut batches_ptr,
                ptr::null_mut(),
                0,
            )
        };
        assert_eq!(rc as u32, GenevaError::Success as u32);
        assert!(!batches_ptr.is_null());

        let req = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: vec![LogRecord {
                        time_unix_nano: record.time_unix_nano,
                        body: Some(opentelemetry_proto::tonic::common::v1::AnyValue {
                            value: Some(
                                opentelemetry_proto::tonic::common::v1::any_value::Value::StringValue(
                                    "severity omitted".to_string(),
                                ),
                            ),
                        }),
                        event_name: "UnsetSeverity".to_string(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };

        let req_bytes = req.encode_to_vec();
        let expected = expected_client
            .encode_and_compress_logs(&RawLogsData::new(&req_bytes))
            .expect("expected OTLP encoding to succeed");

        let batches = unsafe { Box::from_raw(batches_ptr) };
        let actual = &batches.batches;
        assert_eq!(actual.len(), 1);
        assert_eq!(expected.len(), 1);
        assert_eq!(actual[0], expected[0]);

        drop(batches);
        drop(handle_box);
    }

    #[test]
    fn test_convert_obo_event_map_valid() {
        let event_name = CString::new("TestEvent").unwrap();
        let identity = CString::new("Microsoft.TestService").unwrap();
        let annotations = CString::new("<Config onBehalfFields=\"resourceId\"/>").unwrap();

        let entry = FfiOboEventConfig {
            event_name: event_name.as_ptr(),
            identity: identity.as_ptr(),
            annotations: annotations.as_ptr(),
        };

        let map = FfiOboEventMap {
            entries: &entry as *const FfiOboEventConfig,
            count: 1,
        };

        let result = unsafe { convert_obo_event_map(&map as *const FfiOboEventMap) };
        assert!(result.is_ok());
        let result = result.unwrap();
        assert!(result.is_some());
        let obo_map = result.unwrap();
        assert_eq!(obo_map.len(), 1);
        let config = obo_map.get("TestEvent").unwrap();
        assert_eq!(config.identity, "Microsoft.TestService");
        assert_eq!(
            config.annotations.as_deref(),
            Some("<Config onBehalfFields=\"resourceId\"/>")
        );
    }

    #[test]
    fn test_convert_obo_event_map_null_annotations() {
        let event_name = CString::new("TestEvent").unwrap();
        let identity = CString::new("Microsoft.TestService").unwrap();

        let entry = FfiOboEventConfig {
            event_name: event_name.as_ptr(),
            identity: identity.as_ptr(),
            annotations: std::ptr::null(),
        };

        let map = FfiOboEventMap {
            entries: &entry as *const FfiOboEventConfig,
            count: 1,
        };

        let result = unsafe { convert_obo_event_map(&map as *const FfiOboEventMap) };
        assert!(result.is_ok());
        let result = result.unwrap();
        assert!(result.is_some());
        let obo_map = result.unwrap();
        let config = obo_map.get("TestEvent").unwrap();
        assert_eq!(config.identity, "Microsoft.TestService");
        assert!(config.annotations.is_none());
    }

    #[test]
    fn test_convert_obo_event_map_null() {
        let result = unsafe { convert_obo_event_map(std::ptr::null()) };
        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
    }

    #[test]
    fn test_convert_obo_event_map_multiple_entries() {
        let event1 = CString::new("Event1").unwrap();
        let id1 = CString::new("Microsoft.Service1").unwrap();
        let event2 = CString::new("Event2").unwrap();
        let id2 = CString::new("Microsoft.Service2").unwrap();
        let ann2 = CString::new("<Config/>").unwrap();

        let entries = [
            FfiOboEventConfig {
                event_name: event1.as_ptr(),
                identity: id1.as_ptr(),
                annotations: std::ptr::null(),
            },
            FfiOboEventConfig {
                event_name: event2.as_ptr(),
                identity: id2.as_ptr(),
                annotations: ann2.as_ptr(),
            },
        ];

        let map = FfiOboEventMap {
            entries: entries.as_ptr(),
            count: entries.len(),
        };

        let result = unsafe { convert_obo_event_map(&map as *const FfiOboEventMap) };
        assert!(result.is_ok());
        let result = result.unwrap();
        assert!(result.is_some());
        let obo_map = result.unwrap();
        assert_eq!(obo_map.len(), 2);
        assert_eq!(
            obo_map.get("Event1").unwrap().identity,
            "Microsoft.Service1"
        );
        assert_eq!(
            obo_map.get("Event2").unwrap().identity,
            "Microsoft.Service2"
        );
    }

    #[test]
    fn test_convert_obo_event_map_invalid_utf8_event_name() {
        // Build a CString-like buffer with invalid UTF-8 (0xFF) followed by a NUL byte.
        // CString::new rejects interior NULs but allows non-UTF-8 bytes, so we use it directly.
        let bad_event_name = CString::new([0xFFu8, 0x65, 0x76, 0x65, 0x6E, 0x74]).unwrap();
        let identity = CString::new("Microsoft.TestService").unwrap();

        let entry = FfiOboEventConfig {
            event_name: bad_event_name.as_ptr(),
            identity: identity.as_ptr(),
            annotations: std::ptr::null(),
        };

        let map = FfiOboEventMap {
            entries: &entry as *const FfiOboEventConfig,
            count: 1,
        };

        let result = unsafe { convert_obo_event_map(&map as *const FfiOboEventMap) };
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.contains("obo_event_map.event_name"),
            "expected error to mention field name, got: {err}"
        );
    }

    #[test]
    fn test_convert_obo_event_map_invalid_utf8_identity() {
        let event_name = CString::new("TestEvent").unwrap();
        let bad_identity = CString::new([0xFFu8, 0x69, 0x64]).unwrap();

        let entry = FfiOboEventConfig {
            event_name: event_name.as_ptr(),
            identity: bad_identity.as_ptr(),
            annotations: std::ptr::null(),
        };

        let map = FfiOboEventMap {
            entries: &entry as *const FfiOboEventConfig,
            count: 1,
        };

        let result = unsafe { convert_obo_event_map(&map as *const FfiOboEventMap) };
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.contains("obo_event_map.identity"),
            "expected error to mention field name, got: {err}"
        );
    }

    #[test]
    fn test_convert_obo_event_map_invalid_utf8_annotations() {
        let event_name = CString::new("TestEvent").unwrap();
        let identity = CString::new("Microsoft.TestService").unwrap();
        let bad_annotations = CString::new([0xFFu8, 0x61, 0x6E, 0x6E]).unwrap();

        let entry = FfiOboEventConfig {
            event_name: event_name.as_ptr(),
            identity: identity.as_ptr(),
            annotations: bad_annotations.as_ptr(),
        };

        let map = FfiOboEventMap {
            entries: &entry as *const FfiOboEventConfig,
            count: 1,
        };

        let result = unsafe { convert_obo_event_map(&map as *const FfiOboEventMap) };
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.contains("obo_event_map.annotations"),
            "expected error to mention field name, got: {err}"
        );
    }

    #[test]
    fn test_client_creation_with_obo_map() {
        unsafe {
            let endpoint = CString::new("https://test.geneva.com").unwrap();
            let environment = CString::new("test").unwrap();
            let account = CString::new("testaccount").unwrap();
            let namespace = CString::new("testns").unwrap();
            let region = CString::new("testregion").unwrap();
            let tenant = CString::new("testtenant").unwrap();
            let role_name = CString::new("testrole").unwrap();
            let role_instance = CString::new("testinstance").unwrap();

            let event_name = CString::new("MyEvent").unwrap();
            let identity = CString::new("Microsoft.TestService").unwrap();
            let annotations = CString::new("<Config/>").unwrap();

            let entries = [FfiOboEventConfig {
                event_name: event_name.as_ptr(),
                identity: identity.as_ptr(),
                annotations: annotations.as_ptr(),
            }];

            let obo_map = FfiOboEventMap {
                entries: entries.as_ptr(),
                count: entries.len(),
            };

            let config = GenevaConfig {
                endpoint: endpoint.as_ptr(),
                environment: environment.as_ptr(),
                account: account.as_ptr(),
                namespace_name: namespace.as_ptr(),
                account_group: ptr::null(),
                account_group_mapping: ptr::null(),
                region: region.as_ptr(),
                config_major_version: 1,
                auth_method: 0, // SystemManagedIdentity - union not used
                tenant: tenant.as_ptr(),
                role_name: role_name.as_ptr(),
                role_instance: role_instance.as_ptr(),
                // SAFETY: GenevaAuthConfig only contains raw pointers (*const c_char).
                // Zero-initializing raw pointers creates null pointers, which is valid.
                // The union is never accessed for SystemManagedIdentity (auth_method 0).
                auth: std::mem::zeroed(),
                msi_resource: ptr::null(),
                logs_default_event_name: ptr::null(),
                logs_event_name_mapping: ptr::null(),
                spans_default_event_name: ptr::null(),
                spans_event_name_mapping: ptr::null(),
                obo_map: &obo_map as *const FfiOboEventMap,
            };

            let mut out: *mut GenevaClientHandle = std::ptr::null_mut();
            let rc = geneva_client_new(&config, &mut out, ptr::null_mut(), 0);
            // Client creation may fail (e.g. MSI token acquisition), but the OBO map
            // conversion path must not crash. We just verify it doesn't panic.
            // If it somehow succeeds, clean up.
            if !out.is_null() {
                geneva_client_free(out);
            }
            let _ = rc;
        }
    }
}
