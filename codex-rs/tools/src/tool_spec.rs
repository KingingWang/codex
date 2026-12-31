use crate::FreeformTool;
use crate::JsonSchema;
use crate::LoadableToolSpec;
use crate::ResponsesApiNamespace;
use crate::ResponsesApiNamespaceTool;
use crate::ResponsesApiTool;
use crate::TOOL_SEARCH_TOOL_NAME;
use crate::default_namespace_description;
use codex_protocol::DEFAULT_FUNCTION_NAMESPACE;
use codex_protocol::config_types::WebSearchContextSize;
use codex_protocol::config_types::WebSearchFilters as ConfigWebSearchFilters;
use codex_protocol::config_types::WebSearchUserLocation as ConfigWebSearchUserLocation;
use codex_protocol::config_types::WebSearchUserLocationType;
use serde::Serialize;
use serde::ser::Error as _;
use serde_json::Value;
use serde_json::value::RawValue;
use std::collections::HashMap;
use std::sync::Arc;

/// When serialized as JSON, this produces a valid "Tool" in the OpenAI
/// Responses API.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "type")]
pub enum ToolSpec {
    #[serde(rename = "function")]
    Function(ResponsesApiTool),
    #[serde(rename = "namespace")]
    Namespace(ResponsesApiNamespace),
    #[serde(rename = "tool_search")]
    ToolSearch {
        execution: String,
        description: String,
        parameters: JsonSchema,
    },
    // TODO: Understand why we get an error on web_search although the API docs
    // say it's supported.
    // https://platform.openai.com/docs/guides/tools-web-search?api-mode=responses#:~:text=%7B%20type%3A%20%22web_search%22%20%7D%2C
    // `external_web_access` distinguishes cached from live-capable search, while
    // `indexed_web_access` restricts live fetches to indexed URLs.
    // https://platform.openai.com/docs/guides/tools-web-search#live-internet-access
    #[serde(rename = "web_search")]
    WebSearch {
        #[serde(skip_serializing_if = "Option::is_none")]
        external_web_access: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        indexed_web_access: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        filters: Option<ResponsesApiWebSearchFilters>,
        #[serde(skip_serializing_if = "Option::is_none")]
        user_location: Option<ResponsesApiWebSearchUserLocation>,
        #[serde(skip_serializing_if = "Option::is_none")]
        search_context_size: Option<WebSearchContextSize>,
        #[serde(skip_serializing_if = "Option::is_none")]
        search_content_types: Option<Vec<String>>,
    },
    #[serde(rename = "custom")]
    Freeform(FreeformTool),
}

impl ToolSpec {
    pub fn name(&self) -> &str {
        match self {
            ToolSpec::Function(tool) => tool.name.as_str(),
            ToolSpec::Namespace(namespace) => namespace.name.as_str(),
            ToolSpec::ToolSearch { .. } => "tool_search",
            ToolSpec::WebSearch { .. } => "web_search",
            ToolSpec::Freeform(tool) => tool.name.as_str(),
        }
    }
}

impl From<LoadableToolSpec> for ToolSpec {
    fn from(value: LoadableToolSpec) -> Self {
        match value {
            LoadableToolSpec::Function(tool) => ToolSpec::Function(tool),
            LoadableToolSpec::Namespace(namespace) => ToolSpec::Namespace(namespace),
        }
    }
}

/// Returns JSON values that are compatible with Function Calling in the
/// Responses API:
/// https://platform.openai.com/docs/guides/function-calling?api-mode=responses
pub fn create_tools_json_for_responses_api(
    tools: &[ToolSpec],
) -> Result<Vec<Value>, serde_json::Error> {
    let mut tools_json = Vec::new();

    for tool in tools {
        let json = serde_json::to_value(tool)?;
        tools_json.push(json);
    }

    Ok(tools_json)
}

