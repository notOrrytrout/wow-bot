use crate::framing::ClientFrame;
use wow_domain::EntityId;

const SMSG_MESSAGECHAT: u32 = 0x0096;
const CMSG_MESSAGECHAT: u32 = 0x0095;
const MAX_TEXT_BYTES: usize = 255; // Stock WorldSession::HandleMessagechatOpcode.
const ORDINARY_CHAT_TAGS: u8 = 0x01 | 0x02; // AFK/DND only, not GM/DEV.
const SAY: u8 = 1;
const PARTY: u8 = 2;
const RAID: u8 = 3;
const PARTY_LEADER: u8 = 51;
const RAID_LEADER: u8 = 39;

/// Stock player /say, /party, and /raid messages use the default
/// ChatHandler::BuildChatPacket layout, without a sender name or packed GUID.
pub(super) fn decode_player_chat(
    opcode: u32,
    body: &[u8],
    player: EntityId,
) -> Option<(EntityId, u8, &str)> {
    if opcode != SMSG_MESSAGECHAT || !is_player(player.0) {
        return None;
    }
    let wire_channel = *body.first()?;
    let channel = match wire_channel {
        SAY => SAY,
        PARTY | PARTY_LEADER => PARTY,
        RAID | RAID_LEADER => RAID,
        _ => return None,
    };
    let language = u32::from_le_bytes(body.get(1..5)?.try_into().ok()?);
    // LANG_UNIVERSAL may appear on legitimate server-relayed group chat.
    // Unknown and addon languages are not eligible.
    if !matches!(language, 0..=3 | 6..=14 | 33 | 35..=38) {
        return None;
    }
    let sender = EntityId(u64::from_le_bytes(body.get(5..13)?.try_into().ok()?));
    if !is_player(sender.0) || sender == player || body.get(13..17)? != [0; 4] {
        return None;
    }
    let receiver = u64::from_le_bytes(body.get(17..25)?.try_into().ok()?);
    // Player::Say passes the speaker also as the receiver; group broadcasts
    // use an empty receiver. No private-message variants share this path.
    if receiver != if channel == SAY { sender.0 } else { 0 } {
        return None;
    }
    let length = u32::from_le_bytes(body.get(25..29)?.try_into().ok()?) as usize;
    if !(2..=MAX_TEXT_BYTES + 1).contains(&length) || body.len() != 29 + length + 1 {
        return None;
    }
    let (tag, message) = body.get(29..)?.split_last()?;
    if tag & !ORDINARY_CHAT_TAGS != 0 {
        return None;
    }
    let text = std::str::from_utf8(message.strip_suffix(&[0])?).ok()?;
    if text.trim().is_empty() || text.chars().any(char::is_control) {
        return None;
    }
    Some((sender, channel, text))
}

pub(super) fn encode_fixed_reply(channel: u32, text: &str, race: u8) -> Option<ClientFrame> {
    if !wow_policy::dialogue::social::is_fixed_reply(channel, text) {
        return None;
    }
    encode_chat_frame(channel, text, race)
}

#[cfg(debug_assertions)]
pub(super) fn encode_debug_say(text: &str, race: u8) -> Option<ClientFrame> {
    if !wow_policy::chat_commands::debug_chat::valid_text(text) {
        return None;
    }
    encode_chat_frame(u32::from(SAY), text, race)
}

#[cfg(debug_assertions)]
pub(super) fn encode_debug_gm(command: &str, race: u8) -> Option<ClientFrame> {
    if !wow_policy::chat_commands::debug_chat::valid_gm_command(command) {
        return None;
    }
    encode_chat_frame(u32::from(SAY), command, race)
}

fn encode_chat_frame(channel: u32, text: &str, race: u8) -> Option<ClientFrame> {
    let language: u32 = match race {
        1 | 3 | 4 | 7 | 11 => 7, // Alliance: LANG_COMMON.
        2 | 5 | 6 | 8 | 10 => 1, // Horde: LANG_ORCISH.
        _ => return None,
    };
    let mut body = Vec::with_capacity(9 + text.len());
    body.extend_from_slice(&channel.to_le_bytes());
    body.extend_from_slice(&language.to_le_bytes());
    body.extend_from_slice(text.as_bytes());
    body.push(0);
    Some(ClientFrame {
        opcode: CMSG_MESSAGECHAT,
        body,
    })
}

#[cfg(debug_assertions)]
pub(super) fn matches_say_echo(opcode: u32, body: &[u8], player: EntityId, text: &str) -> bool {
    let guid = player.0.to_le_bytes();
    opcode == SMSG_MESSAGECHAT
        && body.first() == Some(&(SAY as u8))
        && body.get(5..13) == Some(guid.as_slice())
        && body.get(17..25) == Some(guid.as_slice())
        && body.get(25..29) == Some(((text.len() + 1) as u32).to_le_bytes().as_slice())
        && body.len() == 31 + text.len()
        && body[29..].starts_with(text.as_bytes())
        && body[29 + text.len()] == 0
}

