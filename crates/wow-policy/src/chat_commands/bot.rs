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

/// A single grammar table drives verb dispatch and both help surfaces. The
/// canonical argument suffix is shared by usage errors, in-game help and the
/// terminal view; aliases are input compatibility, not separate actions.
macro_rules! bot_commands {
    ($(
        $first:ident => ($first_name:literal, $first_args:literal, $first_hint:literal, $first_target:literal, [$($first_alias:literal),*])
        $(, $rest:ident => ($rest_name:literal, $rest_args:literal, $rest_hint:literal, $rest_target:literal, [$($rest_alias:literal),*]))*;
    )*) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        enum BotVerb { $($first, $($rest,)*)* }

        const COMMANDS: &[BotSyntax] = &[
            $(
                BotSyntax { verb: BotVerb::$first, name: $first_name, args: $first_args, target: $first_target, aliases: &[$($first_alias),*] },
                $(BotSyntax { verb: BotVerb::$rest, name: $rest_name, args: $rest_args, target: $rest_target, aliases: &[$($rest_alias),*] },)*
            )*
        ];

        pub const BOT_HELP_LINES: &[&str] = &[
            $(concat!(".bot ", $first_name, $first_args, $first_hint $(, " | .bot ", $rest_name, $rest_args, $rest_hint)*),)*
        ];
        pub const TERMINAL_BOT_HELP_LINES: &[&str] = &[
            $(concat!(".bot ", $first_name, $first_target, $first_args, $first_hint $(, " | .bot ", $rest_name, $rest_target, $rest_args, $rest_hint)*),)*
        ];
        pub const HELP_LINES: &[&str] = &[
            $(concat!(".bot ", $first_name, $first_args, $first_hint $(, " | .bot ", $rest_name, $rest_args, $rest_hint)*),)*
            ".log start [label] | .log mark [label] | .log status | .log stop | .log help",
            ".log start records packet metadata and limited bodies plus movement positions until .log stop",
        ];
    }
}

struct BotSyntax {
    verb: BotVerb,
    name: &'static str,
    args: &'static str,
    target: &'static str,
    aliases: &'static [&'static str],
}

bot_commands! {
    Quest => ("quest", "", " (mission commands auto-enable)", " <character>", []),
    Gather => ("gather", " <resource>", "", " <character>", []),
    Grind => ("grind", " [creature]", " (current observed target if omitted)", " <character>", []),
    Goal => ("goal", " <text>", "", " <character>", []);
    Pvp => ("pvp", " bg", "", " <character>", []),
    Party => ("party", " [auto|tank|healer|melee|ranged|support]", "", " <character>", []),
    Raid => ("raid", " [auto|tank|healer|melee|ranged|support]", " (heal = healer)", " <character>", []);
    Auto => ("auto", "", " (default questing with chat)", " <character>", []),
    On => ("on", "", " (resume control, keep mission)", " <character>", []),
    Off => ("off", "", " (disable control, keep mission)", " <character>", []),
    Clear => ("clear", "", "", " <character>", []),
    Forget => ("forget", "", " (debug enabled only)", " <character>", []),
    Status => ("status", "", "", " <character>", []),
    Help => ("help", "", "", "", []);
    Craft => ("craft", " <recipe-spell-id> [--materials-copper <budget>]", " (one craft)", " <character>", []);
    ProfessionLevel => ("profession-level", " <recipe-spell-id> <target-rank 1-450> <max-crafts 1-100> [--materials-copper <budget>]", " (alias: levelcraft)", " <character>", ["levelcraft"]);
}

impl BotSyntax {
    fn usage(&self, terminal: bool) -> String {
        format!(
            "usage: .bot {}{}{}",
            self.name,
            if terminal { self.target } else { "" },
            self.args
        )
    }
}

fn command_syntax(verb: &str) -> Option<&'static BotSyntax> {
    COMMANDS.iter().find(|spec| {
        spec.name.eq_ignore_ascii_case(verb)
            || spec
                .aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(verb))
    })
}

/// Exact command namespace boundary: accidental concatenations like
/// ".boton" are not commands, and case/normal whitespace are accepted.
fn namespace_rest(text: &str) -> Option<&str> {
    let (prefix, rest) = take_word(text)?;
    prefix.eq_ignore_ascii_case(".bot").then_some(rest.trim())
}

pub fn is_namespace(text: &str) -> bool {
    namespace_rest(text).is_some()
}

