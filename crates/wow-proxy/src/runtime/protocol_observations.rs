use super::packet::{read_packed_guid, read_u32_cursor as read_u32};
use wow_domain::{
    EntityId, Vec3, WorldPosition,
    binary::{cstring_at, u32_le_at, u64_le_at},
    time::Millis,
};
use wow_state::ProtocolObservation;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn homebind_and_new_mail_require_well_formed_server_observations() {
        let mut body = Vec::new();
        for coordinate in [1.0_f32, 2.0, 3.0] {
            body.extend_from_slice(&coordinate.to_le_bytes());
        }
        body.extend_from_slice(&1_u32.to_le_bytes());
        body.extend_from_slice(&2_u32.to_le_bytes());
        assert!(
            matches!(maintenance_observations(0x0155, &body).as_slice(), [ProtocolObservation::HomebindObserved { position }] if position.map == 1 && position.point == Vec3::new(1.0, 2.0, 3.0))
        );
        assert!(maintenance_observations(0x0155, &body[..19]).is_empty());
        body[..4].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(maintenance_observations(0x0155, &body).is_empty());
        assert!(matches!(
            maintenance_observations(0x0285, &[0; 4]).as_slice(),
            [ProtocolObservation::NewMailObserved]
        ));
        assert!(maintenance_observations(0x0285, &[0; 3]).is_empty());
    }

    #[test]
    fn battleground_world_state_packets_decode_full_snapshots_and_updates() {
        let mut packet = Vec::new();
        packet.extend_from_slice(&30_i32.to_le_bytes());
        packet.extend_from_slice(&1377_i32.to_le_bytes());
        packet.extend_from_slice(&0_i32.to_le_bytes());
        packet.extend_from_slice(&2_u16.to_le_bytes());
        for (variable, value) in [(4247_i32, 1_i32), (1601, -1)] {
            packet.extend_from_slice(&variable.to_le_bytes());
            packet.extend_from_slice(&value.to_le_bytes());
        }
        assert!(matches!(
            maintenance_observations(0x02C2, &packet).as_slice(),
            [ProtocolObservation::BattlegroundWorldStatesInitialized {
                map_id: 30, zone_id: 1377, area_id: 0, states,
            }] if states == &vec![(4247, 1), (1601, -1)]
        ));
        assert!(maintenance_observations(0x02C2, &packet[..packet.len() - 1]).is_empty());

        let mut update = 4247_i32.to_le_bytes().to_vec();
        update.extend_from_slice(&0_i32.to_le_bytes());
        assert!(matches!(
            maintenance_observations(0x02C3, &update).as_slice(),
            [ProtocolObservation::BattlegroundWorldStateUpdated {
                variable: 4247,
                value: 0
            }]
        ));
        assert!(maintenance_observations(0x02C3, &update[..7]).is_empty());
    }

    #[test]
    fn show_bank_observation_keeps_the_authoritative_banker_guid() {
        let banker = 0x1122_3344_5566_7788_u64;
        let body = banker.to_le_bytes();
        assert!(matches!(
            maintenance_observations(0x01B8, &body).as_slice(),
            [ProtocolObservation::BankOpened { banker: EntityId(guid) }] if *guid == banker
        ));
        assert!(maintenance_observations(0x01B8, &body[..7]).is_empty());
        assert!(maintenance_observations(0x01B8, &[0; 8]).is_empty());
    }

    #[test]
    fn item_template_observation_keeps_fields_needed_for_gear_scoring() {
        let mut packet = Vec::new();
        for value in [100, 4, 1, 0] {
            packet.extend_from_slice(&value_u32(value));
        }
        packet.extend_from_slice(b"Conjured Frostwater\0");
        for _ in 0..3 {
            packet.extend_from_slice(b"\0");
        }
        for value in [1, 2, 0, 0, 0, 10, 10, 0, 0, 70, 10] {
            packet.extend_from_slice(&value_u32(value));
        }
        for value in [0; 9] {
            packet.extend_from_slice(&value_u32(value));
        }
        packet.extend_from_slice(&value_u32(0)); // container slots
        packet.extend_from_slice(&value_u32(1)); // one stat
        packet.extend_from_slice(&value_u32(4));
        packet.extend_from_slice(&value_u32(12));
        packet.extend_from_slice(&[0; 8]); // scaling
        for value in [1.0_f32, 2.0] {
            packet.extend_from_slice(&value.to_bits().to_le_bytes());
        }
        packet.extend_from_slice(&value_u32(0));
        packet.extend_from_slice(&[0; 8]); // second damage range
        packet.extend_from_slice(&value_u32(0));
        packet.extend_from_slice(&value_u32(25)); // armor
        packet.extend_from_slice(&[0; 24]);
        packet.extend_from_slice(&value_u32(1800));
        packet.extend_from_slice(&value_u32(1));
        packet.extend_from_slice(&value_u32(0)); // ranged modifier
        packet.extend_from_slice(&value_u32(1234)); // item use spell
        packet.extend_from_slice(&value_u32(0)); // on use
        packet.extend_from_slice(&[0; 16]);
        for (spell, trigger) in [(7683, 1), (7683, 1), (5678, 2), (u32::MAX, 1)] {
            packet.extend_from_slice(&value_u32(spell));
            packet.extend_from_slice(&value_u32(trigger));
            packet.extend_from_slice(&[0; 16]);
        }

        let Some(ProtocolObservation::ItemTemplate { item, metadata }) =
            parse_item_template(&packet)
        else {
            panic!("item metadata expected")
        };
        assert_eq!(item, 100);
        assert_eq!(metadata.inventory_type, 10);
        assert_eq!(metadata.item_level, 70);
        assert_eq!(metadata.required_level, 10);
        assert_eq!(metadata.stats, vec![(4, 12)]);
        assert_eq!(metadata.armor, 25);
        assert_eq!(metadata.delay_ms, 1800);
        assert_eq!(metadata.name, "Conjured Frostwater");
        assert_eq!(metadata.use_spell_id, 1234);
        assert_eq!(metadata.equip_spell_ids, vec![7683]);
        assert!(
            metadata.auction_template.is_none(),
            "old partial query cannot prove tradability"
        );
        packet.extend_from_slice(&value_u32(4)); // quest bonding
        let Some(ProtocolObservation::ItemTemplate { metadata, .. }) = parse_item_template(&packet)
        else {
            panic!("extended item metadata expected");
        };
        let evidence = metadata.auction_template.unwrap();
        assert_eq!(evidence.bonding, 4);
        assert_eq!(evidence.flags, 0);
        assert_eq!(evidence.stackable, 0);
    }

    #[test]
    fn mail_list_parser_preserves_cod_money_and_attachment_identity() {
        let mut mail = Vec::new();
        mail.extend_from_slice(&77_u32.to_le_bytes());
        mail.push(0); // normal mail
        mail.extend_from_slice(&0x1122_3344_5566_7788_u64.to_le_bytes());
        mail.extend_from_slice(&0_u32.to_le_bytes()); // COD
        mail.extend_from_slice(&0_u32.to_le_bytes()); // compatibility field
        mail.extend_from_slice(&41_u32.to_le_bytes()); // stationery
        mail.extend_from_slice(&12_345_u32.to_le_bytes()); // attached money
        mail.extend_from_slice(&0_u32.to_le_bytes()); // checked flags
        mail.extend_from_slice(&1.0_f32.to_le_bytes()); // expiry
        mail.extend_from_slice(&0_u32.to_le_bytes()); // template
        mail.extend_from_slice(b"subject\0body\0");
        mail.push(1); // attachment count
        mail.push(0); // attachment slot
        mail.extend_from_slice(&9001_u32.to_le_bytes()); // low GUID
        mail.extend_from_slice(&4306_u32.to_le_bytes()); // item ID
        mail.extend_from_slice(&[0; 84]); // enchantments
        mail.extend_from_slice(&0_i32.to_le_bytes()); // random property
        mail.extend_from_slice(&0_u32.to_le_bytes()); // suffix factor
        mail.extend_from_slice(&260_u32.to_le_bytes()); // full-width stack count
        mail.extend_from_slice(&0_u32.to_le_bytes()); // spell charges
        mail.extend_from_slice(&0_u32.to_le_bytes()); // max durability
        mail.extend_from_slice(&0_u32.to_le_bytes()); // durability
        mail.push(0); // WotLK unknown

        let mut body = Vec::new();
        body.extend_from_slice(&1_u32.to_le_bytes()); // server total
        body.push(1); // visible count
        body.extend_from_slice(&((mail.len() + 2) as u16).to_le_bytes());
        body.extend_from_slice(&mail);
        let Some(ProtocolObservation::Mailbox(mailbox)) = parse_mail_list(&body) else {
            panic!("expected authoritative mailbox observation");
        };
        assert!(mailbox.authoritative);
        let mail = mailbox.mails.get(&77).expect("mail entry");
        assert_eq!(mail.cod_copper, Some(0));
        assert_eq!(mail.money, 12_345);
        assert_eq!(mail.attachments.get(&9001).unwrap().item_id, 4306);
        assert_eq!(mail.attachments.get(&9001).unwrap().count, 260);
        assert!(matches!(
            maintenance_observations(0x023B, &body).as_slice(),
            [ProtocolObservation::Mailbox(_)]
        ));

        let mut cod_mail = body.clone();
        let cod_offset = 5 + 2 + 4 + 1 + 8;
        cod_mail[cod_offset..cod_offset + 4].copy_from_slice(&100_u32.to_le_bytes());
        let Some(ProtocolObservation::Mailbox(cod_box)) = parse_mail_list(&cod_mail) else {
            panic!("nonzero COD must remain represented");
        };
        assert_eq!(cod_box.mails[&77].cod_copper, Some(100));
        assert!(parse_mail_list(&body[..body.len() - 1]).is_none());
        const ROW: usize = 118;
        let mut multiple = body.clone();
        let second_row = multiple.len();
        multiple.extend_from_within(second_row - ROW..second_row);
        multiple[second_row - ROW - 1] = 2;
        multiple[second_row] = 1;
        multiple[second_row + 1..second_row + 5].copy_from_slice(&9002_u32.to_le_bytes());
        let size = u16::try_from(multiple.len() - 5).unwrap();
        multiple[5..7].copy_from_slice(&size.to_le_bytes());
        let next_mail = multiple.len();
        multiple.extend_from_slice(&body[5..]);
        multiple[next_mail + 2..next_mail + 6].copy_from_slice(&78_u32.to_le_bytes());
        multiple[0] = 2;
        multiple[4] = 2;
        let Some(ProtocolObservation::Mailbox(list)) = parse_mail_list(&multiple) else {
            panic!("two complete mail records")
        };
        assert_eq!(list.mails[&77].attachments.len(), 2);
        assert_eq!(list.mails[&78].attachments[&9001].count, 260);
        let mut broken = multiple.clone();
        broken[second_row + 1..second_row + 5].copy_from_slice(&9001_u32.to_le_bytes());
        assert!(parse_mail_list(&broken).is_none()); // duplicated attachment
        broken[second_row + 1..second_row + 5].fill(0);
        assert!(parse_mail_list(&broken).is_none()); // entry/count but no identity
        let mut partial = multiple.clone();
        partial[0] = 9;
        assert!(parse_mail_list(&partial).is_some()); // legitimate capped listing
        multiple.push(0);
        assert!(parse_mail_list(&multiple).is_none());
        let mut undersized = body.clone();
        undersized[5] -= 2;
        assert!(parse_mail_list(&undersized).is_none());
    }

    #[test]
    fn mail_take_result_identifies_operation_and_exact_realm_tail() {
        let parse = |words: &[u32]| {
            parse_mail_take_result(
                &words
                    .iter()
                    .flat_map(|v| v.to_le_bytes())
                    .collect::<Vec<_>>(),
            )
        };
        assert!(matches!(
            parse(&[77, 2, 0, 55, 12]),
            Some(ProtocolObservation::MailTakeResult {
                mail_id: 77,
                attachment: true,
                accepted: true,
                item_low: Some(55)
            })
        ));
        assert!(matches!(
            parse(&[77, 1, 0]),
            Some(ProtocolObservation::MailTakeResult {
                attachment: false,
                accepted: true,
                item_low: None,
                ..
            })
        ));
        assert!(matches!(
            parse(&[77, 2, 1, 9]),
            Some(ProtocolObservation::MailTakeResult {
                attachment: true,
                accepted: false,
                item_low: None,
                ..
            })
        ));
        for bad in [
            &[77, 2, 0, 55][..],
            &[77, 2, 0, 0, 1],
            &[77, 2, 0, 55, 0],
            &[77, 1, 0, 0],
            &[0, 1, 0],
            &[77, 0, 0],
        ] {
            assert!(parse(bad).is_none());
        }
    }

    #[test]
    fn vendor_list_and_buy_packets_preserve_observed_offer_fields() {
        let vendor = 0x1122_3344_5566_7788_u64;
        let mut packet = vendor.to_le_bytes().to_vec();
        packet.push(2);
        for (slot, item, stock, price, buy_count, extended_cost) in [
            (1_u32, 6947_u32, -1_i32, 120_u32, 5_u32, 0_u32),
            (2, 2892, 7, 200, 5, 0),
        ] {
            for value in [slot, item, 0] {
                packet.extend_from_slice(&value.to_le_bytes());
            }
            packet.extend_from_slice(&stock.to_le_bytes());
            for value in [price, 0, buy_count, extended_cost] {
                packet.extend_from_slice(&value.to_le_bytes());
            }
        }
        let ProtocolObservation::VendorInventory {
            vendor: observed,
            offers,
        } = parse_vendor_list(&packet).expect("valid vendor list")
        else {
            panic!("vendor inventory observation expected")
        };
        assert_eq!(observed, EntityId(vendor));
        assert_eq!(offers.len(), 2);
        assert_eq!(offers[0].stock, None);
        assert_eq!(offers[0].buy_count, 5);
        assert_eq!(offers[1].stock, Some(7));
        assert_eq!(offers[1].price_copper, 200);
        assert!(parse_vendor_list(&packet[..packet.len() - 1]).is_none());

        let mut bought = vendor.to_le_bytes().to_vec();
        bought.extend_from_slice(&2_u32.to_le_bytes());
        bought.extend_from_slice(&2_i32.to_le_bytes());
        bought.extend_from_slice(&1_u32.to_le_bytes());
        assert!(matches!(
            parse_vendor_buy_response(&bought),
            Some(ProtocolObservation::VendorStockUpdated {
                vendor: EntityId(guid), slot: 2, stock: Some(2), purchased_lots: 1,
            }) if guid == vendor
        ));
    }

    #[test]
    fn trainer_list_keeps_authoritative_spell_cost_and_requirements() {
        let trainer = 0x1122_3344_5566_7788_u64;
        let mut packet = trainer.to_le_bytes().to_vec();
        packet.extend_from_slice(&0_i32.to_le_bytes()); // class trainer
        packet.extend_from_slice(&1_u32.to_le_bytes());
        packet.extend_from_slice(&1234_u32.to_le_bytes());
        packet.push(0); // available
        packet.extend_from_slice(&25_000_u32.to_le_bytes());
        packet.extend_from_slice(&[0; 8]); // point costs
        packet.push(20); // required level
        packet.extend_from_slice(&164_u32.to_le_bytes()); // skill line
        packet.extend_from_slice(&75_u32.to_le_bytes()); // skill rank
        packet.extend_from_slice(&[0; 12]); // prerequisite spells
        packet.extend_from_slice(b"Trainer\0");

        let Some(ProtocolObservation::TrainerList {
            trainer: observed,
            trainer_type,
            offers,
        }) = parse_trainer_list(&packet)
        else {
            panic!("trainer list observation expected")
        };
        assert_eq!(observed, EntityId(trainer));
        assert_eq!(trainer_type, 0);
        assert_eq!(offers.len(), 1);
        assert_eq!(offers[0].spell, 1234);
        assert_eq!(offers[0].cost_copper, 25_000);
        assert_eq!(offers[0].required_level, 20);
        assert_eq!(offers[0].required_skill_line, 164);
        assert_eq!(offers[0].required_skill_rank, 75);
        assert!(matches!(
            maintenance_observations(0x01b1, &packet).as_slice(),
            [ProtocolObservation::TrainerList { trainer: found, .. }] if *found == EntityId(trainer)
        ));
        assert!(parse_trainer_list(&packet[..packet.len() - 9]).is_none());
    }

    #[test]
    fn spell_log_miss_extracts_only_evade_entries() {
        let mut body = Vec::new();
        body.extend_from_slice(&133_u32.to_le_bytes()); // Fireball
        body.extend_from_slice(&3180_u64.to_le_bytes()); // caster
        body.push(0); // log type
        body.extend_from_slice(&3_u32.to_le_bytes()); // count
        body.extend_from_slice(&111_u64.to_le_bytes());
        body.push(7); // immune
        body.extend_from_slice(&222_u64.to_le_bytes());
        body.push(11); // reflect, one byte in SMSG_SPELLLOGMISS
        body.extend_from_slice(&333_u64.to_le_bytes());
        body.push(6); // SPELL_MISS_EVADE
        let parsed = maintenance_observations(0x024B, &body);
        assert!(matches!(
            parsed.as_slice(),
            [ProtocolObservation::SpellEvaded {
                caster: EntityId(3180),
                target: EntityId(333),
                spell: 133,
            }]
        ));
        assert!(maintenance_observations(0x024B, &body[..body.len() - 1]).is_empty());
        body.push(0);
        assert!(maintenance_observations(0x024B, &body).is_empty());
    }

    fn value_u32(value: u32) -> [u8; 4] {
        value.to_le_bytes()
    }

    #[test]
    fn rune_observation_requires_six_valid_runes() {
        let mut packet = 6u32.to_le_bytes().to_vec();
        packet.extend_from_slice(&[0, 255, 1, 0, 2, 255, 3, 0, 1, 255, 2, 0]);
        let runes = parse_player_runes(&packet).expect("six rune states");
        assert_eq!(runes.len(), 6);
        assert!(runes[0].ready);
        assert!(!runes[1].ready);

        assert!(parse_player_runes(&packet[..packet.len() - 1]).is_none());
        packet[4] = 4;
        assert!(parse_player_runes(&packet).is_none());
    }

    #[test]
    fn combo_points_decode_packed_target_and_reject_trailing_bytes() {
        let packet = [0b0000_0010, 0x34, 5];
        assert!(matches!(
            parse_combo_points(&packet),
            ProtocolObservation::ComboPoints {
                target: Some(EntityId(0x3400)),
                points: Some(5),
                observed_at_ms: Some(_),
            }
        ));
        assert!(matches!(
            parse_combo_points(&[0b0000_0010, 0x34, 5, 9]),
            ProtocolObservation::ComboPoints {
                target: Some(EntityId(0x3400)),
                points: None,
                observed_at_ms: None,
            }
        ));
    }

    #[test]
    fn cooldown_flags_observe_global_cooldown_start() {
        let mut packet = vec![0; 9];
        packet[8] = 1;
        packet.extend_from_slice(&123u32.to_le_bytes());
        packet.extend_from_slice(&500u32.to_le_bytes());
        packet[0] = 7;
        let player = Some(EntityId(7));
        assert!(parse_spell_cooldowns(&packet, None).is_empty());
        assert!(parse_spell_cooldowns(&packet, Some(EntityId(8))).is_empty());
        let observations = parse_spell_cooldowns(&packet, player);
        packet.push(1);
        assert!(parse_spell_cooldowns(&packet, player).is_empty());
        assert_eq!(observations.len(), 2);
        assert!(matches!(
            observations[0],
            ProtocolObservation::SpellCooldown { spell: 123, .. }
        ));
        assert!(matches!(
            observations[1],
            ProtocolObservation::SpellGlobalCooldown { spell: 123, .. }
        ));
    }

    #[test]
    fn cast_start_and_channel_packets_share_millisecond_deadlines() {
        let spell = 133u32;
        let duration = 1_500u32;

        let mut spell_start = vec![0, 1, 0x34, 1];
        spell_start.extend_from_slice(&spell.to_le_bytes());
        spell_start.extend_from_slice(&0u32.to_le_bytes());
        spell_start.extend_from_slice(&duration.to_le_bytes());
        let ProtocolObservation::CastStarted {
            caster,
            spell: observed_spell,
            started_at_ms,
            ends_at_ms,
        } = parse_spell_start(&spell_start).expect("valid spell start")
        else {
            panic!("spell start observation expected")
        };
        assert_eq!(caster, EntityId(0x34));
        assert_eq!(observed_spell, spell);
        assert_eq!(ends_at_ms - started_at_ms, u64::from(duration));
        assert!(parse_spell_start(&spell_start[..spell_start.len() - 1]).is_none());

        let mut channel_start = vec![1, 0x34];
        channel_start.extend_from_slice(&spell.to_le_bytes());
        channel_start.extend_from_slice(&duration.to_le_bytes());
        let ProtocolObservation::CastStarted {
            started_at_ms,
            ends_at_ms,
            ..
        } = parse_channel_start(&channel_start).expect("valid channel start")
        else {
            panic!("channel start observation expected")
        };
        assert_eq!(ends_at_ms - started_at_ms, u64::from(duration));

        let mut channel_update = vec![1, 0x34];
        channel_update.extend_from_slice(&duration.to_le_bytes());
        assert!(matches!(
            parse_channel_update(&channel_update),
            Some(ProtocolObservation::CastUpdated { caster: EntityId(0x34), ends_at_ms })
                if ends_at_ms > 0
        ));
        channel_update[2..].copy_from_slice(&0u32.to_le_bytes());
        assert!(matches!(
            parse_channel_update(&channel_update),
            Some(ProtocolObservation::CastUpdated { ends_at_ms: 0, .. })
        ));
    }

    #[test]
    fn ordinary_cast_delay_and_interrupt_are_scoped_to_the_active_realm_cast() {
        use crate::configured_session::player::CastActivity;
        let p = EntityId(7);
        let mut tracker = PlayerCastWireState::default();
        let mut start = vec![1, 7, 1, 7, 9];
        start.extend(133_u32.to_le_bytes());
        start.extend(0_u32.to_le_bytes());
        start.extend(3000_u32.to_le_bytes());
        let observe = |world, opcode, body: &[u8], tracker: &mut PlayerCastWireState| {
            let mut obs = maintenance_observations(opcode, body);
            tracker.observe(world, Some(p), opcode, body, &mut obs);
            obs
        };
        let start_obs = observe(1, SMSG_SPELL_START, &start, &mut tracker);
        let [
            ProtocolObservation::CastStarted {
                started_at_ms,
                ends_at_ms,
                ..
            },
        ] = start_obs.as_slice()
        else {
            panic!("ordinary cast")
        };
        let delta = |caster: u8, ms: u32| {
            let mut b = vec![1, caster];
            b.extend(ms.to_le_bytes());
            b
        };
        assert!(observe(1, SMSG_SPELL_DELAYED, &delta(8, 500), &mut tracker).is_empty());
        let shifted = observe(1, SMSG_SPELL_DELAYED, &delta(7, 500), &mut tracker);
        assert!(
            matches!(&shifted[..], [ProtocolObservation::CastUpdated {caster,ends_at_ms:new}] if *caster==p && new==&(ends_at_ms+500))
        );
        let now = std::time::Instant::now();
        assert_eq!(
            attended_cast_activity(SMSG_SPELL_DELAYED, &shifted[0], p, *started_at_ms, now),
            Some(CastActivity::CastUntil(
                now + std::time::Duration::from_millis(3500)
            ))
        );
        let stop = |caster: u8, seq: u8, spell: u32| {
            let mut b = vec![1, caster, seq];
            b.extend(spell.to_le_bytes());
            b.push(50);
            b
        };
        for wrong in [
            stop(7, 8, 133),
            stop(8, 9, 133),
            stop(7, 9, 116),
            stop(7, 9, 133)[..7].to_vec(),
        ] {
            assert!(observe(1, SMSG_SPELL_FAILURE, &wrong, &mut tracker).is_empty());
        }
        let interrupted = observe(1, SMSG_SPELL_FAILURE, &stop(7, 9, 133), &mut tracker);
        assert_eq!(
            attended_cast_activity(SMSG_SPELL_FAILURE, &interrupted[0], p, *started_at_ms, now),
            Some(CastActivity::Interrupted)
        );
        assert!(observe(1, SMSG_SPELL_FAILED_OTHER, &stop(7, 9, 133), &mut tracker).is_empty());
        observe(1, SMSG_SPELL_START, &start, &mut tracker);
        assert!(observe(2, SMSG_SPELL_DELAYED, &delta(7, 500), &mut tracker).is_empty());
        observe(2, SMSG_SPELL_START, &start, &mut tracker);
        let mut ch = vec![1, 7];
        ch.extend(116_u32.to_le_bytes());
        ch.extend(3000_u32.to_le_bytes());
        observe(2, MSG_CHANNEL_START, &ch, &mut tracker);
        assert!(observe(2, SMSG_SPELL_FAILED_OTHER, &stop(7, 9, 133), &mut tracker).is_empty());
    }

    #[test]
    fn attended_channel_end_uses_only_its_exact_realm_packet_and_character() {
        use crate::configured_session::player::{CastActivity, ChannelHold};
        let caster = EntityId(52);
        let now = std::time::Instant::now();
        let mut start = vec![1, 52];
        start.extend(133_u32.to_le_bytes());
        start.extend(u32::MAX.to_le_bytes());
        let observation = parse_channel_start(&start).unwrap();
        assert_eq!(
            attended_cast_activity(MSG_CHANNEL_START, &observation, caster, 0, now),
            Some(CastActivity::ChannelStart(ChannelHold::UntilRealmEnd))
        );
        let mut end = vec![1, 52, 0, 0, 0, 0];
        let observation = parse_channel_update(&end).unwrap();
        assert_eq!(
            attended_cast_activity(MSG_CHANNEL_UPDATE, &observation, caster, 0, now),
            Some(CastActivity::ChannelUpdate(None))
        );
        assert_eq!(
            attended_cast_activity(MSG_CHANNEL_UPDATE, &observation, EntityId(53), 0, now),
            None
        );
        assert_eq!(
            attended_cast_activity(SMSG_SPELL_START, &observation, caster, 0, now),
            None
        );
        end.push(0);
        assert!(parse_channel_update(&end).is_none());
        start.push(0);
        assert!(parse_channel_start(&start).is_none());
    }

    #[test]
    fn single_and_multiple_quest_statuses_share_the_record_layout() {
        let mut entry = 77_u64.to_le_bytes().to_vec();
        entry.push(3);
        assert!(matches!(
            parse_single_quest_status(&entry),
            Some(ProtocolObservation::QuestGiverStatus {
                giver: EntityId(77),
                status: 3
            })
        ));
        let mut multiple = 1_u32.to_le_bytes().to_vec();
        multiple.extend_from_slice(&entry);
        assert!(matches!(
            parse_multiple_quest_status(&multiple).as_slice(),
            [ProtocolObservation::QuestGiverStatus {
                giver: EntityId(77),
                status: 3
            }]
        ));
        assert!(parse_single_quest_status(&entry[..8]).is_none());
    }

    #[test]
    fn initial_spellbook_projects_stock_individual_and_category_cooldown() {
        let before = wow_domain::time::Millis::wall_clock_now().0;
        let mut stock = vec![0, 0, 0, 1, 0];
        stock.extend(42_u32.to_le_bytes());
        stock.extend([0; 4]);
        stock.extend(2_000_u32.to_le_bytes());
        stock.extend(3_000_u32.to_le_bytes());
        assert!(matches!(parse_initial_spells(&stock),
            Some(ProtocolObservation::InitialSpellbook { cooldowns, .. })
              if cooldowns[&42] >= before + 3_000));
    }

    #[test]
    fn questgiver_reward_requires_complete_stock_payload() {
        let mut reward = [0; 24];
        reward[..4].copy_from_slice(&170_u32.to_le_bytes());
        assert!(quest_observations(0x0191, &reward[..4]).is_empty());
        assert!(matches!(
            quest_observations(0x0191, &reward).as_slice(),
            [ProtocolObservation::QuestCompleted { quest: 170 }]
        ));
    }

    #[test]
    fn only_complete_itemless_reward_offer_proves_no_item_space_needed() {
        let mut bytes = Vec::new();
        bytes.extend(77_u64.to_le_bytes());
        bytes.extend(42_u32.to_le_bytes());
        bytes.extend(b"title\0reward\0");
        bytes.extend([0; 9]); // auto finish, flags, suggested players
        bytes.extend(0_u32.to_le_bytes()); // emotes
        bytes.extend(0_u32.to_le_bytes()); // choices
        let guaranteed = bytes.len();
        bytes.extend(0_u32.to_le_bytes());
        bytes.extend([0; (11 + 3 * 5) * 4]);
        let itemless = |body: &[u8]| {
            matches!(parse_quest_offer_reward(body),
            Some(ProtocolObservation::QuestTurnInDialog { dialog, .. }) if dialog.stage.proven_itemless())
        };
        assert!(itemless(&bytes));
        assert!(!itemless(&bytes[..bytes.len() - 1]));
        let mut nonempty = bytes.clone();
        nonempty[guaranteed..guaranteed + 4].copy_from_slice(&1_u32.to_le_bytes());
        nonempty.splice(
            guaranteed + 4..guaranteed + 4,
            [1_u32, 1, 0].into_iter().flat_map(u32::to_le_bytes),
        );
        assert!(!itemless(&nonempty));
        let fixed_rows = |body: &[u8]| {
            use wow_state::quests::QuestTurnInStage;
            match parse_quest_offer_reward(body) {
                Some(ProtocolObservation::QuestTurnInDialog { dialog, .. }) => match dialog.stage {
                    QuestTurnInStage::OfferReward { fixed_rewards, .. } => fixed_rewards,
                    _ => None,
                },
                _ => None,
            }
        };
        assert_eq!(fixed_rows(&nonempty).unwrap().items, [(1, 1)]);
        assert_eq!(fixed_rows(&bytes).unwrap().items, []);
        assert!(fixed_rows(&nonempty[..nonempty.len() - 1]).is_none());
        let mut malformed = nonempty.clone();
        malformed[guaranteed + 8..guaranteed + 12].fill(0);
        assert!(fixed_rows(&malformed).is_none());
        bytes[guaranteed + 4 + 5 * 4..guaranteed + 4 + 6 * 4].copy_from_slice(&1_u32.to_le_bytes());
        assert!(!itemless(&bytes));
        assert!(fixed_rows(&bytes).unwrap().has_reward_spell);
    }

    #[test]
    fn quest_rejection_packets_are_not_reward_completion() {
        assert!(matches!(
            quest_observations(0x018F, &5_u32.to_le_bytes()).as_slice(),
            [ProtocolObservation::QuestGiverInvalid { reason: 5 }]
        ));
        assert!(matches!(
            quest_observations(0x0195, &[]).as_slice(),
            [ProtocolObservation::QuestLogFull]
        ));
        assert!(quest_observations(0x018F, &[0; 24]).is_empty());
        assert!(quest_observations(0x0195, &[0]).is_empty());
    }

    #[test]
    fn direct_quest_details_require_complete_accept_enabled_npc_dialog() {
        // Matching AzerothCore SendQuestGiverQuestDetails payload: single
        // ordinary quest, zero sharing divider, two variable reward arrays.
        let mut body = 3_u64.to_le_bytes().to_vec();
        body.extend_from_slice(&0_u64.to_le_bytes());
        body.extend_from_slice(&106_u32.to_le_bytes());
        body.extend_from_slice(b"Quest\0Details\0Objectives\0");
        let accept_offset = body.len();
        body.push(1);
        body.extend_from_slice(&[0; 9]);
        let choices_offset = body.len();
        body.extend_from_slice(&1_u32.to_le_bytes());
        body.extend_from_slice(&[0; 12]);
        body.extend_from_slice(&1_u32.to_le_bytes());
        body.extend_from_slice(&[0; 12]);
        body.extend_from_slice(&[0; 100]);
        body.extend_from_slice(&4_u32.to_le_bytes());
        body.extend_from_slice(&[0; 32]);
        assert!(matches!(
            quest_observations(0x0188, &body).as_slice(),
            [ProtocolObservation::QuestDirectOffer {
                giver: EntityId(3),
                quest: 106
            }]
        ));
        for cut in 0..body.len() {
            assert!(quest_observations(0x0188, &body[..cut]).is_empty());
        }
        let mut altered = body.clone();
        altered.push(0);
        assert!(quest_observations(0x0188, &altered).is_empty());
        for (index, value) in [
            (0, 0),
            (8, 1),
            (16, 0),
            (accept_offset, 0),
            (choices_offset, 7),
        ] {
            let mut altered = body.clone();
            altered[index] = value;
            assert!(quest_observations(0x0188, &altered).is_empty());
        }
    }

    #[test]
    fn quest_list_and_gossip_decode_the_same_offer_record() {
        let mut record = 77_u32.to_le_bytes().to_vec();
        record.extend_from_slice(&9_u32.to_le_bytes());
        record.extend_from_slice(&[0; 9]);
        record.extend_from_slice(b"A quest\0");

        let mut quest_list = 3_u64.to_le_bytes().to_vec();
        quest_list.extend_from_slice(b"NPC\0");
        quest_list.extend_from_slice(&[0; 8]);
        quest_list.push(1);
        quest_list.extend_from_slice(&record);
        assert!(matches!(
            parse_quest_list(&quest_list).as_slice(),
            [
                ProtocolObservation::QuestGiverListReceived { offer_count: 1, .. },
                ProtocolObservation::QuestOffer {
                    quest: 77,
                    icon: 9,
                    ..
                }
            ]
        ));

        let mut gossip = 3_u64.to_le_bytes().to_vec();
        gossip.extend_from_slice(&[0; 8]);
        gossip.extend_from_slice(&0_u32.to_le_bytes());
        gossip.extend_from_slice(&1_u32.to_le_bytes());
        gossip.extend_from_slice(&record);
        assert!(matches!(
            parse_gossip_message(&gossip).as_slice(),
            [
                ProtocolObservation::QuestGiverListReceived { offer_count: 1, .. },
                ProtocolObservation::QuestOffer {
                    quest: 77,
                    icon: 9,
                    ..
                }
            ]
        ));

        let mut offset = 0;
        assert_eq!(
            parse_quest_offer_record(&record, &mut offset),
            Some((77, 9))
        );
        assert_eq!(offset, record.len());
        assert!(parse_quest_offer_record(&record[..record.len() - 1], &mut 0).is_none());

        record[..4].copy_from_slice(&0_u32.to_le_bytes());
        let mut gossip_zero = 3_u64.to_le_bytes().to_vec();
        gossip_zero.extend_from_slice(&[0; 8]);
        gossip_zero.extend_from_slice(&0_u32.to_le_bytes());
        gossip_zero.extend_from_slice(&1_u32.to_le_bytes());
        gossip_zero.extend_from_slice(&record);
        assert!(matches!(
            parse_gossip_message(&gossip_zero).as_slice(),
            [ProtocolObservation::QuestGiverListReceived { offer_count: 1, .. }]
        ));
    }
}

