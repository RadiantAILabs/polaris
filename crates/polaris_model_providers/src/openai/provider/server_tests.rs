//! Tests that run `OpenAiProvider` against a local HTTP server.

use super::*;
use core::time::Duration;
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REQUEST_BYTES: usize = 64 * 1024;

pub(in crate::openai) async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(TIMEOUT, future)
        .await
        .expect("timed out waiting on the loopback server or provider")
}

/// Serves one canned response and records the complete JSON request body.
pub(in crate::openai) struct Server {
    pub(in crate::openai) base_url: String,
    task: JoinHandle<Value>,
}

impl Server {
    async fn start(content_type: &str, body: String) -> Self {
        Self::with_status("200 OK", content_type, body).await
    }

    async fn with_status(status: &str, content_type: &str, body: String) -> Self {
        let listener = within(TcpListener::bind("127.0.0.1:0"))
            .await
            .expect("should bind a local port");
        let addr = listener.local_addr().expect("listener should have an addr");
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let task = tokio::spawn(within(async move {
            let (mut socket, _) = listener.accept().await.expect("should accept a connection");
            let request = read_request_body(&mut socket).await;
            socket
                .write_all(response.as_bytes())
                .await
                .expect("should write the canned response");
            socket.shutdown().await.expect("should close the socket");
            request
        }));
        Self {
            base_url: format!("http://{addr}/v1"),
            task,
        }
    }

    pub(in crate::openai) async fn json_response() -> Self {
        Self::start("application/json", sparse_text_response().to_string()).await
    }

    fn provider(&self) -> OpenAiProvider {
        OpenAiProvider::new("test").with_base_url(&self.base_url)
    }

