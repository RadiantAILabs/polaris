//! `OpenAI` [`LlmProvider`] implementation using the Responses API.

use super::compat;
use crate::pricing::PriceStore;
use crate::schema::normalize_schema_for_strict_mode;
use async_openai::config::{Config, OpenAIConfig};
use async_openai::error::OpenAIError;
use async_openai::types::responses::{
    CreateResponseArgs, EasyInputContent, EasyInputMessage, FunctionCallOutput,
    FunctionCallOutputItemParam, FunctionTool, FunctionToolCall, InputContent, InputImageContent,
    InputItem, InputParam, InputTextContent, Item, OutputContent, OutputItem, OutputMessageContent,
    ReasoningItem, Response, ResponseFormatJsonSchema, ResponseStreamEvent, ResponseTextParam,
    ResponseUsage, Role, SummaryPart, SummaryTextContent, TextResponseFormatConfiguration, Tool,
    ToolChoiceFunction, ToolChoiceOptions, ToolChoiceParam,
};
use core::pin::Pin;
use core::task::{Context, Poll};
use futures_core::Stream;
use polaris_models::llm::{
    AssistantBlock, ContentBlockDelta, ContentBlockStartData, GenerationError, ImageMediaType,
    LlmProvider, LlmRequest, LlmResponse, LlmStream, Message, ModelPricing, ReasoningBlock,
    ReasoningEffort, StopReason, StreamEvent, TextBlock, ToolCall, ToolChoice, ToolFunction,
    ToolResultContent as PolarisToolResult, ToolResultStatus, Usage, UserBlock,
};
use std::collections::{HashMap, VecDeque};

mod transport;

/// Bounds held arguments, refusal text and item IDs across small events.
pub(super) const MAX_BUFFERED_BYTES: usize = 16 * 1024 * 1024;
/// Bounds per-stream bookkeeping even when every event has empty strings.
pub(super) const MAX_TRACKED_ITEMS: usize = 1024;

/// `OpenAI` [`LlmProvider`] implementation using the Responses API.
pub struct OpenAiProvider {
    client: reqwest::Client,
    config: OpenAIConfig,
    pricing: PriceStore,
    store: Option<bool>,
}

impl OpenAiProvider {
    /// Creates a new provider with the given API key.
    ///
    /// Pricing defaults to [`PriceStore::builtin`]: the built-in price table,
    /// with no network access and no files. Use
    /// [`with_pricing_store`](Self::with_pricing_store) to opt into live
    /// prices, for example with [`PriceStore::live`].
    #[must_use]
    pub fn new(api_key: impl Into<String>) -> Self {
        let config = OpenAIConfig::new().with_api_key(api_key);
        let base_url = config.api_base().trim_end_matches('/').to_owned();
        let config = config.with_api_base(base_url);
        Self {
            client: reqwest::Client::new(),
            config,
            pricing: PriceStore::builtin(),
            store: None,
        }
    }

    /// Sets the Responses API base URL, overriding `OPENAI_BASE_URL`.
    /// The configured server receives the API key. Trailing slashes are ignored.
    #[must_use]
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.config = self
            .config
            .with_api_base(base_url.into().trim_end_matches('/'));
        self
    }

    /// Sets the Responses API `store` field for generation and streaming.
    /// By default the field is omitted and the server applies its own default.
    ///
    /// ```no_run
    /// use polaris_model_providers::openai::OpenAiProvider;
    ///
    /// let provider = OpenAiProvider::new(std::env::var("OPENAI_API_KEY")?)
    ///     .with_base_url("https://api.openai.com/v1")
    ///     .with_store(false);
    /// # Ok::<(), std::env::VarError>(())
    /// ```
    #[must_use]
    pub fn with_store(mut self, store: bool) -> Self {
        self.store = Some(store);
        self
    }

    /// Replaces this provider's price store (default: [`PriceStore::builtin`]).
    ///
    /// Pass [`PriceStore::live`] to fetch current prices from the web and
    /// cache them on disk, or build your own store to choose the source,
    /// cache path, and TTL. A live store fetches and writes files; see
    /// [`crate::pricing`] for exactly when.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use polaris_model_providers::openai::OpenAiProvider;
    /// use polaris_model_providers::pricing::PriceStore;
    ///
    /// let provider = OpenAiProvider::new("api-key").with_pricing_store(PriceStore::live());
    /// # let _ = provider;
    /// ```
    #[must_use]
    pub fn with_pricing_store(mut self, pricing: PriceStore) -> Self {
        self.pricing = pricing;
        self
    }

    /// Adds a per-model pricing override for this provider only, beating
    /// whatever its price store says for models starting with `prefix`.
    ///
    /// Other providers are not affected, even when they share the same
    /// [`PriceStore`] (see [`PriceStore::with_override`]). Call it after
    /// [`with_pricing_store`](Self::with_pricing_store), which replaces the
    /// store together with its overrides.
    ///
    /// # Examples
    ///
    /// ```
    /// use polaris_model_providers::openai::OpenAiProvider;
    /// use polaris_models::llm::{LlmProvider, ModelPricing};
    ///
    /// let provider = OpenAiProvider::new("api-key")
    ///     .with_pricing_override("gpt-5.5", ModelPricing::new(4.0, 24.0));
    /// assert_eq!(provider.pricing("gpt-5.5"), Some(ModelPricing::new(4.0, 24.0)));
    /// ```
    #[must_use]
    pub fn with_pricing_override(
        mut self,
        prefix: impl Into<String>,
        pricing: ModelPricing,
    ) -> Self {
        self.pricing = self.pricing.with_override(prefix, pricing);
        self
    }
}

impl LlmProvider for OpenAiProvider {
    fn name(&self) -> &'static str {
        "openai"
    }

    async fn generate(
        &self,
        model: &str,
        request: LlmRequest,
    ) -> Result<LlmResponse, GenerationError> {
        let body = request_body(model, &request, false, self.store)?;
        // Parse the raw JSON leniently, so servers other than `OpenAI` that
        // leave out optional-in-practice fields still work.
        let raw = self.generate_raw(&body).await?;
        convert_response(compat::parse_response(raw)?)
    }

    /// Streams a response from the `OpenAI` Responses API.
    ///
    /// Uses bounded HTTP body reads and SSE framing, and parses
    /// each event leniently, so Responses API servers other than `OpenAI`
    /// that leave out fields or send extra event types still work. An
    /// `OpenAiStreamAdapter` (private) converts the parsed
    /// [`ResponseStreamEvent`]s into Polaris [`StreamEvent`]s.
    ///
    /// # Errors
    ///
    /// Returns [`GenerationError::Provider`] if the API returns an error event
    /// or a non-2xx status code.
    /// Returns [`GenerationError::Refusal`] if the model refuses to respond.
    /// Returns [`GenerationError::InvalidResponse`] for malformed events or
    /// function calls whose identity is still missing when the item or response ends.
    /// Returns [`GenerationError::Json`] if required event fields cannot be parsed.
    async fn stream(&self, model: &str, request: LlmRequest) -> Result<LlmStream, GenerationError> {
        // Set the stream flag explicitly on the raw JSON request.
        let body = request_body(model, &request, true, self.store)?;
        let raw_stream = self.stream_raw(&body);

        Ok(Box::pin(OpenAiStreamAdapter::new(
            compat::LenientEvents::new(raw_stream),
        )))
    }

    fn pricing(&self, model: &str) -> Option<ModelPricing> {
        self.pricing.get(model)
    }

    fn endpoint(&self) -> Option<String> {
        Some(self.config.api_base().to_string())
    }
}

// ---------------------------------------------------------------------------
// Request conversion (Polaris -> OpenAI)
// ---------------------------------------------------------------------------

/// The JSON body sent to the Responses endpoint for `request`.
///
/// Built from [`convert_request`], then the reasoning effort is set on the
/// JSON itself: `async_openai`'s own effort type has no `max` and no free-form
/// level, and servers other than `OpenAI` accept both.
fn request_body(
    model: &str,
    request: &LlmRequest,
    stream: bool,
    store: Option<bool>,
) -> Result<serde_json::Value, GenerationError> {
    let mut create_response = convert_request(model, request)?;
    create_response.store = store;
    if stream {
        create_response.stream = Some(true);
    }
    let mut body = serde_json::to_value(create_response)?;
    apply_reasoning_effort(&mut body, request.reasoning_effort.as_ref());
    Ok(body)
}

/// Sets `reasoning.effort` on a serialized Responses request body, keeping
/// any other `reasoning` setting already there. Does nothing for `None`.
pub(crate) fn apply_reasoning_effort(
    body: &mut serde_json::Value,
    effort: Option<&ReasoningEffort>,
) {
    let Some(effort) = effort else {
        return;
    };
    if !body["reasoning"].is_object() {
        body["reasoning"] = serde_json::json!({});
    }
    body["reasoning"]["effort"] = effort.as_str().into();
}

pub(crate) fn convert_request(
    model: &str,
    request: &LlmRequest,
) -> Result<async_openai::types::responses::CreateResponse, GenerationError> {
    let input_items = convert_messages(&request.messages)?;

    let tools: Option<Vec<Tool>> = request.tools.as_ref().map(|tools| {
        // Unlike Anthropic (which caps strict tools per request — see
        // `MAX_STRICT_TOOLS`), the OpenAI Responses API imposes no per-request
        // strict-tool cap, so every tool's strict preference is honored verbatim.
        tools
            .iter()
            .map(|tool| {
                // Honor each tool's strict preference. Normalize the schema only
                // when strict — a non-strict tool keeps its full schema rather
                // than having strict-incompatible constructs stripped.
                let parameters = if tool.strict {
                    normalize_schema_for_strict_mode(tool.parameters.clone())
                } else {
                    tool.parameters.clone()
                };
                Tool::Function(FunctionTool {
                    name: tool.name.clone(),
                    description: Some(tool.description.clone()),
                    parameters: Some(parameters),
                    strict: Some(tool.strict),
                })
            })
            .collect()
    });

    let tool_choice = request.tool_choice.as_ref().map(convert_tool_choice);

    let text = request.output_schema.as_ref().map(|schema| {
        let normalized = normalize_schema_for_strict_mode(schema.clone());
        ResponseTextParam {
            format: TextResponseFormatConfiguration::JsonSchema(ResponseFormatJsonSchema {
                name: "structured_output".to_string(),
                description: None,
                schema: Some(normalized),
                strict: Some(true),
            }),
            verbosity: None,
        }
    });

    let mut builder = CreateResponseArgs::default();
    builder.model(model).input(InputParam::Items(input_items));

    if let Some(system) = &request.system {
        builder.instructions(system.clone());
    }
    if let Some(tools) = tools {
        builder.tools(tools);
    }
    if let Some(tool_choice) = tool_choice {
        builder.tool_choice(tool_choice);
    }
    if let Some(text) = text {
        builder.text(text);
    }
    if let Some(max_output_tokens) = request.max_output_tokens {
        builder.max_output_tokens(max_output_tokens.get());
    }

    builder.build().map_err(|build_err| {
        GenerationError::InvalidRequest(format!("Failed to build CreateResponse: {build_err}"))
    })
}