pub fn create_tools_json_for_responses_lite<'a>(
    tools: impl IntoIterator<Item = &'a ToolSpec>,
) -> Result<Vec<Value>, serde_json::Error> {
    let mut members = Vec::new();
    let mut member_names = Vec::new();
    let mut description = None;
    let mut functions_index = None;
    let mut tools_json = Vec::new();

    for tool in tools {
        match tool {
            ToolSpec::Function(function) => {
                member_names.push((function.name.as_str(), "function"));
                members.push(serde_json::to_value(tool)?);
            }
            ToolSpec::Freeform(freeform) => {
                member_names.push((freeform.name.as_str(), "custom"));
                members.push(serde_json::to_value(tool)?);
            }
            ToolSpec::Namespace(namespace) if namespace.name == DEFAULT_FUNCTION_NAMESPACE => {
                if !namespace.description.trim().is_empty() {
                    description = Some(&namespace.description);
                }
                for member in &namespace.tools {
                    let (name, kind) = match member {
                        ResponsesApiNamespaceTool::Function(tool) => {
                            (tool.name.as_str(), "function")
                        }
                        ResponsesApiNamespaceTool::Custom(tool) => (tool.name.as_str(), "custom"),
                    };
                    member_names.push((name, kind));
                    members.push(serde_json::to_value(member)?);
                }
            }
            tool => {
                tools_json.push(serde_json::to_value(tool)?);
                continue;
            }
        }
        functions_index.get_or_insert(tools_json.len());
    }

    // The default namespace is a single flat scope on the server: two tools
    // sharing a bare name there are an invalid request every strict gateway
    // rejects with an opaque 400. Fail locally with the colliding names so
    // the error names the tools instead.
    let mut seen_names: HashMap<&str, &str> = HashMap::new();
    for (name, kind) in member_names {
        if let Some(previous_kind) = seen_names.insert(name, kind) {
            return Err(serde_json::Error::custom(format!(
                "duplicate tool name `{name}` in the default `{DEFAULT_FUNCTION_NAMESPACE}` namespace ({previous_kind} + {kind}); tool names must be unique before the request is sent"
            )));
        }
    }

    if let Some(functions_index) = functions_index
        && !members.is_empty()
    {
        // The serialized bytes feed the additional_tools ID. Keep the namespace field order.
        let mut namespace = serde_json::to_value(ToolSpec::Namespace(ResponsesApiNamespace {
            name: DEFAULT_FUNCTION_NAMESPACE.to_string(),
            description: description
                .cloned()
                .unwrap_or_else(|| default_namespace_description(DEFAULT_FUNCTION_NAMESPACE)),
            tools: Vec::new(),
        }))?;
        namespace["tools"] = Value::Array(members);
        tools_json.insert(functions_index, namespace);
    }

    Ok(tools_json)
}

/// Returns raw JSON that can be embedded directly in a Responses API request.
pub fn create_tools_raw_json_for_responses_api(
    tools: &[ToolSpec],
) -> Result<Arc<RawValue>, serde_json::Error> {
    serde_json::value::to_raw_value(tools).map(Arc::from)
}

/// Reports a freeform tool that the Chat Completions wire protocol cannot carry.
///
/// Freeform tools are Responses-API custom tools constrained by a grammar. Callers
/// are expected to lower them to the equivalent function form before serializing a
/// Chat Completions request, so this is a diagnostics aid rather than an expected
/// path: without it the tool disappears from the request silently.
fn warn_unrepresentable_freeform_tool(name: &str, namespace: Option<&str>) {
    match namespace {
        Some(namespace) => tracing::warn!(
            tool = name,
            namespace,
            "dropping freeform tool that the Chat Completions API cannot represent"
        ),
        None => tracing::warn!(
            tool = name,
            "dropping freeform tool that the Chat Completions API cannot represent"
        ),
    }
}

