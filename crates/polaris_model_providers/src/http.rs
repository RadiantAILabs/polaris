//! Shared bounded HTTP body reads.

use polaris_models::llm::GenerationError;

/// Reads a response body of at most `limit` bytes.
///
/// A longer body fails with [`GenerationError::InvalidResponse`] when
/// `fail_when_over` is set, and is cut off at the limit otherwise.
pub(crate) async fn read_capped(
    mut response: reqwest::Response,
    limit: usize,
    fail_when_over: bool,
) -> Result<Vec<u8>, GenerationError> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| GenerationError::Http(err.to_string()))?
    {
        if body.len() + chunk.len() > limit {
            if fail_when_over {
                return Err(GenerationError::InvalidResponse(format!(
                    "the response body is larger than the {limit} byte limit"
                )));
            }
            body.extend_from_slice(&chunk[..limit - body.len()]);
            break;
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}
