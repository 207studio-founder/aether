use crate::error::AuthError;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMethod {
    OAuthPkce,
    OAuthDevice,
    ApiKey,
    ExternalCmd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingClass {
    Subscription,
    Metered,
}

impl AuthMethod {
    pub fn billing_class(self) -> BillingClass {
        match self {
            Self::OAuthPkce | Self::OAuthDevice => BillingClass::Subscription,
            Self::ApiKey | Self::ExternalCmd => BillingClass::Metered,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingPolicy {
    #[default]
    StrictIsolated,
    SubscriptionOnly,
    MeteredOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireKind {
    OpenAiChat,
    OpenAiResponses,
    AnthropicMessages,
    GoogleGenAi,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderAuthSpec {
    pub id: String,
    pub wire: WireKind,
    pub base_url: String,
    pub default_model: String,
    pub auth_url: Option<String>,
    pub token_url: Option<String>,
    pub device_url: Option<String>,
    pub client_id: Option<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub extra_params: HashMap<String, String>,
    pub header_name: String,
    pub header_prefix: String,
    #[serde(default)]
    pub static_headers: HashMap<String, String>,
}

impl ProviderAuthSpec {
    pub fn builtin_registry() -> HashMap<String, ProviderAuthSpec> {
        let mut map = HashMap::new();
        map.insert(
            "openai".to_string(),
            ProviderAuthSpec {
                id: "openai".to_string(),
                wire: WireKind::OpenAiResponses,
                base_url: "https://api.openai.com/v1".to_string(),
                default_model: "gpt-6.1-terra".to_string(),
                auth_url: Some("https://auth.openai.com/api/accounts/authorize".to_string()),
                token_url: Some("https://auth.openai.com/api/accounts/oauth/token".to_string()),
                device_url: None,
                client_id: Some("dynamic_agent_client".to_string()),
                scopes: vec![
                    "openid".into(),
                    "profile".into(),
                    "email".into(),
                    "offline_access".into(),
                    "resource.invoke".into(),
                    "chatgpt.tokens.use.direct".into(),
                ],
                extra_params: HashMap::from([(
                    "resource".into(),
                    "https://api.openai.com/v1".into(),
                )]),
                header_name: "authorization".to_string(),
                header_prefix: "Bearer ".to_string(),
                static_headers: HashMap::new(),
            },
        );
        map.insert(
            "anthropic".to_string(),
            ProviderAuthSpec {
                id: "anthropic".to_string(),
                wire: WireKind::AnthropicMessages,
                base_url: "https://api.anthropic.com/v1".to_string(),
                default_model: "claude-sonnet-4-5".to_string(),
                auth_url: None,
                token_url: None,
                device_url: None,
                client_id: None,
                scopes: vec![],
                extra_params: HashMap::new(),
                header_name: "x-api-key".to_string(),
                header_prefix: String::new(),
                static_headers: HashMap::new(),
            },
        );
        map.insert(
            "google".to_string(),
            ProviderAuthSpec {
                id: "google".to_string(),
                wire: WireKind::GoogleGenAi,
                base_url: "https://generativelanguage.googleapis.com/v1beta".to_string(),
                default_model: "gemini-2.5-pro".to_string(),
                auth_url: Some("https://accounts.google.com/o/oauth2/v2/auth".to_string()),
                token_url: Some("https://oauth2.googleapis.com/token".to_string()),
                device_url: Some("https://oauth2.googleapis.com/device/code".to_string()),
                client_id: None,
                scopes: vec!["https://www.googleapis.com/auth/generative-language.retriever".into()],
                extra_params: HashMap::from([
                    ("access_type".into(), "offline".into()),
                    ("prompt".into(), "consent".into()),
                ]),
                header_name: "authorization".to_string(),
                header_prefix: "Bearer ".to_string(),
                static_headers: HashMap::new(),
            },
        );
        map.insert(
            "openrouter".to_string(),
            ProviderAuthSpec {
                id: "openrouter".to_string(),
                wire: WireKind::OpenAiChat,
                base_url: "https://openrouter.ai/api/v1".to_string(),
                default_model: "anthropic/claude-sonnet-4.5".to_string(),
                auth_url: Some("https://openrouter.ai/auth".to_string()),
                token_url: Some("https://openrouter.ai/api/v1/auth/keys".to_string()),
                device_url: None,
                client_id: None,
                scopes: vec![],
                extra_params: HashMap::new(),
                header_name: "authorization".to_string(),
                header_prefix: "Bearer ".to_string(),
                static_headers: HashMap::new(),
            },
        );
        map.insert(
            "ollama".to_string(),
            ProviderAuthSpec {
                id: "ollama".to_string(),
                wire: WireKind::OpenAiChat,
                base_url: "http://127.0.0.1:11434/v1".to_string(),
                default_model: "qwen2.5-coder:32b".to_string(),
                auth_url: None,
                token_url: None,
                device_url: None,
                client_id: None,
                scopes: vec![],
                extra_params: HashMap::new(),
                header_name: "authorization".to_string(),
                header_prefix: "Bearer ".to_string(),
                static_headers: HashMap::new(),
            },
        );
        map
    }

    pub fn load_with_overrides(path: Option<&Path>) -> Result<HashMap<String, ProviderAuthSpec>, AuthError> {
        let mut map = Self::builtin_registry();
        if let Some(p) = path {
            if p.exists() {
                let raw = fs::read_to_string(p)?;
                let parsed: ProvidersToml = toml::from_str(&raw)?;
                for (id, mut spec) in parsed.providers {
                    spec.id = id.clone();
                    map.insert(id, spec);
                }
            }
        }
        Ok(map)
    }
}

#[derive(Debug, Deserialize)]
struct ProvidersToml {
    #[serde(default)]
    providers: HashMap<String, ProviderAuthSpec>,
}
