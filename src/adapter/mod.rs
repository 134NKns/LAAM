pub mod google_translate;

pub use google_translate::GoogleTranslateAdapter;

use std::fmt;
use std::str::FromStr;

use async_trait::async_trait;
use thiserror::Error;

/// Input payload for a translation adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranslateRequest {
    pub text: String,
    /// ISO-639-1 source language code. `None` lets the provider auto-detect.
    pub source: Option<String>,
    /// ISO-639-1 target language code.
    pub target: String,
}

impl TranslateRequest {
    pub fn new(text: impl Into<String>, source: Option<String>, target: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            source,
            target: target.into(),
        }
    }
}

/// Normalized output returned by any translation adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranslateResponse {
    pub translated_text: String,
    pub detected_source_language: Option<String>,
}

/// Errors produced while constructing or invoking a translation adapter.
#[derive(Debug, Error)]
pub enum AdapterError {
    #[error("missing required configuration: {0}")]
    MissingConfig(String),

    #[error("unsupported translation adapter: {0}")]
    UnsupportedAdapter(String),

    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),

    #[error("translation API error ({status}): {message}")]
    Api { status: u16, message: String },

    #[error("translation API returned an empty response")]
    EmptyResponse,
}

/// Common interface implemented by all translation providers.
#[async_trait]
pub trait Translator: Send + Sync {
    fn name(&self) -> &'static str;
    async fn translate(&self, req: &TranslateRequest) -> Result<TranslateResponse, AdapterError>;
}

/// Supported translation adapter backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AdapterKind {
    #[default]
    GoogleTranslate,
}

impl fmt::Display for AdapterKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GoogleTranslate => write!(f, "google-translate"),
        }
    }
}

impl FromStr for AdapterKind {
    type Err = AdapterError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "google-translate" | "google_translate" | "google" => Ok(Self::GoogleTranslate),
            other => Err(AdapterError::UnsupportedAdapter(other.to_string())),
        }
    }
}

/// Builds a translator instance for the selected adapter kind using environment config.
pub fn create(kind: AdapterKind) -> Result<Box<dyn Translator>, AdapterError> {
    match kind {
        AdapterKind::GoogleTranslate => Ok(Box::new(GoogleTranslateAdapter::from_env()?)),
    }
}

/// Parses an adapter name and builds its translator instance.
pub fn create_by_name(name: &str) -> Result<Box<dyn Translator>, AdapterError> {
    let kind: AdapterKind = name.parse()?;
    create(kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_adapter_kind_accepts_google_aliases() {
        assert_eq!(
            "google-translate".parse::<AdapterKind>().unwrap(),
            AdapterKind::GoogleTranslate
        );
        assert_eq!(
            "google_translate".parse::<AdapterKind>().unwrap(),
            AdapterKind::GoogleTranslate
        );
        assert_eq!(
            "GOOGLE".parse::<AdapterKind>().unwrap(),
            AdapterKind::GoogleTranslate
        );
    }

    #[test]
    fn parse_adapter_kind_rejects_unknown_name() {
        let err = "unknown".parse::<AdapterKind>().unwrap_err();
        assert!(matches!(err, AdapterError::UnsupportedAdapter(name) if name == "unknown"));
    }

    #[test]
    fn adapter_kind_display_matches_canonical_name() {
        assert_eq!(AdapterKind::GoogleTranslate.to_string(), "google-translate");
    }
}
