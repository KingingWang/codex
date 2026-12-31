use codex_protocol::models::WebSearchAction;

use codex_login::AuthManager;
use codex_model_provider_info::ModelProviderInfo;
use codex_protocol::auth::AuthMode;

/// Flat, client-executed search tool exposed when the routed provider cannot
/// carry the hosted Responses `web_search` tool. A single bare name dispatches
/// correctly on Chat Completions, Anthropic and Gemini, unlike the namespaced
/// `web.run` tool which relies on the Responses namespace dialect.
pub const WEB_SEARCH_SIDECAR_TOOL_NAME: &str = "web_search";

/// Whether a provider-decoupled OpenAI search sidecar can run web search.
///
/// True when the routed provider cannot run search itself, but the user holds
/// OpenAI credentials (a ChatGPT login or an OpenAI API key) that the sidecar
/// can use to call the search backend independently of the routed provider.
/// This mirrors the "auth presence" liveness signal: without a credential the
/// sidecar fails closed, so the tool is not advertised.
pub fn web_search_sidecar_available(
    provider: &ModelProviderInfo,
    auth_manager: Option<&AuthManager>,
) -> bool {
    let routed_supports_search = provider.is_openai()
        || provider.uses_openai_actor_authorization()
        || provider.supports_standalone_web_search;
    if routed_supports_search {
        return false;
    }
    auth_manager
        .and_then(|auth| auth.auth_mode())
        .is_some_and(|mode| mode.has_chatgpt_account() || mode == AuthMode::ApiKey)
}

fn search_action_detail(query: &Option<String>, queries: &Option<Vec<String>>) -> String {
    query.clone().filter(|q| !q.is_empty()).unwrap_or_else(|| {
        let items = queries.as_ref();
        let first = items
            .and_then(|queries| queries.first())
            .cloned()
            .unwrap_or_default();
        if items.is_some_and(|queries| queries.len() > 1) && !first.is_empty() {
            format!("{first} ...")
        } else {
            first
        }
    })
}

pub fn web_search_action_detail(action: &WebSearchAction) -> String {
    match action {
        WebSearchAction::Search { query, queries } => search_action_detail(query, queries),
        WebSearchAction::OpenPage { url } => url.clone().unwrap_or_default(),
        WebSearchAction::FindInPage { url, pattern } => match (pattern, url) {
            (Some(pattern), Some(url)) => format!("'{pattern}' in {url}"),
            (Some(pattern), None) => format!("'{pattern}'"),
            (None, Some(url)) => url.clone(),
            (None, None) => String::new(),
        },
        WebSearchAction::Other => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_login::CodexAuth;
    use codex_model_provider_info::WireApi;
    use pretty_assertions::assert_eq;

    fn third_party_chat_provider() -> ModelProviderInfo {
        let mut provider = ModelProviderInfo::create_openai_provider(None);
        provider.name = "third-party".to_string();
        provider.wire_api = WireApi::Chat;
        provider.supports_standalone_web_search = false;
        provider
    }

    #[test]
    fn sidecar_unavailable_when_routed_provider_supports_search() {
        let provider = ModelProviderInfo::create_openai_provider(None);
        let auth =
            AuthManager::from_auth_for_testing(CodexAuth::create_dummy_chatgpt_auth_for_testing());
        assert_eq!(web_search_sidecar_available(&provider, Some(&auth)), false);
    }

    #[test]
    fn sidecar_available_with_chatgpt_login() {
        let provider = third_party_chat_provider();
        let auth =
            AuthManager::from_auth_for_testing(CodexAuth::create_dummy_chatgpt_auth_for_testing());
        assert_eq!(web_search_sidecar_available(&provider, Some(&auth)), true);
    }

    #[test]
    fn sidecar_available_with_api_key() {
        let provider = third_party_chat_provider();
        let auth = AuthManager::from_auth_for_testing(CodexAuth::from_api_key("sk-test"));
        assert_eq!(web_search_sidecar_available(&provider, Some(&auth)), true);
    }

    #[test]
    fn sidecar_unavailable_without_credentials() {
        let provider = third_party_chat_provider();
        assert_eq!(web_search_sidecar_available(&provider, None), false);
    }
}