    pub(in crate::openai) async fn request_body(&mut self) -> Value {
        within(&mut self.task)
            .await
            .expect("loopback server task should not panic")
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn read_request_body(socket: &mut TcpStream) -> Value {
    let mut received = Vec::new();
    let body_start = loop {
        if let Some(end) = received.windows(4).position(|window| window == b"\r\n\r\n") {
            break end + 4;
        }
        read_more(socket, &mut received).await;
    };
    let headers = core::str::from_utf8(&received[..body_start]).expect("headers should be UTF-8");
    assert!(
        headers.starts_with("POST /v1/responses HTTP/1.1\r\n"),
        "{headers}"
    );
    let content_length: usize = headers
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
        .expect("request should carry a Content-Length header")
        .1
        .trim()
        .parse()
        .expect("Content-Length should be a number");
    assert!(content_length <= MAX_REQUEST_BYTES - body_start);
    let body_end = body_start + content_length;
    while received.len() < body_end {
        read_more(socket, &mut received).await;
    }
    serde_json::from_slice(&received[body_start..body_end]).expect("request body should be JSON")
}

async fn read_more(socket: &mut TcpStream, received: &mut Vec<u8>) {
    let mut chunk = [0u8; 4096];
    let read = socket
        .read(&mut chunk)
        .await
        .expect("should read the request");
    assert!(read > 0, "client closed the connection mid-request");
    assert!(
        received.len() + read <= MAX_REQUEST_BYTES,
        "request is too large"
    );
    received.extend_from_slice(&chunk[..read]);
}

fn sparse_text_response() -> Value {
    // No annotations, created_at, object, total_tokens, or usage details.
    json!({
        "id": "resp_sparse",
        "model": "compatible-model",
        "output": [{
            "type": "message",
            "content": [{ "type": "output_text", "text": "Sunny" }],
        }],
        "usage": { "input_tokens": 7, "output_tokens": 3 },
    })
}

async fn assert_tool_result_round_trip(status: ToolResultStatus) {
    let mut server = Server::json_response().await;
    let provider = server.provider();
    let mut call = ToolCall::new("fc_weather", "get_weather", json!({ "city": "Oslo" }));
    call.call_id = Some("call_weather".to_owned());
    let (result_message, payload, expected_output) = match status {
        ToolResultStatus::Success => (
            Message::tool_result_for(&call, PolarisToolResult::Text("Sunny".to_owned())),
            "Sunny",
            "Sunny",
        ),
        ToolResultStatus::Error => (
            Message::tool_error_for(
                &call,
                PolarisToolResult::Text("Weather unavailable".to_owned()),
            ),
            "Weather unavailable",
            "Error: Weather unavailable",
        ),
    };
    let Message::User { content } = &result_message else {
        panic!("expected a user tool result, got {result_message:?}");
    };
    let [UserBlock::ToolResult(result)] = content.as_slice() else {
        panic!("expected one tool result, got {content:?}");
    };
    assert_eq!(result.id, call.id);
    assert_eq!(result.call_id, call.call_id);
    assert_eq!(result.status, status);
    assert!(
        matches!(&result.content, PolarisToolResult::Text(text) if text == payload),
        "{result:?}"
    );

    let request = LlmRequest {
        messages: vec![
            Message::user("What is the weather in Oslo?"),
            Message::assistant_tool_call(call),
            result_message,
        ],
        ..Default::default()
    };
    let response = within(provider.generate("compatible-model", request))
        .await
        .expect("tool result conversation should generate a response");
    assert_eq!(response.text(), "Sunny");

    let body = server.request_body().await;
    let outputs: Vec<_> = body["input"]
        .as_array()
        .expect("input should be an array")
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .collect();
    assert_eq!(outputs.len(), 1, "{body}");
    assert_eq!(outputs[0]["call_id"], "call_weather", "{body}");
    assert_eq!(outputs[0]["output"], expected_output, "{body}");
}

#[tokio::test]
async fn generate_sends_tool_result_with_provider_call_id() {
    assert_tool_result_round_trip(ToolResultStatus::Success).await;
}

#[tokio::test]
async fn generate_sends_tool_error_with_provider_call_id() {
    assert_tool_result_round_trip(ToolResultStatus::Error).await;
}

#[tokio::test]
async fn generate_sends_every_reasoning_effort_as_written() {
    for (effort, wire) in [
        (ReasoningEffort::Minimal, "minimal"),
        (ReasoningEffort::XHigh, "xhigh"),
        // `async_openai`'s own effort type has neither of these.
        (ReasoningEffort::Max, "max"),
        (ReasoningEffort::Other("ultra".to_owned()), "ultra"),
    ] {
        let mut server = Server::json_response().await;
        let provider = server.provider();
        within(provider.generate(
            "compatible-model",
            LlmRequest {
                messages: vec![Message::user("Think hard.")],
                reasoning_effort: Some(effort.clone()),
                ..Default::default()
            },
        ))
        .await
        .expect("the request should succeed");

        let body = server.request_body().await;
        assert_eq!(
            body["reasoning"],
            json!({ "effort": wire }),
            "{effort:?}: {body}"
        );
    }
}

#[tokio::test]
async fn generate_without_reasoning_effort_sends_no_reasoning_object() {
    let mut server = Server::json_response().await;
    let provider = server.provider();
    within(provider.generate(
        "compatible-model",
        LlmRequest {
            messages: vec![Message::user("Hello")],
            ..Default::default()
        },
    ))
    .await
    .expect("the request should succeed");

    let body = server.request_body().await;
    assert!(body.get("reasoning").is_none(), "{body}");
}

#[tokio::test]
async fn generate_accepts_sparse_response_over_http() {
    let mut server = Server::json_response().await;
    let provider = server.provider();
    let response = within(provider.generate(
        "compatible-model",
        LlmRequest {
            messages: vec![Message::user("What is the weather?")],
            ..Default::default()
        },
    ))
    .await
    .expect("sparse response should generate successfully");

    assert_eq!(response.text(), "Sunny");
    assert_eq!(response.content.len(), 1, "{response:?}");
    assert_eq!(response.id.as_deref(), Some("resp_sparse"));
    assert_eq!(response.model.as_deref(), Some("compatible-model"));
    assert_eq!(response.stop_reason, StopReason::EndTurn);
    assert_eq!(
        response.usage,
        Usage {
            input_tokens: Some(7),
            output_tokens: Some(3),
            total_tokens: Some(10),
            cache_read_tokens: Some(0),
            reasoning_output_tokens: Some(0),
            ..Default::default()
        }
    );
    let body = server.request_body().await;
    assert!(body.get("store").is_none(), "{body}");
    assert_eq!(body["model"], "compatible-model", "{body}");
}

#[tokio::test]
async fn stream_accepts_sparse_sse_and_requests_streaming() {
    // Every event omits sequence_number and output_index. Tool identity is
    // supplied only in output_item.done, after two argument deltas.
    let events = [
        json!({ "type": "response.created", "response": {} }),
        json!({
            "type": "response.output_item.added",
            "item": { "type": "function_call", "id": "fc_weather" },
        }),
        json!({ "type": "response.vendor.heartbeat" }),
        json!({
            "type": "response.function_call_arguments.delta",
            "item_id": "fc_weather",
            "delta": "{\"city\":",
        }),
        json!({
            "type": "response.function_call_arguments.delta",
            "item_id": "fc_weather",
            "delta": "\"Oslo\"}",
        }),
        json!({
            "type": "response.output_item.done",
            "item": {
                "type": "function_call",
                "id": "fc_weather",
                "name": "get_weather",
                "call_id": "call_weather",
                "arguments": "{\"city\":\"Oslo\"}",
            },
        }),
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp_stream",
                "model": "compatible-model",
                "output": [{
                    "type": "function_call",
                    "name": "get_weather",
                    "call_id": "call_weather",
                    "arguments": "{\"city\":\"Oslo\"}",
                }],
                "usage": { "input_tokens": 7, "output_tokens": 3 },
            },
        }),
    ];
    let mut sse: String = events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect();
    sse.push_str("data: [DONE]\n\n");
    let mut server = Server::start("text/event-stream", sse).await;
    let provider = server.provider();
    let stream = within(provider.stream(
        "compatible-model",
        LlmRequest {
            messages: vec![Message::user("What is the weather in Oslo?")],
            ..Default::default()
        },
    ))
    .await
    .expect("stream request should succeed");
    let received: Vec<_> = within(
        stream
            .map(|event| event.expect("sparse SSE event should convert"))
            .collect(),
    )
    .await;

    let usage = Usage {
        input_tokens: Some(7),
        output_tokens: Some(3),
        total_tokens: Some(10),
        cache_read_tokens: Some(0),
        reasoning_output_tokens: Some(0),
        ..Default::default()
    };
    assert_eq!(
        received,
        vec![
            StreamEvent::ContentBlockStart {
                index: 0,
                block: ContentBlockStartData::ToolCall {
                    id: "fc_weather".to_owned(),
                    call_id: Some("call_weather".to_owned()),
                    name: "get_weather".to_owned(),
                },
            },
            StreamEvent::ContentBlockDelta {
                index: 0,
                delta: ContentBlockDelta::ToolCall {
                    arguments: "{\"city\":".to_owned()
                },
            },
            StreamEvent::ContentBlockDelta {
                index: 0,
                delta: ContentBlockDelta::ToolCall {
                    arguments: "\"Oslo\"}".to_owned()
                },
            },
            StreamEvent::ContentBlockStop { index: 0 },
            StreamEvent::MessageDelta {
                usage: usage.clone()
            },
            StreamEvent::MessageStop {
                stop_reason: StopReason::ToolUse,
                usage,
                id: Some("resp_stream".to_owned()),
                model: Some("compatible-model".to_owned()),
            },
        ]
    );
    let body = server.request_body().await;
    assert_eq!(body["stream"], true, "{body}");
    assert!(body.get("store").is_none(), "{body}");
    assert_eq!(body["model"], "compatible-model", "{body}");
}