fn convert_messages(messages: &[Message]) -> Result<Vec<InputItem>, GenerationError> {
    let mut items = Vec::new();

    for message in messages {
        match message {
            Message::User { content } => {
                convert_user_message(content, &mut items)?;
            }
            Message::Assistant { content, .. } => {
                convert_assistant_message(content, &mut items)?;
            }
        }
    }

    Ok(items)
}

fn convert_user_message(
    blocks: &[UserBlock],
    items: &mut Vec<InputItem>,
) -> Result<(), GenerationError> {
    // Separate tool results from regular content blocks.
    // Tool results become top-level InputItem entries, while text/image
    // blocks get grouped into a single EasyInputMessage.
    let mut content_parts: Vec<InputContent> = Vec::new();

    for block in blocks {
        match block {
            UserBlock::Text(block) => {
                content_parts.push(InputContent::InputText(InputTextContent {
                    text: block.text.clone(),
                }));
            }
            UserBlock::Image(image) => {
                let data_url = build_image_data_url(image)?;
                content_parts.push(InputContent::InputImage(InputImageContent {
                    image_url: Some(data_url),
                    file_id: None,
                    detail: Default::default(),
                }));
            }
            UserBlock::ToolResult(result) => {
                // Each tool result is a separate top-level item.
                // Flush any accumulated content first.
                flush_user_parts(&mut content_parts, items);

                let output_text = match &result.content {
                    PolarisToolResult::Text(text) => text.clone(),
                    PolarisToolResult::Image(_) => {
                        return Err(GenerationError::UnsupportedContent(
                            "Image tool results are not supported by OpenAI".to_string(),
                        ));
                    }
                };

                let output_text = match result.status {
                    ToolResultStatus::Success => output_text,
                    ToolResultStatus::Error => format!("Error: {output_text}"),
                };

                // OpenAI uses call_id to link function outputs back to function calls.
                let call_id = result.call_id.clone().filter(|id| !id.is_empty()).ok_or_else(|| {
                    GenerationError::InvalidRequest(
                        "Tool result is missing a call_id, which is required by OpenAI to link function outputs back to function calls".to_string(),
                    )
                })?;

                items.push(InputItem::Item(Item::FunctionCallOutput(
                    FunctionCallOutputItemParam {
                        call_id,
                        output: FunctionCallOutput::Text(output_text),
                        id: None,
                        status: None,
                    },
                )));
            }
            UserBlock::Audio(_) => {
                return Err(GenerationError::UnsupportedContent(
                    "Audio content is not yet supported by the OpenAI Responses provider"
                        .to_string(),
                ));
            }
            UserBlock::Document(_) => {
                return Err(GenerationError::UnsupportedContent(
                    "Document content is not yet supported by the OpenAI Responses provider"
                        .to_string(),
                ));
            }
        }
    }

    // Flush any remaining content.
    flush_user_parts(&mut content_parts, items);

    Ok(())
}

fn convert_assistant_message(
    blocks: &[AssistantBlock],
    items: &mut Vec<InputItem>,
) -> Result<(), GenerationError> {
    // Each text block becomes its own assistant message with plain string
    // content. The Responses API requires `output_text` parts inside assistant
    // messages, and `EasyInputContent` can only hold `input_text` parts, so a
    // content list would be rejected. Plain strings keep every block's text
    // unchanged and need no message id. Tool calls and reasoning blocks become
    // individual top-level Item entries, in order.
    for block in blocks {
        match block {
            AssistantBlock::Text(block) => {
                items.push(InputItem::EasyMessage(EasyInputMessage {
                    content: EasyInputContent::Text(block.text.clone()),
                    role: Role::Assistant,
                    r#type: Default::default(),
                }));
            }
            AssistantBlock::ToolCall(call) => {
                let arguments =
                    serde_json::to_string(&call.function.arguments).map_err(|json_err| {
                        GenerationError::InvalidRequest(format!(
                            "Failed to serialize tool call arguments: {json_err}"
                        ))
                    })?;

                items.push(InputItem::Item(Item::FunctionCall(FunctionToolCall {
                    call_id: call.call_id.clone().ok_or_else(|| {
                        GenerationError::InvalidRequest(
                            "Tool call is missing a call_id, which is required by OpenAI to link function calls to their outputs".to_string(),
                        )
                    })?,
                    name: call.function.name.clone(),
                    arguments,
                    id: Some(call.id.clone()),
                    status: None,
                })));
            }
            AssistantBlock::Reasoning(reasoning) => {
                let summary = reasoning
                    .reasoning
                    .iter()
                    .map(|text| SummaryPart::SummaryText(SummaryTextContent { text: text.clone() }))
                    .collect();

                if reasoning.id.is_none() {
                    tracing::warn!(
                        "Reasoning block is missing an ID; using empty string as fallback"
                    );
                }

                items.push(InputItem::Item(Item::Reasoning(ReasoningItem {
                    id: reasoning.id.clone().unwrap_or_default(),
                    summary,
                    content: None,
                    encrypted_content: None,
                    status: None,
                })));
            }
        }
    }

    Ok(())
}

/// Flushes accumulated user content parts into an [`EasyInputMessage`] and
/// appends it to the items list. Does nothing if `parts` is empty.
///
/// User-only: [`InputContent`] parts serialize as `input_*` types, which the
/// Responses API rejects inside assistant messages.
fn flush_user_parts(parts: &mut Vec<InputContent>, items: &mut Vec<InputItem>) {
    if parts.is_empty() {
        return;
    }

    let content = if parts.len() == 1 {
        // Single text block can use the simpler Text variant.
        if let InputContent::InputText(ref text_content) = parts[0] {
            EasyInputContent::Text(text_content.text.clone())
        } else {
            EasyInputContent::ContentList(core::mem::take(parts))
        }
    } else {
        EasyInputContent::ContentList(core::mem::take(parts))
    };

    items.push(InputItem::EasyMessage(EasyInputMessage {
        content,
        role: Role::User,
        r#type: Default::default(),
    }));

    parts.clear();
}

fn build_image_data_url(
    image: &polaris_models::llm::ImageBlock,
) -> Result<String, GenerationError> {
    let mime = match image.media_type {
        ImageMediaType::JPEG => "image/jpeg",
        ImageMediaType::PNG => "image/png",
        ImageMediaType::GIF => "image/gif",
        ImageMediaType::WEBP => "image/webp",
        ref other => {
            return Err(GenerationError::UnsupportedContent(format!(
                "Unsupported image media type for OpenAI: {other:?}"
            )));
        }
    };

    let polaris_models::llm::DocumentSource::Base64(data) = &image.data;
    Ok(format!("data:{mime};base64,{data}"))
}

fn convert_tool_choice(choice: &ToolChoice) -> ToolChoiceParam {
    match choice {
        ToolChoice::Auto => ToolChoiceParam::Mode(ToolChoiceOptions::Auto),
        ToolChoice::Required => ToolChoiceParam::Mode(ToolChoiceOptions::Required),
        ToolChoice::None => ToolChoiceParam::Mode(ToolChoiceOptions::None),
        ToolChoice::Specific(name) => {
            ToolChoiceParam::Function(ToolChoiceFunction { name: name.clone() })
        }
    }
}

// ---------------------------------------------------------------------------
// Response conversion (OpenAI -> Polaris)
// ---------------------------------------------------------------------------

pub(crate) fn convert_response(response: Response) -> Result<LlmResponse, GenerationError> {
    let id = Some(response.id.clone());
    let model = Some(response.model.clone());

    let content = response
        .output
        .into_iter()
        .map(convert_output_item)
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();

    let usage = response.usage.map(convert_usage).unwrap_or_default();

    // The Responses API has no top-level finish_reason. Use
    // `incomplete_details.reason` when present, then fall back to
    // content-based inference.
    let finish_reason = if let Some(details) = response.incomplete_details {
        match details.reason.as_str() {
            "max_output_tokens" => StopReason::MaxOutputTokens,
            "content_filter" => StopReason::ContentFilter,
            other => StopReason::Other(other.to_string()),
        }
    } else if content
        .iter()
        .any(|b| matches!(b, AssistantBlock::ToolCall(_)))
    {
        StopReason::ToolUse
    } else {
        StopReason::EndTurn
    };

    Ok(LlmResponse {
        content,
        usage,
        stop_reason: finish_reason,
        id,
        model,
    })
}

fn convert_output_item(item: OutputItem) -> Result<Vec<AssistantBlock>, GenerationError> {
    match item {
        OutputItem::Message(msg) => msg
            .content
            .into_iter()
            .map(convert_output_message_content)
            .collect::<Result<Vec<_>, _>>(),
        OutputItem::FunctionCall(call) => {
            if call.name.is_empty() || call.call_id.is_empty() {
                let missing = if call.name.is_empty() {
                    "name"
                } else {
                    "call_id"
                };
                return Err(GenerationError::InvalidResponse(format!(
                    "function call `{}` has no {missing}",
                    call.id.as_deref().unwrap_or_default()
                )));
            }
            let arguments: serde_json::Value = serde_json::from_str(&call.arguments)
                .unwrap_or_else(|err| {
                    tracing::warn!(
                        line = err.line(),
                        column = err.column(),
                        "Failed to parse tool call arguments as JSON, falling back to Null"
                    );
                    serde_json::Value::Null
                });

            if call.id.is_none() {
                tracing::warn!("OpenAI function call is missing an item ID");
            }

            Ok(vec![AssistantBlock::ToolCall(ToolCall {
                id: call.id.unwrap_or_default(),
                call_id: Some(call.call_id),
                function: ToolFunction {
                    name: call.name,
                    arguments,
                },
                signature: None,
                additional_params: None,
            })])
        }
        OutputItem::Reasoning(reasoning) => {
            let texts: Vec<String> = reasoning
                .summary
                .into_iter()
                .map(|part| {
                    let SummaryPart::SummaryText(text_content) = part;
                    text_content.text
                })
                .collect();

            if texts.is_empty() {
                Ok(vec![])
            } else {
                Ok(vec![AssistantBlock::Reasoning(ReasoningBlock {
                    id: Some(reasoning.id),
                    reasoning: texts,
                    signature: None,
                })])
            }
        }
        // Other output item types (file search, web search, computer use, etc.)
        // are not mapped to Polaris types yet.
        _ => {
            tracing::warn!(
                "Dropping unsupported OpenAI output item type during response conversion"
            );
            Ok(vec![])
        }
    }
}

fn convert_output_message_content(
    content: OutputMessageContent,
) -> Result<AssistantBlock, GenerationError> {
    match content {
        OutputMessageContent::OutputText(text) => {
            Ok(AssistantBlock::Text(TextBlock { text: text.text }))
        }
        OutputMessageContent::Refusal(refusal) => Err(GenerationError::Refusal(refusal.refusal)),
    }
}