/// Split a terminal command into its target character and the ordinary
/// target-free command understood by the in-game command parser.
pub fn parse_terminal_input(text: &str) -> Result<Option<TerminalBotInput>, String> {
    let Some(rest) = namespace_rest(text) else {
        return Ok(None);
    };
    let Some((verb, after_verb)) = take_word(rest) else {
        return Ok(Some(TerminalBotInput::Help));
    };
    let spec = command_syntax(verb);
    if spec.is_some_and(|spec| spec.verb == BotVerb::Help) && after_verb.trim().is_empty() {
        return Ok(Some(TerminalBotInput::Help));
    }
    let Some((character, arguments)) = take_word(after_verb) else {
        return Err(spec.map_or_else(
            || "usage: .bot <verb> <character> [arguments]".into(),
            |spec| spec.usage(true),
        ));
    };
    let arguments = arguments.trim_start();
    let verb = spec.map_or(verb, |spec| spec.name);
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

/// Free-form arguments may be an unquoted whole tail or a fully quoted whole
/// tail. Do not silently trim mismatched quotes or accept a quoted name plus
/// trailing junk. Preserve balanced literal quotes inside unquoted text.
fn text_argument<'a>(text: &'a str, usage: &str) -> Result<&'a str, String> {
    let text = text.trim();
    let value = if let Some(inner) = text.strip_prefix('"') {
        let Some(inner) = inner.strip_suffix('"') else {
            return Err(usage.into());
        };
        if inner.contains('"') {
            return Err(usage.into());
        }
        inner.trim()
    } else {
        if text.chars().filter(|&character| character == '"').count() % 2 != 0 {
            return Err(usage.into());
        }
        text
    };
    if value.is_empty() {
        return Err(usage.into());
    }
    Ok(value)
}

pub fn parse(text: &str, mission_id: MissionId) -> Result<Option<BotCommand>, String> {
    let Some(rest) = namespace_rest(text) else {
        return Ok(None);
    };
    let Some((verb, arguments)) = take_word(rest) else {
        return Ok(Some(BotCommand::Help));
    };
    let Some(spec) = command_syntax(verb) else {
        return Ok(None);
    };
    let arguments = arguments.trim();
    let usage = spec.usage(false);

    use BotVerb::*;
    let command = match spec.verb {
        Auto | On | Off | Clear | Forget | Status | Help | Quest => {
            if !arguments.is_empty() {
                return Err(usage);
            }
            match spec.verb {
                Auto => BotCommand::Mission(Mission::autonomous(mission_id)),
                On => BotCommand::On,
                Off => BotCommand::Off,
                Clear => BotCommand::Clear(Mission {
                    id: mission_id,
                    ..Mission::idle()
                }),
                Forget => BotCommand::Forget,
                Status => BotCommand::Status,
                Help => BotCommand::Help,
                Quest => BotCommand::Mission(Mission::quest(mission_id)),
                _ => unreachable!(),
            }
        }
        Pvp => {
            if !arguments.eq_ignore_ascii_case("bg") {
                return Err(usage);
            }
            BotCommand::Mission(Mission::battleground(mission_id))
        }
        Gather => BotCommand::Mission(Mission::gather(
            mission_id,
            text_argument(arguments, &usage)?,
        )),
        Grind => {
            let creature = if arguments.is_empty() {
                ""
            } else {
                text_argument(arguments, &usage)?
            };
            BotCommand::Mission(Mission::grind(mission_id, creature))
        }
        Goal => BotCommand::Mission(Mission::goal(mission_id, text_argument(arguments, &usage)?)),
        Party | Raid => {
            let value = if arguments.is_empty() {
                "auto"
            } else {
                text_argument(arguments, &usage)?
            };
            BotCommand::Mission(
                role_mission(mission_id, value, spec.verb == Raid).map_err(|_| usage)?,
            )
        }
        Craft => {
            let mut args = arguments.split_whitespace();
            let recipe = args
                .next()
                .and_then(|value| value.parse::<u32>().ok())
                .filter(|id| *id != 0)
                .ok_or_else(|| usage.clone())?;
            let budget = material_budget(args, &usage)?;
            if crate::gathering::crafting::craft_recipe(recipe).is_none() {
                return Err("recipe is not in the reviewed profession catalog".into());
            }
            BotCommand::Mission(Mission::craft(mission_id, recipe).with_material_budget(budget))
        }
        ProfessionLevel => {
            let mut args = arguments.split_whitespace();
            let recipe = args
                .next()
                .and_then(|value| value.parse::<u32>().ok())
                .ok_or_else(|| usage.clone())?;
            let target_rank = args
                .next()
                .and_then(|value| value.parse::<u16>().ok())
                .ok_or_else(|| usage.clone())?;
            let max_crafts = args
                .next()
                .and_then(|value| value.parse::<u16>().ok())
                .ok_or_else(|| usage.clone())?;
            let budget = material_budget(args, &usage)?;
            if !wow_domain::missions::valid_profession_level_bounds(target_rank, max_crafts) {
                return Err(usage);
            }
            if crate::gathering::crafting::craft_recipe(recipe).is_none() {
                return Err("recipe is not in the reviewed profession catalog".into());
            }
            BotCommand::Mission(
                Mission::profession_level(mission_id, recipe, target_rank, max_crafts)
                    .with_material_budget(budget),
            )
        }
    };
    Ok(Some(command))
}

