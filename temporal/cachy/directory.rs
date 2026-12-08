use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use temporalio_macros::activity_definitions;
use temporalio_sdk::activities::ActivityError;

use crate::image;

const SUTTON: &str = "oem-share.sutton";
const LYONCORE: &str = "oem-share.lyoncore";

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    Bootstrap,
    #[serde(rename = "oem-26.04a")]
    Oem2604A,
    #[serde(rename = "oem-26.04b")]
    Oem2604B,
    /// A full `remote:path` on an approved OEM share.
    Custom(String),
}

impl Source {
    pub fn root(&self) -> Option<&str> {
        match self {
            Self::Bootstrap => Some(
                "oem-share.lyoncore:github-artifacts/oem-pc-image-builder/bootstrap-resolute-generic-hwe-26.04",
            ),
            Self::Oem2604A => Some("oem-share.sutton:releases/resolute/sutton-resolute-oem-26.04a"),
            Self::Oem2604B => Some("oem-share.sutton:releases/resolute/sutton-resolute-oem-26.04b"),
            Self::Custom(root) => normalize(root),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Browse {
    /// Source whose immediate child directories will be listed.
    pub source: Source,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Download {
    /// Full rclone `remote:path` of the build directory to copy.
    pub source: String,
}

// Keep the old Temporal input shapes decodable, but only export the new forms.
#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(untagged)]
#[schemars(with = "Browse")]
pub enum BrowseInput {
    Directory(Browse),
    Iso(image::Browse),
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(untagged)]
#[schemars(with = "Download")]
pub enum DownloadInput {
    Directory(Download),
    Iso(image::Download),
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Candidate {
    pub id: u32,
    pub source: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Receipt {
    pub directory_ref: String,
    pub source: String,
    pub bytes: u64,
}

pub fn normalize(source: &str) -> Option<&str> {
    let source = source.strip_suffix('/').unwrap_or(source);
    let (remote, path) = source.split_once(':')?;
    (matches!(remote, SUTTON | LYONCORE) && path.len() <= 384 && path.split('/').all(component))
        .then_some(source)
}

pub fn component(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !matches!(name, "." | "..")
        && name.trim() == name
        && !name
            .chars()
            .any(|c| c.is_control() || matches!(c, ':' | '/' | '\\'))
}

pub struct Activities;

pub use activities::{DownloadBuild, ListBuilds};

#[activity_definitions]
impl Activities {
    #[activity(name = "cachy-list-builds")]
    pub fn list_builds(_: Browse) -> Result<Vec<Candidate>, ActivityError> {
        unimplemented!()
    }

    #[activity(name = "cachy-download-build")]
    pub fn download_build(_: Download) -> Result<Receipt, ActivityError> {
        unimplemented!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_presets_resolve_to_exact_roots() {
        for (json, root) in [
            (
                r#""bootstrap""#,
                "oem-share.lyoncore:github-artifacts/oem-pc-image-builder/bootstrap-resolute-generic-hwe-26.04",
            ),
            (
                r#""oem-26.04a""#,
                "oem-share.sutton:releases/resolute/sutton-resolute-oem-26.04a",
            ),
            (
                r#""oem-26.04b""#,
                "oem-share.sutton:releases/resolute/sutton-resolute-oem-26.04b",
            ),
            (
                r#"{"custom":"oem-share.lyoncore:other/builds/"}"#,
                "oem-share.lyoncore:other/builds",
            ),
        ] {
            let source: Source = serde_json::from_str(json).unwrap();
            assert_eq!(source.root(), Some(root));
        }
    }

    #[test]
    fn test_source_is_a_directory_on_an_approved_named_remote() {
        assert_eq!(
            normalize("oem-share.sutton:other/build 42/"),
            Some("oem-share.sutton:other/build 42")
        );
        for source in [
            "/var/lib/boreal",
            "./build",
            "https://example.com/images",
            ":local:build",
            "other:build",
            "oem-share.sutton,option=value:build",
            "oem-share.sutton:",
            "oem-share.sutton:/build",
            "oem-share.sutton:./build",
            "oem-share.sutton:a/../b",
            "oem-share.sutton:a//b",
            "oem-share.sutton:a\nb",
            "oem-share.sutton:a\\b",
        ] {
            assert_eq!(normalize(source), None, "{source:?}");
        }
    }

    #[test]
    fn test_public_schemas_hide_legacy_iso_inputs() {
        let browse = schemars::schema_for!(BrowseInput);
        assert_eq!(browse.as_value()["required"], serde_json::json!(["source"]));
        assert!(browse.as_value()["properties"].get("share").is_none());
        let download = schemars::schema_for!(DownloadInput);
        assert_eq!(
            download.as_value()["required"],
            serde_json::json!(["source"])
        );
        assert_eq!(
            download.as_value()["properties"].as_object().unwrap().len(),
            1
        );

        for json in [
            r#"{"share":"sutton","source":"build/a.iso","expected_bytes":42}"#,
            r#"{"source":"oem-share.sutton:builds/a"}"#,
        ] {
            let input: DownloadInput = serde_json::from_str(json).unwrap();
            assert_eq!(
                serde_json::to_value(input).unwrap(),
                serde_json::from_str::<serde_json::Value>(json).unwrap()
            );
        }
    }
}
