use anthropic_wire::CreateMessageParams;
use colored::Colorize;
use serde_json::json;
use snafu::ResultExt;
use tracing::{Instrument, debug, error, info, info_span};
use wreq::{Method, Response, header::ACCEPT};

use super::ClaudeWebState;
use crate::{
    config::CLEWDR_CONFIG,
    error::{CheckClaudeErr, ClewdrError, WreqSnafu},
    utils::print_out_json,
};

impl ClaudeWebState {
    /// Attempts to send a chat message to Claude API with retry mechanism
    ///
    /// This method handles the complete chat flow including:
    /// - Request preparation and logging
    /// - Cookie management for authentication
    /// - Executing the chat request with automatic retries on failure
    /// - Response transformation according to the specified API format
    /// - Error handling and cleanup
    ///
    /// The method implements a sophisticated retry mechanism to handle transient failures,
    /// and manages conversation cleanup to prevent resource leaks. It also includes
    /// performance tracking to measure response times.
    ///
    /// # Arguments
    /// * `p` - The client request body containing messages and configuration
    ///
    /// # Returns
    /// * `Result<axum::response::Response, ClewdrError>` - Formatted response or error
    ///
    /// # Errors
    /// [`ClewdrError::TooManyRetries`] once `max_retries` attempts have all
    /// failed, or any non-retryable error from the attempt itself.
    pub async fn try_chat(
        &mut self,
        p: CreateMessageParams,
    ) -> Result<axum::response::Response, ClewdrError> {
        for i in 0..=CLEWDR_CONFIG.load().max_retries {
            if i > 0 {
                info!("[RETRY] attempt: {}", i.to_string().green());
            }
            let mut state = self.to_owned();
            let p = p.clone();

            let cookie = state.request_cookie()?;
            // check if request is successful
            let web_res = async {
                state.bootstrap().await?;
                let res = state.send_chat(p).await?;
                // On `state`, not `self`: only the former holds the cookie that
                // served the request, which the usage has to be booked on.
                state.transform_response(res).await
            }
            .instrument(info_span!("claude_web", "cookie" = cookie.cookie.mask()))
            .await;

            match web_res {
                Ok(b) => {
                    return Ok(b);
                }
                Err(e) => {
                    error!("{e}");
                    // 429 error
                    if let ClewdrError::InvalidCookie { reason } = e {
                        state.return_cookie(Some(reason.clone()));
                        continue;
                    }
                    return Err(e);
                }
            }
        }
        error!("Max retries exceeded");
        Err(ClewdrError::TooManyRetries)
    }

    /// Sends a message to the Claude API by creating a new conversation and processing the request
    ///
    /// This method performs several key operations:
    /// - Creates a new conversation with a unique UUID
    /// - Configures thinking mode if applicable
    /// - Transforms the client request to the Claude API format
    /// - Handles image uploads if present
    /// - Sends the request to the Claude API endpoint
    ///
    /// The method properly manages conversation state, including creating a new conversation,
    /// configuring its settings, and sending the actual message content. It handles special
    /// features like thinking mode for Pro accounts and image uploads for multimodal requests.
    ///
    /// # Arguments
    /// * `p` - The client request body containing messages and configuration
    ///
    /// # Returns
    /// * `Result<Response, ClewdrError>` - Response from Claude or error
    async fn send_chat(&mut self, p: CreateMessageParams) -> Result<Response, ClewdrError> {
        let org_uuid = self.org_uuid.clone().ok_or(ClewdrError::UnexpectedNone {
            msg: "Organization UUID is not set",
        })?;

        // Create a new conversation
        let new_uuid = uuid::Uuid::new_v4().to_string();
        let endpoint = self
            .endpoint
            .join(&format!("api/organizations/{org_uuid}/chat_conversations"))
            .map_err(|e| ClewdrError::Whatever {
                message: format!("Parse URL error: {e}"),
                source: Some(Box::new(e)),
            })?;
        let is_temporary = !CLEWDR_CONFIG.load().preserve_chats;
        let body = json!({
            "uuid": new_uuid,
            "name": if is_temporary { String::new() } else { format!("ClewdR-{}", chrono::Utc::now().format("%Y-%m-%d %H:%M:%S")) },
            "is_temporary": is_temporary,
        });

        let referer = if is_temporary {
            self.endpoint.join("new?incognito").map_or_else(
                |_| format!("{}new?incognito", crate::config::CLAUDE_ENDPOINT),
                |u| u.to_string(),
            )
        } else {
            self.endpoint.join("new").map_or_else(
                |_| format!("{}new", crate::config::CLAUDE_ENDPOINT),
                |u| u.to_string(),
            )
        };

        self.build_request(Method::POST, &endpoint)
            .header(wreq::header::REFERER, referer)
            .json(&body)
            .send()
            .await
            .context(WreqSnafu {
                msg: "Failed to create new conversation",
            })?
            .check_claude()
            .await?;
        self.conv_uuid = Some(new_uuid.clone());
        debug!("New conversation created: {}", new_uuid);

        // preserve original params for possible post-call token accounting
        self.last_params = Some(p.clone());
        let mut body = json!({});
        // enable thinking mode
        body["settings"]["paprika_mode"] = if p.thinking.is_some() && self.is_pro() {
            "extended".into()
        } else {
            json!(null)
        };

        let endpoint = self
            .endpoint
            .join(&format!(
                "api/organizations/{org_uuid}/chat_conversations/{new_uuid}"
            ))
            .map_err(|e| ClewdrError::Whatever {
                message: format!("Parse URL error: {e}"),
                source: Some(Box::new(e)),
            })?;
        let _ = self
            .build_request(Method::PUT, &endpoint)
            .json(&body)
            .send()
            .await;
        // generate the request body
        // check if the request is empty
        let mut body = self.transform_request(p).ok_or(ClewdrError::BadRequest {
            msg: "Request body is empty",
        })?;

        // check images
        let images = std::mem::take(&mut body.images);

        // upload images
        let files = self.upload_images(images).await;
        body.files = files;

        // send the request
        print_out_json(&body, "claude_web_clewdr_req.json");
        let endpoint = self
            .endpoint
            .join(&format!(
                "api/organizations/{org_uuid}/chat_conversations/{new_uuid}/completion"
            ))
            .expect("Url parse error");

        self.build_request(Method::POST, &endpoint)
            .json(&body)
            .header(ACCEPT, "text/event-stream")
            .send()
            .await
            .context(WreqSnafu {
                msg: "Failed to send chat request",
            })?
            .check_claude()
            .await
    }
}
