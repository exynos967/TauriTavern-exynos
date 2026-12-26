use std::borrow::Cow;

use base64::Engine;
use serde_json::json;
use tt_domain::models::agent::{
    AgentModelContentPart, AgentModelMessage, AgentModelRequest, WorkspacePath,
};
use tt_ports::tool_images::MAX_TOOL_IMAGE_BYTES;

use super::AgentRuntimeService;
use crate::errors::ApplicationError;

const IMAGE_NOT_SHOWN_NOTICE: &str =
    "\n\n[The image is not shown: this model does not accept images.]";

fn message_tool_image_count(message: &AgentModelMessage) -> usize {
    message
        .parts
        .iter()
        .map(|part| match part {
            AgentModelContentPart::ToolResult { result } => result.images.len(),
            _ => 0,
        })
        .sum()
}

impl AgentRuntimeService {
    pub(super) async fn hydrate_tool_images<'a>(
        &self,
        run_id: &str,
        request: &'a AgentModelRequest,
        accepts_images: bool,
    ) -> Result<Cow<'a, AgentModelRequest>, ApplicationError> {
        if !request
            .messages
            .iter()
            .any(|message| message_tool_image_count(message) > 0)
        {
            return Ok(Cow::Borrowed(request));
        }

        let mut request = request.clone();
        if !accepts_images {
            for message in &mut request.messages {
                for part in &mut message.parts {
                    if let AgentModelContentPart::ToolResult { result } = part {
                        for _ in &result.images {
                            result.content.push_str(IMAGE_NOT_SHOWN_NOTICE);
                        }
                    }
                }
            }
            return Ok(Cow::Owned(request));
        }

        let workspace = self.workspace_files(run_id).await?;
        for message in &mut request.messages {
            let extra_media = message_tool_image_count(message);
            if extra_media == 0 {
                continue;
            }
            let mut parts = Vec::with_capacity(message.parts.len() + extra_media);
            for part in std::mem::take(&mut message.parts) {
                match part {
                    AgentModelContentPart::ToolResult { result } if !result.images.is_empty() => {
                        let mut media = Vec::with_capacity(result.images.len());
                        for image in &result.images {
                            let path = WorkspacePath::parse(&image.path)?;
                            let bytes = workspace.read_file(&path, MAX_TOOL_IMAGE_BYTES).await?;
                            let data = base64::engine::general_purpose::STANDARD.encode(bytes);
                            media.push(AgentModelContentPart::Media {
                                mime_type: image.mime_type.clone(),
                                value: json!({
                                    "type": "image_url",
                                    "image_url": {
                                        "url": format!("data:{};base64,{data}", image.mime_type)
                                    }
                                }),
                            });
                        }
                        parts.push(AgentModelContentPart::ToolResult { result });
                        parts.extend(media);
                    }
                    other => parts.push(other),
                }
            }
            message.parts = parts;
        }
        Ok(Cow::Owned(request))
    }
}
