use std::env;
use std::fmt;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use super::{AdapterError, TranslateRequest, TranslateResponse, Translator};

pub const DEFAULT_BASE_URL: &str = "https://translation.googleapis.com/language/translate/v2";
pub const API_KEY_ENV: &str = "GOOGLE_TRANSLATE_API_KEY";

/// Google Cloud Translation API v2 (Basic) adapter.
#[derive(Clone)]
pub struct GoogleTranslateAdapter {
    client: reqwest::Client,
    api_key: String,
    base_url: String,
}

impl fmt::Debug for GoogleTranslateAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoogleTranslateAdapter")
            .field("base_url", &self.base_url)
            .field("api_key", &"<redacted>")
            .finish()
    }
}

impl GoogleTranslateAdapter {
    /// Creates a new adapter with an explicit API key.
    pub fn new(api_key: impl Into<String>) -> Result<Self, AdapterError> {
        let api_key = api_key.into().trim().to_string();
        if api_key.is_empty() {
            return Err(AdapterError::MissingConfig(API_KEY_ENV.to_string()));
        }

        Ok(Self {
            client: reqwest::Client::new(),
            api_key,
            base_url: DEFAULT_BASE_URL.to_string(),
        })
    }

    /// Creates a new adapter using `GOOGLE_TRANSLATE_API_KEY` from the environment.
    pub fn from_env() -> Result<Self, AdapterError> {
        let api_key = env::var(API_KEY_ENV)
            .map_err(|_| AdapterError::MissingConfig(API_KEY_ENV.to_string()))?;
        Self::new(api_key)
    }

    /// Overrides the API endpoint URL (useful for testing or local proxies).
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }
}

#[derive(Debug, Serialize)]
struct GoogleTranslateRequest<'a> {
    q: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<&'a str>,
    target: &'a str,
    // Keep plain text so characters like `'`, `"`, `&`, `<`, `>` are not HTML-escaped.
    format: &'static str,
}

#[derive(Debug, Deserialize)]
struct GoogleTranslateEnvelope {
    data: GoogleTranslateData,
}

#[derive(Debug, Deserialize)]
struct GoogleTranslateData {
    translations: Vec<GoogleTranslationItem>,
}

#[derive(Debug, Deserialize)]
struct GoogleTranslationItem {
    #[serde(rename = "translatedText")]
    translated_text: String,
    #[serde(rename = "detectedSourceLanguage")]
    detected_source_language: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GoogleErrorEnvelope {
    error: GoogleErrorBody,
}

#[derive(Debug, Deserialize)]
struct GoogleErrorBody {
    message: String,
}

#[async_trait]
impl Translator for GoogleTranslateAdapter {
    fn name(&self) -> &'static str {
        "google-translate"
    }

    async fn translate(&self, req: &TranslateRequest) -> Result<TranslateResponse, AdapterError> {
        if req.text.trim().is_empty() {
            return Ok(TranslateResponse {
                translated_text: req.text.clone(),
                detected_source_language: req.source.clone(),
            });
        }

        let payload = GoogleTranslateRequest {
            q: &req.text,
            source: req.source.as_deref(),
            target: &req.target,
            format: "text",
        };

        let response = self
            .client
            .post(&self.base_url)
            .header("x-goog-api-key", &self.api_key)
            .json(&payload)
            .send()
            .await?;

        let status = response.status();
        let body = response.text().await?;

        if !status.is_success() {
            let message = serde_json::from_str::<GoogleErrorEnvelope>(&body)
                .map(|envelope| envelope.error.message)
                .unwrap_or_else(|_| {
                    let trimmed = body.trim();
                    if trimmed.is_empty() {
                        status
                            .canonical_reason()
                            .unwrap_or("request failed")
                            .to_string()
                    } else {
                        trimmed.to_string()
                    }
                });

            return Err(AdapterError::Api {
                status: status.as_u16(),
                message,
            });
        }

        let parsed: GoogleTranslateEnvelope =
            serde_json::from_str(&body).map_err(|err| AdapterError::Api {
                status: status.as_u16(),
                message: format!("failed to parse response JSON: {err}"),
            })?;

        let first = parsed
            .data
            .translations
            .into_iter()
            .next()
            .ok_or(AdapterError::EmptyResponse)?;

        Ok(TranslateResponse {
            translated_text: first.translated_text,
            detected_source_language: first.detected_source_language,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    fn spawn_mock_server(
        status_line: &'static str,
        response_body: &'static str,
    ) -> (String, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let addr = listener.local_addr().expect("mock addr");
        let url = format!("http://{addr}/language/translate/v2");

        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept connection");
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut expected_total_len: Option<usize> = None;

            loop {
                let n = stream.read(&mut chunk).expect("read request");
                if n == 0 {
                    break;
                }
                buffer.extend_from_slice(&chunk[..n]);

                if expected_total_len.is_none()
                    && let Some(header_end) = buffer.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    let headers = String::from_utf8_lossy(&buffer[..header_end]);
                    let content_len = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            if name.eq_ignore_ascii_case("content-length") {
                                value.trim().parse::<usize>().ok()
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0);
                    expected_total_len = Some(header_end + 4 + content_len);
                }

                if let Some(total) = expected_total_len
                    && buffer.len() >= total
                {
                    break;
                }
            }

            let raw_response = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                response_body.len()
            );
            stream
                .write_all(raw_response.as_bytes())
                .expect("write response");

            String::from_utf8_lossy(&buffer).into_owned()
        });

