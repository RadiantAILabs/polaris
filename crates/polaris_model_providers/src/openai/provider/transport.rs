//! Responses transport with bounded reads and pull-based SSE delivery.
//!
//! The SDK's HTTP client has no body-size/middleware hook: even `byot`/raw
//! methods collect the entire body, and streaming uses an unbounded channel.
//! Keep its config, wire types and non-stream retry policy, but read bodies
//! through the same capped helpers as Chat Completions.

use super::{Config, GenerationError, OpenAiProvider, convert_error};
use crate::http::read_capped;
use crate::sse::SseDataStream;
use async_openai::error::{ApiError, OpenAIError, WrappedError};
use core::pin::Pin;
use core::task::{Context, Poll};
use futures_core::Stream;
use futures_util::{TryStreamExt, stream::once};
use reqwest::StatusCode;
use serde_json::Value;

const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 1024 * 1024;

type RawStream = Pin<Box<dyn Stream<Item = Result<Value, GenerationError>> + Send>>;

impl OpenAiProvider {
    fn request(&self, body: &Value, streaming: bool) -> reqwest::RequestBuilder {
        let mut request = self
            .client
            .post(self.config.url("/responses"))
            .query(&self.config.query())
            .headers(self.config.headers())
            .json(body);
        if streaming {
            request = request.header(reqwest::header::ACCEPT, "text/event-stream");
        }
        request
    }

    async fn post(
        &self,
        body: &Value,
        streaming: bool,
    ) -> Result<reqwest::Response, GenerationError> {
        self.request(body, streaming)
            .send()
            .await
            .map_err(|err| GenerationError::Http(err.to_string()))
    }

    pub(super) async fn generate_raw(&self, body: &Value) -> Result<Value, GenerationError> {
        // Match async-openai's default backoff, including its 15 minute budget.
        // Network/read/JSON errors are permanent; only HTTP 5xx and non-quota
        // 429 API errors are retried.
        backoff::future::retry(backoff::ExponentialBackoff::default(), || async {
            let response = self
                .post(body, false)
                .await
                .map_err(backoff::Error::permanent)?;
            let status = response.status();
            if !status.is_success() {
                let bytes = read_capped(response, MAX_ERROR_BODY_BYTES, false)
                    .await
                    .map_err(backoff::Error::permanent)?;
                let error = api_error(status, &bytes);
                let retry = retryable(status, &error);
                let error = convert_error(error);
                return Err(if retry {
                    backoff::Error::transient(error)
                } else {
                    backoff::Error::permanent(error)
                });
            }
            let bytes = read_capped(response, MAX_BODY_BYTES, true)
                .await
                .map_err(backoff::Error::permanent)?;
            serde_json::from_slice(&bytes)
                .map_err(GenerationError::Json)
                .map_err(backoff::Error::permanent)
        })
        .await
    }

    pub(super) fn stream_raw(&self, body: &Value) -> RawStream {
        let request = self.request(body, true);
        // Report setup errors on the stream's first poll. A failed connection
        // after partial output must never replay a billable Responses POST.
        let open = async move {
            let response = request
                .send()
                .await
                .map_err(|err| GenerationError::Http(err.to_string()))?;
            response_events(response).await
        };
        Box::pin(once(open).try_flatten())
    }
}

async fn response_events(response: reqwest::Response) -> Result<RawStream, GenerationError> {
    let status = response.status();
    if !status.is_success() {
        let bytes = read_capped(response, MAX_ERROR_BODY_BYTES, false).await?;
        return Err(convert_error(api_error(status, &bytes)));
    }
    if status != StatusCode::OK {
        return Err(GenerationError::InvalidResponse(format!(
            "Responses stream requires HTTP 200, got {status}"
        )));
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next());
    if !content_type.is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/event-stream")) {
        return Err(GenerationError::InvalidResponse(
            "Responses stream requires Content-Type text/event-stream".to_owned(),
        ));
    }
    Ok(Box::pin(JsonEvents {
        inner: SseDataStream::new(response.bytes_stream()).for_responses(),
        done: false,
    }))
}

