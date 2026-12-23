#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChatFamily {
    Say,
    Yell,
    Party,
    Raid,
    Guild,
    Whisper,
    Emote,
    RaidWarning,
    Battleground,
    Other,
}
impl ChatFamily {
    pub fn supports_local_commands(self) -> bool {
        !matches!(self, Self::Other)
    }
}
pub fn is_local_namespace(text: &str) -> bool {
    let t = text.trim_start().to_ascii_lowercase();
    wow_policy::chat_commands::bot::is_namespace(text) || t.starts_with(".log ") || t == ".log"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bot_namespace_uses_the_shared_exact_token_boundary() {
        assert!(is_local_namespace(" .BoT "));
        assert!(is_local_namespace(".BOT	status"));
        assert!(!is_local_namespace(".botstatus"));
        assert!(!is_local_namespace(".botanywhere"));
        assert!(!is_local_namespace(".tele stormwind"));
    }
}