/// Converts `OpenAI` token usage to Polaris usage.
///
/// `OpenAI` reports `input_tokens` *including* cached input
/// (`input_tokens_details.cached_tokens`) and reasoning output
/// (`output_tokens_details.reasoning_tokens`). To keep `input_tokens` the
/// uncached, full-price count (so cache-read tokens aren't double-counted in
/// cost), the cached subset is subtracted out and surfaced as
/// `cache_read_tokens`. `cache_creation_tokens` is left `None`: `OpenAI` does
/// not report cache-write tokens.
fn convert_usage(usage: ResponseUsage) -> Usage {
    let cached = u64::from(usage.input_tokens_details.cached_tokens);
    let input = u64::from(usage.input_tokens);
    Usage {
        input_tokens: Some(input.saturating_sub(cached)),
        output_tokens: Some(u64::from(usage.output_tokens)),
        total_tokens: Some(u64::from(usage.total_tokens)),
        cache_read_tokens: Some(cached),
        cache_creation_tokens: None,
        reasoning_output_tokens: Some(u64::from(usage.output_tokens_details.reasoning_tokens)),
    }
}

// ---------------------------------------------------------------------------
// Stream Adapter
// ---------------------------------------------------------------------------

/// Sentinel `content_index` used for output items that carry no content index
/// (i.e. function calls). These are tracked by `output_index` alone.
const FUNCTION_CALL_CONTENT_IDX: u32 = u32::MAX;

/// Converts a stream of `async_openai` [`ResponseStreamEvent`]s into Polaris
/// [`StreamEvent`]s.
///
/// The `OpenAI` Responses API uses a hierarchical event model with output items
/// (messages, function calls, reasoning) containing content parts. This adapter
/// flattens that hierarchy into Polaris's sequential content block model,
/// assigning monotonically increasing block indices.
///
/// Usage is captured from the terminal `response.completed` or
/// `response.incomplete` events and emitted as [`StreamEvent::MessageDelta`]
/// followed by [`StreamEvent::MessageStop`].
struct OpenAiStreamAdapter<S> {
    inner: S,
    /// Next block index to assign.
    next_block_index: u32,
    /// Maps `(output_index, content_index)` to the assigned Polaris block index.
    /// Content-less output items (function calls) use [`FUNCTION_CALL_CONTENT_IDX`].
    block_indices: HashMap<(u32, u32), u32>,
    /// Events buffered for delivery (e.g. `MessageDelta` + `MessageStop` from a
    /// single `response.completed`).
    pending: VecDeque<Result<StreamEvent, GenerationError>>,
    /// Accumulated refusal text.
    refusal: Option<String>,
    /// Function calls whose `output_item.added` event had no name or no
    /// `call_id`, by `output_index`. Some Responses API servers send the
    /// identity only in `output_item.done`, so the block is held until then.
    held_calls: HashMap<u32, HeldCall>,
    /// Bytes held across calls and refusal deltas, including argument metadata.
    buffered_bytes: usize,
    /// A size limit failed. Drain the error, then stop polling the source.
    stopped: bool,
}

/// A function call held until its `output_item.done` event.
#[derive(Debug, Default)]
struct HeldCall {
    /// Item ID from the `added` event (may be empty).
    id: String,
    /// Name from the `added` event (may be empty).
    name: String,
    /// `call_id` from the `added` event (may be empty).
    call_id: String,
    /// Argument chunks received before the identity was known.
    arguments: Vec<String>,
}

impl HeldCall {
    fn buffered_size(&self) -> usize {
        self.id.len()
            + self.name.len()
            + self.call_id.len()
            + self
                .arguments
                .iter()
                .map(|argument| argument.len() + size_of::<String>())
                .sum::<usize>()
    }
}

impl<S> OpenAiStreamAdapter<S> {
    fn new(inner: S) -> Self {
        Self {
            inner,
            next_block_index: 0,
            block_indices: HashMap::new(),
            pending: VecDeque::new(),
            refusal: None,
            held_calls: HashMap::new(),
            buffered_bytes: 0,
            stopped: false,
        }
    }

    fn fail_limit(&mut self) {
        self.stopped = true;
        self.held_calls.clear();
        self.refusal = None;
        self.block_indices.clear();
        self.pending.push_back(Err(GenerationError::InvalidResponse(
            "Responses stream retained state exceeds its limit".to_owned(),
        )));
    }

    fn reserve_buffer(&mut self, bytes: usize) -> bool {
        if bytes > MAX_BUFFERED_BYTES - self.buffered_bytes {
            self.fail_limit();
            return false;
        }
        self.buffered_bytes += bytes;
        true
    }

    fn next_index(&mut self) -> Option<u32> {
        if self.next_block_index as usize >= MAX_TRACKED_ITEMS {
            self.fail_limit();
            return None;
        }
        let index = self.next_block_index;
        self.next_block_index += 1;
        Some(index)
    }

    /// Emits a held function call once `output_item.done` supplies its
    /// identity: the block start, the saved argument chunks, and the stop.
    ///
    /// Fails if the name or `call_id` is still missing, because a call
    /// without them cannot be answered on the next request.
    fn release_held_call(&mut self, held: HeldCall, done: &FunctionToolCall) {
        let pick = |from_done: &str, from_added: String| {
            if from_done.is_empty() {
                from_added
            } else {
                from_done.to_owned()
            }
        };
        let name = pick(&done.name, held.name);
        let call_id = pick(&done.call_id, held.call_id);
        let id = pick(done.id.as_deref().unwrap_or_default(), held.id);
        if name.is_empty() || call_id.is_empty() {
            let missing = if name.is_empty() { "name" } else { "call_id" };
            self.pending
                .push_back(Err(GenerationError::InvalidResponse(format!(
                    "function call `{id}` has no {missing} in its output_item events"
                ))));
            return;
        }

        let Some(index) = self.next_index() else {
            return;
        };
        self.pending.push_back(Ok(StreamEvent::ContentBlockStart {
            index,
            block: ContentBlockStartData::ToolCall {
                id,
                call_id: Some(call_id),
                name,
            },
        }));
        // Prefer the saved chunks; fall back to the final arguments when the
        // server sent none as deltas.
        let arguments = if held.arguments.is_empty() && !done.arguments.is_empty() {
            vec![done.arguments.clone()]
        } else {
            held.arguments
        };
        for arguments in arguments {
            self.pending.push_back(Ok(StreamEvent::ContentBlockDelta {
                index,
                delta: ContentBlockDelta::ToolCall { arguments },
            }));
        }
        self.pending
            .push_back(Ok(StreamEvent::ContentBlockStop { index }));
    }

    /// Assigns the next block index for the given `(output_index, content_index)`.
    fn assign_block_index(&mut self, output_index: u32, content_index: u32) -> Option<u32> {
        let idx = self.next_index()?;
        self.block_indices
            .insert((output_index, content_index), idx);
        Some(idx)
    }

    /// Looks up a previously assigned block index.
    fn get_block_index(&self, output_index: u32, content_index: u32) -> Option<u32> {
        self.block_indices
            .get(&(output_index, content_index))
            .copied()
    }