/// Preserve SDK error decoding: 5xx may be plain text; other errors have an
/// `error` envelope. The caller bounds the bytes before decoding either form.
fn api_error(status: StatusCode, bytes: &[u8]) -> OpenAIError {
    if status.is_server_error() {
        return OpenAIError::ApiError(ApiError {
            message: String::from_utf8_lossy(bytes).into_owned(),
            r#type: None,
            param: None,
            code: None,
        });
    }
    match serde_json::from_slice::<WrappedError>(bytes) {
        Ok(wrapped) => OpenAIError::ApiError(wrapped.error),
        Err(err) => OpenAIError::JSONDeserialize(err, String::from_utf8_lossy(bytes).into_owned()),
    }
}

fn retryable(status: StatusCode, error: &OpenAIError) -> bool {
    matches!(error, OpenAIError::ApiError(api) if status.is_server_error()
        || (status == StatusCode::TOO_MANY_REQUESTS
            && api.r#type.as_deref() != Some("insufficient_quota")))
}

/// Parse one bounded payload at a time, without a producer task or channel.
struct JsonEvents<S> {
    inner: S,
    done: bool,
}

impl<S> Stream for JsonEvents<S>
where
    S: Stream<Item = Result<String, GenerationError>> + Unpin,
{
    type Item = Result<Value, GenerationError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.done {
            return Poll::Ready(None);
        }
        match Pin::new(&mut this.inner).poll_next(cx) {
            Poll::Ready(Some(Ok(data))) if data == "[DONE]" => {
                this.done = true;
                Poll::Ready(None)
            }
            Poll::Ready(Some(Ok(data))) => Poll::Ready(Some(
                serde_json::from_str(&data).map_err(GenerationError::Json),
            )),
            Poll::Ready(Some(Err(err))) => {
                this.done = true;
                Poll::Ready(Some(Err(err)))
            }
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{HeldCall, MAX_BUFFERED_BYTES, MAX_TRACKED_ITEMS, OpenAiStreamAdapter};
    use super::*;
    use crate::openai::compat::LenientEvents;
    use crate::openai::provider::server_tests::{Server, within};
    use bytes::Bytes;
    use futures_util::{StreamExt, stream};
    use serde_json::json;

    #[test]
    fn trailing_slashes_preserve_sdk_configuration() {
        let mut provider = OpenAiProvider::new("test");
        provider.config = provider
            .config
            .with_org_id("org_test")
            .with_project_id("proj_test");
        let provider = provider.with_base_url("https://proxy.example/v1///");
        assert_eq!(
            provider.config.url("/responses"),
            "https://proxy.example/v1/responses"
        );
        let headers = provider.config.headers();
        assert_eq!(headers["authorization"], "Bearer test");
        assert_eq!(headers["openai-organization"], "org_test");
        assert_eq!(headers["openai-project"], "proj_test");
    }

    #[tokio::test]
    async fn small_body_limits() {
        for fail_when_over in [false, true] {
            let mut server = Server::json_response().await;
            let provider =
                OpenAiProvider::new("test").with_base_url(format!("{}///", server.base_url));
            let response = within(provider.post(&json!({}), false)).await.unwrap();
            let body = within(read_capped(response, 8, fail_when_over)).await;
            if fail_when_over {
                assert!(matches!(body, Err(GenerationError::InvalidResponse(_))));
            } else {
                assert_eq!(body.unwrap().len(), 8);
            }
            server.request_body().await;
        }
    }

    #[test]
    fn retries_match_sdk_status_and_quota_policy() {
        for (status, body, expected) in [
            (500, "temporary failure", true),
            (502, "<html>upstream unavailable</html>", true),
            (
                429,
                r#"{"error":{"message":"slow down","type":"rate_limit_error"}}"#,
                true,
            ),
            (
                429,
                r#"{"error":{"message":"quota","type":"insufficient_quota"}}"#,
                false,
            ),
            (400, r#"{"error":{"message":"bad request"}}"#, false),
            (429, "malformed error", false),
        ] {
            let status = StatusCode::from_u16(status).unwrap();
            assert_eq!(
                retryable(status, &api_error(status, body.as_bytes())),
                expected
            );
        }
    }

    #[tokio::test]
    async fn sse_keeps_order_ignores_keepalive_and_stops_at_done() {
        let chunks = stream::iter([Ok::<_, String>(Bytes::from_static(
            b"event: keepalive\ndata: ping\n\ndata: {\"type\":\"custom\"}\n\ndata: [DONE]\n\ndata: invalid\n\n",
        ))]);
        let mut events = JsonEvents {
            inner: SseDataStream::new(chunks).for_responses(),
            done: false,
        };
        assert_eq!(
            events.next().await.unwrap().unwrap(),
            json!({"type":"custom"})
        );
        assert!(events.next().await.is_none());
        assert!(events.next().await.is_none());
    }

    #[tokio::test]
    async fn held_arguments_and_refusal_fail_at_the_shared_state_limit() {
        for event in [
            json!({"type":"response.function_call_arguments.delta", "output_index":0, "delta":"{}"}),
            json!({"type":"response.refusal.delta", "delta":"no"}),
        ] {
            let mut adapter =
                OpenAiStreamAdapter::new(LenientEvents::new(stream::iter([Ok(event)])));
            adapter.held_calls.insert(0, HeldCall::default());
            // Exercise the boundary with two harmless bytes, without allocating
            // a production-sized fixture.
            adapter.buffered_bytes = MAX_BUFFERED_BYTES - 1;
            assert!(matches!(
                adapter.next().await,
                Some(Err(GenerationError::InvalidResponse(_)))
            ));
            assert!(adapter.held_calls.is_empty());
            assert!(adapter.next().await.is_none());
        }
    }

    #[tokio::test]
    async fn bounds_bookkeeping_even_for_empty_items() {
        let raw = (0..=MAX_TRACKED_ITEMS).map(|index| {
            Ok(json!({
                "type":"response.output_item.added",
                "item":{"type":"message", "id":format!("msg_{index}"), "content":[]},
            }))
        });
        let mut events = LenientEvents::new(stream::iter(raw));
        for _ in 0..MAX_TRACKED_ITEMS {
            assert!(events.next().await.unwrap().is_ok());
        }
        assert!(matches!(
            events.next().await,
            Some(Err(GenerationError::InvalidResponse(_)))
        ));

        let mut adapter = OpenAiStreamAdapter::new(LenientEvents::new(stream::iter([Ok(json!({
            "type":"response.content_part.added", "part":{"type":"output_text"},
        }))])));
        adapter.next_block_index = MAX_TRACKED_ITEMS as u32;
        assert!(matches!(
            adapter.next().await,
            Some(Err(GenerationError::InvalidResponse(_)))
        ));
        assert!(adapter.block_indices.is_empty());
        assert!(adapter.next().await.is_none());
    }

    #[tokio::test]
    async fn releasing_a_held_call_releases_its_buffer_budget() {
        let raw = [
            json!({"type":"response.output_item.added", "item":{"type":"function_call", "id":"fc"}}),
            json!({"type":"response.function_call_arguments.delta", "delta":"{}"}),
            json!({"type":"response.output_item.done", "item":{"type":"function_call", "name":"tool", "call_id":"call"}}),
        ];
        let mut adapter = OpenAiStreamAdapter::new(LenientEvents::new(stream::iter(raw.map(Ok))));
        assert!(adapter.next().await.unwrap().is_ok());
        assert_eq!(adapter.buffered_bytes, 0);
        assert!(adapter.held_calls.is_empty());
    }
}