#[tokio::test]
async fn stream_sends_the_configured_response_storage_flag() {
    for store in [false, true] {
        let event = json!({ "type": "response.completed", "response": sparse_text_response() });
        let sse = format!("event: response.completed\ndata: {event}\n\ndata: [DONE]\n\n");
        let mut server = Server::start("text/event-stream", sse).await;
        let provider = OpenAiProvider::new("test")
            .with_base_url(format!("{}/", server.base_url))
            .with_store(store);
        assert_eq!(
            provider.endpoint().as_deref(),
            Some(server.base_url.as_str())
        );
        let request = LlmRequest {
            messages: vec![Message::user("Hello")],
            ..Default::default()
        };
        let stream = within(provider.stream("compatible-model", request))
            .await
            .expect("stream request should succeed");
        let events: Vec<_> = within(
            stream
                .map(|event| event.expect("the completed SSE event should decode"))
                .collect(),
        )
        .await;
        assert!(
            matches!(
                events.as_slice(),
                [StreamEvent::MessageDelta { .. },
                 StreamEvent::MessageStop { stop_reason: StopReason::EndTurn, id: Some(id), .. }]
                    if id == "resp_sparse"
            ),
            "{events:?}"
        );
        let body = server.request_body().await;
        assert_eq!(body["store"], store, "{body}");
        assert_eq!(body["stream"], true, "{body}");
    }
}