fn material_budget<'a>(
    mut args: impl Iterator<Item = &'a str>,
    usage: &str,
) -> Result<u64, String> {
    match (args.next(), args.next(), args.next()) {
        (None, None, None) => Ok(0),
        (Some("--materials-copper"), Some(value), None) => {
            value.parse::<u64>().map_err(|_| usage.into())
        }
        _ => Err(usage.into()),
    }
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
    fn exact_namespace_and_bare_help_are_consistent() {
        let id = MissionId(9);
        for text in [".bot", " .BOT ", ".Bot help", ".bot\thelp"] {
            assert_eq!(parse(text, id).unwrap(), Some(BotCommand::Help), "{text}");
            assert_eq!(
                parse_terminal_input(text).unwrap(),
                Some(TerminalBotInput::Help),
                "{text}"
            );
        }
        for text in [
            ".botstatus",
            ".boton",
            ".botquest",
            ".botanywhere",
            ".tele stormwind",
            "hello",
        ] {
            assert!(!is_namespace(text), "{text}");
            assert_eq!(parse(text, id).unwrap(), None, "{text}");
            assert_eq!(parse_terminal_input(text).unwrap(), None, "{text}");
        }
        assert!(is_namespace(".BOT\tstatus"));
        assert_eq!(parse(".BOT\tstatus", id).unwrap(), Some(BotCommand::Status));
        assert_eq!(parse(".bot unknown", id).unwrap(), None);
    }

    #[test]
    fn legitimate_chat_and_terminal_aliases_and_whitespace_have_equal_missions() {
        let id = MissionId(10);
        for (chat, terminal) in [
            (".bot quest", ".BOT QUEST Example"),
            (".bot pvp bg", ".bot   PVP Example   BG"),
            (
                ".bot gather Copper Vein",
                ".bot gather Example \"Copper Vein\"",
            ),
            (".bot grind", ".bot grind Example"),
            (
                ".bot grind \"Forest Elephant\"",
                ".bot grind Example Forest Elephant",
            ),
            (
                ".bot goal Visit the Inn",
                ".bot goal Example \"Visit the Inn\"",
            ),
            (
                ".bot craft 2330 --materials-copper 30",
                ".bot craft Example 2330 --materials-copper 30",
            ),
            (
                ".bot profession-level 2330 115 12",
                ".BOT levelcraft Example 2330 115 12",
            ),
            (".bot party healer", ".bot party Example Heal"),
            (".bot raid auto", ".bot raid Example"),
        ] {
            let Some(TerminalBotInput::Command { character, text }) =
                parse_terminal_input(terminal).unwrap()
            else {
                panic!("expected terminal command: {terminal}");
            };
            assert_eq!(character, "Example");
            assert_eq!(parse(&text, id), parse(chat, id), "{terminal}");
        }
        assert_eq!(parse(".bot   pVp    Bg", id), parse(".bot pvp bg", id),);
    }

    #[test]
    fn required_or_quoted_text_errors_never_fall_through_to_another_action() {
        let id = MissionId(11);
        for text in [
            ".bot auto extra",
            ".bot forget all",
            ".bot status junk",
            ".bot quest extra",
            ".bot gather",
            ".bot goal",
            ".bot gather \"\"",
            ".bot grind \"\"",
            ".bot grind \"Elephant",
            ".bot goal \"x\" junk",
            ".bot raid \"healer",
            ".bot party healer extra",
            ".bot pvp",
            ".bot pvp bg extra",
        ] {
            let error = parse(text, id).expect_err(text);
            assert!(error.starts_with("usage: .bot "), "{text}: {error}");
        }
        let Some(BotCommand::Mission(mission)) =
            parse(".bot goal visit the \"Lion's Pride Inn\"", id).unwrap()
        else {
            panic!("expected goal");
        };
        assert_eq!(
            mission.intent,
            MissionIntent::Goal {
                text: "visit the \"Lion's Pride Inn\"".into()
            }
        );
    }

    #[test]
    fn help_catalog_matches_actual_grammar_in_both_surfaces() {
        let chat = BOT_HELP_LINES.join("\n");
        let terminal = TERMINAL_BOT_HELP_LINES.join("\n");
        for spec in COMMANDS {
            assert!(chat.contains(&format!(".bot {}{}", spec.name, spec.args)));
            assert!(terminal.contains(&format!(".bot {}{}{}", spec.name, spec.target, spec.args)));
        }
        assert!(chat.contains(".bot craft <recipe-spell-id> [--materials-copper <budget>]"));
        assert!(chat.contains("alias: levelcraft"));
        assert!(chat.contains("heal = healer"));
        assert!(chat.contains("mission commands auto-enable"));
        assert!(chat.contains(".bot on (resume control, keep mission)"));
        assert!(chat.contains(".bot off (disable control, keep mission)"));
        assert!(BOT_HELP_LINES.iter().all(|line| line.len() <= 240));
        assert!(terminal.contains(".bot pvp <character> bg"));
        assert!(terminal.contains(".bot help"));
        assert!(!terminal.contains(".bot help <character>"));
        assert!(HELP_LINES.starts_with(BOT_HELP_LINES));
        assert!(HELP_LINES.iter().any(|line| line.starts_with(".log start")));
    }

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
        assert!(parse(".bot auto extra", id).is_err());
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
        assert!(parse(".bot forget all", MissionId(12)).is_err());
    }
}
