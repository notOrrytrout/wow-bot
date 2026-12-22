//! Shared in-game command grammar, also used by local diagnostics.
pub mod bot;
#[cfg(debug_assertions)]
pub mod debug_chat;
pub mod log;

use wow_domain::MissionId;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LocalCommand {
    Bot(bot::BotCommand),
    Log(log::LogCommand),
    #[cfg(debug_assertions)]
    DebugSay(String),
    #[cfg(debug_assertions)]
    DebugGm(String),
}

pub fn parse(text: &str, mission_id: MissionId) -> Result<Option<LocalCommand>, String> {
    #[cfg(debug_assertions)]
    if let Some(command) = debug_chat::parse_gm(text)? {
        return Ok(Some(LocalCommand::DebugGm(command)));
    }
    #[cfg(debug_assertions)]
    if let Some(text) = debug_chat::parse(text)? {
        return Ok(Some(LocalCommand::DebugSay(text)));
    }
    if let Some(command) = log::parse(text) {
        return Ok(Some(LocalCommand::Log(command)));
    }
    Ok(bot::parse(text, mission_id)?.map(LocalCommand::Bot))
}