#[tokio::test]
async fn response_storage_rejection_is_returned_by_generate_and_stream() {
    let rejection = "response storage is disabled for this project";
    let response = json!({"error": {
        "message": rejection, "type": "invalid_request_error", "param": "store",
        "code": "invalid_value"
    }});
    for streaming in [false, true] {
        let mut server =
            Server::with_status("400 Bad Request", "application/json", response.to_string()).await;
        let provider = server.provider().with_store(true);
        let request = LlmRequest {
            messages: vec![Message::user("Hello")],
            ..Default::default()
        };
        let error = if streaming {
            let mut stream = within(provider.stream("compatible-model", request))
                .await
                .expect("HTTP setup failures must be yielded through the stream");
            let error = within(stream.next())
                .await
                .expect("a rejected stream must report an error")
                .expect_err("a rejected stream must not yield a successful event");
            assert!(within(stream.next()).await.is_none());
            error
        } else {
            within(provider.generate("compatible-model", request))
                .await
                .expect_err("a rejected generate call must surface the backend error")
        };
        assert!(
            matches!(&error, GenerationError::Provider { message, .. } if message.contains(rejection)),
            "expected the backend's policy rejection, got {error:?}"
        );
        assert!(
            matches!(&error, GenerationError::Provider { source: Some(source), .. }
            if source.downcast_ref::<OpenAIError>().is_some())
        );
        let body = server.request_body().await;
        assert_eq!(body["store"], true, "{body}");
        assert_eq!(
            body["stream"].as_bool().unwrap_or(false),
            streaming,
            "{body}"
        );
    }
}

#[tokio::test]
async fn streaming_validates_status_and_content_type_on_first_poll() {
    for (status, mime) in [
        ("204 No Content", "text/event-stream"),
        ("201 Created", "text/event-stream"),
        ("200 OK", "text/html"),
        ("200 OK", "application/json"),
        ("200 OK", "text/event-streaming"),
    ] {
        let mut server = Server::with_status(status, mime, "{}".to_owned()).await;
        let mut stream = within(server.provider().stream("model", LlmRequest::default()))
            .await
            .expect("setup errors belong to the stream");
        assert!(
            matches!(
                within(stream.next()).await,
                Some(Err(GenerationError::InvalidResponse(_)))
            ),
            "{status}, {mime}"
        );
        assert!(within(stream.next()).await.is_none());
        server.request_body().await;
    }
    let body = "\u{feff}data: {\"type\":\"response.content_part.added\",\"part\":{\"type\":\"output_text\"}}\r\rdata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\r\r";
    for mime in ["text/event-stream", "TEXT/Event-Stream; charset=UTF-8"] {
        let mut server = Server::start(mime, body.to_owned()).await;
        let mut stream = within(server.provider().stream("model", LlmRequest::default()))
            .await
            .unwrap();
        assert!(matches!(
            within(stream.next()).await,
            Some(Ok(StreamEvent::ContentBlockStart { .. }))
        ));
        assert!(matches!(within(stream.next()).await,
            Some(Ok(StreamEvent::ContentBlockDelta { delta: ContentBlockDelta::Text(text), .. })) if text == "hi"));
        assert!(within(stream.next()).await.is_none());
        server.request_body().await;
    }
}

#[tokio::test]
async fn streaming_yields_request_and_json_errors() {
    let provider = OpenAiProvider::new("test").with_base_url("://invalid");
    let mut stream = within(provider.stream("model", LlmRequest::default()))
        .await
        .unwrap();
    assert!(matches!(
        within(stream.next()).await,
        Some(Err(GenerationError::Http(_)))
    ));
    assert!(within(stream.next()).await.is_none());

    let mut server = Server::start("text/event-stream", "data: invalid\n\n".to_owned()).await;
    let mut stream = within(server.provider().stream("model", LlmRequest::default()))
        .await
        .unwrap();
    assert!(matches!(
        within(stream.next()).await,
        Some(Err(GenerationError::Json(_)))
    ));
    assert!(within(stream.next()).await.is_none());
    server.request_body().await;
}

#[tokio::test]
async fn streaming_does_not_repost_after_partial_data_and_read_failure() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider = OpenAiProvider::new("test")
        .with_base_url(format!("http://{}/v1", listener.local_addr().unwrap()));
    // Returning a stream must not wait for the server to send headers.
    let mut stream = within(provider.stream("model", LlmRequest::default()))
        .await
        .unwrap();
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request_body(&mut socket).await;
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 9999\r\nConnection: close\r\n\r\ndata: {\"type\":\"response.content_part.added\",\"part\":{\"type\":\"output_text\"}}\n\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n").await.unwrap();
        socket.shutdown().await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err(),
            "a partial Responses POST must not be replayed"
        );
    });
    assert!(within(stream.next()).await.unwrap().is_ok());
    assert!(matches!(within(stream.next()).await,
        Some(Ok(StreamEvent::ContentBlockDelta { delta: ContentBlockDelta::Text(text), .. })) if text == "hi"));
    assert!(matches!(
        within(stream.next()).await,
        Some(Err(GenerationError::Http(_)))
    ));
    assert!(within(stream.next()).await.is_none());
    within(task).await.unwrap();
}

