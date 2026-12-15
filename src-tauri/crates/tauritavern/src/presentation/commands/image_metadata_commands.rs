use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use tauri::State;

use crate::app::AppState;
use crate::presentation::commands::helpers::{log_command, map_command_error, to_json_value};
use crate::presentation::errors::CommandError;
use tt_application::dto::image_metadata_dto::{
    CreateImageMetadataFolderDto, DeleteImageMetadataFolderDto, ImageMetadataFolderAssignmentDto,
    SetImageMetadataFolderThumbnailsDto, UpdateImageMetadataFolderDto,
};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ImageMetadataRequest {
    GetBackgroundFolders,
    CreateFolder {
        dto: CreateImageMetadataFolderDto,
    },
    UpdateFolder {
        dto: UpdateImageMetadataFolderDto,
    },
    DeleteFolder {
        dto: DeleteImageMetadataFolderDto,
    },
    SetFolderThumbnails {
        dto: SetImageMetadataFolderThumbnailsDto,
    },
    AssignImages {
        dto: ImageMetadataFolderAssignmentDto,
    },
    UnassignImages {
        dto: ImageMetadataFolderAssignmentDto,
    },
}

#[tauri::command]
pub async fn image_metadata_handle(
    request: ImageMetadataRequest,
    app_state: State<'_, Arc<AppState>>,
) -> Result<Value, CommandError> {
    let service = &app_state.services.image_metadata_service;
    match request {
        ImageMetadataRequest::GetBackgroundFolders => {
            log_command("image_metadata_handle:get_background_folders");
            let payload = service
                .get_background_folders()
                .await
                .map_err(map_command_error("Failed to get background folders"))?;
            to_json_value(payload)
        }
        ImageMetadataRequest::CreateFolder { dto } => {
            log_command("image_metadata_handle:create_folder");
            let folder = service
                .create_folder(dto)
                .await
                .map_err(map_command_error("Failed to create image metadata folder"))?;
            to_json_value(folder)
        }
        ImageMetadataRequest::UpdateFolder { dto } => {
            log_command(format!("image_metadata_handle:update_folder {}", dto.id));
            let folder = service
                .update_folder(dto)
                .await
                .map_err(map_command_error("Failed to update image metadata folder"))?;
            to_json_value(folder)
        }
        ImageMetadataRequest::DeleteFolder { dto } => {
            log_command(format!("image_metadata_handle:delete_folder {}", dto.id));
            service
                .delete_folder(dto)
                .await
                .map_err(map_command_error("Failed to delete image metadata folder"))?;
            Ok(Value::Null)
        }
        ImageMetadataRequest::SetFolderThumbnails { dto } => {
            log_command("image_metadata_handle:set_folder_thumbnails");
            service
                .set_folder_thumbnails(dto)
                .await
                .map_err(map_command_error(
                    "Failed to set image metadata folder thumbnails",
                ))?;
            Ok(Value::Null)
        }
        ImageMetadataRequest::AssignImages { dto } => {
            log_command(format!("image_metadata_handle:assign_images {}", dto.id));
            service
                .assign_images_to_folder(dto)
                .await
                .map_err(map_command_error(
                    "Failed to assign images to metadata folder",
                ))?;
            Ok(Value::Null)
        }
        ImageMetadataRequest::UnassignImages { dto } => {
            log_command(format!("image_metadata_handle:unassign_images {}", dto.id));
            service
                .unassign_images_from_folder(dto)
                .await
                .map_err(map_command_error(
                    "Failed to unassign images from metadata folder",
                ))?;
            Ok(Value::Null)
        }
    }
}
