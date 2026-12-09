use std::error::Error;
use std::sync::Arc;

use reqwest::Client;
use serde::{Deserialize, Serialize};

use crate::error::{AppError, AppResult};
use crate::models::TextTranslationResult;

pub struct LlmTranslateClient {
    http: Arc<Client>,
}

#[derive(Serialize)]
struct ChatRequest {
    model: String,
    messages: Vec<ChatMessage>,
    temperature: f32,
}

#[derive(Serialize, Deserialize, Clone)]
struct ChatMessage {
    role: String,
    content: String,
}

#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<ChatChoice>,
}

#[derive(Deserialize)]
struct ChatChoice {
    message: ChatMessage,
}

impl LlmTranslateClient {
    pub fn new(http: Arc<Client>) -> Self {
        Self { http }
    }

    /// Send one minimal chat request to verify that the configured endpoint,
    /// key and model actually work. Used by the settings "检验连接" button.
    pub async fn test(&self, base_url: &str, api_key: &str, model: &str) -> AppResult<String> {
        let url = endpoint(base_url)?;
        let api_key = api_key.trim();
        if api_key.is_empty() {
            return Err(AppError::Api("LLM API Key 为空".into()));
        }
        let model = model.trim();
        if model.is_empty() {
            return Err(AppError::Api("LLM 模型名称为空".into()));
        }

        let request = ChatRequest {
            model: model.to_string(),
            messages: vec![ChatMessage {
                role: "user".to_string(),
                content: "ping".to_string(),
            }],
            temperature: 0.0,
        };

        let resp = self
            .http
            .post(url)
            .header("Authorization", format!("Bearer {api_key}"))
            .header("Content-Type", "application/json")
            .json(&request)
            .send()
            .await
            .map_err(|e| AppError::Api(format!("连接失败：{}", describe_send_error(&e))))?;

        let status = resp.status();
        let body_text = resp
            .text()
            .await
            .map_err(|e| AppError::Api(format!("读取响应失败：{}", describe_send_error(&e))))?;

        if !status.is_success() {
            return Err(AppError::Api(format!(
                "接口返回 HTTP {}：{}",
                status.as_u16(),
                clip(body_text.trim(), 300)
            )));
        }

        // 200 + OpenAI 兼容 body 才算真正可用；只连上但返回 HTML（地址指向了
        // 网页而不是 API）也给用户提个醒。
        match serde_json::from_str::<ChatResponse>(&body_text) {
            Ok(chat) => match chat.choices.first() {
                Some(choice) if !choice.message.content.trim().is_empty() => Ok(format!(
                    "连接成功，模型回复：{}",
                    clip(choice.message.content.trim(), 80)
                )),
                Some(_) => Ok("连接成功，但模型返回了空内容".to_string()),
                None => Ok("连接成功，但响应里没有 choices".to_string()),
            },
            Err(_) => Err(AppError::Api(format!(
                "接口返回的不是 OpenAI 兼容的 JSON（HTTP {}）：{}",
                status.as_u16(),
                clip(body_text.trim(), 300)
            ))),
        }
    }

    pub async fn translate(
        &self,
        text: &str,
        from: &str,
        to: &str,
        base_url: &str,
        api_key: &str,
        model: &str,
        prompt: &str,
        auto_prompt: &str,
    ) -> AppResult<TextTranslationResult> {
        let from_label = lang_label(from);
        let to_label = lang_label(to);

        // Pick the prompt template based on whether the source language is
        // auto-detect. Each has its own user-configurable template, falling back
        // to the built-in default when empty. `{from}` and `{to}` placeholders
        // are substituted with the resolved language labels.
        let template = if from == "auto" {
            if auto_prompt.trim().is_empty() {
                crate::models::default_llm_auto_prompt()
            } else {
                auto_prompt.to_string()
            }
        } else if prompt.trim().is_empty() {
            crate::models::default_llm_prompt()
        } else {
            prompt.to_string()
        };
        let system_prompt = template
            .replace("{from}", from_label)
            .replace("{to}", to_label);

        let url = endpoint(base_url)?;

        let request = ChatRequest {
            model: model.to_string(),
            messages: vec![
                ChatMessage {
                    role: "system".to_string(),
                    content: system_prompt,
                },
                ChatMessage {
                    role: "user".to_string(),
                    content: text.to_string(),
                },
            ],
            temperature: 0.3,
        };

        let resp = self
            .http
            .post(url)
            .header("Authorization", format!("Bearer {}", api_key))
            .header("Content-Type", "application/json")
            .json(&request)
            .send()
            .await
            .map_err(|e| AppError::Api(format!("LLM 翻译请求失败：{}", describe_send_error(&e))))?;

        let status = resp.status();
        let body_text = resp
            .text()
            .await
            .map_err(|e| AppError::Api(format!("LLM translate read body failed: {e}")))?;

        if !status.is_success() {
            return Err(AppError::Api(format!(
                "LLM 接口返回 HTTP {}：{}",
                status.as_u16(),
                clip(body_text.trim(), 500)
            )));
        }

        let chat_resp: ChatResponse = serde_json::from_str(&body_text)
            .map_err(|e| AppError::Api(format!("LLM translate parse failed: {e}")))?;

        let translated = chat_resp
            .choices
            .first()
            .and_then(|c| Some(c.message.content.clone()))
            .unwrap_or_default()
            .trim()
            .to_string();

        if translated.is_empty() {
            return Err(AppError::Api("LLM returned empty translation".into()));
        }

        Ok(TextTranslationResult {
            translated_text: translated,
            from_lang_detected: from.to_string(),
            alternatives: Vec::new(),
        })
    }
}