pub(super) fn taxi_observations(opcode: u32, body: &[u8]) -> Option<ProtocolObservation> {
    match opcode {
        0x01a9 if (20..=80).contains(&body.len()) && (body.len() - 16).is_multiple_of(4) => {
            if u32_le_at(body, 0)? != 1 {
                return None;
            }
            let flightmaster = EntityId(u64::from_le_bytes(body.get(4..12)?.try_into().ok()?));
            let source = u32_le_at(body, 12)?;
            if flightmaster.0 == 0 || source == 0 {
                return None;
            }
            let mut known_nodes = Vec::new();
            for (index, word) in body[16..].chunks_exact(4).enumerate() {
                let mask = u32::from_le_bytes(word.try_into().ok()?);
                for bit in 0..32 {
                    if mask & (1u32 << bit) != 0 {
                        known_nodes.push(index as u32 * 32 + bit + 1);
                    }
                }
            }
            known_nodes
                .contains(&source)
                .then_some(ProtocolObservation::TaxiMenu(wow_state::taxi::TaxiMenu {
                    flightmaster,
                    source,
                    known_nodes,
                }))
        }
        0x01ae if body.len() == 4 => Some(ProtocolObservation::TaxiActivationReply {
            accepted: u32_le_at(body, 0)? == 0,
        }),
        _ => None,
    }
}

