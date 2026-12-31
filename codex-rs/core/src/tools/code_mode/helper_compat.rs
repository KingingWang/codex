//! Reverse fallback for code-mode `exec`.
//!
//! Weak models on non-Responses wires sometimes answer a code-mode `exec` with a
//! structured nested-helper payload (a shell argument object or a complete
//! `apply_patch` envelope) instead of JavaScript. Recognize only unambiguous
//! shapes and compile them into the `await tools.<helper>(...)` program the model
//! should have written. Values are serialized as data, never interpolated as
//! source, so provider text cannot escape the generated call. Genuine JavaScript
//! is left byte-identical.

use serde_json::Value;

/// Argument keys accepted by the shell helper. A JSON object restricted to these
/// keys with a single command string is an unambiguous structured shell call.
const SHELL_ARGUMENT_KEYS: &[&str] = &[
    "cmd",
    "command",
    "workdir",
    "shell",
    "login",
    "tty",
    "yield_time_ms",
    "max_output_tokens",
    "sandbox_permissions",
    "justification",
    "prefix_rule",
];

/// Compile a recognizable helper payload into exec JavaScript, or return `None`
/// to forward the source unchanged.
pub(crate) fn compile_helper_source(source: &str) -> Option<String> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return None;
    }

    // A complete apply_patch envelope, possibly wrapped in an outer markdown fence.
    let unfenced = codex_apply_patch::strip_outer_markdown_code_fence(trimmed);
    let patch = codex_apply_patch::normalize_apply_patch_delimiters(unfenced.trim());
    if is_complete_patch_envelope(&patch) {
        let patch_literal = serde_json::to_string(&patch).ok()?;
        return Some(format!(
            "const result = await tools.apply_patch({patch_literal});\ntext(result);"
        ));
    }

    // A structured shell argument object.
    if let Some(args_literal) = parse_shell_object(trimmed) {
        return Some(format!(
            "const result = await tools.exec_command({args_literal});\ntext(result);"
        ));
    }

    None
}

fn is_complete_patch_envelope(text: &str) -> bool {
    text.starts_with("*** Begin Patch") && text.ends_with("*** End Patch")
}

/// Recognize a JSON object that is unambiguously a shell helper call: every key is
/// a known shell argument, exactly one of `cmd`/`command` is present, and it holds a
/// non-empty string. Returns the arguments serialized as data with `command`
/// normalized to `cmd`.
fn parse_shell_object(source: &str) -> Option<String> {
    let value: Value = serde_json::from_str(source).ok()?;
    let obj = value.as_object()?;
    if obj.is_empty() {
        return None;
    }
    if obj
        .keys()
        .any(|key| !SHELL_ARGUMENT_KEYS.contains(&key.as_str()))
    {
        return None;
    }
    let has_cmd = obj.contains_key("cmd");
    let has_command = obj.contains_key("command");
    if has_cmd == has_command {
        return None;
    }
    let command = obj.get("cmd").or_else(|| obj.get("command"))?.as_str()?;
    if command.trim().is_empty() {
        return None;
    }
    let mut normalized = obj.clone();
    if let Some(command) = normalized.remove("command") {
        normalized.insert("cmd".to_string(), command);
    }
    serde_json::to_string(&Value::Object(normalized)).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn compiles_a_structured_shell_object() {
        let compiled = compile_helper_source(r#"{"cmd": "echo ok", "workdir": "/tmp"}"#)
            .expect("shell object should compile");
        assert_eq!(
            compiled,
            r#"const result = await tools.exec_command({"cmd":"echo ok","workdir":"/tmp"});
text(result);"#
        );
    }

    #[test]
    fn normalizes_the_command_alias_to_cmd() {
        let compiled = compile_helper_source(r#"{"command": "ls"}"#).expect("should compile");
        assert!(compiled.contains(r#"tools.exec_command({"cmd":"ls"})"#));
        assert!(!compiled.contains(r#""command""#));
    }

    #[test]
    fn compiles_a_complete_patch_envelope() {
        let patch = "*** Begin Patch\n*** Add File: a.txt\n+hello\n*** End Patch";
        let compiled = compile_helper_source(patch).expect("patch should compile");
        assert!(compiled.starts_with("const result = await tools.apply_patch("));
        assert!(compiled.contains("*** Begin Patch"));
        assert!(compiled.ends_with("text(result);"));
    }

    #[test]
    fn compiles_a_fenced_patch_envelope() {
        let fenced = "```\n*** Begin Patch\n*** Add File: a.txt\n+hello\n*** End Patch\n```";
        let compiled = compile_helper_source(fenced).expect("fenced patch should compile");
        assert!(compiled.starts_with("const result = await tools.apply_patch("));
    }

    #[test]
    fn leaves_genuine_javascript_untouched() {
        let js = "const r = await tools.exec_command({ cmd: \"ls\" });\ntext(r);";
        assert_eq!(compile_helper_source(js), None);
    }

    #[test]
    fn leaves_non_shell_json_untouched() {
        assert_eq!(compile_helper_source(r#"{"query": "hello"}"#), None);
    }

    #[test]
    fn leaves_ambiguous_command_objects_untouched() {
        assert_eq!(
            compile_helper_source(r#"{"cmd": "a", "command": "b"}"#),
            None
        );
        assert_eq!(compile_helper_source(r#"{"cmd": ""}"#), None);
        assert_eq!(compile_helper_source(r#"{"cmd": 5}"#), None);
    }

    #[test]
    fn leaves_empty_source_untouched() {
        assert_eq!(compile_helper_source("   "), None);
    }
}
