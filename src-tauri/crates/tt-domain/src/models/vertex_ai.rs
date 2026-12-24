use serde::Deserialize;

use crate::errors::DomainError;
use crate::models::endpoint_url::{HostLabel, append_endpoint_segments};
use crate::models::secret::SecretKeys;

pub const VERTEX_AI_GLOBAL_HOST: &str = "https://aiplatform.googleapis.com";
const VERTEX_AI_DEFAULT_REGION: &str = "us-central1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VertexAiAuthMode {
    Express,
    Full,
}

impl VertexAiAuthMode {
    pub fn parse(value: &str) -> Result<Self, DomainError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "express" => Ok(Self::Express),
            "full" => Ok(Self::Full),
            other => Err(DomainError::InvalidData(format!(
                "Unsupported Vertex AI authentication mode: {other}"
            ))),
        }
    }

    /// The secret that holds this mode's credential.
    pub const fn secret_key(self) -> &'static str {
        match self {
            Self::Express => SecretKeys::VERTEXAI,
            Self::Full => SecretKeys::VERTEXAI_SERVICE_ACCOUNT,
        }
    }
}

/// The user's Vertex AI connection settings, before the credential is read.
#[derive(Debug, Clone)]
pub struct VertexAiSettings {
    auth_mode: VertexAiAuthMode,
    region: HostLabel,
    express_project_id: Option<String>,
}

impl VertexAiSettings {
    pub fn parse(
        auth_mode: &str,
        region: &str,
        express_project_id: &str,
    ) -> Result<Self, DomainError> {
        let auth_mode = VertexAiAuthMode::parse(auth_mode)?;
        let express_project_id = express_project_id.trim();
        Ok(Self {
            auth_mode,
            region: parse_region(region)?,
            express_project_id: (auth_mode == VertexAiAuthMode::Express
                && !express_project_id.is_empty())
            .then(|| express_project_id.to_string()),
        })
    }

    pub const fn auth_mode(&self) -> VertexAiAuthMode {
        self.auth_mode
    }

    /// `credential` is the secret stored under `auth_mode().secret_key()`.
    pub fn connect(self, credential: String) -> Result<VertexAiConnection, DomainError> {
        let (project_id, credential) = match self.auth_mode {
            VertexAiAuthMode::Express => (
                self.express_project_id,
                VertexAiCredential::ApiKey(credential),
            ),
            VertexAiAuthMode::Full => (
                Some(service_account_project_id(&credential)?),
                VertexAiCredential::ServiceAccount(credential),
            ),
        };
        Ok(VertexAiConnection {
            base_url: base_url(&self.region, project_id.as_deref())?,
            credential,
        })
    }
}

/// Where and how to call Vertex AI; the base URL already carries project and location.
#[derive(Clone)]
pub struct VertexAiConnection {
    pub base_url: String,
    pub credential: VertexAiCredential,
}

// Not Debug: both variants are secrets.
#[derive(Clone)]
pub enum VertexAiCredential {
    ApiKey(String),
    /// Service account key JSON; the transport exchanges it for an access token.
    ServiceAccount(String),
}

/// Without a project, Vertex AI Express serves the location chosen at signup.
fn base_url(region: &HostLabel, project_id: Option<&str>) -> Result<String, DomainError> {
    let Some(project_id) = project_id else {
        return Ok(format!("{VERTEX_AI_GLOBAL_HOST}/v1"));
    };
    let url = append_endpoint_segments(
        &host(region),
        &["v1", "projects", project_id, "locations", region.as_str()],
    )?;
    Ok(url.into())
}

fn parse_region(raw: &str) -> Result<HostLabel, DomainError> {
    let raw = raw.trim();
    let region = if raw.is_empty() {
        VERTEX_AI_DEFAULT_REGION.to_string()
    } else {
        raw.to_ascii_lowercase()
    };
    HostLabel::parse("Vertex AI region", &region)
}

fn host(region: &HostLabel) -> String {
    match region.as_str() {
        "global" => VERTEX_AI_GLOBAL_HOST.to_string(),
        "us" | "eu" => format!("https://aiplatform.{region}.rep.googleapis.com"),
        _ => format!("https://{region}-aiplatform.googleapis.com"),
    }
}

fn service_account_project_id(service_account_json: &str) -> Result<String, DomainError> {
    #[derive(Deserialize)]
    struct ServiceAccount {
        project_id: Option<String>,
    }

    let account: ServiceAccount = serde_json::from_str(service_account_json).map_err(|error| {
        DomainError::InvalidData(format!(
            "Vertex AI service account JSON parse failed: {error}"
        ))
    })?;
    account
        .project_id
        .map(|project_id| project_id.trim().to_string())
        .filter(|project_id| !project_id.is_empty())
        .ok_or_else(|| {
            DomainError::InvalidData(
                "Vertex AI service account JSON is missing project_id".to_string(),
            )
        })
}

#[cfg(test)]
mod tests {
    use url::Url;

    use super::*;

    fn service_account_json(project_id: &str) -> String {
        serde_json::json!({ "project_id": project_id }).to_string()
    }