pub(super) fn maintenance_observations(opcode: u32, body: &[u8]) -> Vec<ProtocolObservation> {
    const SMSG_INIT_WORLD_STATES: u32 = 0x02C2;
    const SMSG_UPDATE_WORLD_STATE: u32 = 0x02C3;
    const SMSG_INITIAL_SPELLS: u32 = 0x012A;
    const SMSG_LEARNED_SPELL: u32 = 0x012B;
    const SMSG_REMOVED_SPELL: u32 = 0x0203;
    const SMSG_AURA_UPDATE_ALL: u32 = 0x0495;
    const SMSG_AURA_UPDATE: u32 = 0x0496;
    const SMSG_SPELL_GO: u32 = 0x0132;
    const SMSG_SPELLLOGMISS: u32 = 0x024B;
    const SMSG_RESYNC_RUNES: u32 = 0x0487;
    const SMSG_UPDATE_COMBO_POINTS: u32 = 0x039D;
    const MSG_CORPSE_QUERY: u32 = 0x0216;
    const SMSG_CORPSE_RECLAIM_DELAY: u32 = 0x0269;
    const SMSG_PARTYKILLLOG: u32 = 0x01F5;
    const SMSG_ITEM_QUERY_SINGLE_RESPONSE: u32 = 0x0058;
    const SMSG_LIST_INVENTORY: u32 = 0x019F;
    const SMSG_BUY_ITEM: u32 = 0x01A4;
    const SMSG_TRAINER_LIST: u32 = 0x01B1;
    const SMSG_MAIL_LIST_RESULT: u32 = 0x023B;
    const SMSG_BINDPOINTUPDATE: u32 = 0x0155;
    const SMSG_RECEIVED_MAIL: u32 = 0x0285;
    const SMSG_SHOW_BANK: u32 = 0x01B8;
    const SMSG_INVENTORY_CHANGE_FAILURE: u32 = 0x0112;
    const SMSG_GROUP_UNINVITE: u32 = 0x0077;
    const SMSG_GROUP_DESTROYED: u32 = 0x007C;
    const SMSG_GROUP_LIST: u32 = 0x007D;
    const SMSG_LOOT_START_ROLL: u32 = 0x02A1;
    match opcode {
        SMSG_INIT_WORLD_STATES => parse_initial_world_states(body).into_iter().collect(),
        SMSG_UPDATE_WORLD_STATE => parse_world_state_update(body).into_iter().collect(),
        SMSG_GROUP_LIST => vec![group_roster_observation(body)],
        SMSG_GROUP_UNINVITE | SMSG_GROUP_DESTROYED if body.is_empty() => {
            vec![ProtocolObservation::ObservedGroupRoster(None)]
        }
        SMSG_GROUP_UNINVITE | SMSG_GROUP_DESTROYED => {
            vec![ProtocolObservation::GroupRosterUncertain]
        }
        0x0482 | 0x0483 => parse_group_threat(body, opcode == 0x0482)
            .into_iter()
            .collect(),
        0x0484 | 0x0485 => parse_group_threat_removal(body, opcode == 0x0484)
            .into_iter()
            .collect(),
        SMSG_LOOT_START_ROLL => parse_group_loot_roll(body).into_iter().collect(),
        SMSG_ITEM_QUERY_SINGLE_RESPONSE => parse_item_template(body).into_iter().collect(),
        SMSG_LIST_INVENTORY => parse_vendor_list(body).into_iter().collect(),
        SMSG_BUY_ITEM => parse_vendor_buy_response(body).into_iter().collect(),
        SMSG_TRAINER_LIST => parse_trainer_list(body).into_iter().collect(),
        0x0239 => parse_mail_take_result(body).into_iter().collect(),
        SMSG_MAIL_LIST_RESULT => parse_mail_list(body).into_iter().collect(),
        SMSG_BINDPOINTUPDATE => parse_homebind(body).into_iter().collect(),
        SMSG_RECEIVED_MAIL if body == [0, 0, 0, 0] => vec![ProtocolObservation::NewMailObserved],
        SMSG_SHOW_BANK => parse_bank_opened(body).into_iter().collect(),
        SMSG_INVENTORY_CHANGE_FAILURE => {
            // Stock SMSG_INVENTORY_CHANGE_FAILURE: code + source GUID + target GUID + bag subclass.
            if body.len() >= 18 && body[0] != 0 {
                u64_le_at(body, 1)
                    .filter(|guid| *guid != 0)
                    .map(|guid| ProtocolObservation::BankItemTransferRejected {
                        item_guid: EntityId(guid),
                    })
                    .into_iter()
                    .collect()
            } else {
                Vec::new()
            }
        }
        SMSG_INITIAL_SPELLS => parse_initial_spells(body).into_iter().collect(),
        SMSG_LEARNED_SPELL => u32_le_at(body, 0)
            .filter(|spell| *spell != 0)
            .map(|spell| ProtocolObservation::SpellKnown { spell })
            .into_iter()
            .collect(),
        SMSG_REMOVED_SPELL => u32_le_at(body, 0)
            .filter(|spell| body.len() == 4 && *spell != 0)
            .map(|spell| ProtocolObservation::SpellForgotten { spell })
            .into_iter()
            .collect(),
        SMSG_AURA_UPDATE_ALL => parse_aura_update_all(body).into_iter().collect(),
        SMSG_AURA_UPDATE => parse_aura_update(body).into_iter().collect(),
        SMSG_SPELL_START => parse_spell_start(body).into_iter().collect(),
        SMSG_SPELL_GO => parse_spell_go(body).into_iter().collect(),
        SMSG_SPELLLOGMISS => parse_spell_log_miss_evade(body),
        MSG_CHANNEL_START => parse_channel_start(body).into_iter().collect(),
        MSG_CHANNEL_UPDATE => parse_channel_update(body).into_iter().collect(),
        SMSG_RESYNC_RUNES => vec![ProtocolObservation::PlayerRunes {
            runes: parse_player_runes(body),
        }],
        SMSG_UPDATE_COMBO_POINTS => vec![parse_combo_points(body)],
        MSG_CORPSE_QUERY => parse_corpse_query(body).into_iter().collect(),
        SMSG_CORPSE_RECLAIM_DELAY => parse_reclaim_delay(body).into_iter().collect(),
        SMSG_PARTYKILLLOG => parse_creature_killed(body).into_iter().collect(),
        _ => Vec::new(),
    }
}

