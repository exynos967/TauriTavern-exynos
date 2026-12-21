use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use tauri::State;

use crate::app::AppState;
use crate::presentation::commands::helpers::run_json_command;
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
    let service = &app_state.services.library.image_metadata_service;
    match request {
        ImageMetadataRequest::GetBackgroundFolders => {
            run_json_command(
                "image_metadata_handle:get_background_folders",
                "Failed to get background folders",
                service.get_background_folders(),
            )
            .await
        }
        ImageMetadataRequest::CreateFolder { dto } => {
            run_json_command(
                "image_metadata_handle:create_folder",
                "Failed to create image metadata folder",
                service.create_folder(dto),
            )
            .await
        }
        ImageMetadataRequest::UpdateFolder { dto } => {
            run_json_command(
                format!("image_metadata_handle:update_folder {}", dto.id),
                "Failed to update image metadata folder",
                service.update_folder(dto),
            )
            .await
        }
        ImageMetadataRequest::DeleteFolder { dto } => {
            run_json_command(
                format!("image_metadata_handle:delete_folder {}", dto.id),
                "Failed to delete image metadata folder",
                service.delete_folder(dto),
            )
            .await
        }
        ImageMetadataRequest::SetFolderThumbnails { dto } => {
            run_json_command(
                "image_metadata_handle:set_folder_thumbnails",
                "Failed to set image metadata folder thumbnails",
                service.set_folder_thumbnails(dto),
            )
            .await
        }
        ImageMetadataRequest::AssignImages { dto } => {
            run_json_command(
                format!("image_metadata_handle:assign_images {}", dto.id),
                "Failed to assign images to metadata folder",
                service.assign_images_to_folder(dto),
            )
            .await
        }
        ImageMetadataRequest::UnassignImages { dto } => {
            run_json_command(
                format!("image_metadata_handle:unassign_images {}", dto.id),
                "Failed to unassign images from metadata folder",
                service.unassign_images_from_folder(dto),
            )
            .await
        }
    }
}