#[tokio::test]
async fn disabled_storage_replays_reasoning_as_id_and_summary_only() {
    let mut server = Server::json_response().await;
    let provider = server.provider().with_store(false);
    let reasoning = Message::Assistant {
        id: None,
        content: vec![AssistantBlock::Reasoning(ReasoningBlock {
            id: Some("rs_earlier".to_owned()),
            reasoning: vec!["Weighing the options".to_owned()],
            signature: None,
        })],
    };
    let request = LlmRequest {
        messages: vec![Message::user("First"), reasoning, Message::user("Second")],
        ..Default::default()
    };
    within(provider.generate("compatible-model", request))
        .await
        .expect("generate request should succeed");

    let body = server.request_body().await;
    assert_eq!(body["store"], false, "{body}");
    assert!(body.get("include").is_none(), "{body}");
    let items = body["input"].as_array().expect("input should be an array");
    let reasoning_items: Vec<_> = items
        .iter()
        .filter(|item| item["type"] == "reasoning")
        .collect();
    assert_eq!(
        reasoning_items,
        [&json!({
            "type": "reasoning",
            "id": "rs_earlier",
            "summary": [{ "type": "summary_text", "text": "Weighing the options" }],
        })],
        "{body}"
    );
}

/// Records each tracing event as `target: field=value ...`, with its level.
#[derive(Clone, Default)]
struct EventLog(std::sync::Arc<std::sync::Mutex<Vec<(tracing::Level, String)>>>);

struct EventText(String);

impl tracing::field::Visit for EventText {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn core::fmt::Debug) {
        use core::fmt::Write as _;
        let _ = write!(self.0, " {}={value:?}", field.name());
    }
}

impl tracing::Subscriber for EventLog {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut text = EventText(String::new());
        event.record(&mut text);
        let metadata = event.metadata();
        self.0.lock().expect("event log lock").push((
            *metadata.level(),
            format!("{}:{}", metadata.target(), text.0),
        ));
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

/// Warnings about a response's content must say where the problem is, never
/// repeat the content: tool arguments and dropped output items are model
/// output. The test runs on one thread, so the thread-local subscriber sees
/// every event.
#[tokio::test]
async fn response_warnings_do_not_log_model_content() {
    const SECRET_ARGUMENTS: &str = "SECRET_ARGUMENTS";
    const SECRET_ITEM_INPUT: &str = "SECRET_ITEM_INPUT";
    let response = json!({
        "id": "resp_warnings",
        "model": "compatible-model",
        "output": [
            // Arguments that are not JSON and no item id: two warnings.
            {
                "type": "function_call",
                "call_id": "call_lookup",
                "name": "lookup",
                "arguments": format!("{{\"token\": {SECRET_ARGUMENTS}"),
            },
            // An item type the provider drops: one warning.
            {
                "type": "custom_tool_call",
                "id": "ctc_patch",
                "call_id": "call_patch",
                "name": "patch",
                "input": SECRET_ITEM_INPUT,
            },
        ],
    });
    let mut server = Server::start("application/json", response.to_string()).await;
    let provider = server.provider();
    let log = EventLog::default();

    let response = {
        let _installed = tracing::subscriber::set_default(log.clone());
        within(provider.generate("compatible-model", LlmRequest::default()))
            .await
            .expect("the response should still convert")
    };
    server.request_body().await;

    // The fallbacks still apply: Null arguments, and the dropped item adds no block.
    let [AssistantBlock::ToolCall(call)] = response.content.as_slice() else {
        panic!(
            "expected exactly the function call, got {:?}",
            response.content
        );
    };
    assert_eq!(call.function.arguments, Value::Null);

    let events = log.0.lock().expect("event log lock");
    let warnings: Vec<_> = events
        .iter()
        .filter(|(level, text)| {
            *level == tracing::Level::WARN && text.starts_with("polaris_model_providers")
        })
        .collect();
    assert_eq!(warnings.len(), 3, "{events:?}");
    for (_, text) in events.iter() {
        for secret in [SECRET_ARGUMENTS, SECRET_ITEM_INPUT] {
            assert!(!text.contains(secret), "{secret} leaked into a log: {text}");
        }
    }
}