        (url, handle)
    }

    #[test]
    fn rejects_empty_api_key() {
        let err = GoogleTranslateAdapter::new("   ").unwrap_err();
        assert!(matches!(err, AdapterError::MissingConfig(name) if name == API_KEY_ENV));
    }

    #[test]
    fn debug_redacts_api_key() {
        let adapter = GoogleTranslateAdapter::new("super-secret-key").unwrap();
        let debug = format!("{adapter:?}");
        assert!(!debug.contains("super-secret-key"));
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn serializes_text_format_and_omits_none_source() {
        let req = GoogleTranslateRequest {
            q: "สวัสดี",
            source: None,
            target: "en",
            format: "text",
        };
        let json = serde_json::to_value(req).unwrap();
        assert_eq!(json["format"], "text");
        assert!(json.get("source").is_none());
        assert_eq!(json["target"], "en");
    }

    #[tokio::test]
    async fn empty_input_short_circuits_without_network() {
        let adapter = GoogleTranslateAdapter::new("test-key")
            .unwrap()
            .with_base_url("http://127.0.0.1:1/unreachable");

        let req = TranslateRequest::new("   ", Some("th".into()), "en");
        let res = adapter.translate(&req).await.unwrap();
        assert_eq!(res.translated_text, "   ");
        assert_eq!(res.detected_source_language.as_deref(), Some("th"));
    }

    #[tokio::test]
    async fn sends_api_key_header_and_parses_success_response() {
        let (url, handle) = spawn_mock_server(
            "200 OK",
            r#"{"data":{"translations":[{"translatedText":"Fix the bug in src/main.rs","detectedSourceLanguage":"th"}]}}"#,
        );

        let adapter = GoogleTranslateAdapter::new("test-key")
            .unwrap()
            .with_base_url(url);

        let req = TranslateRequest::new("ช่วยแก้บั๊กใน src/main.rs", Some("th".into()), "en");
        let res = adapter.translate(&req).await.unwrap();

        let raw_request = handle.join().unwrap();
        let lower = raw_request.to_ascii_lowercase();
        assert!(lower.contains("x-goog-api-key: test-key"));
        assert!(raw_request.contains(r#""format":"text""#));
        assert!(raw_request.contains(r#""source":"th""#));
        assert!(raw_request.contains(r#""target":"en""#));

        assert_eq!(res.translated_text, "Fix the bug in src/main.rs");
        assert_eq!(res.detected_source_language.as_deref(), Some("th"));
    }

    #[tokio::test]
    async fn parses_google_error_message_on_non_2xx() {
        let (url, handle) = spawn_mock_server(
            "400 Bad Request",
            r#"{"error":{"code":400,"message":"API key not valid."}}"#,
        );

        let adapter = GoogleTranslateAdapter::new("bad-key")
            .unwrap()
            .with_base_url(url);

        let req = TranslateRequest::new("ทดสอบ", None, "en");
        let err = adapter.translate(&req).await.unwrap_err();
        let _ = handle.join().unwrap();

        assert!(
            matches!(err, AdapterError::Api { status: 400, message } if message == "API key not valid.")
        );
    }
}