fn lang_label(code: &str) -> &str {
    match code {
        "auto" => "auto-detect",
        "zh-CHS" => "Simplified Chinese",
        "zh-CHT" => "Traditional Chinese",
        "en" => "English",
        "ja" => "Japanese",
        "ko" => "Korean",
        "fr" => "French",
        "de" => "German",
        "ru" => "Russian",
        "es" => "Spanish",
        _ => code,
    }
}

/// Parse the user-supplied API address and reject anything that is not an
/// absolute http(s) URL, so a mistyped value fails with a readable message
/// instead of reqwest's opaque "builder error".
fn endpoint(base_url: &str) -> AppResult<reqwest::Url> {
    let raw = base_url.trim();
    if raw.is_empty() {
        return Err(AppError::Api(
            "LLM 接口地址为空：请填写完整的 https://…/v1/chat/completions".into(),
        ));
    }
    let url = reqwest::Url::parse(raw).map_err(|e| {
        AppError::Api(format!(
            "LLM 接口地址不是合法的 URL（{}）：{}",
            clip(&e.to_string(), 80),
            clip(raw, 120)
        ))
    })?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(AppError::Api(format!(
            "LLM 接口地址必须以 http:// 或 https:// 开头：{}",
            clip(raw, 120)
        )));
    }
    if url.host_str().is_none() {
        return Err(AppError::Api(format!(
            "LLM 接口地址缺少主机名：{}",
            clip(raw, 120)
        )));
    }
    Ok(url)
}

/// Turn a reqwest send error into a short, actionable sentence. reqwest's own
/// Display embeds the whole request URL (including the user's text, percent
/// encoded), which made the UI show a wall of "garbled" characters.
fn describe_send_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        return "请求超时：网络慢或被屏蔽，可在设置里换一种代理模式".to_string();
    }
    if e.is_connect() {
        let cause = e
            .source()
            .map(|s| clip(&s.to_string(), 200))
            .unwrap_or_default();
        return if cause.is_empty() {
            "连接失败：检查网络或代理设置".to_string()
        } else {
            format!("连接失败：{cause}")
        };
    }
    if e.is_builder() {
        return format!("请求构建失败：{}", clip(&e.to_string(), 160));
    }
    let cause = e
        .source()
        .map(|s| clip(&s.to_string(), 200))
        .unwrap_or_default();
    if cause.is_empty() {
        format!("请求失败：{}", clip(&e.to_string(), 160))
    } else {
        format!("请求失败：{cause}")
    }
}

/// Char-safe truncation: never slice a UTF-8 string by byte index.
fn clip(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_rejects_non_urls() {
        // 用户实际写入过的值：一串 UUID，不是 URL。
        assert!(endpoint("9101ea44-2c12-4df7-aa25-a02c471abe06").is_err());
        assert!(endpoint("").is_err());
        assert!(endpoint("ftp://example.com/x").is_err());
    }

    #[test]
    fn endpoint_accepts_http_urls() {
        assert!(endpoint("https://api.deepseek.com/v1/chat/completions").is_ok());
        assert!(endpoint("http://127.0.0.1:8080/v1/chat/completions").is_ok());
    }

    #[test]
    fn clip_counts_chars_not_bytes() {
        assert_eq!(clip("中文测试", 2), "中文");
        assert_eq!(clip("abc", 10), "abc");
    }
}

