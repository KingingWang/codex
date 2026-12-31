use codex_tools::FreeformTool;
use codex_tools::FreeformToolFormat;
use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolSpec;
use serde::Deserialize;
use serde::Serialize;
use std::collections::BTreeMap;

pub(crate) fn create_code_mode_tool(description: String) -> ToolSpec {
    const CODE_MODE_FREEFORM_GRAMMAR: &str = r#"
start: pragma_source | plain_source
pragma_source: PRAGMA_LINE NEWLINE SOURCE
plain_source: SOURCE

PRAGMA_LINE: /[ \t]*\/\/ @exec:[^\r\n]*/
NEWLINE: /\r?\n/
SOURCE: /[\s\S]+/
"#;

    ToolSpec::Freeform(FreeformTool {
        name: codex_code_mode::PUBLIC_TOOL_NAME.to_string(),
        description,
        defer_loading: None,
        format: FreeformToolFormat {
            r#type: "grammar".to_string(),
            syntax: "lark".to_string(),
            definition: CODE_MODE_FREEFORM_GRAMMAR.to_string(),
        },
    })
}

/// Arguments for the JSON/function-shaped `exec` tool used on wire protocols
/// that do not support freeform custom tools (Chat Completions, Anthropic,
/// Gemini).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ExecToolArgs {
    pub input: String,
}

const EXEC_FUNCTION_FORM_NOTE: &str = "\n\nThis provider exposes `exec` as a JSON function tool. Pass the raw JavaScript source as the string value of the required `input` parameter. Do not wrap the source in markdown code fences. The optional `// @exec: {...}` pragma still goes on the first line of the source string.";

/// Returns a JSON function tool that runs JavaScript code. Used on wire
/// protocols without freeform custom tool support (Chat Completions, Anthropic,
/// Gemini), where the freeform `exec` declaration cannot be represented and
/// would otherwise be dropped silently during serialization.
pub(crate) fn create_code_mode_function_tool(description: String) -> ToolSpec {
    let properties = BTreeMap::from([(
        "input".to_string(),
        JsonSchema::string(Some(
            "Raw JavaScript source text to evaluate, optionally starting with a `// @exec: {...}` pragma line."
                .to_string(),
        )),
    )]);

    ToolSpec::Function(ResponsesApiTool {
        name: codex_code_mode::PUBLIC_TOOL_NAME.to_string(),
        description: format!("{description}{EXEC_FUNCTION_FORM_NOTE}"),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(
            properties,
            Some(vec!["input".to_string()]),
            Some(false.into()),
        ),
        output_schema: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn create_code_mode_tool_matches_expected_spec() {
        assert_eq!(
            create_code_mode_tool("Run JavaScript code.".to_string()),
            ToolSpec::Freeform(FreeformTool {
                name: codex_code_mode::PUBLIC_TOOL_NAME.to_string(),
                description: "Run JavaScript code.".to_string(),
                defer_loading: None,
                format: FreeformToolFormat {
                    r#type: "grammar".to_string(),
                    syntax: "lark".to_string(),
                    definition: r#"
start: pragma_source | plain_source
pragma_source: PRAGMA_LINE NEWLINE SOURCE
plain_source: SOURCE

PRAGMA_LINE: /[ \t]*\/\/ @exec:[^\r\n]*/
NEWLINE: /\r?\n/
SOURCE: /[\s\S]+/
"#
                    .to_string(),
                },
            })
        );
    }

    #[test]
    fn create_code_mode_function_tool_exposes_a_required_input_parameter() {
        let spec = create_code_mode_function_tool("Run JavaScript code.".to_string());
        let ToolSpec::Function(tool) = &spec else {
            panic!("expected a function tool");
        };
        assert_eq!(tool.name, codex_code_mode::PUBLIC_TOOL_NAME);
        assert!(tool.description.starts_with("Run JavaScript code."));
        assert!(tool.description.contains("JSON function tool"));
        let json = serde_json::to_value(&spec).expect("spec should serialize");
        assert_eq!(json["type"], "function");
        assert!(json["parameters"]["properties"]["input"].is_object());
        assert_eq!(json["parameters"]["required"][0], "input");
    }

    #[test]
    fn exec_tool_args_round_trip_the_source() {
        let args = ExecToolArgs {
            input: "await tools.exec_command({ cmd: \"echo ok\" })".to_string(),
        };
        let json = serde_json::to_string(&args).expect("args should serialize");
        let parsed: ExecToolArgs = serde_json::from_str(&json).expect("args should parse");
        assert_eq!(parsed, args);
    }
}
