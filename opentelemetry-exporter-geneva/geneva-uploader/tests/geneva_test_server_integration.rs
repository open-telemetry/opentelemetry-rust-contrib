use geneva_test_server::testing::TestServer;
use geneva_uploader::{
    AccountRouting, AttributesRowLayout, AuthMethod, GenevaClient, GenevaClientConfig, LogsConfig,
    LogsRowLayout, TracesConfig,
};
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{
    any_value::Value, AnyValue, InstrumentationScope, KeyValue,
};
use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use opentelemetry_proto::tonic::resource::v1::Resource;
use otap_df_pdata::views::otlp::bytes::logs::RawLogsData;
use prost::Message as _;
use std::collections::HashSet;

#[tokio::test]
#[ignore = "run by the dedicated geneva-uploader test-server CI job"]
async fn uploader_batch_is_accepted_and_decoded_by_test_server() {
    let server = TestServer::start().await;
    let client = GenevaClient::new(GenevaClientConfig {
        endpoint: server.base_url().to_string(),
        environment: "testenv".to_string(),
        account: "testaccount".to_string(),
        namespace: "TestNamespace".to_string(),
        account_routing: AccountRouting::new("diag-test-account-group"),
        region: "testregion".to_string(),
        config_major_version: 1,
        auth_method: AuthMethod::MockAuth,
        tenant: "tenant-a".to_string(),
        role_name: "checkout".to_string(),
        role_instance: "instance-1".to_string(),
        // `&` checks that the value stays URL-encoded in the query string instead of starting a new parameter.
        identity_components: vec![("Region".to_string(), "West&US".to_string())],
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
    })
    .expect("client should initialize");

    let request = ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            resource: Some(Resource {
                attributes: vec![
                    string_attr("microsoft.resourceId", "/subscriptions/test"),
                    string_attr("shared", "resource"),
                    string_attr("scope-wins", "resource"),
                ],
                ..Default::default()
            }),
            scope_logs: vec![ScopeLogs {
                scope: Some(InstrumentationScope {
                    attributes: vec![
                        string_attr("scope.attribute", "scope-value"),
                        string_attr("shared", "scope"),
                        string_attr("scope-wins", "scope"),
                    ],
                    ..Default::default()
                }),
                log_records: vec![LogRecord {
                    time_unix_nano: 1_718_432_000_000_000_000,
                    event_name: "CheckoutEvent".to_string(),
                    severity_number: 17,
                    severity_text: "ERROR".to_string(),
                    attributes: vec![
                        string_attr("operation", "checkout"),
                        string_attr("shared", "record"),
                        int_attr("result", 127),
                    ],
                    body: Some(AnyValue {
                        value: Some(Value::StringValue("checkout failed".to_string())),
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }],
    };
    let request_bytes = request.encode_to_vec();
    let request_view = RawLogsData::new(&request_bytes);

    let detail = upload_single_batch_and_wait(&client, &server, &request_view, &[]).await;
    assert_eq!(detail["decode_status"], "decoded");
    assert_eq!(detail["event_name"], "Log");
    assert_eq!(detail["row_count"], 1);
    let source_identity = detail["source_identity"].as_str().expect("source identity");
    assert!(
        source_identity.ends_with("/RoleInstance=instance-1/Region=West&US"),
        "{source_identity}"
    );
    let metadata = detail["metadata"].as_str().expect("blob metadata");
    assert!(
        metadata.ends_with("/roleinstance=instance-1/Region=West&US"),
        "{metadata}"
    );

    let records = detail["records"].as_array().expect("records array");
    assert_eq!(records.len(), 1);
    let payload = &records[0]["payload"];
    assert_eq!(payload["Role"], "checkout");
    assert_eq!(payload["RoleInstance"], "instance-1");
    assert_eq!(payload["env_name"], "Log");
    assert_eq!(payload["env_ver"], "4.0");
    assert_eq!(payload["TIMESTAMP"], payload["env_time"]);
    assert_eq!(payload["name"], "CheckoutEvent");
    assert_eq!(payload["body"], "checkout failed");
    assert_eq!(payload["microsoft.resourceId"], "/subscriptions/test");
    assert_eq!(payload["scope.attribute"], "scope-value");
    assert_eq!(payload["scope-wins"], "scope");
    assert_eq!(payload["shared"], "record");
    assert_eq!(payload["operation"], "checkout");
    assert_eq!(payload["result"], 127);
    let first_request_id = detail["request_id"]
        .as_str()
        .expect("first request id")
        .to_string();

    let common_schema_request = ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            scope_logs: vec![ScopeLogs {
                log_records: vec![LogRecord {
                    time_unix_nano: 1_718_432_000_000_000_000,
                    attributes: vec![
                        int_attr("__csver__", 0x400),
                        string_attr("PartA.time", "2024-06-15T06:00:00Z"),
                        string_attr("PartA.ext_cloud_role", "checkout"),
                        string_attr("PartA.ext_cloud_roleInstance", "instance-1"),
                        string_attr("PartC.operation", "checkout"),
                        int_attr("PartC.result", 127),
                        string_attr("PartB._typeName", "Log"),
                        string_attr("PartB.name", "CommonSchemaCheckoutEvent"),
                        string_attr("PartB.body", "common schema checkout failed"),
                        int_attr("PartB.severityNumber", 17),
                        string_attr("PartB.severityText", "ERROR"),
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }],
    };
    let common_schema_request_bytes = common_schema_request.encode_to_vec();
    let common_schema_request_view = RawLogsData::new(&common_schema_request_bytes);

    let common_schema_detail = upload_single_batch_and_wait(
        &client,
        &server,
        &common_schema_request_view,
        &[first_request_id.as_str()],
    )
    .await;
    assert_eq!(common_schema_detail["decode_status"], "decoded");
    assert_eq!(common_schema_detail["event_name"], "Log");
    assert_eq!(common_schema_detail["row_count"], 1);

    let records = common_schema_detail["records"]
        .as_array()
        .expect("common schema records array");
    assert_eq!(records.len(), 1);
    let payload = &records[0]["payload"];
    assert_eq!(payload["Role"], "checkout");
    assert_eq!(payload["RoleInstance"], "instance-1");
    assert_eq!(payload["env_name"], "Log");
    assert_eq!(payload["env_ver"], "4.0");
    assert_eq!(payload["TIMESTAMP"], payload["env_time"]);
    assert_eq!(payload["name"], "CommonSchemaCheckoutEvent");
    assert_eq!(payload["body"], "common schema checkout failed");
    assert_eq!(payload["severityNumber"], 17);
    assert_eq!(payload["severityText"], "ERROR");
    assert_eq!(payload["operation"], "checkout");
    assert_eq!(payload["result"], 127);
}

#[tokio::test]
#[ignore = "run by the dedicated geneva-uploader test-server CI job"]
async fn attributes_layout_rows_are_decoded_by_test_server() {
    let server = TestServer::start().await;
    let client = GenevaClient::new(GenevaClientConfig {
        endpoint: server.base_url().to_string(),
        environment: "testenv".to_string(),
        account: "testaccount".to_string(),
        namespace: "TestNamespace".to_string(),
        account_routing: AccountRouting::new("diag-test-account-group"),
        region: "testregion".to_string(),
        config_major_version: 1,
        auth_method: AuthMethod::MockAuth,
        tenant: "tenant-a".to_string(),
        role_name: "checkout".to_string(),
        role_instance: "instance-1".to_string(),
        identity_components: Vec::new(),
        msi_resource: None,
        logs: Some(LogsConfig {
            default_event_name: Some("MaEvent".to_string()),
            row_layout: LogsRowLayout::Attributes(AttributesRowLayout::new()),
            ..Default::default()
        }),
        spans: None,
        obo_event_map: None,
    })
    .expect("client should initialize");

    let request = ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            resource: Some(Resource {
                attributes: vec![string_attr("resource.attribute", "resource")],
                ..Default::default()
            }),
            scope_logs: vec![ScopeLogs {
                scope: Some(InstrumentationScope {
                    attributes: vec![string_attr("scope.attribute", "scope")],
                    ..Default::default()
                }),
                log_records: vec![LogRecord {
                    time_unix_nano: 1_718_432_000_123_456_000,
                    event_name: "Ignored".to_string(),
                    severity_number: 9,
                    severity_text: "INFO".to_string(),
                    body: Some(AnyValue {
                        value: Some(Value::StringValue("ignored body".to_string())),
                    }),
                    attributes: vec![
                        string_attr("Tenant", "row-tenant"),
                        int_attr("Level", 4),
                        string_attr("Message", "hello"),
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }],
    };
    let request_bytes = request.encode_to_vec();
    let request_view = RawLogsData::new(&request_bytes);

    let detail = upload_single_batch_and_wait(&client, &server, &request_view, &[]).await;
    assert_eq!(detail["decode_status"], "decoded");
    assert_eq!(detail["event_name"], "MaEvent");
    assert_eq!(detail["row_count"], 1);

    let schemas = detail["schemas"].as_array().expect("schemas array");
    assert_eq!(schemas.len(), 1);
    let fields: Vec<(&str, &str)> = schemas[0]["fields"]
        .as_array()
        .expect("schema fields")
        .iter()
        .map(|field| {
            (
                field["name"].as_str().expect("field name"),
                field["type_id"].as_str().expect("field type"),
            )
        })
        .collect();
    assert_eq!(
        fields,
        vec![
            ("TIMESTAMP", "String"),
            ("Tenant", "String"),
            ("Level", "Int64"),
            ("Message", "String"),
        ]
    );

    let records = detail["records"].as_array().expect("records array");
    assert_eq!(records.len(), 1);
    let payload = &records[0]["payload"];
    assert_eq!(payload["TIMESTAMP"], "2024-06-15T06:13:20.123456+00:00");
    assert_eq!(payload["Tenant"], "row-tenant");
    assert_eq!(payload["Level"], 4);
    assert_eq!(payload["Message"], "hello");
}

async fn upload_single_batch_and_wait(
    client: &GenevaClient,
    server: &TestServer,
    request_view: &RawLogsData<'_>,
    exclude_request_ids: &[&str],
) -> serde_json::Value {
    let batches = client
        .encode_and_compress_logs(request_view)
        .expect("batch should encode");
    assert_eq!(batches.len(), 1);
    client
        .upload_batch(&batches[0])
        .await
        .expect("batch should upload");

    let excluded: HashSet<&str> = exclude_request_ids.iter().copied().collect();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let http = reqwest::Client::new();
    loop {
        let list = http
            .get(format!(
                "{}/api/v1/debug/requests?event={}",
                server.base_url(),
                batches[0].event_name
            ))
            .send()
            .await
            .expect("list requests")
            .json::<serde_json::Value>()
            .await
            .expect("decode request list");

        if let Some(request_id) = list["items"].as_array().and_then(|items| {
            items
                .iter()
                .filter_map(|item| item["request_id"].as_str())
                .find(|id| !excluded.contains(*id))
        }) {
            let detail = http
                .get(format!(
                    "{}/api/v1/debug/requests/{request_id}/wait",
                    server.base_url()
                ))
                .send()
                .await
                .expect("wait request")
                .json::<serde_json::Value>()
                .await
                .expect("decode request detail");
            return detail;
        }

        assert!(
            tokio::time::Instant::now() < deadline,
            "request was not observed before timeout"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

fn string_attr(key: &str, value: &str) -> KeyValue {
    KeyValue {
        key: key.to_string(),
        key_strindex: 0,
        value: Some(AnyValue {
            value: Some(Value::StringValue(value.to_string())),
        }),
    }
}

fn int_attr(key: &str, value: i64) -> KeyValue {
    KeyValue {
        key: key.to_string(),
        key_strindex: 0,
        value: Some(AnyValue {
            value: Some(Value::IntValue(value)),
        }),
    }
}