    #[test]
    fn builds_all_four_vertex_ai_host_templates_and_default_region() {
        // 1. Express mode without project uses the global /v1 endpoint regardless of region.
        let express_no_project = VertexAiSettings::parse("", "eu", "   ").expect("parse express");
        assert_eq!(express_no_project.auth_mode(), VertexAiAuthMode::Express);
        assert_eq!(
            express_no_project.auth_mode().secret_key(),
            SecretKeys::VERTEXAI
        );
        let conn = express_no_project
            .connect("express-api-key".to_string())
            .expect("connect express");
        assert_eq!(conn.base_url, "https://aiplatform.googleapis.com/v1");
        assert!(matches!(
            conn.credential,
            VertexAiCredential::ApiKey(ref key) if key == "express-api-key"
        ));

        // 2. `global` region uses the global host with project/location segments.
        let global = VertexAiSettings::parse("express", " GLOBAL ", "my-proj")
            .expect("parse global")
            .connect("k".to_string())
            .expect("connect global");
        assert_eq!(
            global.base_url,
            "https://aiplatform.googleapis.com/v1/projects/my-proj/locations/global"
        );

        // 3. `us` and `eu` multi-region endpoints use `.rep.googleapis.com`.
        for region in ["us", "EU"] {
            let lowered = region.to_ascii_lowercase();
            let multi = VertexAiSettings::parse("express", region, "my-proj")
                .expect("parse multi-region")
                .connect("k".to_string())
                .expect("connect multi-region");
            assert_eq!(
                multi.base_url,
                format!(
                    "https://aiplatform.{lowered}.rep.googleapis.com/v1/projects/my-proj/locations/{lowered}"
                )
            );
        }

        // 4. Regional endpoint template + empty region defaults to `us-central1`.
        let default_region = VertexAiSettings::parse("full", "  ", "ignored-express-project")
            .expect("parse full default region");
        assert_eq!(default_region.auth_mode(), VertexAiAuthMode::Full);
        assert_eq!(
            default_region.auth_mode().secret_key(),
            SecretKeys::VERTEXAI_SERVICE_ACCOUNT
        );
        let sa_json = service_account_json("sa-proj-1");
        let default_conn = default_region
            .connect(sa_json.clone())
            .expect("connect full default");
        assert_eq!(
            default_conn.base_url,
            "https://us-central1-aiplatform.googleapis.com/v1/projects/sa-proj-1/locations/us-central1"
        );
        assert!(matches!(
            default_conn.credential,
            VertexAiCredential::ServiceAccount(ref json) if json == &sa_json
        ));

        let custom_region = VertexAiSettings::parse("express", " Asia-Northeast1 ", "my-proj")
            .expect("parse custom region")
            .connect("k".to_string())
            .expect("connect custom region");
        assert_eq!(
            custom_region.base_url,
            "https://asia-northeast1-aiplatform.googleapis.com/v1/projects/my-proj/locations/asia-northeast1"
        );
    }

    #[test]
    fn validates_region_host_label_and_encodes_or_rejects_invalid_inputs() {
        // Valid maximum-length DNS label (63 chars) is accepted.
        let max_region = "a".repeat(63);
        let max_conn = VertexAiSettings::parse("express", &max_region, "proj")
            .expect("63-char region should be accepted")
            .connect("k".to_string())
            .expect("connect max region");
        assert_eq!(
            max_conn.base_url,
            format!(
                "https://{max_region}-aiplatform.googleapis.com/v1/projects/proj/locations/{max_region}"
            )
        );

        // Invalid DNS host labels cannot escape the Vertex AI host template.
        for bad_region in [
            "evil.example",
            "us-central1/path",
            "us-central1?x=1",
            "us-central1#frag",
            "user@evil",
            "-us-central1",
            "us-central1-",
            "us_central1",
            &"a".repeat(64),
        ] {
            let err = VertexAiSettings::parse("express", bad_region, "proj")
                .expect_err(&format!("invalid region `{bad_region}` must be rejected"));
            assert!(
                matches!(err, DomainError::InvalidData(_)),
                "unexpected error for `{bad_region}`: {err:?}"
            );
        }

        // Special characters in project_id are percent-encoded into a single path segment.
        let encoded_conn = VertexAiSettings::parse("express", "us-central1", "proj/evil?x=1#frag")
            .expect("parse express with special project_id")
            .connect("k".to_string())
            .expect("connect express with encoded project_id");
        assert_eq!(
            encoded_conn.base_url,
            "https://us-central1-aiplatform.googleapis.com/v1/projects/proj%2Fevil%3Fx=1%23frag/locations/us-central1"
        );
        let parsed_url = Url::parse(&encoded_conn.base_url).expect("valid encoded URL");
        assert_eq!(parsed_url.query(), None);
        assert_eq!(parsed_url.fragment(), None);

        // Invalid auth mode is rejected.
        assert!(matches!(
            VertexAiSettings::parse("oauth", "us-central1", "proj"),
            Err(DomainError::InvalidData(_))
        ));

        // Full mode rejects malformed JSON or missing/blank project_id.
        for bad_sa in [
            "not-json",
            "{}",
            r#"{"project_id": null}"#,
            r#"{"project_id": "   "}"#,
        ] {
            let settings =
                VertexAiSettings::parse("full", "us-central1", "").expect("parse full settings");
            let err = settings
                .connect(bad_sa.to_string())
                .err()
                .unwrap_or_else(|| panic!("invalid service account `{bad_sa}` must fail"));
            assert!(
                matches!(err, DomainError::InvalidData(_)),
                "unexpected error for `{bad_sa}`: {err:?}"
            );
        }
    }
}
