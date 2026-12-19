//! The names Agent Server keeps for itself and the rule for the names an administrator chooses.

/// The tool through which a chat hands a task to a subagent.
pub const DELEGATE_TASK_TOOL: &str = "delegate_task";

/// Tool names Agent Server offers itself. A registered tool cannot take one, so a model's call to
/// such a name always reaches Agent Server.
pub const RESERVED_TOOL_NAMES: [&str; 4] = [
    "list_skills",
    "search_skills",
    "activate_skill",
    DELEGATE_TASK_TOOL,
];

/// Why `valid_public_name` refused a name.
pub const INVALID_PUBLIC_NAME: &str = "a name must be 1 to 128 ASCII letters, digits, '_', '-' or '.', starting with a letter or digit";

/// Whether a name may be a public name of a tool, skill or subagent. The rule lets the name go
/// into a URL path and a provider's tool name as is.
pub fn valid_public_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        && name.as_bytes()[0].is_ascii_alphanumeric()
}
