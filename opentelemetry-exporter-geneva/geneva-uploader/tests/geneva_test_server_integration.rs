use geneva_test_server::testing::TestServer;
use geneva_uploader::{
    AccountRouting, AuthMethod, EncodedBatch, GenevaClient, GenevaClientConfig, LogsConfig,
    TracesConfig,
};
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{
    any_value::Value, AnyValue, InstrumentationScope, KeyValue,
};
use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use opentelemetry_proto::tonic::resource::v1::Resource;
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};
use otap_df_pdata::views::otlp::bytes::logs::RawLogsData;
use prost::Message as _;
use std::collections::HashSet;

fn test_client(server: &TestServer) -> GenevaClient {
    GenevaClient::new(GenevaClientConfig {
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
        }),
        spans: Some(TracesConfig {
            default_event_name: None,
            event_name_mapping: None,
        }),
        obo_event_map: None,
    })
    .expect("client should initialize")
}

#[tokio::test]
#[ignore = "run by the dedicated geneva-uploader test-server CI job"]
async fn uploader_batch_is_accepted_and_decoded_by_test_server() {
    let server = TestServer::start().await;
    let client = test_client(&server);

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
        &[first_request_id],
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
async fn interleaved_schemas_decode_with_blob_local_ids() {
    let server = TestServer::start().await;
    let client = test_client(&server);
    let attributes = |i: i64| vec![int_attr(&format!("key_{}", i % 65), i)];
    let bytes = ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            scope_logs: vec![ScopeLogs {
                log_records: (0..130)
                    .map(|i| LogRecord {
                        attributes: attributes(i),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
    .encode_to_vec();
    let spans = [ResourceSpans {
        scope_spans: vec![ScopeSpans {
            spans: (0..130)
                .map(|i| Span {
                    attributes: attributes(i),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }],
        ..Default::default()
    }];
    for batches in [
        client
            .encode_and_compress_logs(&RawLogsData::new(&bytes))
            .unwrap(),
        client.encode_and_compress_spans(&spans).unwrap(),
    ] {
        assert_eq!(batches.len(), 3);
        let mut requests = Vec::<String>::new();
        for (batch_index, batch) in batches.iter().enumerate() {
            let detail = upload_and_wait(&client, &server, batch, &requests).await;
            requests.push(detail["request_id"].as_str().unwrap().to_owned());
            assert_eq!(detail["decode_status"], "decoded", "{detail}");
            let schemas = detail["schemas"].as_array().unwrap();
            let ids = schemas
                .iter()
                .map(|s| s["md5"].as_str().unwrap())
                .collect::<Vec<_>>()
                .join(";");
            assert_eq!(detail["query"]["schemaIds"], ids);
            assert!(ids.len() <= 1024);
            let records = detail["records"].as_array().unwrap();
            let expected: Vec<_> = (0..130).filter(|i| (i % 65) / 31 == batch_index).collect();
            assert_eq!(records.len(), expected.len());
            for (record, i) in records.iter().zip(expected) {
                let key = i % 65;
                assert_eq!(record["schema_id"], key % 31 + 1);
                assert_eq!(record["payload"][format!("key_{key}")], i);
            }
        }
    }
}

#[tokio::test]
#[ignore = "run by the dedicated geneva-uploader test-server CI job"]
async fn split_log_batches_keep_roles_and_rows_separate() {
    let server = TestServer::start().await;
    let client = test_client(&server);
    // Revisit each role after both have split, using the same schemas in both roles.
    let mut resource_logs = Vec::new();
    for pass in 0..2 {
        for role in ["frontend", "backend"] {
            let log_records = (0..65)
                .map(|key| LogRecord {
                    attributes: vec![string_attr(
                        &format!("key_{key}"),
                        &format!("{role}-{pass}-{key}"),
                    )],
                    ..Default::default()
                })
                .collect();
            resource_logs.push(ResourceLogs {
                resource: Some(Resource {
                    attributes: vec![string_attr("service.name", role)],
                    ..Default::default()
                }),
                scope_logs: vec![ScopeLogs {
                    log_records,
                    ..Default::default()
                }],
                ..Default::default()
            });
        }
    }
    let bytes = ExportLogsServiceRequest { resource_logs }.encode_to_vec();
    let batches = client
        .encode_and_compress_logs(&RawLogsData::new(&bytes))
        .unwrap();
    assert_eq!(batches.len(), 6);

    // Routing groups come from a HashMap, so identify each blob by its contents.
    let mut requests = Vec::<String>::new();
    let mut seen = HashSet::new();
    for batch in &batches {
        let detail = upload_and_wait(&client, &server, batch, &requests).await;
        requests.push(detail["request_id"].as_str().unwrap().to_owned());
        assert_eq!(detail["decode_status"], "decoded", "{detail}");
        let records = detail["records"].as_array().unwrap();
        let role = records[0]["payload"]["Role"].as_str().unwrap();
        assert!(matches!(role, "frontend" | "backend"));
        assert!(detail["metadata"]
            .as_str()
            .unwrap()
            .contains(&format!("/role={role}/")));
        let count = detail["schemas"].as_array().unwrap().len();
        let first = [0, 31, 62]
            .into_iter()
            .find(|key| records[0]["payload"].get(format!("key_{key}")).is_some())
            .expect("first schema in the batch");
        assert_eq!(count, (65 - first).min(31));
        assert!(seen.insert((role.to_owned(), first)));
        assert_eq!(records.len(), 2 * count);
        for (i, record) in records.iter().enumerate() {
            let key = first + i % count;
            assert_eq!(record["schema_id"], i % count + 1);
            assert_eq!(record["payload"]["Role"], role);
            assert_eq!(
                record["payload"][format!("key_{key}")],
                format!("{role}-{}-{key}", i / count)
            );
        }
    }
}

async fn upload_single_batch_and_wait(
    client: &GenevaClient,
    server: &TestServer,
    request_view: &RawLogsData<'_>,
    exclude_request_ids: &[String],
) -> serde_json::Value {
    let batches = client
        .encode_and_compress_logs(request_view)
        .expect("batch should encode");
    assert_eq!(batches.len(), 1);
    upload_and_wait(client, server, &batches[0], exclude_request_ids).await
}

async fn upload_and_wait(
    client: &GenevaClient,
    server: &TestServer,
    batch: &EncodedBatch,
    exclude_request_ids: &[String],
) -> serde_json::Value {
    client
        .upload_batch(batch)
        .await
        .expect("batch should upload");

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let http = reqwest::Client::new();
    loop {
        let list = http
            .get(format!(
                "{}/api/v1/debug/requests?event={}",
                server.base_url(),
                batch.event_name
            ))
            .send()
            .await
            .expect("list requests")
            .error_for_status()
            .expect("request list should be available")
            .json::<serde_json::Value>()
            .await
            .expect("decode request list");

        if let Some(request_id) = list["items"].as_array().and_then(|items| {
            items
                .iter()
                .filter_map(|item| item["request_id"].as_str())
                .find(|id| !exclude_request_ids.iter().any(|seen| seen == id))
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
