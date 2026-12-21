//! Shared in-game command grammar, also used by local diagnostics.
pub mod bot;
pub mod log;

use wow_domain::MissionId;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LocalCommand {
    Bot(bot::BotCommand),
    Log(log::LogCommand),
}

pub fn parse(text: &str, mission_id: MissionId) -> Result<Option<LocalCommand>, String> {
    if let Some(command) = log::parse(text) {
        return Ok(Some(LocalCommand::Log(command)));
    }
    Ok(bot::parse(text, mission_id)?.map(LocalCommand::Bot))
}