fn is_player(guid: u64) -> bool {
    guid >> 48 == 0 && guid as u32 != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn player_chat(channel: u8, language: u32, sender: u64, message: &[u8], tag: u8) -> Vec<u8> {
        let receiver = if channel == SAY { sender } else { 0 };
        let mut body = vec![channel];
        body.extend_from_slice(&language.to_le_bytes());
        body.extend_from_slice(&sender.to_le_bytes());
        body.extend_from_slice(&0_u32.to_le_bytes());
        body.extend_from_slice(&receiver.to_le_bytes());
        body.extend_from_slice(&((message.len() + 1) as u32).to_le_bytes());
        body.extend_from_slice(message);
        body.extend_from_slice(&[0, tag]);
        body
    }

    #[test]
    fn stock_player_chat_families_normalize_leaders_and_allow_group_universal_language() {
        let player = EntityId(7);
        for (wire, channel) in [(1, 1), (2, 2), (51, 2), (3, 3), (39, 3)] {
            let packet = player_chat(wire, if wire == SAY { 7 } else { 0 }, 9, b"hi Bot", 1);
            assert_eq!(
                decode_player_chat(SMSG_MESSAGECHAT, &packet, player),
                Some((EntityId(9), channel, "hi Bot"))
            );
        }
    }

    #[test]
    fn excluded_channel_sender_and_tag_variants_never_produce_observations() {
        let cases = [
            (SMSG_MESSAGECHAT, player_chat(7, 7, 9, b"hi Bot", 0)), // whisper
            (SMSG_MESSAGECHAT, player_chat(0, 0, 9, b"hi Bot", 0)), // system
            (SMSG_MESSAGECHAT, player_chat(12, 0, 9, b"hi Bot", 0)), // NPC say
            (
                SMSG_MESSAGECHAT,
                player_chat(PARTY, u32::MAX, 9, b"hi Bot", 0),
            ), // addon
            (SMSG_MESSAGECHAT, player_chat(PARTY, 7, 7, b"hi Bot", 0)), // self
            (SMSG_MESSAGECHAT, player_chat(PARTY, 7, 0, b"hi Bot", 0)), // missing sender
            (
                SMSG_MESSAGECHAT,
                player_chat(PARTY, 7, 0xF130_0000_0000_0009, b"hi Bot", 0),
            ),
            (SMSG_MESSAGECHAT, player_chat(PARTY, 7, 9, b"hi Bot", 4)), // GM tag
            (0x03B3, player_chat(PARTY, 7, 9, b"hi Bot", 0)),           // GM opcode
            (SMSG_MESSAGECHAT, player_chat(PARTY, 7, 9, b"hi\0Bot", 0)),
            (SMSG_MESSAGECHAT, player_chat(PARTY, 7, 9, &[0xFF], 0)),
            (SMSG_MESSAGECHAT, player_chat(PARTY, 7, 9, &[b'a'; 256], 0)),
        ];
        for (opcode, body) in cases {
            assert!(decode_player_chat(opcode, &body, EntityId(7)).is_none());
        }
        let mut malformed = player_chat(PARTY, 7, 9, b"hi Bot", 0);
        for truncated in 0..malformed.len() {
            assert!(
                decode_player_chat(SMSG_MESSAGECHAT, &malformed[..truncated], EntityId(7))
                    .is_none()
            );
        }
        malformed[17] = 9; // A non-empty group receiver is not the stock layout.
        assert!(decode_player_chat(SMSG_MESSAGECHAT, &malformed, EntityId(7)).is_none());
    }

    #[test]
    fn fixed_replies_encode_normal_chat_using_the_selected_characters_language() {
        let common = encode_fixed_reply(2, "no problem!", 3).unwrap();
        assert_eq!(common.opcode, 0x0095);
        assert_eq!(common.body, b"\x02\0\0\0\x07\0\0\0no problem!\0");
        let orcish = encode_fixed_reply(3, "You are welcome.", 10).unwrap();
        assert_eq!(orcish.body, b"\x03\0\0\0\x01\0\0\0You are welcome.\0");
        assert!(encode_fixed_reply(51, "hey", 3).is_none());
        assert!(encode_fixed_reply(7, "hey", 3).is_none());
        assert!(encode_fixed_reply(1, "hey", 0).is_none());
        assert!(encode_fixed_reply(1, ".gm on", 3).is_none());
        assert!(encode_fixed_reply(1, "hey\0", 3).is_none());
    }

    #[cfg(debug_assertions)]
    #[test]
    fn debug_say_encodes_exact_ordinary_text_and_rejects_invalid_inputs() {
        let hi = encode_debug_say("hi", 3).unwrap();
        assert_eq!(hi.opcode, 0x0095);
        assert_eq!(hi.body, b"\x01\0\0\0\x07\0\0\0hi\0");
        let horde = encode_debug_say("hi", 2).unwrap();
        assert_eq!(horde.body, b"\x01\0\0\0\x01\0\0\0hi\0");
        assert!(encode_debug_say("", 3).is_none());
        assert!(encode_debug_say("   ", 3).is_none());
        assert!(encode_debug_say(".gm on", 3).is_none());
        assert!(encode_debug_say("/say hi", 3).is_none());
        assert!(encode_debug_say("hi\0", 3).is_none());
        assert!(encode_debug_say("hi", 0).is_none());
    }

    #[cfg(debug_assertions)]
    #[test]
    fn debug_gm_encodes_dot_commands_and_rejects_local_or_plain_text() {
        let levelup = encode_debug_gm(".levelup Twarrior 10", 3).unwrap();
        assert_eq!(levelup.opcode, 0x0095);
        assert_eq!(levelup.body, b"\x01\0\0\0\x07\0\0\0.levelup Twarrior 10\0");
        assert!(encode_debug_gm("hi", 3).is_none());
        assert!(encode_debug_gm(".bot on", 3).is_none());
        assert!(encode_debug_gm(".test-gm .gm on", 3).is_none());
        assert!(encode_debug_gm(".gm on", 0).is_none());
    }
}
