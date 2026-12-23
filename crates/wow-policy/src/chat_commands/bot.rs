use wow_domain::{GroupRole, Mission, MissionId};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BotCommand {
    On,
    Off,
    Clear(Mission),
    Forget,
    Status,
    Help,
    Mission(Mission),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TerminalBotInput {
    Help,
    Command { character: String, text: String },
}

/// Split a terminal command into its target character and the ordinary
/// target-free command understood by the in-game command parser.
pub fn parse_terminal_input(text: &str) -> Result<Option<TerminalBotInput>, String> {
    let text = text.trim();
    let Some(prefix) = text.get(..4) else {
        return Ok(None);
    };
    if !prefix.eq_ignore_ascii_case(".bot")
        || text
            .as_bytes()
            .get(4)
            .is_some_and(|byte| !byte.is_ascii_whitespace())
    {
        return Ok(None);
    }

    let rest = text[4..].trim();
    if rest.eq_ignore_ascii_case("help") {
        return Ok(Some(TerminalBotInput::Help));
    }
    let Some((verb, after_verb)) = take_word(rest) else {
        return Err("usage: .bot <command> <character> [arguments]".into());
    };
    let Some((character, arguments)) = take_word(after_verb.trim_start()) else {
        return Err(format!("usage: .bot {verb} <character> [arguments]"));
    };
    let character = character.trim();
    if character.is_empty() {
        return Err(format!("usage: .bot {verb} <character> [arguments]"));
    }
    let arguments = arguments.trim_start();
    let command = if arguments.is_empty() {
        format!(".bot {verb}")
    } else {
        format!(".bot {verb} {arguments}")
    };
    Ok(Some(TerminalBotInput::Command {
        character: character.to_owned(),
        text: command,
    }))
}

fn take_word(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start();
    if text.is_empty() {
        return None;
    }
    match text.find(char::is_whitespace) {
        Some(index) => Some((&text[..index], &text[index..])),
        None => Some((text, "")),
    }
}

pub const BOT_HELP_LINES: &[&str] = &[
    ".bot quest | .bot gather \"resource\" | .bot grind [\"creature\"] (current observed target if omitted) | .bot pvp bg | .bot goal \"text\"",
    ".bot party [auto|tank|healer|melee|ranged|support] | .bot raid [auto|tank|healer|melee|ranged|support]",
    ".bot auto (default questing with chat) | .bot on | .bot off | .bot clear | .bot forget | .bot status | .bot help",
    ".bot craft <recipe-spell-id> (one craft)",
    ".bot profession-level <recipe-spell-id> <target-rank> <max-crafts> [--materials-copper <budget>] (max 100)",
];

pub const HELP_LINES: &[&str] = &[
    BOT_HELP_LINES[0],
    BOT_HELP_LINES[1],
    BOT_HELP_LINES[2],
    BOT_HELP_LINES[3],
    BOT_HELP_LINES[4],
    ".log start [label] | .log mark [label] | .log status | .log stop | .log help",
    ".log start records packet metadata and limited bodies plus movement positions until .log stop",
];

pub fn parse(text: &str, mission_id: MissionId) -> Result<Option<BotCommand>, String> {
    let trimmed = text.trim();
    if !trimmed.to_ascii_lowercase().starts_with(".bot") {
        return Ok(None);
    }
    let rest = trimmed.get(4..).unwrap_or("").trim();
    if rest.eq_ignore_ascii_case("auto") {
        return Ok(Some(BotCommand::Mission(Mission::autonomous(mission_id))));
    }
    if rest.eq_ignore_ascii_case("on") {
        return Ok(Some(BotCommand::On));
    }
    if rest.eq_ignore_ascii_case("off") {
        return Ok(Some(BotCommand::Off));
    }
    if rest.eq_ignore_ascii_case("clear") {
        return Ok(Some(BotCommand::Clear(Mission {
            id: mission_id,
            ..Mission::idle()
        })));
    }
    if rest.eq_ignore_ascii_case("forget") {
        return Ok(Some(BotCommand::Forget));
    }
    if rest.eq_ignore_ascii_case("status") {
        return Ok(Some(BotCommand::Status));
    }
    if rest.eq_ignore_ascii_case("help") {
        return Ok(Some(BotCommand::Help));
    }
    if rest.eq_ignore_ascii_case("quest") {
        return Ok(Some(BotCommand::Mission(Mission::quest(mission_id))));
    }
    if rest.eq_ignore_ascii_case("pvp bg") {
        return Ok(Some(BotCommand::Mission(Mission::battleground(mission_id))));
    }
    if let Some(arg) = command_arg(rest, "gather") {
        return Ok(Some(BotCommand::Mission(Mission::gather(mission_id, arg))));
    }
    if let Some((verb, arg)) = take_word(rest)
        && verb.eq_ignore_ascii_case("craft")
    {
        const USAGE: &str =
            "usage: .bot craft <recipe-spell-id> [--materials-copper <budget>] (one craft)";
        let mut arguments = arg.split_whitespace();
        let recipe = arguments
            .next()
            .and_then(|value| value.parse::<u32>().ok())
            .filter(|id| *id != 0)
            .ok_or(USAGE)?;
        let budget = material_budget(arguments, USAGE)?;
        if crate::gathering::crafting::craft_recipe(recipe).is_none() {
            return Err("recipe is not in the reviewed profession catalog".into());
        }
        return Ok(Some(BotCommand::Mission(
            Mission::craft(mission_id, recipe).with_material_budget(budget),
        )));
    }
    if let Some((verb, arg)) = take_word(rest)
        && (verb.eq_ignore_ascii_case("profession-level")
            || verb.eq_ignore_ascii_case("levelcraft"))
    {
        let usage = "usage: .bot profession-level <recipe-spell-id> <target-rank 1-450> <max-crafts 1-100> [--materials-copper <budget>]";
        let mut args = arg.split_whitespace();
        let recipe = args
            .next()
            .and_then(|n| n.parse::<u32>().ok())
            .ok_or(usage)?;
        let target_rank = args
            .next()
            .and_then(|n| n.parse::<u16>().ok())
            .ok_or(usage)?;
        let max_crafts = args
            .next()
            .and_then(|n| n.parse::<u16>().ok())
            .ok_or(usage)?;
        let budget = material_budget(args, usage)?;
        if !wow_domain::missions::valid_profession_level_bounds(target_rank, max_crafts) {
            return Err(usage.into());
        }
        if crate::gathering::crafting::craft_recipe(recipe).is_none() {
            return Err("recipe is not in the reviewed profession catalog".into());
        }
        return Ok(Some(BotCommand::Mission(
            Mission::profession_level(mission_id, recipe, target_rank, max_crafts)
                .with_material_budget(budget),
        )));
    }
    if rest.eq_ignore_ascii_case("grind") {
        return Ok(Some(BotCommand::Mission(Mission::grind(mission_id, ""))));
    }
    if let Some(arg) = command_arg(rest, "grind") {
        return Ok(Some(BotCommand::Mission(Mission::grind(mission_id, arg))));
    }
    if let Some(arg) = command_arg(rest, "goal") {
        return Ok(Some(BotCommand::Mission(Mission::goal(mission_id, arg))));
    }
    if rest.eq_ignore_ascii_case("party") || rest.eq_ignore_ascii_case("party auto") {
        return role_mission(mission_id, "auto", false).map(|m| Some(BotCommand::Mission(m)));
    }
    if let Some(arg) = command_arg(rest, "party") {
        return role_mission(mission_id, arg, false).map(|m| Some(BotCommand::Mission(m)));
    }
    if rest.eq_ignore_ascii_case("raid") || rest.eq_ignore_ascii_case("raid auto") {
        return role_mission(mission_id, "auto", true).map(|m| Some(BotCommand::Mission(m)));
    }
    if let Some(arg) = command_arg(rest, "raid") {
        return role_mission(mission_id, arg, true).map(|m| Some(BotCommand::Mission(m)));
    }
    Ok(None)
}

fn material_budget<'a>(
    mut args: impl Iterator<Item = &'a str>,
    usage: &'static str,
) -> Result<u64, String> {
    match (args.next(), args.next(), args.next()) {
        (None, None, None) => Ok(0),
        (Some("--materials-copper"), Some(value), None) => {
            value.parse::<u64>().map_err(|_| usage.into())
        }
        _ => Err(usage.into()),
    }
}