fn parse_initial_world_states(body: &[u8]) -> Option<ProtocolObservation> {
    let map_id = i32::from_le_bytes(body.get(0..4)?.try_into().ok()?) as u32;
    let zone_id = i32::from_le_bytes(body.get(4..8)?.try_into().ok()?) as u32;
    let area_id = i32::from_le_bytes(body.get(8..12)?.try_into().ok()?) as u32;
    let count = u16::from_le_bytes(body.get(12..14)?.try_into().ok()?) as usize;
    if count > 4096 || body.len() < 14 + count * 8 {
        return None;
    }
    let states = (0..count)
        .map(|index| {
            let offset = 14 + index * 8;
            let variable =
                i32::from_le_bytes(body.get(offset..offset + 4)?.try_into().ok()?) as u32;
            let value = i32::from_le_bytes(body.get(offset + 4..offset + 8)?.try_into().ok()?);
            Some((variable, value))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(ProtocolObservation::BattlegroundWorldStatesInitialized {
        map_id,
        zone_id,
        area_id,
        states,
    })
}

fn parse_world_state_update(body: &[u8]) -> Option<ProtocolObservation> {
    Some(ProtocolObservation::BattlegroundWorldStateUpdated {
        variable: i32::from_le_bytes(body.get(0..4)?.try_into().ok()?) as u32,
        value: i32::from_le_bytes(body.get(4..8)?.try_into().ok()?),
    })
}

// Stock removal broadcasts a complete 28-byte leave record, not a malformed list.
fn group_roster_observation(body: &[u8]) -> ProtocolObservation {
    if body.len() == 28 && body[..4] == [0x10, 0, 0, 0] && body[16..].iter().all(|byte| *byte == 0)
    {
        let group = EntityId(u64::from_le_bytes(
            body[4..12].try_into().expect("fixed group GUID"),
        ));
        let counter = u32::from_le_bytes(body[12..16].try_into().expect("fixed group counter"));
        if group.0 != 0 {
            return ProtocolObservation::GroupRosterLeft { group, counter };
        }
    }
    parse_group_roster(body).map_or(ProtocolObservation::GroupRosterUncertain, |roster| {
        ProtocolObservation::ObservedGroupRoster(Some(roster))
    })
}

// Only exclusive LFG role evidence or the explicit main tank flag.
// Damage doesn't establish melee vs ranged; preferences may be ambiguous.
fn observed_group_role(flags: u8, roles: u8) -> Option<String> {
    match (flags & 2 != 0, roles & 0x0e) {
        (true, _) => Some("main tank"),
        (false, 2) => Some("tank"),
        (false, 4) => Some("healer"),
        (false, 8) => Some("damage"),
        _ => None,
    }
    .map(str::to_owned)
}

// The stock 3.3.5 SMSG_GROUP_LIST describes the other members (not self).
fn parse_group_roster(body: &[u8]) -> Option<wow_state::group::ObservedGroupRoster> {
    use wow_state::group::{GroupLootMethod, GroupMember, ObservedGroupRoster};
    let kind = *body.first()?;
    if kind & 0x11 != 0 {
        // leave packet or a separate PvP roster
        return None;
    }
    let mut cursor = 4 + usize::from(kind & 0x08 != 0) * 5;
    let group = EntityId(u64_le_at(body, cursor)?);
    cursor += 8;
    let counter = read_u32(body, &mut cursor)?;
    let count = usize::try_from(read_u32(body, &mut cursor)?).ok()?;
    if group.0 == 0 || !(1..=39).contains(&count) {
        return None;
    }
    let mut members = Vec::with_capacity(count);
    let mut ids = std::collections::BTreeSet::new();
    for _ in 0..count {
        let (name, next) = cstring_at(body, cursor, Some(48)).ok()?;
        cursor = next;
        if name.is_empty() {
            return None;
        }
        let entity = EntityId(u64_le_at(body, cursor)?);
        cursor += 8;
        let [status, _, flags, roles] = <[u8; 4]>::try_from(body.get(cursor..cursor + 4)?).ok()?;
        cursor += 4;
        if entity.0 == 0 || !ids.insert(entity) {
            return None;
        }
        let role = observed_group_role(flags, roles);
        members.push(GroupMember {
            entity,
            name: name.to_owned(),
            role,
            online: status & 1 != 0,
        });
    }
    let leader = EntityId(u64_le_at(body, cursor)?);
    cursor += 8;
    let tail = body.get(cursor..)?;
    if leader.0 == 0 || tail.len() != 13 {
        return None;
    }
    Some(ObservedGroupRoster {
        self_role: observed_group_role(body[2], body[3]),
        group,
        counter,
        leader,
        raid: kind & 2 != 0,
        members,
        loot_method: GroupLootMethod::from_wire(tail[0]),
    })
}

fn parse_group_threat(body: &[u8], includes_highest: bool) -> Option<ProtocolObservation> {
    let mut cursor = 0;
    let enemy = EntityId(read_packed_guid(body, &mut cursor)?);
    if enemy.0 == 0 {
        return None;
    }
    if includes_highest && read_packed_guid(body, &mut cursor)? == 0 {
        return None;
    }
    let count = read_u32(body, &mut cursor)?;
    if count > 128 {
        return None;
    }
    let mut entries_x100 = std::collections::BTreeMap::new();
    for _ in 0..count {
        let victim = EntityId(read_packed_guid(body, &mut cursor)?);
        let threat = read_u32(body, &mut cursor)?;
        if victim.0 == 0 || entries_x100.insert(victim, threat).is_some() {
            return None;
        }
    }
    (cursor == body.len()).then(|| ProtocolObservation::GroupThreatObserved {
        enemy,
        table: wow_state::group::ObservedThreatTable {
            observed_at_ms: Millis::wall_clock_now().0,
            entries_x100,
        },
    })
}

fn parse_group_threat_removal(body: &[u8], one_victim: bool) -> Option<ProtocolObservation> {
    let mut cursor = 0;
    let enemy = EntityId(read_packed_guid(body, &mut cursor)?);
    if enemy.0 == 0 {
        return None;
    }
    let event = if one_victim {
        let member = EntityId(read_packed_guid(body, &mut cursor)?);
        if member.0 == 0 {
            return None;
        }
        ProtocolObservation::GroupThreatRemoved { enemy, member }
    } else {
        ProtocolObservation::GroupThreatCleared { enemy }
    };
    (cursor == body.len()).then_some(event)
}

fn parse_group_loot_roll(body: &[u8]) -> Option<ProtocolObservation> {
    let item_guid = u64_le_at(body, 0)?;
    let map_id = u32_le_at(body, 8)?;
    let item_slot = u32_le_at(body, 12)?;
    let item_id = u32_le_at(body, 16)?;
    // Random suffix and property fields are protocol facts that policy does not use.
    let item_count = u32_le_at(body, 28)?;
    let countdown_ms = u32_le_at(body, 32)?;
    let vote_mask = *body.get(36)?;
    if item_guid == 0 || item_id == 0 || vote_mask == 0 {
        return None;
    }
    Some(ProtocolObservation::GroupLootRollStarted(
        wow_state::group::GroupLootRollRequest {
            item: EntityId(item_guid),
            map_id,
            item_slot,
            item_id,
            item_count,
            countdown_ms,
            vote_mask,
        },
    ))
}

#[cfg(test)]
mod group_loot_observation_tests {
    use super::*;

    fn group_list(method: u8) -> Vec<u8> {
        let mut body = vec![2, 0, 0, 4]; // raid, subgroup, flags, self healer role
        body.extend_from_slice(&41_u64.to_le_bytes());
        body.extend_from_slice(&9_u32.to_le_bytes());
        body.extend_from_slice(&2_u32.to_le_bytes());
        for (name, id, status, flags) in [("Tank", 7_u64, 1, 2), ("Absent", 8, 0, 0)] {
            body.extend_from_slice(name.as_bytes());
            body.push(0);
            body.extend_from_slice(&id.to_le_bytes());
            body.extend_from_slice(&[status, 0, flags, 0]);
        }
        body.extend_from_slice(&7_u64.to_le_bytes());
        body.push(method);
        body.extend_from_slice(&0_u64.to_le_bytes()); // master looter
        body.extend_from_slice(&[2, 0, 0, 0]); // threshold and difficulties
        body
    }

    #[test]
    fn wire_main_tank_beats_closer_ordinary_tank_for_healer_follow() {
        use wow_state::entities::{EntityKind, EntityState};
        let body = group_list(4);
        let mut roster = parse_group_roster(&body).expect("wire roster");
        roster.members[1].online = true;
        roster.members[1].role = observed_group_role(0, 2);
        roster.leader = EntityId(8);
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.position.player = Some(wow_domain::WorldPosition::default());
        for (id, distance) in [(EntityId(7), 25.0), (EntityId(8), 8.0)] {
            let mut position = wow_domain::WorldPosition::default();
            position.point.x = distance;
            state.entities.0.insert(
                id,
                EntityState {
                    id,
                    kind: EntityKind::Player,
                    health: Some((100, 100)),
                    position: Some(position),
                    ..Default::default()
                },
            );
        }
        state.group.update_roster(roster);
        let snapshot = wow_state::Snapshot::from_state(&state);
        assert_eq!(
            wow_policy::group::follow::follow_anchor(
                &snapshot,
                EntityId(1),
                wow_domain::GroupRole::Healer
            )
            .unwrap()
            .member,
            EntityId(7)
        );
    }

    #[test]
    fn group_list_projects_only_the_server_roster_and_clears_invalid_evidence() {
        use wow_state::group::GroupLootMethod;
        let body = group_list(4);
        let events = maintenance_observations(0x007d, &body);
        let [ProtocolObservation::ObservedGroupRoster(Some(roster))] = events.as_slice() else {
            panic!("server roster expected");
        };
        assert_eq!(
            (roster.group, roster.counter, roster.leader),
            (EntityId(41), 9, EntityId(7))
        );
        assert!(roster.raid);
        assert_eq!(roster.self_role.as_deref(), Some("healer"));
        assert_eq!(roster.loot_method, GroupLootMethod::NeedBeforeGreed);
        assert!(roster.members[0].online);
        assert_eq!(roster.members[0].role.as_deref(), Some("main tank"));
        assert_eq!(observed_group_role(0, 2).as_deref(), Some("tank"));
        assert_eq!(observed_group_role(4, 0), None); // main assist is not off-tank
        assert!(!roster.members[1].online);
        assert!(
            matches!(maintenance_observations(0x007d, &group_list(9)).as_slice(),
            [ProtocolObservation::ObservedGroupRoster(Some(roster))] if roster.loot_method == GroupLootMethod::Unknown(9))
        );
        for cut in 0..body.len() {
            assert!(matches!(
                maintenance_observations(0x007d, &body[..cut]).as_slice(),
                [ProtocolObservation::GroupRosterUncertain]
            ));
        }
        let mut leave = vec![0x10, 0, 0, 0];
        leave.extend(41_u64.to_le_bytes());
        leave.extend(9_u32.to_le_bytes());
        leave.extend([0; 12]);
        assert!(matches!(
            maintenance_observations(0x007d, &leave).as_slice(),
            [ProtocolObservation::GroupRosterLeft {
                group: EntityId(41),
                counter: 9
            }]
        ));
        leave[27] = 1;
        assert!(matches!(
            maintenance_observations(0x007d, &leave).as_slice(),
            [ProtocolObservation::GroupRosterUncertain]
        ));
        assert!(matches!(
            maintenance_observations(0x007c, &[]).as_slice(),
            [ProtocolObservation::ObservedGroupRoster(None)]
        ));
    }

    #[test]
    fn threat_table_projects_only_complete_server_entries_and_supports_removal() {
        let mut body = vec![1, 12, 1, 7]; // enemy packed GUID, highest victim packed GUID
        body.extend_from_slice(&2_u32.to_le_bytes());
        for (victim, threat) in [(7, 10_000_u32), (8, 8_000)] {
            body.extend_from_slice(&[1, victim]);
            body.extend_from_slice(&threat.to_le_bytes());
        }
        assert!(matches!(maintenance_observations(0x0482, &body).as_slice(),
            [ProtocolObservation::GroupThreatObserved { enemy: EntityId(12), table }]
                if table.entries_x100.get(&EntityId(8)) == Some(&8_000)));
        for cut in 0..body.len() {
            assert!(maintenance_observations(0x0482, &body[..cut]).is_empty());
        }
        assert!(matches!(
            maintenance_observations(0x0484, &[1, 12, 1, 7]).as_slice(),
            [ProtocolObservation::GroupThreatRemoved {
                enemy: EntityId(12),
                member: EntityId(7)
            }]
        ));
        assert!(matches!(
            maintenance_observations(0x0485, &[1, 12]).as_slice(),
            [ProtocolObservation::GroupThreatCleared {
                enemy: EntityId(12)
            }]
        ));
    }

    #[test]
    fn loot_roll_start_keeps_server_item_identity_and_allowed_vote_mask() {
        let mut body = Vec::new();
        body.extend_from_slice(&0x1122_u64.to_le_bytes());
        body.extend_from_slice(&571_u32.to_le_bytes());
        body.extend_from_slice(&3_u32.to_le_bytes());
        body.extend_from_slice(&1234_u32.to_le_bytes());
        body.extend_from_slice(&0_u32.to_le_bytes()); // random suffix
        body.extend_from_slice(&0_u32.to_le_bytes()); // random property
        body.extend_from_slice(&2_u32.to_le_bytes());
        body.extend_from_slice(&30_000_u32.to_le_bytes());
        body.push(0b0111);
        let observations = maintenance_observations(0x02A1, &body);
        let [ProtocolObservation::GroupLootRollStarted(request)] = observations.as_slice() else {
            panic!("valid server roll request expected");
        };
        assert_eq!(request.item, EntityId(0x1122));
        assert_eq!(request.map_id, 571);
        assert_eq!(request.item_slot, 3);
        assert_eq!(request.item_id, 1234);
        assert_eq!(request.item_count, 2);
        assert_eq!(request.countdown_ms, 30_000);
        assert!(request.allows(0));
        assert!(request.allows(2));
        assert!(!request.allows(3));
        assert!(maintenance_observations(0x02A1, &body[..36]).is_empty());
        body[0..8].fill(0);
        assert!(maintenance_observations(0x02A1, &body).is_empty());
    }
}

fn parse_bank_opened(body: &[u8]) -> Option<ProtocolObservation> {
    if body.len() != 8 {
        return None;
    }
    let banker = EntityId(u64_le_at(body, 0)?);
    (banker.0 != 0).then_some(ProtocolObservation::BankOpened { banker })
}

fn parse_homebind(body: &[u8]) -> Option<ProtocolObservation> {
    if body.len() != 20 {
        return None;
    }
    let point = Vec3::new(
        f32::from_bits(u32_le_at(body, 0)?),
        f32::from_bits(u32_le_at(body, 4)?),
        f32::from_bits(u32_le_at(body, 8)?),
    );
    point
        .is_finite()
        .then_some(ProtocolObservation::HomebindObserved {
            position: WorldPosition {
                map: u32_le_at(body, 12)?,
                point,
                orientation: 0.0,
            },
        })
}

/// Player::SendMailResult varies the tail by both response and outcome.
/// Acknowledges this attempt only, not possession of the contents.
fn parse_mail_take_result(body: &[u8]) -> Option<ProtocolObservation> {
    let mail_id = u32_le_at(body, 0).filter(|id| *id != 0)?;
    let attachment = match u32_le_at(body, 4)? {
        1 => false, // MAIL_MONEY_TAKEN
        2 => true,  // MAIL_ITEM_TAKEN
        _ => return None,
    };
    let error = u32_le_at(body, 8).filter(|e| matches!(e, 0..=6 | 14..=19 | 21))?;
    let expected = if error == 1 {
        16
    } else if attachment {
        20
    } else {
        12
    };
    if body.len() != expected {
        return None;
    }
    let item_low = if attachment && error != 1 {
        let guid = u32_le_at(body, 12)?;
        let count = u32_le_at(body, 16)?;
        if error == 0 && (guid == 0 || count == 0) {
            return None;
        }
        (guid != 0).then_some(guid)
    } else {
        None
    };
    Some(ProtocolObservation::MailTakeResult {
        mail_id,
        attachment,
        accepted: error == 0,
        item_low,
    })
}

fn parse_mail_list(body: &[u8]) -> Option<ProtocolObservation> {
    const MAX_MAILS: usize = 50;
    const MAX_ATTACHMENTS: usize = 12;
    const ATTACHMENT_ENCHANT_BYTES: usize = 7 * 3 * 4;
    let mut header_cursor = 0;
    let total = read_u32(body, &mut header_cursor)?;
    let count = usize::from(*body.get(4)?);
    if count > MAX_MAILS || total > 10_000 {
        return None;
    }
    let mut cursor = 5usize;
    let mut mails = std::collections::BTreeMap::new();
    for _ in 0..count {
        let size = usize::from(u16::from_le_bytes(
            body.get(cursor..cursor.checked_add(2)?)?.try_into().ok()?,
        ));
        // The server includes the two-byte size itself in each mail record.
        let end = cursor.checked_add(size)?;
        let mail = body.get(cursor.checked_add(2)?..end)?;
        cursor = end;
        let mut offset = 0usize;
        let mail_id = read_u32(mail, &mut offset)?;
        let message_type = *mail.get(offset)?;
        offset += 1;
        match message_type {
            0 => offset = offset.checked_add(8)?,
            2..=5 => offset = offset.checked_add(4)?,
            _ => return None,
        }
        let cod = read_u32(mail, &mut offset)?;
        offset = offset.checked_add(4 + 4)?; // compatibility field and stationery
        let money = read_u32(mail, &mut offset)?;
        offset = offset.checked_add(4 + 4 + 4)?; // checked flags, expiry, template
        for _ in 0..2 {
            let terminator = mail.get(offset..)?.iter().position(|byte| *byte == 0)?;
            offset = offset.checked_add(terminator + 1)?;
        }
        let attachment_count = usize::from(*mail.get(offset)?);
        offset += 1;
        if attachment_count > MAX_ATTACHMENTS {
            return None;
        }
        let mut attachments = std::collections::BTreeMap::new();
        for slot in 0..attachment_count {
            if usize::from(*mail.get(offset)?) != slot {
                return None;
            }
            offset += 1;
            let low_guid = read_u32(mail, &mut offset)?;
            let item_id = read_u32(mail, &mut offset)?;
            offset = offset.checked_add(ATTACHMENT_ENCHANT_BYTES + 4 + 4)?;
            let item_count = read_u32(mail, &mut offset)?;
            offset = offset.checked_add(4 + 4 + 4 + 1)?;
            // The server writes an all-zero placeholder when its item no longer exists.
            if (low_guid, item_id, item_count) == (0, 0, 0) {
                continue;
            }
            if low_guid == 0
                || item_id == 0
                || item_count == 0
                || attachments.contains_key(&low_guid)
            {
                return None;
            }
            attachments.insert(
                low_guid,
                wow_state::inventory::MailAttachment {
                    item_id,
                    count: item_count,
                },
            );
        }
        if offset != mail.len() || mail_id == 0 || mails.contains_key(&mail_id) {
            return None;
        }
        mails.insert(
            mail_id,
            wow_state::inventory::MailEntry {
                mail_id,
                money: u64::from(money),
                cod_copper: Some(u64::from(cod)),
                attachments,
            },
        );
    }
    if cursor != body.len() || u32::try_from(count).ok()? > total {
        return None;
    }
    Some(ProtocolObservation::Mailbox(
        wow_state::inventory::MailboxState {
            generation: 0,
            authoritative: true,
            mails,
        },
    ))
}

fn parse_spell_log_miss_evade(body: &[u8]) -> Vec<ProtocolObservation> {
    const MAX_TARGETS: usize = 64;
    const SPELL_MISS_EVADE: u8 = 6;
    let Some(spell) = u32_le_at(body, 0).filter(|&spell| spell != 0) else {
        return Vec::new();
    };
    let Some(caster) = u64_le_at(body, 4).filter(|&guid| guid != 0) else {
        return Vec::new();
    };
    let Some(count) = u32_le_at(body, 13).and_then(|c| usize::try_from(c).ok()) else {
        return Vec::new();
    };
    if count > MAX_TARGETS || body.len() != 17 + 9 * count {
        return Vec::new();
    }
    let mut cursor = 17;
    let mut evades = Vec::new();
    for _ in 0..count {
        let Some(target) = u64_le_at(body, cursor) else {
            return Vec::new();
        };
        cursor += 8;
        let Some(&miss_info) = body.get(cursor) else {
            return Vec::new();
        };
        cursor += 1;
        // SMSG_SPELLLOGMISS always writes one result byte per victim.
        // Only the separate SMSG_SPELL_GO miss list has a reflect tail.
        if miss_info == SPELL_MISS_EVADE && target != 0 {
            evades.push(ProtocolObservation::SpellEvaded {
                caster: EntityId(caster),
                target: EntityId(target),
                spell,
            });
        }
    }
    evades
}

fn parse_trainer_list(body: &[u8]) -> Option<ProtocolObservation> {
    const MAX_TRAINER_OFFERS: usize = 1024;
    let trainer = EntityId(u64_le_at(body, 0)?);
    if trainer.0 == 0 {
        return None;
    }
    let trainer_type = u32_le_at(body, 8)? as i32;
    let count = usize::try_from(u32_le_at(body, 12)?).ok()?;
    if count > MAX_TRAINER_OFFERS {
        return None;
    }
    let mut cursor = 16;
    let mut offers = Vec::with_capacity(count);
    for _ in 0..count {
        let spell = read_u32(body, &mut cursor)?;
        let usable = *body.get(cursor)?;
        cursor += 1;
        let cost_copper = read_u32(body, &mut cursor)?;
        cursor = cursor.checked_add(8)?; // talent and profession point costs
        let required_level = *body.get(cursor)?;
        cursor += 1;
        let required_skill_line = read_u32(body, &mut cursor)?;
        let required_skill_rank = read_u32(body, &mut cursor)?;
        cursor = cursor.checked_add(12)?; // three prerequisite abilities
        if cursor > body.len() || spell == 0 {
            return None;
        }
        offers.push(wow_state::trainer::TrainerSpellOffer {
            spell,
            usable,
            cost_copper,
            required_level,
            required_skill_line,
            required_skill_rank,
        });
    }
    Some(ProtocolObservation::TrainerList {
        trainer,
        trainer_type,
        offers,
    })
}

fn parse_vendor_list(body: &[u8]) -> Option<ProtocolObservation> {
    let vendor = EntityId(u64_le_at(body, 0)?);
    if vendor.0 == 0 {
        return None;
    }
    let count = usize::from(*body.get(8)?);
    let mut cursor = 9;
    let mut offers = Vec::with_capacity(count);
    for _ in 0..count {
        let slot = read_u32(body, &mut cursor)?;
        let item = read_u32(body, &mut cursor)?;
        let _display_id = read_u32(body, &mut cursor)?;
        let stock_raw = read_u32(body, &mut cursor)? as i32;
        let price_copper = read_u32(body, &mut cursor)?;
        let _max_durability = read_u32(body, &mut cursor)?;
        let buy_count = read_u32(body, &mut cursor)?;
        let extended_cost = read_u32(body, &mut cursor)?;
        if slot == 0 || item == 0 || buy_count == 0 {
            continue;
        }
        offers.push(wow_state::inventory::VendorOffer {
            slot,
            item,
            stock: (stock_raw >= 0).then_some(stock_raw as u32),
            price_copper,
            buy_count,
            extended_cost,
        });
    }
    Some(ProtocolObservation::VendorInventory { vendor, offers })
}

fn parse_vendor_buy_response(body: &[u8]) -> Option<ProtocolObservation> {
    let vendor = EntityId(u64_le_at(body, 0)?);
    let slot = u32_le_at(body, 8)?;
    let stock_raw = i32::from_le_bytes(body.get(12..16)?.try_into().ok()?);
    let purchased_lots = u32_le_at(body, 16)?;
    (vendor.0 != 0).then_some(ProtocolObservation::VendorStockUpdated {
        vendor,
        slot,
        stock: (stock_raw >= 0).then_some(stock_raw as u32),
        purchased_lots,
    })
}

fn parse_item_template(body: &[u8]) -> Option<ProtocolObservation> {
    let mut offset = 0usize;
    let item = read_u32(body, &mut offset)?;
    if item == 0 || item & 0x8000_0000 != 0 {
        return None;
    }
    let item_class = read_u32(body, &mut offset)?;
    let subclass = read_u32(body, &mut offset)?;
    read_u32(body, &mut offset)?; // sound override subclass
    let mut names = Vec::with_capacity(4);
    for _ in 0..4 {
        let end = body.get(offset..)?.iter().position(|byte| *byte == 0)? + offset;
        names.push(String::from_utf8_lossy(body.get(offset..end)?).into_owned());
        offset = end.checked_add(1)?;
    }
    offset = offset.checked_add(4)?; // display id
    let quality = read_u32(body, &mut offset)?;
    let flags = read_u32(body, &mut offset)?;
    let flags2 = read_u32(body, &mut offset)?;
    read_u32(body, &mut offset)?; // buy price
    let sell_price = read_u32(body, &mut offset)?;
    let inventory_type = read_u32(body, &mut offset)?;
    let allowable_class = read_u32(body, &mut offset)?;
    read_u32(body, &mut offset)?; // allowable race
    let item_level = read_u32(body, &mut offset)?;
    let required_level = read_u32(body, &mut offset)?;
    offset = offset.checked_add(4 * 7)?; // skill, spell, reputation fields
    let max_count = read_u32(body, &mut offset)? as i32;
    let stackable = read_u32(body, &mut offset)? as i32;
    let container_slots = read_u32(body, &mut offset)?;
    let stat_count = read_u32(body, &mut offset)?.min(10) as usize;
    let mut stats = Vec::with_capacity(stat_count);
    for _ in 0..stat_count {
        let stat = read_u32(body, &mut offset)? as i32;
        let value = read_u32(body, &mut offset)? as i32;
        stats.push((stat, value));
    }
    offset = offset.checked_add(8)?; // scaling distribution and value
    let mut damage_min = f32::from_bits(read_u32(body, &mut offset)?);
    let mut damage_max = f32::from_bits(read_u32(body, &mut offset)?);
    read_u32(body, &mut offset)?; // damage type
    damage_min += f32::from_bits(read_u32(body, &mut offset)?);
    damage_max += f32::from_bits(read_u32(body, &mut offset)?);
    read_u32(body, &mut offset)?; // second damage type
    let armor = read_u32(body, &mut offset)?;
    offset = offset.checked_add(4 * 6)?; // resistances
    let delay_ms = read_u32(body, &mut offset)?;
    let ammo_type = read_u32(body, &mut offset)?;
    offset = offset.checked_add(4)?; // ranged modifier
    let mut use_spell_id = 0;
    let mut equip_spell_ids = Vec::with_capacity(5);
    for _ in 0..5 {
        let spell = read_u32(body, &mut offset)?;
        let trigger = read_u32(body, &mut offset)?;
        offset = offset.checked_add(16)?; // charges, cooldown and category fields
        if use_spell_id == 0 && spell != 0 && trigger == 0 {
            use_spell_id = spell;
        }
        // Negative/sentinel IDs are not actual spells. On-use and chance-on-hit
        // effects must never masquerade as permanent equipment bonuses.
        if trigger == 1 && (spell as i32) > 0 && !equip_spell_ids.contains(&spell) {
            equip_spell_ids.push(spell);
        }
    }
    Some(ProtocolObservation::ItemTemplate {
        item,
        metadata: wow_state::inventory::ItemTemplateMetadata {
            auction_template: read_u32(body, &mut offset).map(|bonding| {
                wow_state::inventory::AuctionTemplateEvidence {
                    flags,
                    flags2,
                    max_count,
                    stackable,
                    bonding,
                }
            }),
            name: names.into_iter().next().unwrap_or_default(),
            item_class,
            subclass,
            quality,
            sell_price,
            inventory_type,
            allowable_class,
            item_level,
            required_level,
            stats,
            armor,
            damage_min,
            damage_max,
            delay_ms,
            container_slots,
            ammo_type,
            use_spell_id,
            equip_spell_ids,
        },
    })
}

fn parse_creature_killed(body: &[u8]) -> Option<ProtocolObservation> {
    let killer = EntityId(u64_le_at(body, 0)?);
    let victim = EntityId(u64_le_at(body, 8)?);
    (killer.0 != 0 && victim.0 != 0)
        .then_some(ProtocolObservation::CreatureKilled { killer, victim })
}

const SMSG_SPELL_START: u32 = 0x0131;
const MSG_CHANNEL_START: u32 = 0x0139;
const MSG_CHANNEL_UPDATE: u32 = 0x013A;

/// Tracks only this connection's player ordinary cast. Delays carry no spell
/// ID, so they must never create a hold or adjust another caster/channel.
#[derive(Default)]
pub(super) struct PlayerCastWireState {
    world: Option<u64>,
    current: Option<(EntityId, u8, u32, u64)>,
}

const SMSG_SPELL_FAILURE: u32 = 0x0133;
const SMSG_SPELL_FAILED_OTHER: u32 = 0x02A6;
const SMSG_SPELL_DELAYED: u32 = 0x01E2;
pub(super) const SPELL_GO_OPCODE: u32 = 0x0132;

pub(super) fn cast_prefix(body: &[u8]) -> Option<(EntityId, u8, u32, usize)> {
    let mut at = 0;
    read_packed_guid(body, &mut at)?;
    let caster = EntityId(read_packed_guid(body, &mut at)?);
    let count = *body.get(at)?;
    at += 1;
    let spell = read_u32(body, &mut at)?;
    (caster.0 != 0 && spell != 0).then_some((caster, count, spell, at))
}

/// Accept only the ordinary targeted party-aura GO layout, with an exact target.
/// A broadcast hit list alone cannot identify which member the client targeted.
pub(super) fn party_buff_go(body: &[u8]) -> Option<(EntityId, u8, u32, EntityId)> {
    let (caster, seq, spell, mut at) = cast_prefix(body)?;
    let flags = read_u32(body, &mut at)?;
    const POWER_LEFT: u32 = 0x800;
    if flags & !(0x100 | POWER_LEFT | 0x40000) != 0 {
        return None;
    }
    read_u32(body, &mut at)?; // server time
    let hits = usize::from(*body.get(at)?);
    at += 1 + 8 * hits;
    let misses = *body.get(at)?;
    at += 1;
    for _ in 0..misses {
        at += 8;
        let reason = *body.get(at)?;
        if reason > 11 {
            return None;
        }
        at += 1 + usize::from(reason == 11);
    }
    if read_u32(body, &mut at)? != 2 {
        return None;
    } // explicit TARGET_FLAG_UNIT only
    let target = EntityId(read_packed_guid(body, &mut at)?);
    if flags & POWER_LEFT != 0 {
        read_u32(body, &mut at)?;
    }
    (target.0 != 0 && at == body.len()).then_some((caster, seq, spell, target))
}

impl PlayerCastWireState {
    pub(super) fn observe(
        &mut self,
        world: u64,
        player: Option<EntityId>,
        opcode: u32,
        body: &[u8],
        observations: &mut Vec<ProtocolObservation>,
    ) {
        if self.world != Some(world) || self.current.is_some_and(|(id, ..)| Some(id) != player) {
            self.world = Some(world);
            self.current = None;
        }
        let Some(player) = player else {
            return;
        };
        match opcode {
            SMSG_SPELL_START => {
                if let (
                    Some((id, seq, spell, _)),
                    Some(ProtocolObservation::CastStarted {
                        caster, ends_at_ms, ..
                    }),
                ) = (cast_prefix(body), observations.first())
                    && id == player
                    && *caster == player
                {
                    self.current = Some((id, seq, spell, *ends_at_ms));
                }
            }
            MSG_CHANNEL_START if matches!(observations.first(), Some(ProtocolObservation::CastStarted { caster, .. }) if *caster == player) =>
            {
                self.current = None;
            }
            SMSG_SPELL_DELAYED => {
                let mut at = 0;
                let id = read_packed_guid(body, &mut at).map(EntityId);
                let delay = read_u32(body, &mut at);
                if let Some((caster, _, _, end)) = self.current.as_mut()
                    && Some(*caster) == id
                    && at == body.len()
                    && let Some(delay) = delay.filter(|ms| *ms > 0)
                {
                    *end = end.saturating_add(u64::from(delay));
                    observations.push(ProtocolObservation::CastUpdated {
                        caster: *caster,
                        ends_at_ms: *end,
                    });
                }
            }
            SMSG_SPELL_FAILURE | SMSG_SPELL_FAILED_OTHER => {
                let mut at = 0;
                let Some(caster) = read_packed_guid(body, &mut at).map(EntityId) else {
                    return;
                };
                let Some(&count) = body.get(at) else {
                    return;
                };
                at += 1;
                let Some(spell) = read_u32(body, &mut at) else {
                    return;
                };
                if body.len() == at + 1
                    && self.current.is_some_and(|(id, seq, active, _)| {
                        (id, seq, active) == (caster, count, spell)
                    })
                {
                    self.current = None;
                    // Ends only this observed cast. Not a successful spell-go.
                    observations.push(ProtocolObservation::CastUpdated {
                        caster,
                        ends_at_ms: 0,
                    });
                }
            }
            SPELL_GO_OPCODE => {
                if let Some((id, seq, spell, _)) = cast_prefix(body)
                    && self.current.is_some_and(|(active, count, current, _)| {
                        (active, count, current) == (id, seq, spell)
                    })
                {
                    self.current = None;
                }
            }
            _ => {}
        }
    }
}

/// The existing realm decoder produces one ordered cast/channel observation.
/// A zero channel update clears only a previously started channel. -1 is
/// the realm's indefinite channel, not a 49-day local timer.
pub(super) fn attended_cast_activity(
    opcode: u32,
    observation: &ProtocolObservation,
    player: EntityId,
    wall_ms: u64,
    now: std::time::Instant,
) -> Option<crate::configured_session::player::CastActivity> {
    use crate::configured_session::player::{CastActivity, ChannelHold};
    let deadline = |end: u64| {
        now.checked_add(std::time::Duration::from_millis(
            end.saturating_sub(wall_ms),
        ))
    };
    match observation {
        ProtocolObservation::CastStarted {
            caster,
            started_at_ms,
            ends_at_ms,
            ..
        } if *caster == player => match opcode {
            SMSG_SPELL_START => Some(CastActivity::CastUntil(deadline(*ends_at_ms)?)),
            MSG_CHANNEL_START
                if ends_at_ms.checked_sub(*started_at_ms) == Some(u64::from(u32::MAX)) =>
            {
                Some(CastActivity::ChannelStart(ChannelHold::UntilRealmEnd))
            }
            MSG_CHANNEL_START => Some(CastActivity::ChannelStart(ChannelHold::Until(deadline(
                *ends_at_ms,
            )?))),
            _ => None,
        },
        ProtocolObservation::CastUpdated { caster, ends_at_ms }
            if *caster == player && opcode == SMSG_SPELL_DELAYED =>
        {
            Some(CastActivity::CastUntil(deadline(*ends_at_ms)?))
        }
        ProtocolObservation::CastUpdated {
            caster,
            ends_at_ms: 0,
        } if *caster == player
            && matches!(opcode, SMSG_SPELL_FAILURE | SMSG_SPELL_FAILED_OTHER) =>
        {
            Some(CastActivity::Interrupted)
        }
        ProtocolObservation::CastUpdated { caster, ends_at_ms }
            if *caster == player && opcode == MSG_CHANNEL_UPDATE =>
        {
            Some(CastActivity::ChannelUpdate(if *ends_at_ms == 0 {
                None
            } else {
                Some(ChannelHold::Until(deadline(*ends_at_ms)?))
            }))
        }
        _ => None,
    }
}

fn parse_spell_start(body: &[u8]) -> Option<ProtocolObservation> {
    let (caster, _, spell, mut offset) = cast_prefix(body)?;
    offset = offset.checked_add(4)?; // cast flags
    let remaining_ms = read_u32(body, &mut offset)?;
    cast_started(caster, spell, remaining_ms)
}

fn parse_spell_go(body: &[u8]) -> Option<ProtocolObservation> {
    let mut offset = 0usize;
    read_packed_guid(body, &mut offset)?; // cast item or caster
    let caster = EntityId(read_packed_guid(body, &mut offset)?);
    offset = offset.checked_add(1)?; // cast count
    let spell = read_u32(body, &mut offset)?;
    (caster.0 != 0 && spell != 0).then_some(ProtocolObservation::CastFinished { caster, spell })
}

fn parse_channel_start(body: &[u8]) -> Option<ProtocolObservation> {
    let mut offset = 0usize;
    let caster = EntityId(read_packed_guid(body, &mut offset)?);
    let spell = read_u32(body, &mut offset)?;
    let duration_ms = read_u32(body, &mut offset)?;
    if offset != body.len() {
        return None;
    }
    cast_started(caster, spell, duration_ms)
}

fn cast_started(caster: EntityId, spell: u32, duration_ms: u32) -> Option<ProtocolObservation> {
    if caster.0 == 0 || spell == 0 || duration_ms == 0 {
        return None;
    }
    let started_at_ms = Millis::wall_clock_now().0;
    Some(ProtocolObservation::CastStarted {
        caster,
        spell,
        started_at_ms,
        ends_at_ms: Millis(started_at_ms)
            .saturating_add(u64::from(duration_ms))
            .0,
    })
}

fn parse_channel_update(body: &[u8]) -> Option<ProtocolObservation> {
    let mut offset = 0usize;
    let caster = EntityId(read_packed_guid(body, &mut offset)?);
    let remaining_ms = read_u32(body, &mut offset)?;
    if caster.0 == 0 || offset != body.len() {
        return None;
    }
    let ends_at_ms = if remaining_ms == 0 {
        0
    } else {
        Millis::wall_clock_now()
            .saturating_add(u64::from(remaining_ms))
            .0
    };
    Some(ProtocolObservation::CastUpdated { caster, ends_at_ms })
}

pub(super) fn parse_corpse_query(body: &[u8]) -> Option<ProtocolObservation> {
    if *body.first()? == 0 {
        return Some(ProtocolObservation::CorpseLocation { position: None });
    }
    let map = u32_le_at(body, 1)?;
    let x = f32::from_bits(u32_le_at(body, 5)?);
    let y = f32::from_bits(u32_le_at(body, 9)?);
    let z = f32::from_bits(u32_le_at(body, 13)?);
    let point = Vec3::new(x, y, z);
    if !point.is_finite() {
        return None;
    }
    Some(ProtocolObservation::CorpseLocation {
        position: Some(WorldPosition {
            map,
            point,
            orientation: 0.0,
        }),
    })
}
pub(super) fn parse_reclaim_delay(body: &[u8]) -> Option<ProtocolObservation> {
    let delay = u32_le_at(body, 0)?;
    Some(ProtocolObservation::CorpseReclaimDelay {
        ready_at_ms: Millis::wall_clock_now().saturating_add(u64::from(delay)).0,
    })
}

pub(super) fn parse_spell_cooldowns(
    body: &[u8],
    player: Option<EntityId>,
) -> Vec<ProtocolObservation> {
    if body.len() < 17
        || !(body.len() - 9).is_multiple_of(8)
        || player.is_none_or(|id| id.0 == 0 || u64_le_at(body, 0) != Some(id.0))
    {
        return Vec::new();
    }
    let now = Millis::wall_clock_now().0;
    let mut offset = 9usize; // caster GUID + flags
    let starts_global_cooldown = body[8] & 0x01 != 0;
    let mut out = Vec::new();
    while offset + 8 <= body.len() {
        let spell = u32_le_at(body, offset).unwrap_or_default();
        let cooldown = u32_le_at(body, offset + 4).unwrap_or_default();
        offset += 8;
        if spell != 0 {
            out.push(ProtocolObservation::SpellCooldown {
                spell,
                ready_at_ms: Millis(now).saturating_add(u64::from(cooldown)).0,
            });
            if starts_global_cooldown {
                out.push(ProtocolObservation::SpellGlobalCooldown {
                    spell,
                    started_at_ms: now,
                });
            }
        }
    }
    out
}

pub(super) fn parse_player_runes(body: &[u8]) -> Option<Vec<wow_state::capabilities::RuneState>> {
    if body.len() < 4 {
        return None;
    }
    let count = u32_le_at(body, 0)? as usize;
    if count != 6 || body.len() != 4 + count * 2 {
        return None;
    }
    let mut runes = Vec::with_capacity(count);
    for pair in body[4..].chunks_exact(2) {
        let rune_type = pair[0];
        if rune_type > 3 {
            return None;
        }
        runes.push(wow_state::capabilities::RuneState {
            rune_type,
            ready: pair[1] == u8::MAX,
        });
    }
    Some(runes)
}

pub(super) fn parse_combo_points(body: &[u8]) -> ProtocolObservation {
    let mut offset = 0;
    let target = read_packed_guid(body, &mut offset).map(EntityId);
    let points = body
        .get(offset)
        .copied()
        .filter(|points| offset + 1 == body.len() && *points <= 5);
    ProtocolObservation::ComboPoints {
        target: target.filter(|id| id.0 != 0),
        points,
        observed_at_ms: points.map(|_| Millis::wall_clock_now().0),
    }
}

pub(super) fn parse_initial_spells(body: &[u8]) -> Option<ProtocolObservation> {
    if body.first() != Some(&0) {
        return None;
    }
    let count = usize::from(wow_domain::binary::u16_le_at(body, 1)?);
    let spell_end = 3 + count * 6;
    let cooldowns = usize::from(wow_domain::binary::u16_le_at(body, spell_end)?);
    // The stock packet ends with a counted 16-byte cooldown list. A truncated
    // refresh must not clear the prior authoritative spellbook.
    if count > 4096 || body.len() != spell_end + 2 + cooldowns * 16 {
        return None;
    }
    let spells = body
        .get(3..spell_end)?
        .chunks_exact(6)
        .filter_map(|row| u32_le_at(row, 0).filter(|spell| *spell != 0))
        .collect();
    let now = wow_domain::time::Millis::wall_clock_now().0;
    let mut deadlines = std::collections::BTreeMap::<u32, u64>::new();
    for row in body.get(spell_end + 2..)?.chunks_exact(16) {
        let spell = u32_le_at(row, 0)?;
        let spell_ms = u32_le_at(row, 8)?;
        let category_ms = u32_le_at(row, 12)?;
        let deadline = if spell_ms == 1 && category_ms == 0x8000_0000 {
            u64::MAX // stock "on hold"; a later cooldown observation replaces it
        } else {
            now.saturating_add(u64::from(spell_ms.max(category_ms)))
        };
        if spell != 0 && deadline > now {
            deadlines
                .entry(spell)
                .and_modify(|old| *old = (*old).max(deadline))
                .or_insert(deadline);
        }
    }
    Some(ProtocolObservation::InitialSpellbook {
        spells,
        cooldowns: deadlines,
    })
}

pub(super) fn parse_aura_update(body: &[u8]) -> Option<ProtocolObservation> {
    let mut offset = 0usize;
    let entity = EntityId(read_packed_guid(body, &mut offset)?);
    let slot = *body.get(offset)?;
    offset += 1;
    let aura = parse_aura_entry(body, &mut offset, slot)?;
    Some(ProtocolObservation::AuraSlot { entity, slot, aura })
}

pub(super) fn parse_aura_update_all(body: &[u8]) -> Option<ProtocolObservation> {
    let mut offset = 0usize;
    let entity = EntityId(read_packed_guid(body, &mut offset)?);
    let mut auras = Vec::new();
    while offset < body.len() {
        let slot = *body.get(offset)?;
        offset += 1;
        if let Some(aura) = parse_aura_entry(body, &mut offset, slot)? {
            auras.push(aura);
        }
    }
    Some(ProtocolObservation::AuraSnapshot { entity, auras })
}

fn parse_aura_entry(
    body: &[u8],
    offset: &mut usize,
    slot: u8,
) -> Option<Option<wow_state::auras::AuraInstance>> {
    let spell = u32_le_at(body, *offset)?;
    *offset += 4;
    if spell == 0 {
        return Some(None);
    }
    let flags = *body.get(*offset)?;
    *offset += 1;
    body.get(*offset..offset.checked_add(2)?)?;
    *offset += 2; // aura level and applications/stacks
    let caster = if flags & 0x08 == 0 {
        Some(EntityId(read_packed_guid(body, offset)?))
    } else {
        None
    };
    let (max_duration_ms, remaining_ms, observed_at_ms) = if flags & 0x20 != 0 {
        let max = u32_le_at(body, *offset)? as i32;
        *offset += 4;
        let remaining = u32_le_at(body, *offset)? as i32;
        *offset += 4;
        (
            (max >= 0).then_some(max as u32),
            (remaining >= 0).then_some(remaining as u32),
            (remaining >= 0).then(|| wow_domain::time::Millis::wall_clock_now().0),
        )
    } else {
        (None, None, None)
    };
    if flags & 0x40 != 0 {
        for effect in 0..3 {
            if flags & (1 << effect) != 0 {
                body.get(*offset..offset.checked_add(4)?)?;
                *offset += 4;
            }
        }
    }
    Some(Some(wow_state::auras::AuraInstance {
        slot,
        spell,
        positive: Some(flags & 0x10 != 0),
        caster,
        max_duration_ms,
        remaining_ms,
        observed_at_ms,
    }))
}

pub(super) fn controlled_abilities_observation(
    opcode: u32,
    body: &[u8],
) -> Option<ProtocolObservation> {
    const SMSG_PET_SPELLS: u32 = 0x0179;
    if opcode != SMSG_PET_SPELLS {
        return None;
    }
    let packet = wow_state::pets::parse_controlled_unit_spell_bar(body)?;
    let mover = packet.mover?;
    let spells = packet
        .abilities
        .into_iter()
        .map(|ability| ability.spell)
        .collect();
    Some(ProtocolObservation::ControlledAbilities { mover, spells })
}

pub(super) fn quest_observations(opcode: u32, body: &[u8]) -> Vec<ProtocolObservation> {
    const SMSG_QUESTGIVER_STATUS: u32 = 0x0183;
    const SMSG_QUESTGIVER_QUEST_LIST: u32 = 0x0185;
    const SMSG_GOSSIP_MESSAGE: u32 = 0x017D;
    const SMSG_QUESTGIVER_QUEST_DETAILS: u32 = 0x0188;
    const SMSG_QUESTGIVER_REQUEST_ITEMS: u32 = 0x018B;
    const SMSG_QUESTGIVER_OFFER_REWARD: u32 = 0x018D;
    const SMSG_QUESTGIVER_QUEST_INVALID: u32 = 0x018F;
    const SMSG_QUESTGIVER_QUEST_COMPLETE: u32 = 0x0191;
    const SMSG_QUESTLOG_FULL: u32 = 0x0195;
    const SMSG_QUESTGIVER_STATUS_MULTIPLE: u32 = 0x0418;
    const SMSG_QUEST_QUERY_RESPONSE: u32 = 0x005D;
    match opcode {
        SMSG_QUESTGIVER_STATUS => parse_single_quest_status(body).into_iter().collect(),
        SMSG_QUESTGIVER_STATUS_MULTIPLE => parse_multiple_quest_status(body),
        SMSG_QUESTGIVER_QUEST_LIST => parse_quest_list(body),
        SMSG_GOSSIP_MESSAGE => parse_gossip_message(body),
        SMSG_QUESTGIVER_QUEST_DETAILS => parse_quest_details(body).into_iter().collect(),
        SMSG_QUESTGIVER_REQUEST_ITEMS => parse_quest_request_items(body).into_iter().collect(),
        SMSG_QUESTGIVER_OFFER_REWARD => parse_quest_offer_reward(body).into_iter().collect(),
        SMSG_QUESTGIVER_QUEST_INVALID => u32_le_at(body, 0)
            .filter(|_| body.len() == 4)
            .map(|reason| ProtocolObservation::QuestGiverInvalid { reason })
            .into_iter()
            .collect(),
        SMSG_QUESTLOG_FULL if body.is_empty() => vec![ProtocolObservation::QuestLogFull],
        // Stock AzerothCore sends the complete 24-byte form from SendQuestReward.
        SMSG_QUESTGIVER_QUEST_COMPLETE => u32_le_at(body, 0)
            .filter(|quest| body.len() == 24 && *quest != 0)
            .map(|quest| ProtocolObservation::QuestCompleted { quest })
            .into_iter()
            .collect(),
        SMSG_QUEST_QUERY_RESPONSE => parse_quest_query_response(body).into_iter().collect(),
        _ => Vec::new(),
    }
}

pub(super) fn parse_single_quest_status(body: &[u8]) -> Option<ProtocolObservation> {
    parse_quest_status_entry(body, 0)
}

pub(super) fn parse_multiple_quest_status(body: &[u8]) -> Vec<ProtocolObservation> {
    let Some(count) = u32_le_at(body, 0).map(|count| count as usize) else {
        return Vec::new();
    };
    if count > 4096 || body.len() < 4 + count.saturating_mul(9) {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(count);
    let mut offset = 4;
    for _ in 0..count {
        let Some(observation) = parse_quest_status_entry(body, offset) else {
            return Vec::new();
        };
        out.push(observation);
        offset += 9;
    }
    out
}

pub(super) fn parse_quest_list(body: &[u8]) -> Vec<ProtocolObservation> {
    let Some(giver) = read_guid(body, 0) else {
        return Vec::new();
    };
    let mut offset = 8;
    if read_cstring(body, &mut offset).is_none() {
        return Vec::new();
    }
    if body.get(offset..offset + 8).is_none() {
        return Vec::new();
    }
    offset += 8; // emote delay + emote type
    let Some(count) = body.get(offset).copied() else {
        return Vec::new();
    };
    offset += 1;
    let mut offers = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let Some((quest, icon)) = parse_quest_offer_record(body, &mut offset) else {
            return Vec::new();
        };
        offers.push(ProtocolObservation::QuestOffer { giver, quest, icon });
    }
    let mut out = Vec::with_capacity(offers.len() + 1);
    out.push(ProtocolObservation::QuestGiverListReceived {
        giver,
        offer_count: count,
    });
    out.extend(offers);
    out
}

pub(super) fn parse_gossip_message(body: &[u8]) -> Vec<ProtocolObservation> {
    const MAX_GOSSIP_ENTRIES: usize = 64;

    let Some(giver) = read_guid(body, 0) else {
        return Vec::new();
    };
    let mut offset = 8usize;
    if body.get(offset..offset + 8).is_none() {
        return Vec::new();
    }
    offset += 8; // gossip menu ID and NPC text ID

    let Some(gossip_count) = u32_le_at(body, offset).map(|count| count as usize) else {
        return Vec::new();
    };
    if gossip_count > MAX_GOSSIP_ENTRIES {
        return Vec::new();
    }
    offset += 4;
    for _ in 0..gossip_count {
        if body.get(offset..offset + 10).is_none() {
            return Vec::new();
        }
        offset += 10; // option index, icon, coded, and box money
        if read_cstring(body, &mut offset).is_none() || read_cstring(body, &mut offset).is_none() {
            return Vec::new();
        }
    }

    let Some(quest_count) = u32_le_at(body, offset).map(|count| count as usize) else {
        return Vec::new();
    };
    if quest_count > MAX_GOSSIP_ENTRIES {
        return Vec::new();
    }
    offset += 4;

    let mut observations = Vec::with_capacity(quest_count + 1);
    observations.push(ProtocolObservation::QuestGiverListReceived {
        giver,
        offer_count: quest_count as u8,
    });
    for _ in 0..quest_count {
        let Some((quest, icon)) = parse_quest_offer_record(body, &mut offset) else {
            return Vec::new();
        };
        if quest != 0 {
            observations.push(ProtocolObservation::QuestOffer { giver, quest, icon });
        }
    }
    observations
}

fn parse_quest_offer_record(body: &[u8], offset: &mut usize) -> Option<(u32, u32)> {
    let quest = u32_le_at(body, *offset)?;
    let icon = u32_le_at(body, offset.checked_add(4)?)?;
    body.get(*offset..offset.checked_add(17)?)?;
    *offset += 17;
    read_cstring(body, offset)?;
    Some((quest, icon))
}

/// Stock 3.3.5a opens a single normal quest directly rather than sending a
/// list. A player-shared or non-accept-enabled dialog is not an NPC offer.
/// Require the complete stock details shape before handing off to the worker.
fn parse_quest_details(body: &[u8]) -> Option<ProtocolObservation> {
    let giver = read_guid(body, 0).filter(|giver| giver.0 != 0)?;
    let divider = read_guid(body, 8)?;
    let quest = u32_le_at(body, 16).filter(|quest| *quest != 0)?;
    if divider.0 != 0 {
        return None;
    }
    let mut offset = 20usize;
    for _ in 0..3 {
        read_cstring(body, &mut offset)?;
    }
    if body.get(offset).copied()? != 1 {
        return None;
    }
    offset = offset.checked_add(1 + 4 + 4)?;
    if body.get(offset).copied()? != 0 {
        return None;
    }
    offset += 1;
    // Choice rewards (at most six) and fixed rewards (at most four), each
    // consisting of an item ID, count, and display ID.
    for max in [6, 4] {
        let count = u32_le_at(body, offset)? as usize;
        if count > max {
            return None;
        }
        offset = offset.checked_add(4 + count * 12)?;
    }
    // Money/XP; eight reward fields; three arrays of five faction fields.
    offset = offset.checked_add(8 + 8 * 4 + 3 * 5 * 4)?;
    let emotes = u32_le_at(body, offset)? as usize;
    if emotes != 4 || offset.checked_add(4 + emotes * 8)? != body.len() {
        return None;
    }
    Some(ProtocolObservation::QuestDirectOffer { giver, quest })
}

pub(super) fn parse_quest_request_items(body: &[u8]) -> Option<ProtocolObservation> {
    use wow_state::quests::{QuestTurnInDialog, QuestTurnInStage};
    let giver = read_guid(body, 0)?;
    let quest = u32_le_at(body, 8)?;
    if body.len() < 28 {
        return None;
    }
    let completion_code = u32_le_at(body, body.len().checked_sub(16)?)?;
    Some(ProtocolObservation::QuestTurnInDialog {
        quest,
        dialog: QuestTurnInDialog {
            giver,
            stage: QuestTurnInStage::RequestItems {
                can_complete: completion_code == 3,
            },
        },
    })
}

pub(super) fn parse_quest_offer_reward(body: &[u8]) -> Option<ProtocolObservation> {
    use wow_state::quests::{FixedQuestRewards, QuestTurnInDialog, QuestTurnInStage};
    let giver = read_guid(body, 0)?;
    let quest = u32_le_at(body, 8)?;
    let mut offset = 12usize;
    let _title = read_cstring(body, &mut offset)?;
    let _reward_text = read_cstring(body, &mut offset)?;
    offset = offset.checked_add(1 + 4 + 4)?;
    let emote_count = u32_le_at(body, offset)? as usize;
    if emote_count > 64 {
        return None;
    }
    offset = offset.checked_add(4 + emote_count.checked_mul(8)?)?;
    let choice_count = u32_le_at(body, offset)? as usize;
    if choice_count > 6 {
        return None;
    }
    offset = offset.checked_add(4)?;
    let mut reward_items = Vec::with_capacity(choice_count);
    let mut reward_counts = Vec::with_capacity(choice_count);
    for _ in 0..choice_count {
        let item = u32_le_at(body, offset)?;
        let count = u32_le_at(body, offset.checked_add(4)?)?;
        // The final word is the client display id. It is not needed by policy,
        // but its presence is part of each packet record.
        u32_le_at(body, offset.checked_add(8)?)?;
        if item == 0 || count == 0 {
            return None;
        }
        reward_items.push(item);
        reward_counts.push(count);
        offset = offset.checked_add(12)?;
    }
    // AzerothCore writes up to four guaranteed item rows, eleven reward
    // words, then three five-word reputation arrays. Only the exact complete
    // tail can prove which fixed items, or none, will accompany the choice.
    let fixed_rewards = (|| {
        let count = u32_le_at(body, offset)? as usize;
        let rows = offset.checked_add(4)?;
        let tail = rows.checked_add(count.checked_mul(12)?)?;
        if count > 4
            || tail.checked_add((11 + 3 * 5) * 4) != Some(body.len())
            || giver.0 == 0
            || quest == 0
        {
            return None;
        }
        let mut items = Vec::with_capacity(count);
        for n in 0..count {
            let row = rows + n * 12;
            let (item, quantity) = (u32_le_at(body, row)?, u32_le_at(body, row + 4)?);
            if item == 0 || quantity == 0 {
                return None;
            }
            items.push((item, quantity));
        }
        Some(FixedQuestRewards {
            items,
            has_reward_spell: u32_le_at(body, tail + 5 * 4)? != 0
                || u32_le_at(body, tail + 6 * 4)? != 0,
        })
    })();
    let itemless = choice_count == 0
        && fixed_rewards
            .as_ref()
            .is_some_and(|fixed| fixed.items.is_empty() && !fixed.has_reward_spell);
    Some(ProtocolObservation::QuestTurnInDialog {
        quest,
        dialog: QuestTurnInDialog {
            giver,
            stage: QuestTurnInStage::OfferReward {
                reward_items,
                reward_counts,
                fixed_rewards,
                itemless,
            },
        },
    })
}

pub(super) fn parse_quest_query_response(body: &[u8]) -> Option<ProtocolObservation> {
    use wow_state::quests::{
        QuestDefinition, QuestItemObjective, QuestTargetKind, QuestTargetObjective,
    };
    // AzerothCore 3.3.5a writes 65 four-byte fields before the five strings.
    if body.len() < 260 {
        return None;
    }
    let read_u32 = |index: usize| -> Option<u32> {
        let offset = index.checked_mul(4)?;
        u32_le_at(body, offset)
    };
    let quest = read_u32(0)?;
    let poi_map_raw = read_u32(61)?;
    let poi_x = f32::from_bits(read_u32(62)?);
    let poi_y = f32::from_bits(read_u32(63)?);
    let mut offset = 260usize;
    let title = read_cstring(body, &mut offset)?.to_owned();
    let _objectives = read_cstring(body, &mut offset)?;
    let _details = read_cstring(body, &mut offset)?;
    let _area = read_cstring(body, &mut offset)?;
    let _completed = read_cstring(body, &mut offset)?;

    let mut raw_targets = Vec::with_capacity(4);
    for _ in 0..4 {
        let encoded = u32_le_at(body, offset)?;
        offset += 4;
        let required = u32_le_at(body, offset)?;
        offset += 4;
        let item_drop = u32_le_at(body, offset)?;
        offset += 4;
        let _source_count = u32_le_at(body, offset)?;
        offset += 4;
        let (kind, entry) = if encoded & 0x8000_0000 != 0 {
            (QuestTargetKind::GameObject, encoded & 0x7FFF_FFFF)
        } else {
            (QuestTargetKind::Creature, encoded)
        };
        raw_targets.push((kind, entry, required, item_drop));
    }
    let mut items = Vec::new();
    for _ in 0..6 {
        let item = u32_le_at(body, offset)?;
        offset += 4;
        let required = u32_le_at(body, offset)?;
        offset += 4;
        if item != 0 && required != 0 {
            items.push(QuestItemObjective { item, required });
        }
    }
    let mut texts = Vec::with_capacity(4);
    for _ in 0..4 {
        texts.push(
            read_cstring(body, &mut offset)
                .unwrap_or_default()
                .to_owned(),
        );
    }
    let targets = raw_targets
        .into_iter()
        .enumerate()
        .filter(|&(_, (_, entry, required, _))| entry != 0 && required != 0)
        .map(
            |(i, (kind, entry, required, item_drop))| QuestTargetObjective {
                slot: i,
                kind,
                entry,
                required,
                item_drop,
                text: texts.get(i).cloned().unwrap_or_default(),
            },
        )
        .collect();
    let poi_valid = poi_map_raw != u32::MAX
        && poi_x.is_finite()
        && poi_y.is_finite()
        && (poi_x != 0.0 || poi_y != 0.0);
    Some(ProtocolObservation::QuestDefinition {
        definition: QuestDefinition {
            quest,
            title,
            poi_map: poi_valid.then_some(poi_map_raw),
            poi_x: poi_valid.then_some(poi_x),
            poi_y: poi_valid.then_some(poi_y),
            targets,
            items,
        },
    })
}

pub(super) fn read_cstring<'a>(body: &'a [u8], offset: &mut usize) -> Option<&'a str> {
    let (text, next) = cstring_at(body, *offset, None).ok()?;
    *offset = next;
    Some(text)
}

fn read_guid(body: &[u8], offset: usize) -> Option<EntityId> {
    Some(EntityId(u64_le_at(body, offset)?))
}

fn parse_quest_status_entry(body: &[u8], offset: usize) -> Option<ProtocolObservation> {
    let giver = read_guid(body, offset)?;
    let status = *body.get(offset.checked_add(8)?)?;
    Some(ProtocolObservation::QuestGiverStatus { giver, status })
}
