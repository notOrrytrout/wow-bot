//! Debug-only ordinary `/say` chat validation and in-game test command grammar.

/// Stock AzerothCore `WorldSession::HandleMessagechatOpcode` limit.
pub const MAX_TEXT_BYTES: usize = 255;

/// In-game test command prefix for ordinary `/say` messages.
pub const COMMAND_PREFIX: &str = ".test-say";

/// In-game test command prefix for debug-only GM dot-commands.
pub const GM_COMMAND_PREFIX: &str = ".test-gm";

/// Validate ordinary chat text without modifying it.
///
/// Rejects empty/whitespace-only messages, oversized payloads, control
/// characters (including NUL and newlines), and slash/dot commands.
pub fn valid_text(text: &str) -> bool {
    !text.trim().is_empty()
        && text.len() <= MAX_TEXT_BYTES
        && !text.chars().any(char::is_control)
        && !text.trim_start().starts_with(['.', '/'])
}

/// Format an explicit in-game test command carrying exact ordinary text.
pub fn format_command(text: &str) -> Result<String, String> {
    if !valid_text(text) {
        return Err(
            "debug chat requires ordinary non-empty text (max 255 bytes, no control chars or leading '.'/'/')"
                .into(),
        );
    }
    Ok(format!("{COMMAND_PREFIX} {text}"))
}

/// Parse `.test-say <ordinary text>`, preserving the exact message text.
pub fn parse(text: &str) -> Result<Option<String>, String> {
    parse_prefixed(
        text,
        COMMAND_PREFIX,
        valid_text,
        "usage: .test-say <ordinary text>",
        "debug chat requires ordinary non-empty text (max 255 bytes, no control chars or leading '.'/'/')",
    )
}

/// Validate a debug-only GM dot-command sent to the private realm.
///
/// The realm decides authorization. This only enforces stock chat bounds,
/// a leading `.`, no control characters, and no recursion into local proxy
/// command namespaces (`.bot`, `.log`, `.test-say`, `.test-gm`).
pub fn valid_gm_command(text: &str) -> bool {
    if text.len() < 2
        || text.len() > MAX_TEXT_BYTES
        || !text.starts_with('.')
        || text[1..].trim().is_empty()
        || text.chars().any(char::is_control)
    {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    !matches!(
        lower.as_str(),
        ".bot" | ".log" | ".test-say" | ".test-gm"
    ) && !lower.starts_with(".bot ")
        && !lower.starts_with(".log ")
        && !lower.starts_with(".test-say ")
        && !lower.starts_with(".test-gm ")
}

/// Format an explicit in-game test command carrying a GM dot-command.
pub fn format_gm_command(command: &str) -> Result<String, String> {
    if !valid_gm_command(command) {
        return Err(
            "debug gm command must start with '.' (max 255 bytes, no control chars or local command namespaces)"
                .into(),
        );
    }
    Ok(format!("{GM_COMMAND_PREFIX} {command}"))
}

/// Parse `.test-gm <.command ...>`, preserving the exact GM command text.
pub fn parse_gm(text: &str) -> Result<Option<String>, String> {
    parse_prefixed(
        text,
        GM_COMMAND_PREFIX,
        valid_gm_command,
        "usage: .test-gm <.command [args...]>",
        "debug gm command must start with '.' (max 255 bytes, no control chars or local command namespaces)",
    )
}

fn parse_prefixed(
    text: &str,
    prefix_literal: &str,
    validate: fn(&str) -> bool,
    usage_error: &str,
    invalid_error: &str,
) -> Result<Option<String>, String> {
    let Some(prefix) = text.get(..prefix_literal.len()) else {
        return Ok(None);
    };
    if !prefix.eq_ignore_ascii_case(prefix_literal) {
        return Ok(None);
    }
    let rest = &text[prefix_literal.len()..];
    if rest.is_empty() {
        return Err(usage_error.into());
    }
    let Some(message) = rest.strip_prefix(' ') else {
        return Ok(None);
    };
    if !validate(message) {
        return Err(invalid_error.into());
    }
    Ok(Some(message.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_exact_ordinary_text_and_rejects_unsafe_or_empty_messages() {
        assert_eq!(parse(".test-say hi").unwrap(), Some("hi".into()));
        assert_eq!(
            parse(".test-say hi there").unwrap(),
            Some("hi there".into())
        );
        assert_eq!(parse(".TEST-SAY hi").unwrap(), Some("hi".into()));
        assert_eq!(format_command("hi").unwrap(), ".test-say hi");
        assert_eq!(parse("hello").unwrap(), None);
        assert_eq!(parse(".test-saying hi").unwrap(), None);

        assert!(parse(".test-say").is_err());
        assert!(parse(".test-say   ").is_err());
        assert!(parse(".test-say .gm on").is_err());
        assert!(parse(".test-say /say hi").is_err());
        assert!(parse(".test-say hi\0").is_err());
        assert!(parse(".test-say hi\nbye").is_err());
        assert!(parse(&format!(".test-say {}", "a".repeat(256))).is_err());
        assert_eq!(
            parse(&format!(".test-say {}", "a".repeat(255))).unwrap(),
            Some("a".repeat(255))
        );
    }

    #[test]
    fn parses_debug_gm_commands_and_rejects_local_or_malformed_inputs() {
        assert_eq!(
            parse_gm(".test-gm .levelup Twarrior 10").unwrap(),
            Some(".levelup Twarrior 10".into())
        );
        assert_eq!(
            parse_gm(".TEST-GM .gm on").unwrap(),
            Some(".gm on".into())
        );
        assert_eq!(
            format_gm_command(".levelup Twarrior 10").unwrap(),
            ".test-gm .levelup Twarrior 10"
        );
        assert_eq!(parse_gm(".test-say hi").unwrap(), None);
        assert_eq!(parse_gm("hello").unwrap(), None);

        assert!(parse_gm(".test-gm").is_err());
        assert!(parse_gm(".test-gm .").is_err());
        assert!(parse_gm(".test-gm .   ").is_err());
        assert!(parse_gm(".test-gm hi").is_err());
        assert!(parse_gm(".test-gm /say hi").is_err());
        assert!(parse_gm(".test-gm .bot on").is_err());
        assert!(parse_gm(".test-gm .log start").is_err());
        assert!(parse_gm(".test-gm .test-say hi").is_err());
        assert!(parse_gm(".test-gm .test-gm .gm on").is_err());
        assert!(parse_gm(".test-gm .gm on\0").is_err());
        assert!(parse_gm(&format!(".test-gm .{}", "a".repeat(255))).is_err());
    }
}