fn command_arg<'a>(rest: &'a str, command: &str) -> Option<&'a str> {
    let split = rest.find(char::is_whitespace)?;
    let head = &rest[..split];
    let tail = rest[split..].trim_start();
    if !head.eq_ignore_ascii_case(command) {
        return None;
    }
    let value = tail.trim().trim_matches('"').trim();
    (!value.is_empty()).then_some(value)
}

fn parse_role(value: &str) -> Result<GroupRole, String> {
    match value.to_ascii_lowercase().as_str() {
        "auto" => Ok(GroupRole::Auto),
        "tank" => Ok(GroupRole::Tank),
        "healer" | "heal" => Ok(GroupRole::Healer),
        "melee" => Ok(GroupRole::Melee),
        "ranged" => Ok(GroupRole::Ranged),
        "support" => Ok(GroupRole::Support),
        _ => Err(format!("unsupported group role: {value}")),
    }
}
fn role_mission(id: MissionId, value: &str, raid: bool) -> Result<Mission, String> {
    let role = parse_role(value)?;
    let intent = if raid {
        wow_domain::MissionIntent::Raid { role }
    } else {
        wow_domain::MissionIntent::Party { role }
    };
    Ok(Mission {
        id,
        intent,
        permissions: wow_domain::PermissionSet::MOVE
            | wow_domain::PermissionSet::COMBAT
            | wow_domain::PermissionSet::GROUP
            | wow_domain::PermissionSet::LOOT
            | wow_domain::PermissionSet::MAINTENANCE,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::MissionIntent;

    #[test]
    fn auto_selects_the_unattended_default_in_chat_and_terminal() {
        let id = MissionId(42);
        let mut expected = Mission::quest(id);
        expected.permissions.insert(wow_domain::PermissionSet::CHAT);
        let expected = Some(BotCommand::Mission(expected));
        assert_eq!(parse(" .BOT Auto ", id).unwrap(), expected);
        let Some(TerminalBotInput::Command { character, text }) =
            parse_terminal_input(".bot auto Example").unwrap()
        else {
            panic!("terminal command expected");
        };
        assert_eq!(character, "Example");
        assert_eq!(parse(&text, id).unwrap(), expected);
        assert_eq!(parse(".bot on", id).unwrap(), Some(BotCommand::On));
        assert_eq!(
            parse(".bot quest", id).unwrap(),
            Some(BotCommand::Mission(Mission::quest(id)))
        );
        assert_eq!(parse(".bot auto extra", id).unwrap(), None);
        assert!(HELP_LINES.iter().any(|line| line.contains(".bot auto")));
    }

    #[test]
    fn pvp_bg_and_auto_group_commands_create_expected_missions() {
        let BotCommand::Mission(pvp) = parse(".bot pvp bg", MissionId(9)).unwrap().unwrap() else {
            panic!("mission expected");
        };
        assert_eq!(
            pvp.intent,
            MissionIntent::Battleground { battleground: None }
        );
        let BotCommand::Mission(party) = parse(".bot party", MissionId(10)).unwrap().unwrap()
        else {
            panic!("mission expected");
        };
        assert_eq!(
            party.intent,
            MissionIntent::Party {
                role: GroupRole::Auto
            }
        );
    }

    #[test]
    fn crafting_is_a_single_reviewed_recipe_not_a_raw_spell_or_batch() {
        let Some(BotCommand::Mission(mission)) = parse(".bot craft 2330", MissionId(22)).unwrap()
        else {
            panic!("expected typed craft");
        };
        assert_eq!(mission, Mission::craft(MissionId(22), 2330));
        let Some(BotCommand::Mission(materials)) =
            parse(".bot craft 2330 --materials-copper 30", MissionId(22)).unwrap()
        else {
            panic!("expected budgeted craft");
        };
        assert_eq!(
            materials,
            Mission::craft(MissionId(22), 2330).with_material_budget(30)
        );
        for invalid in [
            ".bot craft",
            ".bot craft 0",
            ".bot craft 2330 2",
            ".bot craft 2330 --materials-copper",
            ".bot craft 2330 --materials-copper -1",
            ".bot craft 2330 --materials-copper 30 2",
            ".bot craft 99999999",
        ] {
            assert!(parse(invalid, MissionId(23)).is_err(), "{invalid}");
        }
    }

    #[test]
    fn profession_level_chat_requires_a_reviewed_recipe_and_two_explicit_bounds() {
        for verb in ["profession-level", "levelcraft"] {
            let command = format!(".bot {verb} 2330 115 12");
            assert_eq!(
                parse(&command, MissionId(23)).unwrap(),
                Some(BotCommand::Mission(Mission::profession_level(
                    MissionId(23),
                    2330,
                    115,
                    12
                )))
            );
        }
        for invalid in [
            ".bot profession-level",
            ".bot profession-level 2330 115",
            ".bot levelcraft 2330 0 1",
            ".bot levelcraft 2330 451 1",
            ".bot levelcraft 2330 115 0",
            ".bot levelcraft 2330 115 101",
            ".bot levelcraft 13262 115 12",
            ".bot levelcraft 2330 115 12 extra",
        ] {
            assert!(parse(invalid, MissionId(23)).is_err(), "{invalid}");
        }
    }

    #[test]
    fn clear_creates_idle_mission_with_fresh_revision_id() {
        let BotCommand::Clear(mission) = parse(".bot clear", MissionId(11)).unwrap().unwrap()
        else {
            panic!("clear command expected");
        };
        assert_eq!(mission.id, MissionId(11));
        assert_eq!(mission.intent, MissionIntent::Idle);
    }

    #[test]
    fn forget_requires_exact_local_command() {
        assert_eq!(
            parse(".bot forget", MissionId(12)).unwrap(),
            Some(BotCommand::Forget)
        );
        assert!(parse(".bot forget all", MissionId(12)).unwrap().is_none());
    }
}