    /// Converts a single raw event, potentially pushing multiple results into
    /// `self.pending`. Returns `true` if at least one event was produced.
    fn convert_event(&mut self, raw: ResponseStreamEvent) -> bool {
        if !self.held_calls.is_empty()
            && matches!(
                &raw,
                ResponseStreamEvent::ResponseCompleted(_)
                    | ResponseStreamEvent::ResponseIncomplete(_)
                    | ResponseStreamEvent::ResponseFailed(_)
            )
        {
            let mut calls: Vec<_> = self
                .held_calls
                .drain()
                .map(|(index, call)| format!("`{}` (output_index {index})", call.id))
                .collect();
            calls.sort();
            self.pending
                .push_back(Err(GenerationError::InvalidResponse(format!(
                    "response ended before output_item.done for function call(s): {}",
                    calls.join(", ")
                ))));
            return true;
        }
        match raw {
            // ── Text content ────────────────────────────────────────────
            ResponseStreamEvent::ResponseContentPartAdded(event) => {
                let block = match event.part {
                    OutputContent::OutputText(_) => ContentBlockStartData::Text,
                    // Refusals are accumulated via RefusalDelta/RefusalDone and
                    // emitted as GenerationError::Refusal. Skipping here means no
                    // block_indices entry is created, so any subsequent
                    // ResponseOutputTextDelta on this content_index will silently
                    // no-op (get_block_index returns None).
                    OutputContent::Refusal(_) => return false,
                    OutputContent::ReasoningText(_) => ContentBlockStartData::Reasoning,
                };
                let Some(index) = self.assign_block_index(event.output_index, event.content_index)
                else {
                    return true;
                };
                self.pending
                    .push_back(Ok(StreamEvent::ContentBlockStart { index, block }));
                true
            }
            ResponseStreamEvent::ResponseOutputTextDelta(event) => {
                if let Some(index) = self.get_block_index(event.output_index, event.content_index) {
                    self.pending.push_back(Ok(StreamEvent::ContentBlockDelta {
                        index,
                        delta: ContentBlockDelta::Text(event.delta),
                    }));
                    true
                } else {
                    false
                }
            }
            ResponseStreamEvent::ResponseContentPartDone(event) => {
                if let Some(index) = self.get_block_index(event.output_index, event.content_index) {
                    self.pending
                        .push_back(Ok(StreamEvent::ContentBlockStop { index }));
                    true
                } else {
                    false
                }
            }

            // ── Function calls ──────────────────────────────────────────
            ResponseStreamEvent::ResponseOutputItemAdded(event) => {
                match event.item {
                    OutputItem::FunctionCall(ref call)
                        if call.name.is_empty() || call.call_id.is_empty() =>
                    {
                        if let Some(old) = self.held_calls.remove(&event.output_index) {
                            self.buffered_bytes -= old.buffered_size();
                        }
                        let held = HeldCall {
                            id: call.id.clone().unwrap_or_default(),
                            name: call.name.clone(),
                            call_id: call.call_id.clone(),
                            arguments: Vec::new(),
                        };
                        if self.held_calls.len() >= MAX_TRACKED_ITEMS {
                            self.fail_limit();
                            return true;
                        }
                        if !self.reserve_buffer(held.buffered_size()) {
                            return true;
                        }
                        self.held_calls.insert(event.output_index, held);
                        false
                    }
                    OutputItem::FunctionCall(ref call) => {
                        let Some(index) =
                            self.assign_block_index(event.output_index, FUNCTION_CALL_CONTENT_IDX)
                        else {
                            return true;
                        };
                        self.pending.push_back(Ok(StreamEvent::ContentBlockStart {
                            index,
                            block: ContentBlockStartData::ToolCall {
                                id: call.id.clone().unwrap_or_default(),
                                call_id: Some(call.call_id.clone()),
                                name: call.name.clone(),
                            },
                        }));
                        true
                    }
                    // Reasoning summary parts handle their own block starts via
                    // `ResponseReasoningSummaryPartAdded`, so we skip the item-level
                    // event. All other output items (file search, web search, etc.)
                    // are also not mapped.
                    _ => false,
                }
            }
            ResponseStreamEvent::ResponseFunctionCallArgumentsDelta(event) => {
                if self.held_calls.contains_key(&event.output_index)
                    && !self.reserve_buffer(event.delta.len() + size_of::<String>())
                {
                    return true;
                }
                if let Some(held) = self.held_calls.get_mut(&event.output_index) {
                    held.arguments.push(event.delta);
                    false
                } else if let Some(index) =
                    self.get_block_index(event.output_index, FUNCTION_CALL_CONTENT_IDX)
                {
                    self.pending.push_back(Ok(StreamEvent::ContentBlockDelta {
                        index,
                        delta: ContentBlockDelta::ToolCall {
                            arguments: event.delta,
                        },
                    }));
                    true
                } else {
                    false
                }
            }
            ResponseStreamEvent::ResponseOutputItemDone(event) => {
                if let OutputItem::FunctionCall(ref call) = event.item
                    && let Some(held) = self.held_calls.remove(&event.output_index)
                {
                    self.buffered_bytes -= held.buffered_size();
                    self.release_held_call(held, call);
                    return true;
                }
                // Emit ContentBlockStop for function calls (which use FUNCTION_CALL_CONTENT_IDX).
                if matches!(event.item, OutputItem::FunctionCall(_))
                    && let Some(index) =
                        self.get_block_index(event.output_index, FUNCTION_CALL_CONTENT_IDX)
                {
                    self.pending
                        .push_back(Ok(StreamEvent::ContentBlockStop { index }));
                    return true;
                }
                false
            }

            // ── Reasoning (summary) ─────────────────────────────────────
            ResponseStreamEvent::ResponseReasoningSummaryPartAdded(event) => {
                let Some(index) = self.assign_block_index(event.output_index, event.summary_index)
                else {
                    return true;
                };
                self.pending.push_back(Ok(StreamEvent::ContentBlockStart {
                    index,
                    block: ContentBlockStartData::Reasoning,
                }));
                true
            }
            ResponseStreamEvent::ResponseReasoningSummaryTextDelta(event) => {
                if let Some(index) = self.get_block_index(event.output_index, event.summary_index) {
                    self.pending.push_back(Ok(StreamEvent::ContentBlockDelta {
                        index,
                        delta: ContentBlockDelta::Reasoning(event.delta),
                    }));
                    true
                } else {
                    false
                }
            }
            ResponseStreamEvent::ResponseReasoningSummaryPartDone(event) => {
                if let Some(index) = self.get_block_index(event.output_index, event.summary_index) {
                    self.pending
                        .push_back(Ok(StreamEvent::ContentBlockStop { index }));
                    true
                } else {
                    false
                }
            }

            // ── Refusal ─────────────────────────────────────────────────
            ResponseStreamEvent::ResponseRefusalDelta(event) => {
                if !self.reserve_buffer(event.delta.len()) {
                    return true;
                }
                self.refusal
                    .get_or_insert_with(String::new)
                    .push_str(&event.delta);
                false
            }
            ResponseStreamEvent::ResponseRefusalDone(_) => {
                if let Some(refusal) = self.refusal.take() {
                    self.buffered_bytes -= refusal.len();
                    self.pending
                        .push_back(Err(GenerationError::Refusal(refusal)));
                    true
                } else {
                    false
                }
            }

            // ── Terminal events ──────────────────────────────────────────
            ResponseStreamEvent::ResponseCompleted(event) => {
                let stop_reason = infer_stop_reason(&event.response);
                let id = Some(event.response.id.clone());
                let model = Some(event.response.model.clone());
                let usage = event.response.usage.map(convert_usage).unwrap_or_default();

                // OpenAI reports usage only once, at completion — there is no
                // intermediate usage to report. `MessageDelta` is emitted for
                // protocol consistency; consumers that want the final value
                // should use `MessageStop`.
                self.pending.push_back(Ok(StreamEvent::MessageDelta {
                    usage: usage.clone(),
                }));
                self.pending.push_back(Ok(StreamEvent::MessageStop {
                    stop_reason,
                    usage,
                    id,
                    model,
                }));
                true
            }
            ResponseStreamEvent::ResponseIncomplete(event) => {
                let id = Some(event.response.id.clone());
                let model = Some(event.response.model.clone());
                let usage = event.response.usage.map(convert_usage).unwrap_or_default();
                let stop_reason = event
                    .response
                    .incomplete_details
                    .as_ref()
                    .map(|d| match d.reason.as_str() {
                        "max_output_tokens" => StopReason::MaxOutputTokens,
                        "content_filter" => StopReason::ContentFilter,
                        other => StopReason::Other(other.to_string()),
                    })
                    .unwrap_or(StopReason::MaxOutputTokens);

                self.pending.push_back(Ok(StreamEvent::MessageDelta {
                    usage: usage.clone(),
                }));
                self.pending.push_back(Ok(StreamEvent::MessageStop {
                    stop_reason,
                    usage,
                    id,
                    model,
                }));
                true
            }
            ResponseStreamEvent::ResponseFailed(event) => {
                let message = event
                    .response
                    .error
                    .map(|err| format!("{}: {}", err.code, err.message))
                    .unwrap_or_else(|| "Response failed".to_string());
                self.pending.push_back(Err(GenerationError::Provider {
                    status: None,
                    message,
                    source: None,
                }));
                true
            }
            ResponseStreamEvent::ResponseError(event) => {
                self.pending.push_back(Err(GenerationError::Provider {
                    status: None,
                    message: event.message,
                    source: None,
                }));
                true
            }

            // ── Filtered events ─────────────────────────────────────────
            // Created, in-progress, queued, text done, arguments done, reasoning
            // text deltas (raw, not summary), file/web/image/code/MCP search
            // events, annotations, and custom tool calls are not mapped.
            _ => false,
        }
    }
}

/// Infers the [`StopReason`] from a completed [`Response`].
///
/// The `incomplete_details` guard is a defensive fallback; in practice this
/// function is only called for `ResponseCompleted` where `incomplete_details`
/// should always be `None`. `ResponseIncomplete` uses its own dedicated handler.
fn infer_stop_reason(response: &Response) -> StopReason {
    if let Some(details) = &response.incomplete_details {
        return match details.reason.as_str() {
            "max_output_tokens" => StopReason::MaxOutputTokens,
            "content_filter" => StopReason::ContentFilter,
            other => StopReason::Other(other.to_string()),
        };
    }
    if response
        .output
        .iter()
        .any(|item| matches!(item, OutputItem::FunctionCall(_)))
    {
        StopReason::ToolUse
    } else {
        StopReason::EndTurn
    }
}

