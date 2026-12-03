use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use temporalio_macros::activity_definitions;
use temporalio_sdk::activities::ActivityError;

pub const MAX_CANDIDATES: usize = 100;
pub const MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Share {
    Sutton,
    Lyoncore,
}

impl Share {
    pub fn root(self) -> &'static str {
        match self {
            Self::Sutton => "oem-share.sutton:releases/resolute",
            Self::Lyoncore => {
                "oem-share.lyoncore:github-artifacts/oem-pc-image-builder/bootstrap-resolute-generic-hwe-26.04"
            }
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Browse {
    pub share: Share,
    /// Directory relative to the configured share root. Empty means the root.
    #[serde(default)]
    pub directory: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Download {
    pub share: Share,
    /// ISO, directory, or latest marker relative to the share root. Empty means the root.
    pub source: String,
    /// Optional expected size in bytes for an exact ISO selection.
    #[serde(default)]
    pub expected_bytes: Option<u64>,
}

impl Download {
    pub fn valid(&self) -> bool {
        directory(&self.source).is_some_and(|source| {
            self.expected_bytes
                .is_none_or(|bytes| is_iso(source) && valid_size(bytes))
        })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Candidate {
    pub id: u32,
    pub source: String,
    pub bytes: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Receipt {
    pub image_ref: String,
    pub source: String,
    pub bytes: u64,
}

pub fn directory(value: &str) -> Option<&str> {
    if value.is_empty() {
        Some(value)
    } else {
        relative(value)
    }
}

pub fn relative(value: &str) -> Option<&str> {
    let value = value.strip_suffix('/').unwrap_or(value);
    (value.len() <= 384 && value.split('/').all(component)).then_some(value)
}

pub fn component(value: &str) -> bool {
    value.len() <= 128
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'+' | b'.'))
}

pub fn is_iso(source: &str) -> bool {
    source.ends_with(".iso")
}

pub fn valid_size(bytes: u64) -> bool {
    (1..=MAX_IMAGE_BYTES).contains(&bytes)
}

pub struct Activities;

pub use activities::{DownloadImage, ListImages};

#[activity_definitions]
impl Activities {
    #[activity(name = "cachy-list-images")]
    pub fn list_images(_: Browse) -> Result<Vec<Candidate>, ActivityError> {
        unimplemented!()
    }

    #[activity(name = "cachy-download-image")]
    pub fn download_image(_: Download) -> Result<Receipt, ActivityError> {
        unimplemented!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_paths_are_relative_components() {
        assert_eq!(directory(""), Some(""));
        assert_eq!(relative("builds/26.04+1/"), Some("builds/26.04+1"));
        for invalid in [
            "",
            "/",
            "/foo.iso",
            "../foo",
            "a/../b.iso",
            "a//b",
            "a/.",
            "a\\b",
            "foo:bar",
            "a\nb",
            "-flag",
        ] {
            assert_eq!(relative(invalid), None, "{invalid:?}");
        }
    }
}
