use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use tauri::State;

use crate::presentation::commands::helpers::run_json_command;
use crate::presentation::errors::CommandError;
use tt_application::services::user_media_service::{
    ListUserImagesInput, UploadUserImageInput, UserMediaService,
};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum UserImageRequest {
    #[serde(rename_all = "camelCase")]
    Upload {
        image_base64: String,
        format: String,
        filename: Option<String>,
        ch_name: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    List {
        folder: String,
        sort_field: Option<String>,
        sort_order: Option<String>,
        media_type: Option<u32>,
    },
    ListFolders,
    Delete {
        path: String,
    },
}

#[tauri::command]
pub async fn user_image_handle(
    request: UserImageRequest,
    user_media: State<'_, Arc<UserMediaService>>,
) -> Result<Value, CommandError> {
    match request {
        UserImageRequest::Upload {
            image_base64,
            format,
            filename,
            ch_name,
        } => {
            run_json_command(
                "user_image_handle:upload",
                "Failed to upload user image",
                user_media.upload_user_image(UploadUserImageInput {
                    image_base64,
                    format,
                    filename,
                    ch_name,
                }),
            )
            .await
        }
        UserImageRequest::List {
            folder,
            sort_field,
            sort_order,
            media_type,
        } => {
            run_json_command(
                "user_image_handle:list",
                "Failed to list user images",
                user_media.list_user_images(ListUserImagesInput {
                    folder,
                    sort_field,
                    sort_order,
                    media_type,
                }),
            )
            .await
        }
        UserImageRequest::ListFolders => {
            run_json_command(
                "user_image_handle:list_folders",
                "Failed to list user image folders",
                user_media.list_user_image_folders(),
            )
            .await
        }
        UserImageRequest::Delete { path } => {
            run_json_command(
                "user_image_handle:delete",
                "Failed to delete user image",
                user_media.delete_user_image(&path),
            )
            .await
        }
    }
}