impl<S> Stream for OpenAiStreamAdapter<S>
where
    S: Stream<Item = Result<ResponseStreamEvent, GenerationError>> + Unpin,
{
    type Item = Result<StreamEvent, GenerationError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        // Drain any buffered events first.
        if let Some(event) = this.pending.pop_front() {
            return Poll::Ready(Some(event));
        }

        if this.stopped {
            return Poll::Ready(None);
        }
        loop {
            match Pin::new(&mut this.inner).poll_next(cx) {
                Poll::Ready(Some(Ok(raw))) => {
                    if this.convert_event(raw) {
                        return Poll::Ready(this.pending.pop_front());
                    }
                    // Event was filtered — poll again.
                }
                Poll::Ready(Some(Err(err))) => return Poll::Ready(Some(Err(err))),
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Error conversion
// ---------------------------------------------------------------------------

pub(crate) fn convert_error(err: OpenAIError) -> GenerationError {
    match err {
        OpenAIError::ApiError(api_err) => GenerationError::Provider {
            status: None,
            message: api_err.message.clone(),
            source: Some(Box::new(OpenAIError::ApiError(api_err))),
        },
        OpenAIError::Reqwest(ref reqwest_err) => {
            if reqwest_err
                .status()
                .is_some_and(|s| s == reqwest::StatusCode::UNAUTHORIZED)
            {
                GenerationError::Auth(err.to_string())
            } else if reqwest_err
                .status()
                .is_some_and(|s| s == reqwest::StatusCode::TOO_MANY_REQUESTS)
            {
                GenerationError::RateLimited { retry_after: None }
            } else {
                GenerationError::Http(err.to_string())
            }
        }
        OpenAIError::JSONDeserialize(serde_err, ref _body) => GenerationError::Json(serde_err),
        OpenAIError::InvalidArgument(msg) => GenerationError::InvalidRequest(msg),
        _ => GenerationError::Provider {
            status: None,
            message: err.to_string(),
            source: Some(Box::new(err)),
        },
    }
}

#[cfg(test)]
pub(super) mod server_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use async_openai::types::responses::{
        AssistantRole, ErrorObject, OutputContent, OutputMessage, OutputStatus, OutputTextContent,
        ResponseCompletedEvent, ResponseContentPartAddedEvent, ResponseContentPartDoneEvent,
        ResponseCreatedEvent, ResponseErrorEvent, ResponseFailedEvent,
        ResponseFunctionCallArgumentsDeltaEvent, ResponseFunctionCallArgumentsDoneEvent,
        ResponseInProgressEvent, ResponseIncompleteEvent, ResponseOutputItemAddedEvent,
        ResponseOutputItemDoneEvent, ResponseReasoningSummaryPartAddedEvent,
        ResponseReasoningSummaryPartDoneEvent, ResponseReasoningSummaryTextDeltaEvent,
        ResponseRefusalDeltaEvent, ResponseRefusalDoneEvent, ResponseTextDeltaEvent,
        ResponseTextDoneEvent, ResponseUsage, Status,
    };

    /// A store that serves only the built-in table and never touches the
    /// network or the disk, so pricing tests stay hermetic.
    fn fallback_only_pricing_store() -> PriceStore {
        PriceStore::builtin()
    }

    #[test]
    fn pricing_maps_gpt5_families_to_list_prices() {
        let provider =
            OpenAiProvider::new("test-key").with_pricing_store(fallback_only_pricing_store());
        assert_eq!(
            provider.pricing("gpt-5.5"),
            Some(ModelPricing::new(5.0, 30.0))
        );
        // The mini variant must match before the bare gpt-5.4 prefix.
        assert_eq!(
            provider.pricing("gpt-5.4-mini"),
            Some(ModelPricing::new(0.75, 4.5))
        );
        assert_eq!(
            provider.pricing("gpt-5.4-2026-04-01"),
            Some(ModelPricing::new(2.5, 15.0))
        );
        assert_eq!(provider.pricing("gpt-3.5-turbo"), None);
    }

    #[test]
    fn endpoint_returns_the_configured_api_base() {
        let provider =
            OpenAiProvider::new("test-key").with_base_url("https://proxy.example.com/v1");
        assert_eq!(
            provider.endpoint(),
            Some("https://proxy.example.com/v1".to_string()),
            "endpoint() should return the configured api_base"
        );
    }

    /// Builds a minimal [`Response`] for use in terminal events.
    fn stub_response(status: Status, usage: Option<ResponseUsage>) -> Response {
        // Response has many fields; we deserialize from minimal JSON.
        let usage_json = match usage {
            Some(u) => serde_json::to_value(u).unwrap(),
            None => serde_json::Value::Null,
        };
        serde_json::from_value(serde_json::json!({
            "id": "resp_test",
            "created_at": 0,
            "model": "gpt-4o",
            "object": "response",
            "output": [],
            "parallel_tool_calls": true,
            "status": status,
            "usage": usage_json,
        }))
        .unwrap()
    }

    fn stub_usage() -> ResponseUsage {
        serde_json::from_value(serde_json::json!({
            "input_tokens": 10,
            "output_tokens": 5,
            "total_tokens": 15,
            "input_tokens_details": { "cached_tokens": 0 },
            "output_tokens_details": { "reasoning_tokens": 0 }
        }))
        .unwrap()
    }

    #[test]
    fn apply_reasoning_effort_sets_the_level_and_keeps_other_reasoning_settings() {
        let mut body = serde_json::json!({"model": "m", "reasoning": {"summary": "auto"}});
        apply_reasoning_effort(&mut body, Some(&ReasoningEffort::High));
        assert_eq!(
            body["reasoning"],
            serde_json::json!({"summary": "auto", "effort": "high"})
        );

        let mut absent = serde_json::json!({"model": "m"});
        apply_reasoning_effort(&mut absent, None);
        assert_eq!(absent, serde_json::json!({"model": "m"}));

        let mut replaced = serde_json::json!({"reasoning": "not an object"});
        apply_reasoning_effort(&mut replaced, Some(&ReasoningEffort::Low));
        assert_eq!(replaced["reasoning"], serde_json::json!({"effort": "low"}));
    }

    #[test]
    fn request_body_carries_effort_and_the_stream_flag() {
        let request = LlmRequest {
            messages: vec![Message::user("hi")],
            reasoning_effort: Some(ReasoningEffort::Medium),
            ..Default::default()
        };
        let plain = request_body("gpt-5.5", &request, false, None).unwrap();
        assert_eq!(plain["reasoning"]["effort"], "medium");
        assert!(plain.get("stream").is_none(), "{plain}");
        let streaming = request_body("gpt-5.5", &request, true, None).unwrap();
        assert_eq!(streaming["reasoning"]["effort"], "medium");
        assert_eq!(streaming["stream"], true);
    }

    #[test]
    fn convert_usage_surfaces_cache_read_and_reasoning() {
        // OpenAI reports cached input and reasoning output. The converter
        // surfaces them as `cache_read_tokens` / `reasoning_output_tokens` and
        // reports `input_tokens` net of the cached subset, so cache-read tokens
        // are billed at the cache tier rather than double-counted at full price.
        // `cache_creation_tokens` stays `None`: OpenAI reports no cache-write.
        let usage: ResponseUsage = serde_json::from_value(serde_json::json!({
            "input_tokens": 100,
            "output_tokens": 20,
            "total_tokens": 120,
            "input_tokens_details": { "cached_tokens": 30 },
            "output_tokens_details": { "reasoning_tokens": 8 }
        }))
        .unwrap();
        let converted = convert_usage(usage);
        assert_eq!(converted.input_tokens, Some(70));
        assert_eq!(converted.output_tokens, Some(20));
        assert_eq!(converted.total_tokens, Some(120));
        assert_eq!(converted.cache_read_tokens, Some(30));
        assert_eq!(converted.cache_creation_tokens, None);
        assert_eq!(converted.reasoning_output_tokens, Some(8));
    }

    // ── Per-tool strict mode: request-side wiring ──

    use polaris_models::llm::ToolDefinition;

    fn tool_def(name: &str) -> ToolDefinition {
        ToolDefinition::new(
            name,
            format!("{name} tool"),
            serde_json::json!({"type": "object", "properties": {}}),
        )
    }

    /// The JSON the wire request serializes to. The `Tool` enum is internally
    /// tagged on `type`, so a function tool flattens to
    /// `{"type":"function","name":…,"parameters":…,"strict":…}`.
    fn request_json(request: &LlmRequest) -> serde_json::Value {
        serde_json::to_value(convert_request("gpt-5.5", request).unwrap()).unwrap()
    }

    #[test]
    fn output_token_limit_is_sent_when_requested() {
        let request = LlmRequest {
            messages: vec![Message::user("hi")],
            max_output_tokens: core::num::NonZeroU32::new(512),
            ..Default::default()
        };

        assert_eq!(request_json(&request)["max_output_tokens"], 512);
    }

    #[test]
    fn unset_output_token_limit_is_omitted() {
        let request = LlmRequest {
            messages: vec![Message::user("hi")],
            ..Default::default()
        };

        assert!(request_json(&request).get("max_output_tokens").is_none());
    }

    /// The Responses API rejects `input_text` parts inside assistant messages
    /// (HTTP 400). An assistant turn with several text blocks must therefore
    /// replay as plain-string assistant messages, one per block, with the text
    /// unchanged.
    #[test]
    fn assistant_text_blocks_replay_as_plain_string_messages() {
        let request = LlmRequest {
            messages: vec![
                Message::user("hi"),
                Message::Assistant {
                    id: None,
                    content: vec![
                        AssistantBlock::Text(TextBlock {
                            text: "first".to_owned(),
                        }),
                        AssistantBlock::Text(TextBlock {
                            text: "second".to_owned(),
                        }),
                    ],
                },
            ],
            ..Default::default()
        };

        assert_eq!(
            request_json(&request)["input"],
            serde_json::json!([
                {"type": "message", "role": "user", "content": "hi"},
                {"type": "message", "role": "assistant", "content": "first"},
                {"type": "message", "role": "assistant", "content": "second"},
            ])
        );
    }

    /// Text around a tool call keeps its position relative to the call.
    #[test]
    fn assistant_text_and_tool_call_keep_their_order() {
        let request = LlmRequest {
            messages: vec![Message::Assistant {
                id: None,
                content: vec![
                    AssistantBlock::Text(TextBlock {
                        text: "before".to_owned(),
                    }),
                    AssistantBlock::ToolCall(ToolCall {
                        id: "fc_1".to_owned(),
                        call_id: Some("call_1".to_owned()),
                        function: ToolFunction {
                            name: "lookup".to_owned(),
                            arguments: serde_json::json!({}),
                        },
                        signature: None,
                        additional_params: None,
                    }),
                    AssistantBlock::Text(TextBlock {
                        text: "after".to_owned(),
                    }),
                ],
            }],
            ..Default::default()
        };

        let input = request_json(&request)["input"].clone();
        let input = input.as_array().expect("input is a list of items");
        assert_eq!(input.len(), 3);
        assert_eq!(
            input[0],
            serde_json::json!({"type": "message", "role": "assistant", "content": "before"})
        );
        assert_eq!(input[1]["type"], "function_call");
        assert_eq!(input[1]["call_id"], "call_1");
        assert_eq!(
            input[2],
            serde_json::json!({"type": "message", "role": "assistant", "content": "after"})
        );
    }

    #[test]
    fn strict_tool_is_marked_and_schema_normalized() {
        // The default tool keeps strict on; OpenAI has no per-request strict-tool
        // cap, so the preference is honored verbatim and the schema is normalized
        // for constrained decoding (sealed with `additionalProperties: false`).
        let request = LlmRequest {
            messages: vec![Message::user("hi")],
            tools: Some(vec![tool_def("search")]),
            ..Default::default()
        };
        let tool = &request_json(&request)["tools"][0];
        assert_eq!(tool["type"], "function");
        assert_eq!(tool["strict"], true, "default tool is strict: {tool}");
        assert_eq!(
            tool["parameters"]["additionalProperties"], false,
            "strict schema is normalized: {tool}"
        );
    }

    #[test]
    fn non_strict_tool_is_marked_and_schema_left_intact() {
        // A tool that opts out is sent `strict: false` and keeps its full schema
        // rather than having strict-incompatible constructs stripped.
        let request = LlmRequest {
            messages: vec![Message::user("hi")],
            tools: Some(vec![tool_def("search").with_strict(false)]),
            ..Default::default()
        };
        let tool = &request_json(&request)["tools"][0];
        assert_eq!(
            tool["strict"], false,
            "opted-out tool is non-strict: {tool}"
        );
        assert!(
            tool["parameters"].get("additionalProperties").is_none(),
            "non-strict schema is left un-normalized: {tool}"
        );
    }

    #[test]
    fn converts_text_stream() {
        let mut adapter = OpenAiStreamAdapter::new(());

        let events: Vec<ResponseStreamEvent> = vec![
            ResponseStreamEvent::ResponseCreated(ResponseCreatedEvent {
                sequence_number: 0,
                response: stub_response(Status::InProgress, None),
            }),
            ResponseStreamEvent::ResponseInProgress(ResponseInProgressEvent {
                sequence_number: 1,
                response: stub_response(Status::InProgress, None),
            }),
            ResponseStreamEvent::ResponseOutputItemAdded(ResponseOutputItemAddedEvent {
                sequence_number: 2,
                output_index: 0,
                item: OutputItem::Message(OutputMessage {
                    id: "msg_1".to_string(),
                    content: vec![],
                    role: AssistantRole::Assistant,
                    status: OutputStatus::InProgress,
                }),
            }),
            ResponseStreamEvent::ResponseContentPartAdded(ResponseContentPartAddedEvent {
                sequence_number: 3,
                item_id: "msg_1".to_string(),
                output_index: 0,
                content_index: 0,
                part: OutputContent::OutputText(OutputTextContent {
                    text: String::new(),
                    annotations: vec![],
                    logprobs: None,
                }),
            }),
            ResponseStreamEvent::ResponseOutputTextDelta(ResponseTextDeltaEvent {
                sequence_number: 4,
                item_id: "msg_1".to_string(),
                output_index: 0,
                content_index: 0,
                delta: "Hello".to_string(),
                logprobs: None,
            }),
            ResponseStreamEvent::ResponseOutputTextDelta(ResponseTextDeltaEvent {
                sequence_number: 5,
                item_id: "msg_1".to_string(),
                output_index: 0,
                content_index: 0,
                delta: " world".to_string(),
                logprobs: None,
            }),
            ResponseStreamEvent::ResponseOutputTextDone(ResponseTextDoneEvent {
                sequence_number: 6,
                item_id: "msg_1".to_string(),
                output_index: 0,
                content_index: 0,
                text: "Hello world".to_string(),
                logprobs: None,
            }),
            ResponseStreamEvent::ResponseContentPartDone(ResponseContentPartDoneEvent {
                sequence_number: 7,
                item_id: "msg_1".to_string(),
                output_index: 0,
                content_index: 0,
                part: OutputContent::OutputText(OutputTextContent {
                    text: "Hello world".to_string(),
                    annotations: vec![],
                    logprobs: None,
                }),
            }),
            ResponseStreamEvent::ResponseCompleted(ResponseCompletedEvent {
                sequence_number: 8,
                response: stub_response(Status::Completed, Some(stub_usage())),
            }),
        ];

        let converted: Vec<_> = events
            .into_iter()
            .flat_map(|raw| {
                adapter.convert_event(raw);
                adapter.pending.drain(..).collect::<Vec<_>>()
            })
            .collect();

        // Expected: ContentBlockStart, 2x delta, ContentBlockStop, MessageDelta, MessageStop
        assert_eq!(converted.len(), 6);

        assert!(matches!(
            converted[0].as_ref().unwrap(),
            StreamEvent::ContentBlockStart {
                index: 0,
                block: ContentBlockStartData::Text
            }
        ));
        assert!(matches!(
            converted[1].as_ref().unwrap(),
            StreamEvent::ContentBlockDelta { index: 0, delta: ContentBlockDelta::Text(t) } if t == "Hello"
        ));
        assert!(matches!(
            converted[2].as_ref().unwrap(),
            StreamEvent::ContentBlockDelta { index: 0, delta: ContentBlockDelta::Text(t) } if t == " world"
        ));
        assert!(matches!(
            converted[3].as_ref().unwrap(),
            StreamEvent::ContentBlockStop { index: 0 }
        ));
        assert!(matches!(
            converted[4].as_ref().unwrap(),
            StreamEvent::MessageDelta { usage } if usage.input_tokens == Some(10)
        ));
        assert!(
            matches!(
                converted[5].as_ref().unwrap(),
                StreamEvent::MessageStop {
                    stop_reason: StopReason::EndTurn,
                    usage,
                    id: Some(id),
                    model: Some(model),
                } if usage.output_tokens == Some(5) && id.as_str() == "resp_test" && model.as_str() == "gpt-4o"
            ),
            "response id and model should surface on MessageStop"
        );
    }

    #[test]
    fn converts_tool_call_stream() {
        let mut adapter = OpenAiStreamAdapter::new(());

        let events: Vec<ResponseStreamEvent> = vec![
            ResponseStreamEvent::ResponseOutputItemAdded(ResponseOutputItemAddedEvent {
                sequence_number: 0,
                output_index: 0,
                item: OutputItem::FunctionCall(FunctionToolCall {
                    arguments: String::new(),
                    call_id: "call_abc123".to_string(),
                    name: "get_weather".to_string(),
                    id: Some("fc_1".to_string()),
                    status: None,
                }),
            }),
            ResponseStreamEvent::ResponseFunctionCallArgumentsDelta(
                ResponseFunctionCallArgumentsDeltaEvent {
                    sequence_number: 1,
                    item_id: "fc_1".to_string(),
                    output_index: 0,
                    delta: r#"{"city""#.to_string(),
                },
            ),
            ResponseStreamEvent::ResponseFunctionCallArgumentsDelta(
                ResponseFunctionCallArgumentsDeltaEvent {
                    sequence_number: 2,
                    item_id: "fc_1".to_string(),
                    output_index: 0,
                    delta: r#":"London"}"#.to_string(),
                },
            ),
            ResponseStreamEvent::ResponseFunctionCallArgumentsDone(
                ResponseFunctionCallArgumentsDoneEvent {
                    name: Some("get_weather".to_string()),
                    sequence_number: 3,
                    item_id: "fc_1".to_string(),
                    output_index: 0,
                    arguments: r#"{"city":"London"}"#.to_string(),
                },
            ),
            ResponseStreamEvent::ResponseOutputItemDone(ResponseOutputItemDoneEvent {
                sequence_number: 4,
                output_index: 0,
                item: OutputItem::FunctionCall(FunctionToolCall {
                    arguments: r#"{"city":"London"}"#.to_string(),
                    call_id: "call_abc123".to_string(),
                    name: "get_weather".to_string(),
                    id: Some("fc_1".to_string()),
                    status: None,
                }),
            }),
        ];

        let converted: Vec<_> = events
            .into_iter()
            .flat_map(|raw| {
                adapter.convert_event(raw);
                adapter.pending.drain(..).collect::<Vec<_>>()
            })
            .collect();

        // Expected: ContentBlockStart, 2x delta, ContentBlockStop
        assert_eq!(converted.len(), 4);

        assert!(matches!(
            converted[0].as_ref().unwrap(),
            StreamEvent::ContentBlockStart {
                index: 0,
                block: ContentBlockStartData::ToolCall { id, call_id, name }
            } if id == "fc_1" && call_id.as_deref() == Some("call_abc123") && name == "get_weather"
        ));
        assert!(matches!(
            converted[1].as_ref().unwrap(),
            StreamEvent::ContentBlockDelta {
                index: 0,
                delta: ContentBlockDelta::ToolCall { arguments }
            } if arguments == r#"{"city""#
        ));
        assert!(matches!(
            converted[2].as_ref().unwrap(),
            StreamEvent::ContentBlockDelta {
                index: 0,
                delta: ContentBlockDelta::ToolCall { arguments }
            } if arguments == r#":"London"}"#
        ));
        assert!(matches!(
            converted[3].as_ref().unwrap(),
            StreamEvent::ContentBlockStop { index: 0 }
        ));
    }

    #[test]
    fn non_streaming_rejects_missing_or_empty_tool_identity() {
        for missing in ["name", "call_id"] {
            for omit in [false, true] {
                let mut item = serde_json::json!({
                    "type": "function_call", "id": "fc_1", "name": "search",
                    "call_id": "call_1", "arguments": "{}",
                });
                if omit {
                    item.as_object_mut().unwrap().remove(missing);
                } else {
                    item[missing] = serde_json::json!("");
                }
                let response = compat::parse_response(serde_json::json!({ "output": [item] }))
                    .expect("lenient parsing fills omitted identity fields");
                let err = convert_response(response).expect_err("missing identity is rejected");
                assert!(
                    matches!(
                        &err,
                        GenerationError::InvalidResponse(message)
                            if message.contains(missing) && message.contains("fc_1")
                    ),
                    "{err:?}"
                );
            }
        }
    }

    #[test]
    fn tool_result_rejects_missing_or_empty_call_id() {
        for call_id in [None, Some(String::new())] {
            let request = LlmRequest {
                messages: vec![Message::User {
                    content: vec![UserBlock::ToolResult(polaris_models::llm::ToolResult {
                        id: "fc_1".to_owned(),
                        call_id,
                        content: PolarisToolResult::Text("result".to_owned()),
                        status: ToolResultStatus::Success,
                    })],
                }],
                ..Default::default()
            };
            let err = convert_request("m", &request).expect_err("missing call_id is rejected");
            assert!(
                matches!(
                    &err,
                    GenerationError::InvalidRequest(message) if message.contains("missing a call_id")
                ),
                "{err:?}"
            );
        }
    }

    fn function_call(id: &str, name: &str, call_id: &str, arguments: &str) -> OutputItem {
        OutputItem::FunctionCall(FunctionToolCall {
            arguments: arguments.to_string(),
            call_id: call_id.to_string(),
            name: name.to_string(),
            id: Some(id.to_string()),
            status: None,
        })
    }

    fn arguments_delta(delta: &str) -> ResponseStreamEvent {
        ResponseStreamEvent::ResponseFunctionCallArgumentsDelta(
            ResponseFunctionCallArgumentsDeltaEvent {
                sequence_number: 0,
                item_id: "fc_1".to_string(),
                output_index: 0,
                delta: delta.to_string(),
            },
        )
    }

    fn item_added(item: OutputItem) -> ResponseStreamEvent {
        ResponseStreamEvent::ResponseOutputItemAdded(ResponseOutputItemAddedEvent {
            sequence_number: 0,
            output_index: 0,
            item,
        })
    }

    fn item_done(item: OutputItem) -> ResponseStreamEvent {
        ResponseStreamEvent::ResponseOutputItemDone(ResponseOutputItemDoneEvent {
            sequence_number: 0,
            output_index: 0,
            item,
        })
    }

    /// Feeds `events` one at a time and returns what each one produced.
    fn convert_each(
        events: Vec<ResponseStreamEvent>,
    ) -> Vec<Vec<Result<StreamEvent, GenerationError>>> {
        let mut adapter = OpenAiStreamAdapter::new(());
        events
            .into_iter()
            .map(|raw| {
                adapter.convert_event(raw);
                adapter.pending.drain(..).collect()
            })
            .collect()
    }

    #[test]
    fn holds_tool_call_until_done_supplies_identity() {
        let produced = convert_each(vec![
            item_added(function_call("fc_1", "", "", "")),
            arguments_delta(r#"{"city""#),
            arguments_delta(r#":"London"}"#),
            item_done(function_call(
                "fc_1",
                "get_weather",
                "call_abc123",
                r#"{"city":"London"}"#,
            )),
        ]);

        // Nothing is emitted before the identity is known.
        assert!(produced[..3].iter().all(Vec::is_empty), "{produced:?}");
        let released = &produced[3];
        assert_eq!(released.len(), 4, "{released:?}");
        assert!(
            matches!(
                released[0].as_ref().unwrap(),
                StreamEvent::ContentBlockStart {
                    index: 0,
                    block: ContentBlockStartData::ToolCall { id, call_id, name }
                } if id == "fc_1" && call_id.as_deref() == Some("call_abc123") && name == "get_weather"
            ),
            "{released:?}"
        );
        assert!(
            matches!(
                released[1].as_ref().unwrap(),
                StreamEvent::ContentBlockDelta {
                    index: 0,
                    delta: ContentBlockDelta::ToolCall { arguments }
                } if arguments == r#"{"city""#
            ),
            "{released:?}"
        );
        assert!(
            matches!(
                released[2].as_ref().unwrap(),
                StreamEvent::ContentBlockDelta {
                    index: 0,
                    delta: ContentBlockDelta::ToolCall { arguments }
                } if arguments == r#":"London"}"#
            ),
            "{released:?}"
        );
        assert!(
            matches!(
                released[3].as_ref().unwrap(),
                StreamEvent::ContentBlockStop { index: 0 }
            ),
            "{released:?}"
        );
    }

    #[test]
    fn held_tool_call_uses_final_arguments_without_deltas() {
        let produced = convert_each(vec![
            item_added(function_call("fc_1", "get_weather", "", "")),
            item_done(function_call(
                "fc_1",
                "",
                "call_abc123",
                r#"{"city":"Oslo"}"#,
            )),
        ]);

        let released = &produced[1];
        assert_eq!(released.len(), 3, "{released:?}");
        // The name from `added` is kept when `done` leaves it empty.
        assert!(
            matches!(
                released[0].as_ref().unwrap(),
                StreamEvent::ContentBlockStart {
                    block: ContentBlockStartData::ToolCall { call_id, name, .. },
                    ..
                } if call_id.as_deref() == Some("call_abc123") && name == "get_weather"
            ),
            "{released:?}"
        );
        assert!(
            matches!(
                released[1].as_ref().unwrap(),
                StreamEvent::ContentBlockDelta {
                    delta: ContentBlockDelta::ToolCall { arguments },
                    ..
                } if arguments == r#"{"city":"Oslo"}"#
            ),
            "{released:?}"
        );
    }

    #[test]
    fn held_tool_call_without_call_id_fails() {
        let produced = convert_each(vec![
            item_added(function_call("fc_1", "get_weather", "", "")),
            arguments_delta("{}"),
            item_done(function_call("fc_1", "get_weather", "", "{}")),
        ]);

        let released = &produced[2];
        assert_eq!(released.len(), 1, "{released:?}");
        let Err(GenerationError::InvalidResponse(message)) = &released[0] else {
            panic!("expected an invalid-response error, got {released:?}");
        };
        assert!(message.contains("call_id"), "{message}");
    }

    #[test]
    fn held_tool_call_without_name_fails() {
        let produced = convert_each(vec![
            item_added(function_call("fc_1", "", "call_1", "")),
            arguments_delta("{}"),
            item_done(function_call("fc_1", "", "call_1", "{}")),
        ]);
        assert!(produced[..2].iter().all(Vec::is_empty), "{produced:?}");
        assert!(
            matches!(
                produced[2].as_slice(),
                [Err(GenerationError::InvalidResponse(message))]
                    if message.contains("name") && message.contains("fc_1")
            ),
            "{produced:?}"
        );
    }

    #[tokio::test]
    async fn interleaved_held_calls_keep_separate_identity_arguments_and_indices() {
        use futures_util::StreamExt;
        use serde_json::json;

        let raw = vec![
            json!({ "type": "response.output_item.added", "output_index": 3,
                "item": { "type": "function_call", "id": "fc_a", "call_id": "call_a" } }),
            json!({ "type": "response.output_item.added", "output_index": 8,
                "item": { "type": "function_call", "id": "fc_b", "name": "tool_b" } }),
            json!({ "type": "response.function_call_arguments.delta", "item_id": "fc_a", "delta": "{\"a\":" }),
            json!({ "type": "response.function_call_arguments.delta", "item_id": "fc_b", "delta": "{\"b\":2}" }),
            json!({ "type": "response.function_call_arguments.delta", "item_id": "fc_a", "delta": "1}" }),
            // Done arrives in reverse order; omitted identity fields and item IDs
            // must retain the values from added, independently for each call.
            json!({ "type": "response.output_item.done", "output_index": 8,
                "item": { "type": "function_call", "call_id": "call_b" } }),
            json!({ "type": "response.output_item.done", "output_index": 3,
                "item": { "type": "function_call", "name": "tool_a" } }),
        ];
        let inner = futures_util::stream::iter(raw.into_iter().map(Ok::<_, GenerationError>));
        let events: Vec<_> = OpenAiStreamAdapter::new(compat::LenientEvents::new(inner))
            .map(|event| event.expect("held call should convert"))
            .collect()
            .await;
        assert_eq!(
            events,
            vec![
                StreamEvent::ContentBlockStart {
                    index: 0,
                    block: ContentBlockStartData::ToolCall {
                        id: "fc_b".to_owned(),
                        call_id: Some("call_b".to_owned()),
                        name: "tool_b".to_owned(),
                    },
                },
                StreamEvent::ContentBlockDelta {
                    index: 0,
                    delta: ContentBlockDelta::ToolCall {
                        arguments: r#"{"b":2}"#.to_owned()
                    },
                },
                StreamEvent::ContentBlockStop { index: 0 },
                StreamEvent::ContentBlockStart {
                    index: 1,
                    block: ContentBlockStartData::ToolCall {
                        id: "fc_a".to_owned(),
                        call_id: Some("call_a".to_owned()),
                        name: "tool_a".to_owned(),
                    },
                },
                StreamEvent::ContentBlockDelta {
                    index: 1,
                    delta: ContentBlockDelta::ToolCall {
                        arguments: r#"{"a":"#.to_owned()
                    },
                },
                StreamEvent::ContentBlockDelta {
                    index: 1,
                    delta: ContentBlockDelta::ToolCall {
                        arguments: "1}".to_owned()
                    },
                },
                StreamEvent::ContentBlockStop { index: 1 },
            ]
        );
    }

    #[tokio::test]
    async fn terminal_events_reject_unfinished_held_calls() {
        use futures_util::StreamExt;
        use serde_json::json;

        for event_type in [
            "response.completed",
            "response.incomplete",
            "response.failed",
        ] {
            let raw = vec![
                json!({ "type": "response.output_item.added", "output_index": 2,
                    "item": { "type": "function_call", "id": "fc_a" } }),
                json!({ "type": "response.output_item.added", "output_index": 5,
                    "item": { "type": "function_call", "id": "fc_b" } }),
                json!({ "type": event_type, "response": {} }),
            ];
            let inner = futures_util::stream::iter(raw.into_iter().map(Ok::<_, GenerationError>));
            let events: Vec<_> = OpenAiStreamAdapter::new(compat::LenientEvents::new(inner))
                .collect()
                .await;
            assert!(
                matches!(
                    events.as_slice(),
                    [Err(GenerationError::InvalidResponse(message))]
                        if message.contains("fc_a") && message.contains("fc_b")
                            && message.contains("output_index 2") && message.contains("output_index 5")
                ),
                "{event_type}: {events:?}"
            );
        }
    }

    #[tokio::test]
    async fn lenient_stream_handles_sparse_failed_incomplete_and_error_events() {
        use futures_util::StreamExt;
        use serde_json::json;

        let raw = vec![
            json!({ "type": "response.failed", "response": {} }),
            json!({ "type": "response.incomplete", "response": {} }),
            json!({ "type": "error" }),
        ];
        let inner = futures_util::stream::iter(raw.into_iter().map(Ok::<_, GenerationError>));
        let events: Vec<_> = OpenAiStreamAdapter::new(compat::LenientEvents::new(inner))
            .collect()
            .await;
        assert!(
            matches!(
                events.as_slice(),
                [Err(GenerationError::Provider { message: failed, .. }),
                    Ok(StreamEvent::MessageDelta { .. }),
                    Ok(StreamEvent::MessageStop { stop_reason: StopReason::MaxOutputTokens, .. }),
                    Err(GenerationError::Provider { message: error, .. })]
                    if failed == "Response failed" && error == "unknown error"
            ),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn lenient_stream_handles_identity_only_in_done_event() {
        use futures_util::StreamExt;

        // Shaped like a server that leaves out `output_index`, `sequence_number`
        // and the tool identity in `added`, and sends an extra event type.
        let raw = vec![
            serde_json::json!({ "type": "response.created", "response": {} }),
            serde_json::json!({
                "type": "response.output_item.added",
                "item": { "type": "function_call", "id": "fc_1" },
            }),
            serde_json::json!({ "type": "response.vendor.heartbeat" }),
            serde_json::json!({
                "type": "response.function_call_arguments.delta",
                "item_id": "fc_1",
                "delta": "{}",
            }),
            serde_json::json!({
                "type": "response.output_item.done",
                "item": {
                    "type": "function_call",
                    "id": "fc_1",
                    "name": "get_weather",
                    "call_id": "call_abc123",
                    "arguments": "{}",
                },
            }),
            serde_json::json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_1",
                    "model": "m",
                    "output": [{
                        "type": "function_call",
                        "name": "get_weather",
                        "call_id": "call_abc123",
                        "arguments": "{}",
                    }],
                    "usage": { "input_tokens": 3, "output_tokens": 2 },
                },
            }),
        ];
        let inner = futures_util::stream::iter(raw.into_iter().map(Ok::<_, GenerationError>));
        let adapter = OpenAiStreamAdapter::new(compat::LenientEvents::new(inner));
        let events: Vec<StreamEvent> = adapter
            .map(|event| event.expect("stream event should convert"))
            .collect()
            .await;

        let usage = Usage {
            input_tokens: Some(3),
            output_tokens: Some(2),
            total_tokens: Some(5),
            cache_read_tokens: Some(0),
            reasoning_output_tokens: Some(0),
            ..Default::default()
        };
        assert_eq!(
            events,
            vec![
                StreamEvent::ContentBlockStart {
                    index: 0,
                    block: ContentBlockStartData::ToolCall {
                        id: "fc_1".to_owned(),
                        call_id: Some("call_abc123".to_owned()),
                        name: "get_weather".to_owned(),
                    },
                },
                StreamEvent::ContentBlockDelta {
                    index: 0,
                    delta: ContentBlockDelta::ToolCall {
                        arguments: "{}".to_owned()
                    },
                },
                StreamEvent::ContentBlockStop { index: 0 },
                StreamEvent::MessageDelta {
                    usage: usage.clone()
                },
                StreamEvent::MessageStop {
                    stop_reason: StopReason::ToolUse,
                    usage,
                    id: Some("resp_1".to_owned()),
                    model: Some("m".to_owned()),
                },
            ]
        );
    }

    #[test]
    fn converts_reasoning_stream() {
        let mut adapter = OpenAiStreamAdapter::new(());

        let events: Vec<ResponseStreamEvent> = vec![
            ResponseStreamEvent::ResponseReasoningSummaryPartAdded(
                ResponseReasoningSummaryPartAddedEvent {
                    sequence_number: 0,
                    item_id: "rs_1".to_string(),
                    output_index: 0,
                    summary_index: 0,
                    part: SummaryPart::SummaryText(SummaryTextContent {
                        text: String::new(),
                    }),
                },
            ),
            ResponseStreamEvent::ResponseReasoningSummaryTextDelta(
                ResponseReasoningSummaryTextDeltaEvent {
                    sequence_number: 1,
                    item_id: "rs_1".to_string(),
                    output_index: 0,
                    summary_index: 0,
                    delta: "Let me think...".to_string(),
                },
            ),
            ResponseStreamEvent::ResponseReasoningSummaryPartDone(
                ResponseReasoningSummaryPartDoneEvent {
                    sequence_number: 2,
                    item_id: "rs_1".to_string(),
                    output_index: 0,
                    summary_index: 0,
                    part: SummaryPart::SummaryText(SummaryTextContent {
                        text: "Let me think...".to_string(),
                    }),
                },
            ),
        ];

        let converted: Vec<_> = events
            .into_iter()
            .flat_map(|raw| {
                adapter.convert_event(raw);
                adapter.pending.drain(..).collect::<Vec<_>>()
            })
            .collect();

        assert_eq!(converted.len(), 3);
        assert!(matches!(
            converted[0].as_ref().unwrap(),
            StreamEvent::ContentBlockStart {
                index: 0,
                block: ContentBlockStartData::Reasoning
            }
        ));
        assert!(matches!(
            converted[1].as_ref().unwrap(),
            StreamEvent::ContentBlockDelta { index: 0, delta: ContentBlockDelta::Reasoning(t) } if t == "Let me think..."
        ));
        assert!(matches!(
            converted[2].as_ref().unwrap(),
            StreamEvent::ContentBlockStop { index: 0 }
        ));
    }

    #[test]
    fn mixed_content_assigns_sequential_indices() {
        let mut adapter = OpenAiStreamAdapter::new(());

        // Reasoning block at output_index 0
        adapter.convert_event(ResponseStreamEvent::ResponseReasoningSummaryPartAdded(
            ResponseReasoningSummaryPartAddedEvent {
                sequence_number: 0,
                item_id: "rs_1".to_string(),
                output_index: 0,
                summary_index: 0,
                part: SummaryPart::SummaryText(SummaryTextContent {
                    text: String::new(),
                }),
            },
        ));
        // Text block at output_index 1, content_index 0
        adapter.convert_event(ResponseStreamEvent::ResponseContentPartAdded(
            ResponseContentPartAddedEvent {
                sequence_number: 1,
                item_id: "msg_1".to_string(),
                output_index: 1,
                content_index: 0,
                part: OutputContent::OutputText(OutputTextContent {
                    text: String::new(),
                    annotations: vec![],
                    logprobs: None,
                }),
            },
        ));
        // Function call at output_index 2
        adapter.convert_event(ResponseStreamEvent::ResponseOutputItemAdded(
            ResponseOutputItemAddedEvent {
                sequence_number: 2,
                output_index: 2,
                item: OutputItem::FunctionCall(FunctionToolCall {
                    arguments: String::new(),
                    call_id: "call_1".to_string(),
                    name: "search".to_string(),
                    id: Some("fc_1".to_string()),
                    status: None,
                }),
            },
        ));

        let events: Vec<_> = adapter.pending.drain(..).collect();
        assert_eq!(events.len(), 3);

        // Reasoning gets index 0
        assert!(matches!(
            events[0].as_ref().unwrap(),
            StreamEvent::ContentBlockStart {
                index: 0,
                block: ContentBlockStartData::Reasoning
            }
        ));
        // Text gets index 1
        assert!(matches!(
            events[1].as_ref().unwrap(),
            StreamEvent::ContentBlockStart {
                index: 1,
                block: ContentBlockStartData::Text
            }
        ));
        // Function call gets index 2
        assert!(matches!(
            events[2].as_ref().unwrap(),
            StreamEvent::ContentBlockStart {
                index: 2,
                block: ContentBlockStartData::ToolCall { .. }
            }
        ));
    }

    #[test]
    fn usage_from_completed() {
        let mut adapter = OpenAiStreamAdapter::new(());

        adapter.convert_event(ResponseStreamEvent::ResponseCompleted(
            ResponseCompletedEvent {
                sequence_number: 0,
                response: stub_response(Status::Completed, Some(stub_usage())),
            },
        ));

        let events: Vec<_> = adapter.pending.drain(..).collect();
        assert_eq!(events.len(), 2);

        let delta = events[0].as_ref().unwrap();
        assert!(matches!(
            delta,
            StreamEvent::MessageDelta { usage }
                if usage.input_tokens == Some(10)
                && usage.output_tokens == Some(5)
                && usage.total_tokens == Some(15)
        ));

        let stop = events[1].as_ref().unwrap();
        assert!(matches!(
            stop,
            StreamEvent::MessageStop {
                stop_reason: StopReason::EndTurn,
                ..
            }
        ));
    }

    #[test]
    fn incomplete_response_maps_to_max_output_tokens() {
        let mut adapter = OpenAiStreamAdapter::new(());

        let mut response = stub_response(Status::Incomplete, Some(stub_usage()));
        response.incomplete_details = Some(async_openai::types::responses::IncompleteDetails {
            reason: "max_output_tokens".to_string(),
        });

        adapter.convert_event(ResponseStreamEvent::ResponseIncomplete(
            ResponseIncompleteEvent {
                sequence_number: 0,
                response,
            },
        ));

        let events: Vec<_> = adapter.pending.drain(..).collect();
        assert_eq!(events.len(), 2);
        assert!(matches!(
            events[1].as_ref().unwrap(),
            StreamEvent::MessageStop {
                stop_reason: StopReason::MaxOutputTokens,
                ..
            }
        ));
    }

    #[test]
    fn failed_response_maps_to_error() {
        let mut adapter = OpenAiStreamAdapter::new(());

        let mut response = stub_response(Status::Failed, None);
        response.error = Some(ErrorObject {
            code: "server_error".to_string(),
            message: "Internal error".to_string(),
        });

        adapter.convert_event(ResponseStreamEvent::ResponseFailed(ResponseFailedEvent {
            sequence_number: 0,
            response,
        }));

        let events: Vec<_> = adapter.pending.drain(..).collect();
        assert_eq!(events.len(), 1);
        assert!(events[0].is_err());
    }

    #[test]
    fn error_event_maps_to_generation_error() {
        let mut adapter = OpenAiStreamAdapter::new(());

        adapter.convert_event(ResponseStreamEvent::ResponseError(ResponseErrorEvent {
            sequence_number: 0,
            code: Some("rate_limit_exceeded".to_string()),
            message: "Rate limit exceeded".to_string(),
            param: None,
        }));

        let events: Vec<_> = adapter.pending.drain(..).collect();
        assert_eq!(events.len(), 1);
        assert!(events[0].is_err());
    }

    #[test]
    fn refusal_accumulates_and_emits_error() {
        let mut adapter = OpenAiStreamAdapter::new(());

        adapter.convert_event(ResponseStreamEvent::ResponseRefusalDelta(
            ResponseRefusalDeltaEvent {
                sequence_number: 0,
                item_id: "msg_1".to_string(),
                output_index: 0,
                content_index: 0,
                delta: "I cannot ".to_string(),
            },
        ));
        assert!(adapter.pending.is_empty(), "delta should not emit events");

        adapter.convert_event(ResponseStreamEvent::ResponseRefusalDelta(
            ResponseRefusalDeltaEvent {
                sequence_number: 1,
                item_id: "msg_1".to_string(),
                output_index: 0,
                content_index: 0,
                delta: "help with that".to_string(),
            },
        ));

        adapter.convert_event(ResponseStreamEvent::ResponseRefusalDone(
            ResponseRefusalDoneEvent {
                sequence_number: 2,
                item_id: "msg_1".to_string(),
                output_index: 0,
                content_index: 0,
                refusal: "I cannot help with that".to_string(),
            },
        ));

        let events: Vec<_> = adapter.pending.drain(..).collect();
        assert_eq!(events.len(), 1);
        match &events[0] {
            Err(GenerationError::Refusal(msg)) => {
                assert_eq!(msg, "I cannot help with that");
            }
            other => panic!("expected Refusal error, got {other:?}"),
        }
    }

    #[test]
    fn filtered_events_produce_no_output() {
        let mut adapter = OpenAiStreamAdapter::new(());

        // Created
        let produced =
            adapter.convert_event(ResponseStreamEvent::ResponseCreated(ResponseCreatedEvent {
                sequence_number: 0,
                response: stub_response(Status::InProgress, None),
            }));
        assert!(!produced);

        // InProgress
        let produced = adapter.convert_event(ResponseStreamEvent::ResponseInProgress(
            ResponseInProgressEvent {
                sequence_number: 1,
                response: stub_response(Status::InProgress, None),
            },
        ));
        assert!(!produced);

        // OutputTextDone (we only use deltas for text, done is informational)
        let produced = adapter.convert_event(ResponseStreamEvent::ResponseOutputTextDone(
            ResponseTextDoneEvent {
                sequence_number: 2,
                item_id: "msg_1".to_string(),
                output_index: 0,
                content_index: 0,
                text: "Hello".to_string(),
                logprobs: None,
            },
        ));
        assert!(!produced);

        // FunctionCallArgumentsDone (we only use deltas, done is informational)
        let produced =
            adapter.convert_event(ResponseStreamEvent::ResponseFunctionCallArgumentsDone(
                ResponseFunctionCallArgumentsDoneEvent {
                    name: Some("test".to_string()),
                    sequence_number: 3,
                    item_id: "fc_1".to_string(),
                    output_index: 0,
                    arguments: "{}".to_string(),
                },
            ));
        assert!(!produced);

        assert!(adapter.pending.is_empty());
    }

    #[tokio::test]
    async fn poll_next_sequences_buffered_events() {
        use futures_util::StreamExt;

        let events = vec![
            Ok(ResponseStreamEvent::ResponseContentPartAdded(
                ResponseContentPartAddedEvent {
                    sequence_number: 0,
                    item_id: "msg_1".to_string(),
                    output_index: 0,
                    content_index: 0,
                    part: OutputContent::OutputText(OutputTextContent {
                        text: String::new(),
                        annotations: vec![],
                        logprobs: None,
                    }),
                },
            )),
            Ok(ResponseStreamEvent::ResponseOutputTextDelta(
                ResponseTextDeltaEvent {
                    sequence_number: 1,
                    item_id: "msg_1".to_string(),
                    output_index: 0,
                    content_index: 0,
                    delta: "Hi".to_string(),
                    logprobs: None,
                },
            )),
            Ok(ResponseStreamEvent::ResponseContentPartDone(
                ResponseContentPartDoneEvent {
                    sequence_number: 2,
                    item_id: "msg_1".to_string(),
                    output_index: 0,
                    content_index: 0,
                    part: OutputContent::OutputText(OutputTextContent {
                        text: "Hi".to_string(),
                        annotations: vec![],
                        logprobs: None,
                    }),
                },
            )),
            Ok(ResponseStreamEvent::ResponseCompleted(
                ResponseCompletedEvent {
                    sequence_number: 3,
                    response: stub_response(Status::Completed, Some(stub_usage())),
                },
            )),
        ];

        let inner = futures_util::stream::iter(events);
        let mut adapter = std::pin::pin!(OpenAiStreamAdapter::new(inner));

        // ContentBlockStart
        let event = adapter.as_mut().next().await.unwrap().unwrap();
        assert!(matches!(
            event,
            StreamEvent::ContentBlockStart {
                index: 0,
                block: ContentBlockStartData::Text
            }
        ));

        // ContentBlockDelta
        let event = adapter.as_mut().next().await.unwrap().unwrap();
        assert!(matches!(
            event,
            StreamEvent::ContentBlockDelta {
                index: 0,
                delta: ContentBlockDelta::Text(ref t)
            } if t == "Hi"
        ));

        // ContentBlockStop
        let event = adapter.as_mut().next().await.unwrap().unwrap();
        assert!(matches!(event, StreamEvent::ContentBlockStop { index: 0 }));

        // MessageDelta (buffered from ResponseCompleted)
        let event = adapter.as_mut().next().await.unwrap().unwrap();
        assert!(matches!(
            event,
            StreamEvent::MessageDelta { usage } if usage.input_tokens == Some(10)
        ));

        // MessageStop (also buffered from the same ResponseCompleted)
        let event = adapter.as_mut().next().await.unwrap().unwrap();
        assert!(matches!(
            event,
            StreamEvent::MessageStop {
                stop_reason: StopReason::EndTurn,
                ..
            }
        ));

        // Stream exhausted
        assert!(adapter.as_mut().next().await.is_none());
    }

    #[test]
    fn tool_use_stop_reason_inferred_from_completed() {
        let mut adapter = OpenAiStreamAdapter::new(());

        let mut response = stub_response(Status::Completed, Some(stub_usage()));
        response.output = vec![OutputItem::FunctionCall(FunctionToolCall {
            arguments: "{}".to_string(),
            call_id: "call_1".to_string(),
            name: "search".to_string(),
            id: Some("fc_1".to_string()),
            status: None,
        })];

        adapter.convert_event(ResponseStreamEvent::ResponseCompleted(
            ResponseCompletedEvent {
                sequence_number: 0,
                response,
            },
        ));

        let events: Vec<_> = adapter.pending.drain(..).collect();
        assert!(matches!(
            events[1].as_ref().unwrap(),
            StreamEvent::MessageStop {
                stop_reason: StopReason::ToolUse,
                ..
            }
        ));
    }
}