/// Returns JSON values that are compatible with Function Calling in the
/// Chat Completions API:
/// https://platform.openai.com/docs/guides/function-calling?api-mode=responses
pub fn create_tools_json_for_chat_completions(
    tools: &[ToolSpec],
) -> Result<Vec<Value>, serde_json::Error> {
    let mut tools_json = Vec::new();
    // Chat Completions has no namespace scoping: every declaration flattens
    // to a bare function name, so two tools sharing one name produce an
    // invalid request the upstream rejects with an opaque 400. Detect the
    // collision locally and report both origins instead.
    let mut seen_names: HashMap<String, String> = HashMap::new();

    for tool in tools {
        match tool {
            ToolSpec::Function(resp_tool) => {
                if let Some(origin) =
                    seen_names.insert(resp_tool.name.clone(), "a top-level function".to_string())
                {
                    return Err(serde_json::Error::custom(format!(
                        "duplicate tool name `{}` for the Chat Completions API (already provided by {origin}); namespaced tools flatten to bare names and must be unique",
                        resp_tool.name
                    )));
                }
                // Convert to chat/completions format: {"type": "function", "function": {...}}
                let func = serde_json::json!({
                    "name": resp_tool.name,
                    "description": resp_tool.description,
                    "parameters": resp_tool.parameters,
                });
                tools_json.push(serde_json::json!({
                    "type": "function",
                    "function": func,
                }));
            }
            ToolSpec::Namespace(ns) => {
                // Convert namespace tools to individual function tools
                for tool in &ns.tools {
                    match tool {
                        ResponsesApiNamespaceTool::Function(resp_tool) => {
                            if let Some(origin) = seen_names
                                .insert(resp_tool.name.clone(), format!("namespace `{}`", ns.name))
                            {
                                return Err(serde_json::Error::custom(format!(
                                    "duplicate tool name `{}` for the Chat Completions API (namespace `{}` collides with {origin}); namespaced tools flatten to bare names and must be unique",
                                    resp_tool.name, ns.name
                                )));
                            }
                            let func = serde_json::json!({
                                "name": resp_tool.name,
                                "description": resp_tool.description,
                                "parameters": resp_tool.parameters,
                            });
                            tools_json.push(serde_json::json!({
                                "type": "function",
                                "function": func,
                            }));
                        }
                        // The Chat Completions API has no freeform (custom)
                        // tools, so a namespaced freeform declaration has no
                        // representation here.
                        ResponsesApiNamespaceTool::Custom(tool) => {
                            warn_unrepresentable_freeform_tool(&tool.name, Some(&ns.name));
                        }
                    }
                }
            }
            // A top-level freeform tool has no Chat Completions representation.
            // Tool registration is expected to lower it to the function form
            // first, so reaching this arm means the tool would otherwise vanish
            // from the request without a trace.
            ToolSpec::Freeform(tool) => {
                warn_unrepresentable_freeform_tool(&tool.name, /*namespace*/ None);
            }
            // tool_search is client-executed lazy tool discovery. Chat Completions
            // has no native tool_search item, so lower it to a plain function tool.
            // The client runs the search locally and re-advertises the matched tools
            // on the next request, so no provider-side hosted capability is required.
            ToolSpec::ToolSearch {
                description,
                parameters,
                ..
            } => {
                if let Some(origin) = seen_names.insert(
                    TOOL_SEARCH_TOOL_NAME.to_string(),
                    "the tool_search discovery tool".to_string(),
                ) {
                    return Err(serde_json::Error::custom(format!(
                        "duplicate tool name `{TOOL_SEARCH_TOOL_NAME}` for the Chat Completions API (already provided by {origin}); namespaced tools flatten to bare names and must be unique"
                    )));
                }
                let func = serde_json::json!({
                    "name": TOOL_SEARCH_TOOL_NAME,
                    "description": description,
                    "parameters": parameters,
                });
                tools_json.push(serde_json::json!({
                    "type": "function",
                    "function": func,
                }));
            }
            // Hosted web search is a Responses-API tool with no Chat Completions
            // representation. Surface the drop so a missing search tool is
            // diagnosable instead of vanishing without a trace.
            ToolSpec::WebSearch { .. } => {
                tracing::warn!(
                    tool = "web_search",
                    "dropping hosted web_search tool that the Chat Completions API cannot represent"
                );
            }
            // Other hosted tool types (image_generation, etc.) are not supported
            // in chat/completions API - skip them
            _ => {}
        }
    }

    Ok(tools_json)
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ResponsesApiWebSearchFilters {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_domains: Option<Vec<String>>,
}

impl From<ConfigWebSearchFilters> for ResponsesApiWebSearchFilters {
    fn from(filters: ConfigWebSearchFilters) -> Self {
        Self {
            allowed_domains: filters.allowed_domains,
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ResponsesApiWebSearchUserLocation {
    #[serde(rename = "type")]
    pub r#type: WebSearchUserLocationType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub city: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
}

impl From<ConfigWebSearchUserLocation> for ResponsesApiWebSearchUserLocation {
    fn from(user_location: ConfigWebSearchUserLocation) -> Self {
        Self {
            r#type: user_location.r#type,
            country: user_location.country,
            region: user_location.region,
            city: user_location.city,
            timezone: user_location.timezone,
        }
    }
}

#[cfg(test)]
#[path = "tool_spec_tests.rs"]
mod tests;
