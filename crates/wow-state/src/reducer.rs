use crate::capabilities::{OVERPOWER_SPELL, TASTE_FOR_BLOOD_PROC};
use crate::{AuthoritativeState, ProtocolObservation, StateDelta, position::MovementProvenance};
use wow_domain::EntityId;

fn reset_consumed_taste_for_blood_if_absent(
    state: &mut AuthoritativeState,
    entity: EntityId,
    delta: &mut StateDelta,
) {
    if state.session.character_guid == Some(entity.0)
        && state.capabilities.taste_for_blood_consumed
        && state
            .auras
            .self_cast_auras(entity, TASTE_FOR_BLOOD_PROC)
            .next()
            .is_none()
    {
        state.capabilities.taste_for_blood_consumed = false;
        delta.changed.push("capabilities".into());
    }
}

fn ensure_quest_giver(state: &mut AuthoritativeState, giver: EntityId) {
    state
        .entities
        .0
        .entry(giver)
        .or_insert_with(|| crate::entities::EntityState {
            id: giver,
            interactable: true,
            ..Default::default()
        });
}

fn advance_loot_generation(state: &mut AuthoritativeState, ownership: crate::LootOwnership) {
    state.inventory.loot_generation = state.inventory.loot_generation.wrapping_add(1);
    if matches!(ownership, crate::LootOwnership::Bot) {
        state.inventory.bot_loot_generation = state.inventory.bot_loot_generation.wrapping_add(1);
    }
}

fn retire_giver_offers(
    quests: &mut crate::quests::QuestState,
    giver: wow_domain::EntityId,
) -> bool {
    let before = quests.offers.len();
    quests.offers.retain(|_, offer| offer.giver != giver);
    quests.offers.len() != before
}

// A negative request-items dialog is evidence only of the requirements
// at the time the server generated it. A changed requirement can justify
// asking again, not upgrading that negative dialog into a reward offer.
fn retire_unready_turn_ins(
    state: &mut AuthoritativeState,
    delta: &mut StateDelta,
    eligible: impl Fn(u32, &crate::quests::QuestState) -> bool,
) {
    let stale: Vec<_> = state
        .quests
        .turn_in
        .iter()
        .filter_map(|(&quest, dialog)| {
            (matches!(
                dialog.stage,
                crate::quests::QuestTurnInStage::RequestItems {
                    can_complete: false
                }
            ) && eligible(quest, &state.quests))
            .then_some(quest)
        })
        .collect();
    if !stale.is_empty() {
        for quest in stale {
            state.quests.turn_in.remove(&quest);
        }
        delta.changed.push("quests".into());
    }
}

fn retire_unready_turn_ins_for_items(
    state: &mut AuthoritativeState,
    delta: &mut StateDelta,
    increased: impl Fn(u32) -> bool,
) {
    retire_unready_turn_ins(state, delta, |quest, quests| {
        quests.definitions.get(&quest).is_some_and(|definition| {
            definition
                .items
                .iter()
                .any(|objective| increased(objective.item))
                || definition
                    .targets
                    .iter()
                    .any(|objective| objective.item_drop != 0 && increased(objective.item_drop))
        })
    });
}

fn record_quest_completion(state: &mut AuthoritativeState, quest: u32) {
    if !state.quests.completed.contains(&quest) {
        state.quests.completed.push(quest);
    }
}

fn mark_entity_changed(delta: &mut StateDelta, entity: EntityId, sections: &[&str]) {
    delta.touched_entities.push(entity);
    delta
        .changed
        .extend(sections.iter().map(|section| (*section).into()));
}

fn enter_character_world(state: &mut AuthoritativeState, character: u64) {
    let previous = state.session.character_guid;
    if state.session.in_world || previous.is_some() {
        clear_world_transients(state);
        if previous != Some(character) || character == 0 {
            state.position = Default::default();
            state.session.homebind = None;
            state.session.new_mail = false;
            state.quests = Default::default();
            state.inventory = Default::default();
            state.professions = Default::default();
            state.capabilities = Default::default();
            state.group = Default::default();
        }
    }
}

fn clear_world_transients(state: &mut AuthoritativeState) {
    state.taxi.menu = None;
    state.taxi.in_flight = false;
    state.taxi.awaiting_flight = false;
    state.entities = Default::default();
    state.auras = Default::default();
    state.battleground = Default::default();
    state.transport = Default::default();
    state.control = Default::default();
    state.life = Default::default();
    state.pet = Default::default();
    state.totems = Default::default();
    state.trainer = Default::default();
    state.active_casts.clear();
    state.observed_pvp_pressure.clear();
    state.last_environmental_damage = None;
    state.capabilities.overpower_combo = None;
    state.capabilities.taste_for_blood_consumed = false;
    // A world transition drops local member objects, not server membership.
    // A previously observed group remains uncertain until a fresh roster or leave.
    if state.group.lifecycle == crate::group::GroupLifecycle::Solo {
        state.group.clear_observed_roster();
    } else {
        state.group.invalidate_observed_roster();
    }
    state.quests.journal_authoritative = false;
    state.quests.giver_status.clear();
    state.quests.offers.clear();
    state.quests.turn_in.clear();
    state.inventory.current_loot = None;
    state.inventory.current_loot_owner = None;
    state.inventory.vendor = None;
    state.inventory.vendor_inventory = None;
    state.inventory.money_authoritative = false;
    state.inventory.money = 0;
    state.inventory.items.clear();
    state.inventory.totals_authoritative = false;
    state.inventory.instances.clear();
    state.inventory.free_slots = 0;
    state.inventory.free_slots_authoritative = false;
    state.inventory.equipped_items.clear();
    state.inventory.equipped_item_instances.clear();
    state.inventory.equipped_ranged_item = None;
    state.inventory.instances_authoritative = false;
    state.inventory.equipment_slots_authoritative = false;
    state.inventory.owned_item_permanent_enchants.clear();
    state.inventory.equipment_authoritative = false;
    state.inventory.equipment_condition = Default::default();
    state.inventory.trade = Default::default();
    state.inventory.auction = Default::default();
    state.inventory.mailbox = Default::default();
    state.inventory.bank = Default::default();
    state.inventory.bank_items = None;
    state.inventory.auction_owned_evidence.clear();
}

fn backpack_totals(
    inventory: &crate::inventory::InventoryState,
) -> std::collections::BTreeMap<u32, u32> {
    let mut counts = std::collections::BTreeMap::new();
    for stack in inventory.instances.values() {
        let count = counts.entry(stack.item).or_insert(0u32);
        *count = count.saturating_add(stack.count);
    }
    counts
}

/// Full observation boundary. Keep the reducer revision monotonic; only carry
/// authentication metadata across an explicit entry, never prior world facts.
fn reset_session_observations(
    state: &mut AuthoritativeState,
    delta: &mut StateDelta,
    keep_auth: bool,
) {
    let revision = state.revision;
    let authenticated = keep_auth && state.session.authenticated;
    let realm = if keep_auth {
        state.session.realm.take()
    } else {
        None
    };
    *state = AuthoritativeState::default();
    state.revision = revision;
    state.session.authenticated = authenticated;
    state.session.realm = realm;
    delta.changed.extend(
        [
            "session",
            "position",
            "entities",
            "inventory",
            "life",
            "quests",
            "professions",
            "trainer",
            "group",
            "capabilities",
            "control",
            "auras",
            "battleground",
            "desync",
            "transport",
            "pet",
            "totems",
            "active_casts",
            "environmental_damage",
        ]
        .map(str::to_owned),
    );
}

pub fn reduce(state: &mut AuthoritativeState, observation: ProtocolObservation) -> StateDelta {
    reduce_with_movement_provenance(state, observation, MovementProvenance::Server)
}

/// Share ordinary position/control projection; provenance describes the pose
/// evidence without turning local movement into server confirmation.
pub fn reduce_with_movement_provenance(
    state: &mut AuthoritativeState,
    observation: ProtocolObservation,
    provenance: MovementProvenance,
) -> StateDelta {
    let mut delta = StateDelta::default();
    if matches!(
        &observation,
        ProtocolObservation::MovementPrediction(_)
            | ProtocolObservation::ManualFallLandWritten { .. }
            | ProtocolObservation::FacingWritten { .. }
            | ProtocolObservation::StopWritten { .. }
    ) {
        delta.revision = state.revision;
        return delta;
    }
    if provenance.is_prediction()
        && !matches!(
            &observation,
            ProtocolObservation::PlayerPosition { .. }
                | ProtocolObservation::ControlledMover {
                    mover: Some(_),
                    position: Some(_),
                    ..
                }
        )
    {
        delta.revision = state.revision;
        return delta;
    }
    if provenance.is_prediction()
        && (matches!(&observation, ProtocolObservation::ControlledMover { mover, .. } if *mover != state.control.mover)
            || matches!(&observation, ProtocolObservation::PlayerPosition { .. } if state.control.mover.is_some()))
    {
        delta.revision = state.revision;
        return delta;
    }
    match observation {
        ProtocolObservation::EnvironmentalDamage(damage) => {
            if provenance.is_server()
                && state.session.in_world
                && !state.session.awaiting_world_entry
                && state.session.world_entry_revision.is_some()
                && damage.victim.0 != 0
                && state.session.character_guid == Some(damage.victim.0)
                && state
                    .position
                    .player
                    .is_some_and(|position| position.map == damage.map)
            {
                state.last_environmental_damage = Some(damage);
                delta.changed.push("environmental_damage".into());
            }
        }
        ProtocolObservation::TaxiClientAvailable {
            attended,
            headless_completion,
        } if state.session.in_world => {
            state.taxi.attended = attended;
            state.taxi.headless_completion = headless_completion;
            delta.changed.push("taxi".into());
        }
        ProtocolObservation::TaxiMenu(menu)
            if state.session.in_world && !state.taxi.blocks_commands() =>
        {
            state.taxi.menu_generation = state.taxi.menu_generation.wrapping_add(1);
            state.taxi.menu = Some(menu);
            delta.changed.push("taxi".into());
        }
        ProtocolObservation::TaxiActivationReply { accepted } if state.session.in_world => {
            state.taxi.observe_reply(accepted);
            delta.changed.push("taxi".into());
        }
        ProtocolObservation::TaxiClientAvailable { .. }
        | ProtocolObservation::TaxiMenu(_)
        | ProtocolObservation::TaxiActivationReply { .. } => {}
        ProtocolObservation::ProjectionPerformance(_)
        | ProtocolObservation::SocialChat { .. }
        | ProtocolObservation::FacingWritten { .. }
        | ProtocolObservation::StopWritten { .. }
        | ProtocolObservation::MovementPrediction(_)
        | ProtocolObservation::ManualFallLandWritten { .. }
        | ProtocolObservation::QuestDirectOffer { .. } => {}
        ProtocolObservation::Authenticated { realm } => {
            let reset = state.session.in_world
                || state.session.character_guid.is_some()
                || state.session.awaiting_world_entry;
            if reset {
                reset_session_observations(state, &mut delta, false);
                state.session.awaiting_world_entry = true;
            } else {
                delta.changed.push("session".into());
            }
            state.session.authenticated = true;
            state.session.realm = realm;
        }
        ProtocolObservation::EnteredWorld {
            character_guid,
            position,
        } => {
            let reset = state.session.in_world
                || state.session.character_guid.is_some()
                || state.session.awaiting_world_entry;
            if reset {
                reset_session_observations(state, &mut delta, true);
            }
            state.session.awaiting_world_entry = false;
            state.session.world_entry_revision = Some(state.revision.next());
            state.capabilities.talent_group_count = None;
            state.capabilities.active_talent_group = None;
            state.capabilities.unspent_talent_points = None;
            state.capabilities.talent_observation = None;
            state.capabilities.talent_groups = None;
            state.capabilities.active_talents.clear();
            state.capabilities.active_glyph_properties = None;
            state.capabilities.specialization_tree = None;
            if !reset {
                delta.changed.push("capabilities".into());
            }
            delta.changed.push("specialization".into());
            state.session.in_world = true;
            state.session.character_guid = Some(character_guid);
            state.position.player = position;
            state.position.provenance = if position.is_some() {
                MovementProvenance::Server
            } else {
                MovementProvenance::Unknown
            };
            state.position.moving = false;
            state.position.flags = 0;
            state.position.client_time = 0;
            if !reset {
                delta.changed.extend(["session".into(), "position".into()]);
            }
        }
        // A map-change indication alone cannot reopen an explicitly closed
        // session. Wait for an explicit new world entry instead.
        ProtocolObservation::WorldChanged { .. } if state.session.awaiting_world_entry => {}
        ProtocolObservation::WorldChanged {
            character_guid,
            position,
        } => {
            // A socket reconnect can resume an existing character and doesn't
            // establish vacancy. An observed cross-map transfer is different:
            // stock RemovePlayerFromMap -> Unit::RemoveFromWorld unsummons.
            let changed_map = state.session.in_world
                && state.session.character_guid == Some(character_guid)
                && state
                    .position
                    .player
                    .is_some_and(|from| from.map != position.map);
            if state.session.in_world || state.session.character_guid.is_some() {
                enter_character_world(state, character_guid);
            } else {
                clear_world_transients(state);
            }
            if state.session.character_guid != Some(character_guid)
                || state.session.world_entry_revision.is_none()
            {
                state.session.world_entry_revision = Some(state.revision.next());
            }
            if changed_map {
                state.totems.confirm_all_vacant();
            }
            state.session.in_world = true;
            state.session.character_guid = Some(character_guid);
            state.position.player = Some(position);
            state.position.provenance = MovementProvenance::Server;
            state.position.moving = false;
            state.position.flags = 0;
            state.position.client_time = 0;
            delta.changed.extend(
                [
                    "session",
                    "position",
                    "entities",
                    "auras",
                    "battleground",
                    "transport",
                    "control",
                    "pet",
                    "totems",
                    "active_casts",
                    "environmental_damage",
                    "group",
                    "quests",
                    "inventory",
                    "professions",
                    "capabilities",
                    "trainer",
                ]
                .map(str::to_owned),
            );
        }
        ProtocolObservation::LeftWorld => {
            reset_session_observations(state, &mut delta, false);
            state.session.awaiting_world_entry = true;
        }
        ProtocolObservation::PlayerPosition {
            position,
            moving,
            flags,
            client_time,
        } => {
            state.position.player = Some(position);
            state.position.provenance = provenance;
            state.position.moving = moving;
            state.position.flags = flags;
            state.position.client_time = client_time;
            delta.changed.push("position".into());
        }
        ProtocolObservation::RunSpeedChanged { yards_per_second } => {
            if yards_per_second.is_finite() && (0.1..=100.0).contains(&yards_per_second) {
                state.position.run_speed_yards_per_second = Some(yards_per_second);
                delta.changed.push("position".into());
            }
        }
        ProtocolObservation::ControlledMover {
            mover,
            position,
            flags,
        } => {
            if state.control.mover != mover || mover.is_none() {
                state.control.abilities.clear();
            }
            if mover.is_some() && state.capabilities.overpower_combo.take().is_some() {
                delta.changed.push("capabilities".into());
            }
            state.control.mover = mover;
            state.control.mover_position = mover.and(position);
            state.control.position_provenance = if state.control.mover_position.is_some() {
                provenance
            } else {
                MovementProvenance::Unknown
            };
            state.control.movement_flags = if mover.is_some() { flags } else { 0 };
            delta.changed.push("control".into());
        }
        ProtocolObservation::ControlledAbilities { mover, spells } => {
            if state.control.mover == Some(mover) {
                state.control.abilities = spells.into_iter().collect();
                delta.changed.push("control".into());
            }
        }
        ProtocolObservation::Transport { state: transport } => {
            if state.transport != transport {
                state.transport = transport;
                delta.changed.push("transport".into());
            }
        }
        ProtocolObservation::PetControl {
            pet,
            reaction,
            abilities,
        } => {
            state.pet.control_known = true;
            state.pet.guid = pet;
            state.pet.reaction = reaction;
            state.pet.abilities = abilities;
            delta.changed.push("pet".into());
        }
        ProtocolObservation::OwnedTotemCreated { owner, totem } => {
            if state.session.in_world
                && owner.0 != 0
                && totem.guid != owner
                && state.session.character_guid == Some(owner.0)
                && state.totems.record(totem)
            {
                delta.changed.push("totems".into());
            }
        }
        ProtocolObservation::AutoRepeatCancelled { owner, unit } => {
            // The stock owner emits this with the totem's GUID on unsummon.
            // Generic object removal is also used for visibility loss.
            if state.session.in_world
                && state.session.character_guid == Some(owner.0)
                && owner != unit
                && state.totems.retire(unit)
            {
                delta.changed.push("totems".into());
            }
        }
        ProtocolObservation::CastFailed { .. } | ProtocolObservation::SpellEvaded { .. } => {}
        ProtocolObservation::CastStarted {
            caster,
            spell,
            started_at_ms,
            ends_at_ms,
        } => {
            if spell != 0 && ends_at_ms > started_at_ms {
                state.active_casts.insert(
                    caster,
                    crate::ActiveCastState {
                        spell,
                        started_at_ms,
                        ends_at_ms,
                    },
                );
                mark_entity_changed(&mut delta, caster, &["active_casts"]);
            }
        }
        ProtocolObservation::CastFinished { caster, spell } => {
            // Stock 36936 has SPELL_EFFECT_DESTROY_ALL_TOTEMS. A server
            // spell-go for the local Shaman is distinct from a cast request.
            if spell == 36936
                && state.session.in_world
                && state.capabilities.class_id == Some(7)
                && state.session.character_guid == Some(caster.0)
            {
                state.totems.confirm_all_vacant();
                delta.changed.push("totems".into());
            }
            if spell == OVERPOWER_SPELL && state.session.character_guid == Some(caster.0) {
                state.capabilities.overpower_combo = None;
                state.capabilities.taste_for_blood_consumed = state
                    .auras
                    .self_cast_auras(caster, TASTE_FOR_BLOOD_PROC)
                    .next()
                    .is_some();
                delta.changed.push("capabilities".into());
            }
            let matches_spell = spell == 0
                || state
                    .active_casts
                    .get(&caster)
                    .is_some_and(|active| active.spell == spell);
            if matches_spell && state.active_casts.remove(&caster).is_some() {
                mark_entity_changed(&mut delta, caster, &["active_casts"]);
            }
        }
        ProtocolObservation::CastUpdated { caster, ends_at_ms } => {
            if let Some(active) = state.active_casts.get_mut(&caster) {
                active.ends_at_ms = ends_at_ms;
                if ends_at_ms == 0 {
                    state.active_casts.remove(&caster);
                }
                mark_entity_changed(&mut delta, caster, &["active_casts"]);
            }
        }
        ProtocolObservation::CorpseLocation { position } => {
            if state.life.corpse != position {
                state.life.corpse = position;
                state.life.recovery_generation = state.life.recovery_generation.wrapping_add(1);
            }
            delta.changed.push("life".into());
        }
        ProtocolObservation::CorpseReclaimDelay { ready_at_ms } => {
            state.life.reclaim_ready_at_ms = ready_at_ms;
            delta.changed.push("life".into());
        }
        ProtocolObservation::EntityUpsert { entity } => {
            let entity_id = entity.id;
            if state.session.character_guid == Some(entity_id.0)
                && let Some(flags) = entity.unit_flags
            {
                state.taxi.observe_unit_flags(flags);
                delta.changed.push("taxi".into());
            }
            let player_leveled = state.session.character_guid == Some(entity_id.0)
                && state
                    .entities
                    .0
                    .get(&entity_id)
                    .and_then(|old| old.level)
                    .zip(entity.level)
                    .is_some_and(|(old, new)| new > old);
            if state.session.character_guid == Some(entity_id.0)
                && entity.is_dead()
                && state
                    .entities
                    .0
                    .get(&entity_id)
                    .is_some_and(|old| !old.is_dead())
            {
                state.life.corpse = None;
                state.life.recovery_generation = state.life.recovery_generation.wrapping_add(1);
                state.active_casts.remove(&entity_id);
                state.capabilities.overpower_combo = None;
                state.capabilities.taste_for_blood_consumed = state
                    .auras
                    .self_cast_auras(entity_id, TASTE_FOR_BLOOD_PROC)
                    .next()
                    .is_some();
                delta.changed.extend(["life".into(), "capabilities".into()]);
            }
            if entity.is_dead() {
                if state.session.character_guid == Some(entity_id.0) {
                    if state
                        .entities
                        .0
                        .get(&entity_id)
                        .is_none_or(|old| !old.is_dead())
                    {
                        state.totems.confirm_all_vacant();
                        delta.changed.push("totems".into());
                    }
                } else if state.totems.retire(entity_id) {
                    delta.changed.push("totems".into());
                }
            }
            // A terminal entity life, identity or map transition invalidates the
            // matching threat sample. Do not carry a table across a respawn.
            let threat_scope_changed = entity.is_dead()
                || state.entities.0.get(&entity_id).is_some_and(|old| {
                    old.is_dead()
                        || (old.entry != 0 && entity.entry != 0 && old.entry != entity.entry)
                        || old
                            .position
                            .zip(entity.position)
                            .is_some_and(|(a, b)| a.map != b.map)
                });
            if threat_scope_changed && state.group.observed_threat.remove(&entity_id).is_some() {
                delta.changed.push("group".into());
            }
            if provenance.is_server() {
                use crate::entities::{EntityKind, FactionReaction};
                let owner = state.session.character_guid.map(EntityId);
                if owner == Some(entity_id)
                    && (entity.is_dead() || entity.in_combat() == Some(false))
                {
                    state.observed_pvp_pressure.clear();
                } else if owner != Some(entity_id) {
                    let eligible = entity.kind == EntityKind::Player
                        && entity.hostile
                        && !entity.is_dead()
                        && entity.faction_reaction != FactionReaction::Friendly
                        && entity.in_combat() == Some(true)
                        && state
                            .position
                            .player
                            .zip(entity.position)
                            .is_some_and(|(a, b)| {
                                a.map == b.map
                                    && a.point.is_finite()
                                    && b.point.is_finite()
                                    && a.point.distance(b.point) <= 40.
                            });
                    if !eligible || threat_scope_changed {
                        state.observed_pvp_pressure.remove(&entity_id);
                    }
                    if eligible && entity.target == owner && owner.is_some() {
                        state.observed_pvp_pressure.insert(entity_id);
                    }
                }
            }
            state.entities.0.insert(entity_id, entity);
            if player_leveled {
                state.trainer = Default::default();
                delta.changed.push("trainer".into());
            }
            mark_entity_changed(&mut delta, entity_id, &["entities"]);
        }
        ProtocolObservation::EntityRemoved { entity } => {
            if state.group.observed_threat.remove(&entity).is_some() {
                delta.changed.push("group".into());
            }

            state.observed_pvp_pressure.remove(&entity);
            state.entities.0.remove(&entity);
            if state.active_casts.remove(&entity).is_some() {
                delta.changed.push("active_casts".into());
            }
            state.auras.full_snapshot_revision.remove(&entity);
            state.auras.weakened_soul_removed_revision.remove(&entity);
            if state.auras.by_entity.remove(&entity).is_some() {
                delta.changed.push("auras".into());
            }
            if state
                .capabilities
                .overpower_combo
                .is_some_and(|(target, _)| {
                    target == entity || state.session.character_guid == Some(entity.0)
                })
            {
                state.capabilities.overpower_combo = None;
                delta.changed.push("capabilities".into());
            }
            reset_consumed_taste_for_blood_if_absent(state, entity, &mut delta);
            if state.capabilities.combo_points.remove(&entity).is_some() {
                delta.changed.push("capabilities".into());
            }
            if state.control.mover == Some(entity) {
                state.control = Default::default();
                delta.changed.push("control".into());
            }
            let removed_giver_status = state.quests.giver_status.remove(&entity).is_some();
            let removed_offers = retire_giver_offers(&mut state.quests, entity);
            let turn_in_count = state.quests.turn_in.len();
            state
                .quests
                .turn_in
                .retain(|_, dialog| dialog.giver != entity);
            if removed_giver_status || removed_offers || state.quests.turn_in.len() != turn_in_count
            {
                delta.changed.push("quests".into());
            }
            if state.inventory.vendor == Some(entity) {
                state.inventory.vendor = None;
                state.inventory.vendor_inventory = None;
            }
            if state.inventory.bank.banker == Some(entity) {
                state.inventory.bank = Default::default();
            }
            if state.inventory.current_loot == Some(entity) {
                state.inventory.current_loot = None;
                if let Some(ownership) = state.inventory.current_loot_owner.take() {
                    advance_loot_generation(state, ownership);
                } else {
                    state.inventory.loot_generation =
                        state.inventory.loot_generation.wrapping_add(1);
                }
            }
            if state.inventory.trade.partner == Some(entity) {
                state.inventory.trade.open = false;
                state.inventory.trade.generation = state.inventory.trade.generation.wrapping_add(1);
            }
            let trainer_removed = state.trainer.trainer == Some(entity);
            if trainer_removed {
                state.trainer = Default::default();
            }
            if trainer_removed {
                mark_entity_changed(&mut delta, entity, &["entities", "inventory", "trainer"]);
            } else {
                mark_entity_changed(&mut delta, entity, &["entities", "inventory"]);
            }
        }
        ProtocolObservation::CreatureKilled { victim, .. } => {
            if state.group.observed_threat.remove(&victim).is_some() {
                delta.changed.push("group".into());
            }
            if state.totems.retire(victim) {
                delta.changed.push("totems".into());
            }
            if let Some(entity) = state.entities.0.get_mut(&victim) {
                entity.mark_dead();
                mark_entity_changed(&mut delta, victim, &["entities"]);
            }
        }
        ProtocolObservation::InventoryCount { item, count } => {
            if count
                > state
                    .inventory
                    .items
                    .get(&item)
                    .copied()
                    .unwrap_or_default()
            {
                retire_unready_turn_ins_for_items(state, &mut delta, |id| id == item);
            }
            if count == 0 {
                state.inventory.items.remove(&item);
            } else {
                state.inventory.items.insert(item, count);
            }
            delta.changed.push("inventory".into());
        }
        ProtocolObservation::InventoryTotalsUnavailable => {
            state.inventory.totals_authoritative = false;
            state.inventory.items = backpack_totals(&state.inventory);
            delta.changed.push("inventory".into());
        }
        ProtocolObservation::InventoryTotals { items } => {
            if !state.quests.turn_in.is_empty() {
                let increased: std::collections::BTreeSet<_> = items
                    .iter()
                    .filter_map(|(&item, &count)| {
                        (count
                            > state
                                .inventory
                                .items
                                .get(&item)
                                .copied()
                                .unwrap_or_default())
                        .then_some(item)
                    })
                    .collect();
                retire_unready_turn_ins_for_items(state, &mut delta, |id| increased.contains(&id));
            }
            state.inventory.totals_authoritative = true;
            state.inventory.items = items;
            delta.changed.push("inventory".into());
        }
        ProtocolObservation::AuctionInspectionObserved(inspection) => {
            if state.session.in_world
                && state.session.character_guid == Some(inspection.scope.owner.0)
                && inspection.scope.writer != 0
                && inspection.scope.house != 0
                && inspection.scope.auctioneer.0 != 0
                && inspection.item != 0
                && inspection.source_guid.0 != 0
                && inspection.source_count != 0
                && inspection.source_created_at != 0
                && inspection.observed_at_ms != 0
                && inspection.total as usize == inspection.rows.len()
            {
                state.inventory.auction.inspection = Some(inspection);
                delta.changed.push("inventory".into());
            }
        }
        ProtocolObservation::AuctionListingRejected(receipt) => {
            if state.session.in_world
                && state.session.character_guid == Some(receipt.scope.owner.0)
                && receipt.error != 0
                && receipt.source_guid.0 != 0
                && state
                    .inventory
                    .auction
                    .inspection
                    .as_ref()
                    .is_some_and(|view| {
                        view.scope == receipt.scope
                            && view.item == receipt.item
                            && view.source_guid == receipt.source_guid
                            && view.source_count == receipt.count
                    })
            {
                state.inventory.auction.last_rejected_listing = Some(receipt);
                state.inventory.auction.inspection = None;
                delta.changed.push("inventory".into());
            }
        }
        ProtocolObservation::AuctionListingConfirmed(receipt) => {
            if state.session.in_world
                && state.session.character_guid == Some(receipt.scope.owner.0)
                && receipt.id != 0
                && receipt.source_guid.0 != 0
                && receipt.count != 0
                && state
                    .inventory
                    .auction
                    .inspection
                    .as_ref()
                    .is_some_and(|view| {
                        view.scope == receipt.scope
                            && view.item == receipt.item
                            && view.source_guid == receipt.source_guid
                            && view.source_count == receipt.count
                    })
            {
                state.inventory.auction.last_listing = Some(receipt);
                state.inventory.auction.inspection = None;
                delta.changed.push("inventory".into());
            }
        }
        ProtocolObservation::AuctionOwnedObserved { items } => {
            let mut evidence = std::collections::BTreeMap::new();
            for item in items {
                if !state.inventory.instances_authoritative
                    || !state
                        .inventory
                        .instances
                        .get(&item.guid)
                        .is_some_and(|instance| {
                            instance.item == item.item
                                && instance.count == item.count
                                && instance.backpack_slot == item.backpack_slot
                        })
                {
                    continue;
                }
                if evidence.insert(item.guid, item).is_some() {
                    evidence.clear();
                    break;
                }
            }
            state.inventory.auction_owned_evidence = evidence;
            delta.changed.push("inventory".into());
        }
        ProtocolObservation::InventoryInstancesUnavailable => {
            state.inventory.auction_owned_evidence.clear();
            state.inventory.instances.clear();
            state.inventory.instances_authoritative = false;
            if !state.inventory.totals_authoritative {
                state.inventory.items.clear();
            }
            delta.changed.push("inventory".into());
        }
        ProtocolObservation::ItemTemplate { item, metadata } => {
            state.inventory.item_metadata.insert(item, metadata);
            delta.changed.push("inventory".into());
        }
        ProtocolObservation::InventoryInstances { items } => {
            state.inventory.instances = items
                .into_iter()
                .map(|instance| (instance.guid, instance))
                .collect();
            state.inventory.instances_authoritative = true;
            state
                .inventory
                .auction_owned_evidence
                .retain(|guid, proof| {
                    state.inventory.instances.get(guid).is_some_and(|item| {
                        item.item == proof.item
                            && item.count == proof.count
                            && item.backpack_slot == proof.backpack_slot
                    })
                });
            if !state.inventory.totals_authoritative {
                let items = backpack_totals(&state.inventory);
                if !state.quests.turn_in.is_empty() {
                    let increased: std::collections::BTreeSet<_> = items
                        .iter()
                        .filter_map(|(&item, &count)| {
                            (count
                                > state
                                    .inventory
                                    .items
                                    .get(&item)
                                    .copied()
                                    .unwrap_or_default())
                            .then_some(item)
                        })
                        .collect();
                    retire_unready_turn_ins_for_items(state, &mut delta, |id| {
                        increased.contains(&id)
                    });
                }
                state.inventory.items = items;
            }
            delta.changed.push("inventory".into());
        }
        ProtocolObservation::OwnedItemPermanentEnchants { slots } => {
            state.inventory.owned_item_permanent_enchants = slots;
            delta.changed.push("inventory".into());
        }
        ProtocolObservation::EquipmentCondition(condition) => {
            state.inventory.equipment_condition = condition;
            delta.changed.push("inventory".into());
        }
        ProtocolObservation::InventoryFreeSlots { count } => {
            state.inventory.free_slots = count;
            state.inventory.free_slots_authoritative = true;
            delta.changed.push("inventory".into());
        }
        ProtocolObservation::InventoryFreeSlotsUnavailable => {
            state.inventory.free_slots = 0;
            state.inventory.free_slots_authoritative = false;
            delta.changed.push("inventory".into());
        }
        ProtocolObservation::EquippedRangedItemUnavailable => {
            state.inventory.equipped_ranged_item = None;
            state.inventory.equipment_authoritative = false;
            delta.changed.push("inventory".into());
        }
        ProtocolObservation::EquippedRangedItem { item } => {
            state.inventory.equipped_ranged_item = item;
            state.inventory.equipment_authoritative = true;
            delta.changed.push("inventory".into());
        }
        ProtocolObservation::EquippedItems { items, instances } => {
            state.inventory.equipment_slots_authoritative = items.is_some();
            state.inventory.equipped_items = items.unwrap_or_default();
            state.inventory.equipped_item_instances = instances.unwrap_or_default();
            delta.changed.push("inventory".into());
        }
        ProtocolObservation::Money { copper } => {
            if !state.inventory.money_authoritative || copper > state.inventory.money {
                retire_unready_turn_ins(state, &mut delta, |_, _| true);
            }
            state.inventory.money = copper;
            state.inventory.money_authoritative = true;
            delta.changed.push("inventory".into());
        }
        ProtocolObservation::MoneyUnavailable => {
            state.inventory.money = 0;
            state.inventory.money_authoritative = false;
            delta.changed.push("inventory".into());
        }
        ProtocolObservation::LootOpened { target, ownership } => {
            state.inventory.current_loot = Some(target);
            state.inventory.current_loot_owner = Some(ownership);
            advance_loot_generation(state, ownership);
            delta.changed.push("inventory".into());
        }
        ProtocolObservation::LootRejected { .. }
        | ProtocolObservation::LootReleasedWithoutWindow { .. } => {}
        ProtocolObservation::LootClosed { ownership } => {
            // A delayed release cannot close a window opened by a different
            // owner. With no current owner, retain the receipt as a generation
            // update; it still cannot prove any particular item was received.
            if state
                .inventory
                .current_loot_owner
                .is_none_or(|owner| owner == ownership)
            {
                state.inventory.current_loot = None;
                state.inventory.current_loot_owner = None;
                advance_loot_generation(state, ownership);
                delta.changed.push("inventory".into());
            }
        }
        ProtocolObservation::LootInterrupted {
            target,
            server_confirmed,
        } => {
            if state.inventory.current_loot == Some(target)
                && state.inventory.current_loot_owner == Some(crate::LootOwnership::Bot)
            {
                state.inventory.current_loot = None;
                state.inventory.current_loot_owner = None;
                if server_confirmed {
                    advance_loot_generation(state, crate::LootOwnership::Bot);
                }
                delta.changed.push("inventory".into());
            }
        }
        ProtocolObservation::VendorOpened { vendor } => {
            if state.inventory.vendor != Some(vendor) {
                state.inventory.vendor_inventory = None;
            }
            state.inventory.vendor = Some(vendor);
            delta.changed.push("inventory".into());
        }
        ProtocolObservation::VendorInventory { vendor, offers } => {
            state.inventory.vendor = Some(vendor);
            state.inventory.vendor_inventory =
                Some(crate::inventory::VendorInventory { vendor, offers });
            delta.changed.push("inventory".into());
        }
        ProtocolObservation::VendorStockUpdated {
            vendor,
            slot,
            stock,
            purchased_lots: _,
        } => {
            if let Some(inventory) = state
                .inventory
                .vendor_inventory
                .as_mut()
                .filter(|inventory| inventory.vendor == vendor)
                && let Some(offer) = inventory.offers.iter_mut().find(|offer| offer.slot == slot)
            {
                offer.stock = stock;
                delta.changed.push("inventory".into());
            }
        }
        ProtocolObservation::VendorClosed => {
            state.inventory.vendor = None;
            state.inventory.vendor_inventory = None;
            delta.changed.push("inventory".into());
        }
        ProtocolObservation::TrainerList {
            trainer,
            trainer_type,
            offers,
        } => {
            state.trainer = crate::trainer::TrainerState {
                trainer: Some(trainer),
                trainer_type: Some(trainer_type),
                offers,
            };
            delta.changed.push("trainer".into());
        }
        ProtocolObservation::Trade(trade) => {
            state.inventory.trade = trade;
            delta.changed.push("inventory".into());
        }
        ProtocolObservation::Auction(auction) => {
            state.inventory.auction = auction;
            delta.changed.push("inventory".into());
        }
        ProtocolObservation::HomebindObserved { position } => {
            if state.session.in_world && position.point.is_finite() {
                state.session.homebind = Some(position);
                delta.changed.push("session".into());
            }
        }
        ProtocolObservation::NewMailObserved => {
            if state.session.in_world {
                state.session.new_mail = true;
                delta.changed.push("session".into());
            }
        }
        ProtocolObservation::MailTakeResult { .. } => {}
        ProtocolObservation::Mailbox(mailbox) => {
            state.session.new_mail = false;
            delta.changed.push("session".into());
            let generation = state.inventory.mailbox.generation.saturating_add(1);
            state.inventory.mailbox = mailbox;
            state.inventory.mailbox.generation = generation;
            state.inventory.mailbox.authoritative = true;
            delta.changed.push("inventory".into());
        }
        ProtocolObservation::BankItemsObserved { items } => {
            state.inventory.bank_items = items.and_then(|items| {
                let mut slots = std::collections::BTreeMap::new();
                let mut guids = std::collections::BTreeSet::new();
                for item in items {
                    if !(39..=66).contains(&item.bank_slot)
                        || item.guid.0 == 0
                        || item.item == 0
                        || item.count == 0
                        || !guids.insert(item.guid)
                        || slots.insert(item.bank_slot, item).is_some()
                    {
                        return None;
                    }
                }
                Some(slots)
            });
            delta.changed.push("inventory".into());
        }
        ProtocolObservation::BankItemTransferRejected { .. } => {}
        ProtocolObservation::BankOpened { banker } => {
            state.inventory.bank = crate::inventory::BankState {
                authoritative: true,
                banker: Some(banker),
            };
            delta.changed.push("inventory".into());
        }
        ProtocolObservation::QuestGiverStatus { giver, status } => {
            state.quests.giver_status.insert(giver, status);
            if !crate::quests::quest_giver_has_available_quest(status) {
                retire_giver_offers(&mut state.quests, giver);
            }
            ensure_quest_giver(state, giver);
            mark_entity_changed(&mut delta, giver, &["quests", "entities"]);
        }
        ProtocolObservation::QuestGiverListReceived { giver, .. } => {
            if retire_giver_offers(&mut state.quests, giver) {
                delta.changed.push("quests".into());
            }
        }
        ProtocolObservation::QuestOffer { giver, quest, icon } => {
            if !state.quests.active.contains_key(&quest) && !state.quests.completed.contains(&quest)
            {
                state
                    .quests
                    .offers
                    .insert(quest, crate::quests::QuestOffer { giver, icon });
                ensure_quest_giver(state, giver);
                mark_entity_changed(&mut delta, giver, &["quests", "entities"]);
            }
        }
        ProtocolObservation::QuestAccepted { quest } => {
            state.quests.active.entry(quest).or_default();
            state.quests.offers.remove(&quest);
            delta.changed.push("quests".into());
        }
        ProtocolObservation::QuestLogFull => {
            state.quests.log_full_reported = true;
            delta.changed.push("quests".into());
        }
        ProtocolObservation::QuestGiverInvalid { .. } => {}
        ProtocolObservation::QuestDefinition { definition } => {
            state
                .quests
                .definitions
                .insert(definition.quest, definition);
            delta.changed.push("quests".into());
        }
        ProtocolObservation::QuestTurnInDialog { quest, dialog } => {
            state.quests.turn_in.insert(quest, dialog);
            delta.changed.push("quests".into());
        }
        ProtocolObservation::QuestJournalObserved => {
            state.quests.journal_authoritative = true;
            state.quests.log_full_reported = false;
            delta.changed.push("quests".into());
        }
        ProtocolObservation::QuestProgress {
            quest,
            objectives,
            complete,
        } => {
            let changed = state.quests.active.get(&quest).is_none_or(|previous| {
                previous.complete != complete || previous.objectives != objectives
            });
            if changed {
                retire_unready_turn_ins(state, &mut delta, |id, _| id == quest);
            }
            state.quests.offers.remove(&quest);
            state.quests.active.insert(
                quest,
                crate::quests::QuestProgress {
                    complete,
                    objectives,
                },
            );
            delta.changed.push("quests".into());
        }
        ProtocolObservation::QuestRemoved { quest } => {
            if state.quests.active.remove(&quest).is_some() {
                state.quests.log_full_reported = false;
            }
            state.quests.turn_in.remove(&quest);
            delta.changed.push("quests".into());
        }
        ProtocolObservation::QuestCompleted { quest } => {
            if state.quests.active.remove(&quest).is_some() {
                state.quests.log_full_reported = false;
            }
            state.quests.offers.remove(&quest);
            state.quests.turn_in.remove(&quest);
            record_quest_completion(state, quest);
            delta.changed.push("quests".into());
        }
        ProtocolObservation::SpellKnown { spell } => {
            if spell != 0 && state.capabilities.spells.insert(spell) {
                delta.changed.push("capabilities".into());
            }
        }
        ProtocolObservation::InitialSpellbook { spells, cooldowns } => {
            state.capabilities.spells = spells;
            state.capabilities.spell_cooldowns = cooldowns;
            delta.changed.push("capabilities".into());
        }
        ProtocolObservation::SpellForgotten { spell } => {
            if state.capabilities.spells.remove(&spell) {
                state.capabilities.spell_cooldowns.remove(&spell);
                delta.changed.push("capabilities".into());
            }
        }
        ProtocolObservation::SpellCooldown { spell, ready_at_ms } => {
            state
                .capabilities
                .spell_cooldowns
                .insert(spell, ready_at_ms);
            delta.changed.push("capabilities".into());
        }
        ProtocolObservation::SpellGlobalCooldown {
            spell,
            started_at_ms,
        } => {
            state.capabilities.global_cooldown_spell = Some(spell);
            state.capabilities.global_cooldown_started_at_ms = Some(started_at_ms);
            delta.changed.push("capabilities".into());
        }
        ProtocolObservation::PlayerRunes { runes } => {
            state.capabilities.runes = runes;
            delta.changed.push("capabilities".into());
        }
        ProtocolObservation::ComboPoints {
            target,
            points,
            observed_at_ms,
        } => {
            // The stock warrior dodge reaction uses a combo point on the victim.
            // A fresh positive observation replaces the previous target; an older
            // replay without a receive time must not open a new reactive window.
            state.capabilities.overpower_combo = match (target, points, observed_at_ms) {
                (Some(target), Some(1..=5), Some(at))
                    if state.capabilities.class_id == Some(1)
                        && state.session.in_world
                        && state.session.character_guid.is_some()
                        && state.session.character_guid != Some(target.0)
                        && state.control.mover.is_none() =>
                {
                    Some((target, at))
                }
                _ => None,
            };
            match (target, points) {
                (Some(target), Some(points)) => {
                    state.capabilities.combo_points.insert(target, points);
                }
                (Some(target), None) => {
                    state.capabilities.combo_points.remove(&target);
                }
                (None, _) => state.capabilities.combo_points.clear(),
            }
            delta.changed.push("capabilities".into());
        }
        ProtocolObservation::PlayerClass { class_id } => {
            if state.capabilities.class_id != Some(class_id) {
                state.capabilities.overpower_combo = None;
            }
            state.capabilities.class_id = Some(class_id);
            state.capabilities.specialization_tree =
                crate::talents::active_tree(Some(class_id), &state.capabilities.active_talents);
            delta
                .changed
                .extend(["capabilities".into(), "specialization".into()]);
        }
        ProtocolObservation::PlayerTalentInput => {
            // A valid attached-client action may make the previous point
            // balance stale. Only a new server snapshot can restore trust.
            state.capabilities.talent_observation = None;
            state.capabilities.unspent_talent_points = None;
            state.capabilities.talent_groups = None;
            delta.changed.push("capabilities".into());
        }
        ProtocolObservation::PlayerTalents {
            unspent_points,
            groups,
            group_count,
            active_group,
            talents,
            glyph_properties,
        } => {
            let valid = group_count.is_some_and(|count| (1..=2).contains(&count))
                && active_group.is_some_and(|group| group_count.is_some_and(|count| group < count));
            let mut seen = std::collections::BTreeSet::new();
            let valid = valid
                && talents.iter().all(|rank| {
                    rank.talent_id != 0 && rank.rank < 5 && seen.insert(rank.talent_id)
                });
            let valid = valid
                && groups.as_ref().is_none_or(|groups| {
                    group_count.map(usize::from) == Some(groups.len())
                        && active_group
                            .and_then(|index| groups.get(usize::from(index)))
                            .is_some_and(|active| {
                                active.talents == talents
                                    && glyph_properties.as_ref() == Some(&active.glyph_properties)
                            })
                        && groups.iter().all(|group| {
                            let mut seen = std::collections::BTreeSet::new();
                            group.talents.len() <= 150
                                && group.glyph_properties.len() <= 6
                                && group.talents.iter().all(|rank| {
                                    rank.talent_id != 0
                                        && rank.rank < 5
                                        && seen.insert(rank.talent_id)
                                })
                        })
                });
            state.capabilities.talent_observation = if valid && state.session.in_world {
                state
                    .session
                    .character_guid
                    .filter(|&guid| guid != 0)
                    .zip(state.session.world_entry_revision)
                    .map(|(guid, world_entry_revision)| {
                        crate::capabilities::TalentObservationProvenance {
                            character: EntityId(guid),
                            world_entry_revision,
                            observation_revision: state.revision.next(),
                        }
                    })
            } else {
                None
            };
            state.capabilities.unspent_talent_points =
                state.capabilities.talent_observation.and(unspent_points);
            state.capabilities.talent_groups = state.capabilities.talent_observation.and(groups);
            state.capabilities.talent_group_count = valid.then_some(group_count).flatten();
            state.capabilities.active_talent_group = valid.then_some(active_group).flatten();
            state.capabilities.active_talents = if valid { talents } else { Vec::new() };
            state.capabilities.active_glyph_properties =
                if valid { glyph_properties } else { None };
            state.capabilities.specialization_tree = valid
                .then(|| {
                    crate::talents::active_tree(
                        state.capabilities.class_id,
                        &state.capabilities.active_talents,
                    )
                })
                .flatten();
            delta
                .changed
                .extend(["capabilities".into(), "specialization".into()]);
        }
        ProtocolObservation::AuraSnapshot { entity, auras } => {
            state
                .auras
                .full_snapshot_revision
                .insert(entity, state.revision.next());
            state.auras.by_entity.insert(
                entity,
                auras.into_iter().map(|aura| (aura.slot, aura)).collect(),
            );
            reset_consumed_taste_for_blood_if_absent(state, entity, &mut delta);
            delta.changed.push("auras".into());
        }
        ProtocolObservation::AuraSlot { entity, slot, aura } => {
            let slots = state.auras.by_entity.entry(entity).or_default();
            if state.auras.full_snapshot_revision.contains_key(&entity)
                && slots
                    .get(&slot)
                    .is_some_and(|old| old.spell == crate::auras::WEAKENED_SOUL)
                && aura
                    .as_ref()
                    .is_none_or(|new| new.spell != crate::auras::WEAKENED_SOUL)
            {
                state
                    .auras
                    .weakened_soul_removed_revision
                    .insert(entity, state.revision.next());
            }
            if let Some(aura) = aura {
                let aura = if let Some(previous) = slots.get(&slot).filter(|old| {
                    old.spell == aura.spell
                        && (old.caster == aura.caster
                            || (aura.spell != TASTE_FOR_BLOOD_PROC
                                && (old.caster.is_none() || aura.caster.is_none())))
                }) {
                    // A flag-only update must not make an earlier duration sample look fresh.
                    let (remaining_ms, observed_at_ms) = if aura.remaining_ms.is_some() {
                        (aura.remaining_ms, aura.observed_at_ms)
                    } else {
                        (previous.remaining_ms, previous.observed_at_ms)
                    };
                    crate::auras::AuraInstance {
                        positive: aura.positive.or(previous.positive),
                        caster: aura.caster.or(previous.caster),
                        max_duration_ms: aura.max_duration_ms.or(previous.max_duration_ms),
                        remaining_ms,
                        observed_at_ms,
                        ..aura
                    }
                } else {
                    aura
                };
                slots.insert(slot, aura);
            } else {
                slots.remove(&slot);
            }
            reset_consumed_taste_for_blood_if_absent(state, entity, &mut delta);
            delta.changed.push("auras".into());
        }
        ProtocolObservation::Skill {
            skill,
            current,
            max,
        } => {
            // A single skill update says nothing about other occupied primary slots.
            state.professions.skills.insert(skill, (current, max));
            delta.changed.push("professions".into());
        }
        ProtocolObservation::ProfessionSnapshot { skills, slots } => {
            state.professions.known = true;
            state.professions.skills = skills;
            state.professions.slots = slots;
            delta.changed.push("professions".into());
        }
        ProtocolObservation::RecipeKnown { recipe } => {
            state.professions.known_recipes.insert(recipe);
            delta.changed.push("professions".into());
        }
        ProtocolObservation::ProfessionFlags {
            cooking,
            first_aid,
            fishing,
        } => {
            state.professions.cooking = cooking;
            state.professions.first_aid = first_aid;
            state.professions.fishing = fishing;
            state.capabilities.can_fish = fishing;
            delta
                .changed
                .extend(["professions".into(), "capabilities".into()]);
        }
        ProtocolObservation::Group(group) => {
            state.group = group;
            delta.changed.push("group".into());
        }
        ProtocolObservation::ObservedGroupRoster(roster) => {
            if let Some(roster) = roster {
                state.group.update_roster(roster);
            } else {
                state.group.clear_observed_roster();
            }
            delta.changed.push("group".into());
        }
        ProtocolObservation::GroupRosterUncertain => {
            state.group.invalidate_observed_roster();
            delta.changed.push("group".into());
        }
        ProtocolObservation::GroupRosterLeft { group, counter } => {
            state.group.observe_roster_leave(group, counter);
            delta.changed.push("group".into());
        }
        ProtocolObservation::GroupThreatObserved { enemy, table } => {
            if state.group.roster_identity.is_some()
                && state
                    .entities
                    .0
                    .get(&enemy)
                    .is_some_and(|unit| !unit.is_dead())
                && state
                    .group
                    .observed_threat
                    .get(&enemy)
                    .is_none_or(|old| old.observed_at_ms <= table.observed_at_ms)
                && state.group.record_threat(enemy, table)
            {
                delta.changed.push("group".into());
            }
        }
        ProtocolObservation::GroupThreatRemoved { enemy, member } => {
            if let Some(table) = state.group.observed_threat.get_mut(&enemy) {
                table.entries_x100.remove(&member);
                delta.changed.push("group".into());
            }
        }
        ProtocolObservation::GroupThreatCleared { enemy } => {
            if state.group.observed_threat.remove(&enemy).is_some() {
                delta.changed.push("group".into());
            }
        }
        ProtocolObservation::GroupLootMethod(method) => {
            state.group.loot_method = method;
            if method.is_none() {
                state.group.loot_rolls.clear();
            }
            delta.changed.push("group".into());
        }
        ProtocolObservation::GroupLootRollStarted(request) => {
            state
                .group
                .loot_rolls
                .retain(|roll| roll.item != request.item);
            state.group.loot_rolls.push(request);
            delta.changed.push("group".into());
        }
        ProtocolObservation::BattlegroundQueue(queue)
            if !crate::battleground::valid_queue_slot(queue.queue_slot) => {}
        ProtocolObservation::BattlegroundQueue(queue) => {
            if queue.status == crate::battleground::BattlegroundQueueStatus::None {
                state.battleground.queues.remove(&queue.queue_slot);
            } else {
                state.battleground.queues.insert(queue.queue_slot, queue);
            }
            delta.changed.push("battleground".into());
        }
        ProtocolObservation::BattlegroundWorldStatesInitialized {
            map_id,
            zone_id,
            area_id,
            states,
        } => {
            state.battleground.map_id = Some(map_id);
            state.battleground.zone_id = Some(zone_id);
            state.battleground.area_id = Some(area_id);
            state.battleground.world_states = states.into_iter().collect();
            delta.changed.push("battleground".into());
        }
        ProtocolObservation::BattlegroundWorldStateUpdated { variable, value } => {
            state.battleground.world_states.insert(variable, value);
            delta.changed.push("battleground".into());
        }
        ProtocolObservation::Desync { reason } => {
            const MAX_DESYNC_REASONS: usize = 32;
            state.desync.suspect = true;
            if !state.desync.reasons.contains(&reason) {
                state.desync.reasons.push(reason);
                let excess = state
                    .desync
                    .reasons
                    .len()
                    .saturating_sub(MAX_DESYNC_REASONS);
                state.desync.reasons.drain(..excess);
            }
            delta.changed.push("desync".into());
        }
        ProtocolObservation::Resynchronized => {
            state.desync = Default::default();
            delta.changed.push("desync".into());
        }
        ProtocolObservation::Raw { .. } => {}
    }
    state.revision = state.revision.next();
    delta.revision = state.revision;
    delta
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        entities::EntityState,
        inventory::InventoryItemInstance,
        quests::{QuestProgress, QuestTurnInDialog, QuestTurnInStage},
    };
    use std::collections::BTreeMap;
    use wow_domain::{EntityId, Vec3, WorldPosition};

    #[test]
    fn local_movement_provenance_preserves_pose_without_granting_world_or_quest_authority() {
        let mut state = AuthoritativeState::default();
        let pose = WorldPosition {
            map: 1,
            point: Vec3::new(1., 2., 3.),
            orientation: 1.,
        };
        let corrected = WorldPosition {
            orientation: 2.,
            ..pose
        };
        reduce(
            &mut state,
            ProtocolObservation::EnteredWorld {
                character_guid: 1,
                position: Some(pose),
            },
        );
        assert_eq!(state.position.provenance, MovementProvenance::Server);
        let observation = ProtocolObservation::PlayerPosition {
            position: corrected,
            moving: false,
            flags: 0,
            client_time: 3,
        };
        reduce_with_movement_provenance(&mut state, observation, MovementProvenance::BotPrediction);
        assert_eq!(state.position.player, Some(corrected));
        assert_eq!(state.position.provenance, MovementProvenance::BotPrediction);
        let revision = state.revision;
        reduce_with_movement_provenance(
            &mut state,
            ProtocolObservation::ControlledMover {
                mover: Some(EntityId(7)),
                position: Some(pose),
                flags: 0,
            },
            MovementProvenance::BotPrediction,
        );
        reduce_with_movement_provenance(
            &mut state,
            ProtocolObservation::QuestCompleted { quest: 123 },
            MovementProvenance::BotPrediction,
        );
        assert_eq!(state.revision, revision);
        assert!(state.control.mover.is_none());
        reduce(
            &mut state,
            ProtocolObservation::PlayerPosition {
                position: pose,
                moving: false,
                flags: 0,
                client_time: 4,
            },
        );
        assert_eq!(state.position.player, Some(pose));
        assert_eq!(state.position.provenance, MovementProvenance::Server);
        reduce(&mut state, ProtocolObservation::LeftWorld);
        assert_eq!(state.position.provenance, MovementProvenance::Unknown);
    }

    #[test]
    fn warrior_dodge_window_replaces_old_target_and_clears_on_world_change() {
        let mut state = AuthoritativeState::default();
        reduce(
            &mut state,
            ProtocolObservation::EnteredWorld {
                character_guid: 1,
                position: None,
            },
        );
        reduce(&mut state, ProtocolObservation::PlayerClass { class_id: 1 });
        let sample = |target, points, observed_at_ms| ProtocolObservation::ComboPoints {
            target: Some(EntityId(target)),
            points: Some(points),
            observed_at_ms,
        };
        reduce(&mut state, sample(2, 1, Some(5)));
        assert_eq!(state.capabilities.overpower_combo, Some((EntityId(2), 5)));
        reduce(&mut state, sample(3, 2, Some(6)));
        assert_eq!(state.capabilities.overpower_combo, Some((EntityId(3), 6)));
        reduce(&mut state, sample(3, 0, Some(7)));
        assert_eq!(state.capabilities.overpower_combo, None);
        reduce(&mut state, sample(3, 1, None));
        assert_eq!(state.capabilities.overpower_combo, None);
        reduce(&mut state, sample(3, 1, Some(8)));
        reduce(
            &mut state,
            ProtocolObservation::WorldChanged {
                character_guid: 1,
                position: Default::default(),
            },
        );
        assert_eq!(state.capabilities.class_id, Some(1));
        assert_eq!(state.capabilities.overpower_combo, None);
    }

    #[test]
    fn refreshed_spellbook_and_forgetting_withdraw_stale_capabilities() {
        let mut state = AuthoritativeState::default();
        reduce(&mut state, ProtocolObservation::SpellKnown { spell: 7 });
        reduce(
            &mut state,
            ProtocolObservation::SpellCooldown {
                spell: 7,
                ready_at_ms: 100,
            },
        );
        reduce(
            &mut state,
            ProtocolObservation::SpellCooldown {
                spell: 19,
                ready_at_ms: 100,
            },
        ); // item cooldown
        reduce(
            &mut state,
            ProtocolObservation::InitialSpellbook {
                spells: [8, 9].into_iter().collect(),
                cooldowns: [(19, 100), (9, 600)].into_iter().collect(),
            },
        );
        assert_eq!(state.capabilities.spells, [8, 9].into_iter().collect());
        assert!(!state.capabilities.spell_cooldowns.contains_key(&7));
        assert_eq!(state.capabilities.spell_cooldowns.get(&19), Some(&100));
        reduce(&mut state, ProtocolObservation::SpellForgotten { spell: 8 });
        assert_eq!(state.capabilities.spells, [9].into_iter().collect());
    }

    #[test]
    fn repeated_desync_diagnostics_do_not_accumulate_unbounded_history() {
        let mut state = AuthoritativeState::default();
        for _ in 0..100 {
            reduce(
                &mut state,
                ProtocolObservation::Desync {
                    reason: "same".into(),
                },
            );
        }
        assert_eq!(state.desync.reasons, ["same"]);
        for i in 0..100 {
            reduce(
                &mut state,
                ProtocolObservation::Desync {
                    reason: i.to_string(),
                },
            );
        }
        assert!(state.desync.suspect);
        assert_eq!(state.desync.reasons.len(), 32);
        assert_eq!(state.desync.reasons[0], "68");
        assert_eq!(state.desync.reasons[31], "99");
        reduce(&mut state, ProtocolObservation::Resynchronized);
        assert!(!state.desync.suspect);
        assert!(state.desync.reasons.is_empty());
    }

    #[test]
    fn removing_giver_retires_only_its_quest_context() {
        let mut state = AuthoritativeState::default();
        let removed = EntityId(70);
        let remaining = EntityId(71);
        for (giver, quest) in [(removed, 40), (remaining, 41)] {
            reduce(
                &mut state,
                ProtocolObservation::QuestGiverStatus { giver, status: 8 },
            );
            reduce(
                &mut state,
                ProtocolObservation::QuestOffer {
                    giver,
                    quest,
                    icon: 0,
                },
            );
            reduce(
                &mut state,
                ProtocolObservation::QuestTurnInDialog {
                    quest: quest + 10,
                    dialog: QuestTurnInDialog {
                        giver,
                        stage: QuestTurnInStage::RequestItems { can_complete: true },
                    },
                },
            );
        }
        reduce(&mut state, ProtocolObservation::QuestAccepted { quest: 50 });
        let delta = reduce(
            &mut state,
            ProtocolObservation::EntityRemoved { entity: removed },
        );
        assert!(delta.changed.iter().any(|section| section == "quests"));
        assert!(!state.quests.giver_status.contains_key(&removed));
        assert!(!state.quests.offers.contains_key(&40));
        assert!(!state.quests.turn_in.contains_key(&50));
        assert!(state.quests.active.contains_key(&50));
        assert!(state.quests.giver_status.contains_key(&remaining));
        assert!(state.quests.offers.contains_key(&41));
        assert!(state.quests.turn_in.contains_key(&51));
        reduce(
            &mut state,
            ProtocolObservation::EntityUpsert {
                entity: EntityState {
                    id: removed,
                    ..Default::default()
                },
            },
        );
        assert!(!state.quests.offers.contains_key(&40));
        reduce(
            &mut state,
            ProtocolObservation::QuestOffer {
                giver: removed,
                quest: 40,
                icon: 0,
            },
        );
        assert_eq!(state.quests.offers[&40].giver, removed);
    }

    #[test]
    fn empty_authoritative_quest_list_reports_offer_removal() {
        let mut state = AuthoritativeState::default();
        let giver = EntityId(70);
        reduce(
            &mut state,
            ProtocolObservation::QuestOffer {
                giver,
                quest: 40,
                icon: 0,
            },
        );
        let delta = reduce(
            &mut state,
            ProtocolObservation::QuestGiverListReceived {
                giver,
                offer_count: 0,
            },
        );
        assert!(state.quests.offers.is_empty());
        assert!(delta.changed.iter().any(|section| section == "quests"));
    }

    #[test]
    fn terminal_quest_observations_retire_interaction_context() {
        let mut state = AuthoritativeState::default();
        let giver = EntityId(70);
        reduce(
            &mut state,
            ProtocolObservation::QuestOffer {
                giver,
                quest: 40,
                icon: 0,
            },
        );
        reduce(
            &mut state,
            ProtocolObservation::QuestTurnInDialog {
                quest: 40,
                dialog: QuestTurnInDialog {
                    giver,
                    stage: QuestTurnInStage::RequestItems { can_complete: true },
                },
            },
        );
        for _ in 0..2 {
            reduce(
                &mut state,
                ProtocolObservation::QuestCompleted { quest: 40 },
            );
        }
        assert_eq!(state.quests.completed, [40]);
        assert!(!state.quests.offers.contains_key(&40));
        assert!(!state.quests.turn_in.contains_key(&40));

        reduce(&mut state, ProtocolObservation::QuestAccepted { quest: 41 });
        reduce(&mut state, ProtocolObservation::QuestRemoved { quest: 41 });
        assert!(!state.quests.active.contains_key(&41));
        assert_eq!(state.quests.completed, [40]);
    }

    #[test]
    fn orientation_stays_bound_to_its_mover_and_supplied_pose() {
        let mut state = AuthoritativeState::default();
        let pose = |x, yaw| WorldPosition {
            map: 1,
            point: Vec3::new(x, 2.0, 3.0),
            orientation: yaw,
        };
        let a = EntityId(7);
        let b = EntityId(8);
        let player = pose(1.0, 0.1);
        reduce(
            &mut state,
            ProtocolObservation::PlayerPosition {
                position: player,
                moving: false,
                flags: 0,
                client_time: 1,
            },
        );
        let vehicle = pose(4.0, std::f32::consts::TAU - 0.02);
        let old_revision = state.revision;
        reduce(
            &mut state,
            ProtocolObservation::ControlledMover {
                mover: Some(a),
                position: Some(vehicle),
                flags: 0,
            },
        );
        assert_eq!(state.position.player, Some(player));
        assert_eq!(state.control.mover_position, Some(vehicle));
        assert_eq!(state.revision, old_revision.next());

        reduce(
            &mut state,
            ProtocolObservation::ControlledMover {
                mover: Some(b),
                position: None,
                flags: 0,
            },
        );
        assert_eq!(state.control.mover, Some(b));
        assert_eq!(state.control.mover_position, None);
        assert_eq!(state.position.player, Some(player));
        let supplied = pose(4.0, 0.02);
        reduce(
            &mut state,
            ProtocolObservation::ControlledMover {
                mover: Some(b),
                position: Some(supplied),
                flags: 0,
            },
        );
        assert_eq!(state.control.mover_position, Some(supplied));
        let previous = state.revision;
        reduce(
            &mut state,
            ProtocolObservation::ControlledMover {
                mover: Some(b),
                position: Some(supplied),
                flags: 0,
            },
        );
        assert_eq!(
            state.revision,
            previous.next(),
            "revisions count reduced observations, not orientation changes"
        );
    }

    #[test]
    fn controlled_mover_handoff_and_removal_retire_old_capabilities() {
        let mut state = AuthoritativeState::default();
        let a = EntityId(70);
        let b = EntityId(71);
        reduce(
            &mut state,
            ProtocolObservation::ControlledMover {
                mover: Some(a),
                position: None,
                flags: 1,
            },
        );
        reduce(
            &mut state,
            ProtocolObservation::ControlledAbilities {
                mover: a,
                spells: vec![17],
            },
        );
        reduce(
            &mut state,
            ProtocolObservation::ControlledMover {
                mover: Some(b),
                position: None,
                flags: 2,
            },
        );
        assert!(state.control.abilities.is_empty());
        reduce(
            &mut state,
            ProtocolObservation::ControlledAbilities {
                mover: a,
                spells: vec![17],
            },
        );
        assert!(state.control.abilities.is_empty());
        reduce(
            &mut state,
            ProtocolObservation::ControlledAbilities {
                mover: b,
                spells: vec![18],
            },
        );
        assert!(state.control.abilities.contains(&18));
        reduce(&mut state, ProtocolObservation::EntityRemoved { entity: a });
        assert_eq!(state.control.mover, Some(b));
        let delta = reduce(&mut state, ProtocolObservation::EntityRemoved { entity: b });
        assert!(delta.changed.iter().any(|section| section == "control"));
        assert_eq!(state.control.mover, None);
        assert_eq!(state.control.movement_flags, 0);
        assert!(state.control.abilities.is_empty());
    }

    fn battleground_queue(
        queue_slot: u32,
        status: crate::BattlegroundQueueStatus,
    ) -> ProtocolObservation {
        ProtocolObservation::BattlegroundQueue(crate::BattlegroundQueueState {
            queue_slot,
            battleground_type_id: Some(32),
            status,
            map_id: None,
            invite_timeout_ms: None,
            invite_expires_at_ms: None,
            elapsed_time_ms: None,
            auto_leave_time_ms: None,
            team_alliance: None,
        })
    }

    #[test]
    fn battleground_queue_observations_keep_each_slot_and_unknown_status() {
        let mut state = AuthoritativeState::default();
        reduce(
            &mut state,
            battleground_queue(0, crate::BattlegroundQueueStatus::WaitQueue),
        );
        reduce(
            &mut state,
            battleground_queue(1, crate::BattlegroundQueueStatus::Unknown(9)),
        );

        let invalid = reduce(
            &mut state,
            battleground_queue(99, crate::BattlegroundQueueStatus::WaitQueue),
        );
        assert!(
            !invalid
                .changed
                .iter()
                .any(|section| section == "battleground")
        );
        assert_eq!(state.battleground.queues.len(), 2);
        assert_eq!(
            state.battleground.queues[&1].status,
            crate::BattlegroundQueueStatus::Unknown(9)
        );

        reduce(
            &mut state,
            battleground_queue(0, crate::BattlegroundQueueStatus::None),
        );
        assert!(!state.battleground.queues.contains_key(&0));
        assert!(state.battleground.queues.contains_key(&1));
    }

    #[test]
    fn battleground_world_state_snapshot_replaces_values_and_updates_one_value() {
        let mut state = AuthoritativeState::default();
        reduce(
            &mut state,
            ProtocolObservation::BattlegroundWorldStatesInitialized {
                map_id: 529,
                zone_id: 0,
                area_id: 0,
                states: vec![(1770, 1), (1773, -1)],
            },
        );
        assert_eq!(state.battleground.map_id, Some(529));
        assert_eq!(state.battleground.world_states.get(&1770), Some(&1));
        assert_eq!(state.battleground.world_states.get(&1773), Some(&-1));

        reduce(
            &mut state,
            ProtocolObservation::BattlegroundWorldStateUpdated {
                variable: 1770,
                value: 0,
            },
        );
        assert_eq!(state.battleground.world_states.get(&1770), Some(&0));
        assert_eq!(state.battleground.world_states.get(&1773), Some(&-1));

        reduce(
            &mut state,
            ProtocolObservation::BattlegroundWorldStatesInitialized {
                map_id: 529,
                zone_id: 0,
                area_id: 0,
                states: vec![(1770, 2)],
            },
        );
        assert_eq!(state.battleground.world_states.len(), 1);
        assert_eq!(state.battleground.world_states.get(&1770), Some(&2));
    }

    #[test]
    fn world_transitions_clear_battleground_queue_observations() {
        let mut state = AuthoritativeState::default();
        reduce(
            &mut state,
            battleground_queue(0, crate::BattlegroundQueueStatus::InProgress),
        );
        reduce(
            &mut state,
            ProtocolObservation::WorldChanged {
                character_guid: 7,
                position: WorldPosition {
                    map: 489,
                    point: Vec3::new(1.0, 2.0, 3.0),
                    orientation: 0.0,
                },
            },
        );
        assert!(state.battleground.queues.is_empty());

        reduce(
            &mut state,
            battleground_queue(2, crate::BattlegroundQueueStatus::WaitJoin),
        );
        reduce(&mut state, ProtocolObservation::LeftWorld);
        assert!(state.battleground.queues.is_empty());
    }

    #[test]
    fn only_full_aura_observation_establishes_negative_aura_evidence() {
        let mut state = AuthoritativeState::default();
        let entity = EntityId(19);
        let delta = || ProtocolObservation::AuraSlot {
            entity,
            slot: 1,
            aura: None,
        };
        reduce(&mut state, delta());
        assert!(state.auras.by_entity.contains_key(&entity));
        assert!(!state.auras.full_snapshot_revision.contains_key(&entity));
        reduce(
            &mut state,
            ProtocolObservation::AuraSnapshot {
                entity,
                auras: vec![],
            },
        );
        let full = state.revision;
        assert_eq!(state.auras.full_snapshot_revision.get(&entity), Some(&full));
        reduce(&mut state, delta());
        assert_eq!(state.auras.full_snapshot_revision.get(&entity), Some(&full));
        reduce(&mut state, ProtocolObservation::EntityRemoved { entity });
        assert!(!state.auras.full_snapshot_revision.contains_key(&entity));
        reduce(
            &mut state,
            ProtocolObservation::AuraSnapshot {
                entity,
                auras: vec![],
            },
        );
        reduce(&mut state, ProtocolObservation::LeftWorld);
        assert!(state.auras.full_snapshot_revision.is_empty());
    }
    #[test]
    fn partial_aura_update_keeps_known_caster_and_server_duration() {
        let mut state = AuthoritativeState::default();
        let target = EntityId(22);
        reduce(
            &mut state,
            ProtocolObservation::AuraSlot {
                entity: target,
                slot: 1,
                aura: Some(crate::auras::AuraInstance {
                    slot: 1,
                    spell: 172,
                    positive: Some(false),
                    caster: Some(EntityId(7)),
                    max_duration_ms: Some(18_000),
                    remaining_ms: Some(12_000),
                    observed_at_ms: Some(100),
                }),
            },
        );
        reduce(
            &mut state,
            ProtocolObservation::AuraSlot {
                entity: target,
                slot: 1,
                aura: Some(crate::auras::AuraInstance {
                    slot: 1,
                    spell: 172,
                    positive: None,
                    caster: None,
                    max_duration_ms: None,
                    remaining_ms: None,
                    observed_at_ms: Some(1_000),
                }),
            },
        );

        let aura = &state.auras.by_entity[&target][&1];
        assert_eq!(aura.caster, Some(EntityId(7)));
        assert_eq!(aura.remaining_at(1_100), Some(11_000));

        reduce(
            &mut state,
            ProtocolObservation::AuraSlot {
                entity: target,
                slot: 1,
                aura: Some(crate::auras::AuraInstance {
                    slot: 1,
                    spell: 172,
                    positive: None,
                    caster: Some(EntityId(8)),
                    remaining_ms: None,
                    max_duration_ms: None,
                    observed_at_ms: Some(1_200),
                }),
            },
        );
        let replacement = &state.auras.by_entity[&target][&1];
        assert_eq!(replacement.caster, Some(EntityId(8)));
        assert_eq!(replacement.remaining_at(1_300), None);
    }

    #[test]
    fn authoritative_pet_and_profession_snapshots_keep_unknown_distinct_from_empty() {
        let mut state = AuthoritativeState::default();
        assert_eq!(state.pet.has_active_pet(&state.entities), None);
        reduce(
            &mut state,
            ProtocolObservation::PetControl {
                pet: None,
                reaction: None,
                abilities: Vec::new(),
            },
        );
        assert_eq!(state.pet.has_active_pet(&state.entities), Some(false));

        reduce(
            &mut state,
            ProtocolObservation::PetControl {
                pet: Some(EntityId(10)),
                reaction: None,
                abilities: Vec::new(),
            },
        );
        assert_eq!(state.pet.has_active_pet(&state.entities), Some(true));
        reduce(
            &mut state,
            ProtocolObservation::EntityUpsert {
                entity: EntityState {
                    id: EntityId(10),
                    health: Some((0, 100)),
                    ..Default::default()
                },
            },
        );
        assert_eq!(state.pet.has_active_pet(&state.entities), Some(false));

        reduce(
            &mut state,
            ProtocolObservation::Skill {
                skill: 164,
                current: 50,
                max: 75,
            },
        );
        assert!(
            !state.professions.known,
            "one skill does not establish free primary slots"
        );
        assert_eq!(state.professions.skill(164), 50);

        reduce(
            &mut state,
            ProtocolObservation::ProfessionSnapshot {
                skills: [(164, (75, 150))].into_iter().collect(),
                slots: [(0, 164)].into_iter().collect(),
            },
        );
        assert!(state.professions.known);
        assert_eq!(state.professions.skill(164), 75);
        assert_eq!(state.professions.slots.get(&0), Some(&164));
        let sanitized = crate::SanitizedSnapshot::from(&crate::Snapshot::from_state(&state));
        assert_eq!(sanitized.has_active_pet, Some(false));
        assert_eq!(sanitized.profession_skills.get(&164), Some(&(75, 150)));
    }

    #[test]
    fn quest_completion_events_share_unique_recording() {
        let mut state = AuthoritativeState::default();
        state.quests.active.insert(
            42,
            QuestProgress {
                complete: true,
                objectives: vec![1],
            },
        );
        state.quests.turn_in.insert(
            42,
            QuestTurnInDialog {
                giver: EntityId(7),
                stage: QuestTurnInStage::RequestItems { can_complete: true },
            },
        );

        reduce(&mut state, ProtocolObservation::QuestRemoved { quest: 42 });
        assert!(state.quests.completed.is_empty());
        reduce(
            &mut state,
            ProtocolObservation::QuestCompleted { quest: 42 },
        );

        assert_eq!(state.quests.completed, vec![42]);
    }

    #[test]
    fn direct_details_do_not_grant_offer_authority_without_worker_correlation() {
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        reduce(
            &mut state,
            ProtocolObservation::QuestDirectOffer {
                giver: EntityId(7),
                quest: 106,
            },
        );
        assert!(state.quests.offers.is_empty());
        assert!(!state.entities.0.contains_key(&EntityId(7)));
    }

    #[test]
    fn quest_giver_list_does_not_reintroduce_active_or_completed_offers() {
        let mut state = AuthoritativeState::default();
        state.quests.active.insert(41, QuestProgress::default());
        state.quests.completed.push(42);

        reduce(
            &mut state,
            ProtocolObservation::QuestGiverListReceived {
                giver: EntityId(7),
                offer_count: 3,
            },
        );
        for quest in [41, 42, 43] {
            reduce(
                &mut state,
                ProtocolObservation::QuestOffer {
                    giver: EntityId(7),
                    quest,
                    icon: 0,
                },
            );
        }

        assert_eq!(state.quests.offers.len(), 1);
        assert_eq!(
            state.quests.offers.get(&43).map(|offer| offer.giver),
            Some(EntityId(7))
        );
    }

    #[test]
    fn available_quest_giver_status_keeps_offers_and_other_statuses_clear_them() {
        let mut state = AuthoritativeState::default();
        let giver = EntityId(7);
        state
            .quests
            .offers
            .insert(43, crate::quests::QuestOffer { giver, icon: 0 });

        reduce(
            &mut state,
            ProtocolObservation::QuestGiverStatus { giver, status: 8 },
        );
        assert!(state.quests.offers.contains_key(&43));

        reduce(
            &mut state,
            ProtocolObservation::QuestGiverStatus { giver, status: 5 },
        );
        assert!(state.quests.offers.is_empty());
    }

    #[test]
    fn service_observations_are_character_scoped() {
        let mut state = AuthoritativeState::default();
        let position = wow_domain::WorldPosition {
            map: 1,
            point: wow_domain::Vec3::new(10.0, 20.0, 30.0),
            orientation: 0.0,
        };
        reduce(
            &mut state,
            ProtocolObservation::HomebindObserved { position },
        );
        assert!(state.session.homebind.is_none());
        reduce(
            &mut state,
            ProtocolObservation::EnteredWorld {
                character_guid: 1,
                position: Some(position),
            },
        );
        reduce(
            &mut state,
            ProtocolObservation::HomebindObserved { position },
        );
        reduce(&mut state, ProtocolObservation::NewMailObserved);
        assert_eq!(state.session.homebind, Some(position));
        assert!(state.session.new_mail);
        reduce(
            &mut state,
            ProtocolObservation::Mailbox(crate::inventory::MailboxState::default()),
        );
        assert!(!state.session.new_mail);
        reduce(
            &mut state,
            ProtocolObservation::WorldChanged {
                character_guid: 1,
                position,
            },
        );
        assert_eq!(state.session.homebind, Some(position));
        reduce(
            &mut state,
            ProtocolObservation::EnteredWorld {
                character_guid: 2,
                position: Some(position),
            },
        );
        assert!(state.session.homebind.is_none());
        assert!(!state.session.new_mail);
    }

    #[test]
    fn mailbox_observations_advance_generation_and_keep_cod_evidence() {
        let mut state = AuthoritativeState::default();
        let mut mails = BTreeMap::new();
        mails.insert(
            77,
            crate::inventory::MailEntry {
                mail_id: 77,
                money: 123,
                cod_copper: Some(0),
                attachments: BTreeMap::new(),
            },
        );
        let observed = || {
            ProtocolObservation::Mailbox(crate::inventory::MailboxState {
                generation: 0,
                authoritative: true,
                mails: mails.clone(),
            })
        };
        reduce(&mut state, observed());
        assert_eq!(state.inventory.mailbox.generation, 1);
        assert!(state.inventory.mailbox.authoritative);
        assert_eq!(state.inventory.mailbox.mails[&77].cod_copper, Some(0));

        reduce(&mut state, observed());
        assert_eq!(state.inventory.mailbox.generation, 2);
    }

    #[test]
    fn world_change_clears_old_world_objects_and_keeps_character_progress() {
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(7);
        state.position.player = Some(WorldPosition {
            map: 1,
            point: Vec3::new(1.0, 2.0, 3.0),
            orientation: 0.0,
        });
        state.entities.0.insert(
            EntityId(9),
            EntityState {
                id: EntityId(9),
                ..Default::default()
            },
        );
        state
            .auras
            .by_entity
            .insert(EntityId(7), Default::default());
        state.active_casts.insert(
            EntityId(7),
            crate::ActiveCastState {
                spell: 686,
                started_at_ms: 1,
                ends_at_ms: 2,
            },
        );
        state.quests.active.insert(
            42,
            QuestProgress {
                complete: false,
                objectives: vec![1],
            },
        );
        state.inventory.items.insert(99, 2);
        state.capabilities.spells.insert(686);
        state.quests.giver_status.insert(EntityId(9), 1);

        reduce(
            &mut state,
            ProtocolObservation::WorldChanged {
                character_guid: 7,
                position: WorldPosition {
                    map: 2,
                    point: Vec3::new(10.0, 20.0, 30.0),
                    orientation: 1.0,
                },
            },
        );

        assert_eq!(state.position.player.map(|position| position.map), Some(2));
        assert!(state.entities.0.is_empty());
        assert!(state.auras.by_entity.is_empty());
        assert!(state.active_casts.is_empty());
        assert!(state.quests.giver_status.is_empty());
        assert!(state.quests.active.contains_key(&42));
        assert!(
            state.inventory.items.is_empty(),
            "require new carried evidence after transfer"
        );
        assert!(state.capabilities.spells.contains(&686));
    }

    #[test]
    fn character_swap_requires_new_player_owned_evidence_without_intervening_logout() {
        for world_change in [false, true] {
            let mut state = AuthoritativeState::default();
            state.session.character_guid = Some(7);
            state.session.in_world = true;
            state.session.authenticated = true;
            state.inventory.items.insert(99, 2);
            state.inventory.money = 37;
            state.inventory.money_authoritative = true;
            state.inventory.instances_authoritative = true;
            state.quests.active.insert(42, QuestProgress::default());
            state.quests.completed.push(15);
            state.capabilities.spells.insert(686);
            state.capabilities.class_id = Some(9);
            state.professions.known = true;
            state.professions.skills.insert(186, (45, 75));
            let next = WorldPosition::default();
            reduce(
                &mut state,
                if world_change {
                    ProtocolObservation::WorldChanged {
                        character_guid: 8,
                        position: next,
                    }
                } else {
                    ProtocolObservation::EnteredWorld {
                        character_guid: 8,
                        position: Some(next),
                    }
                },
            );
            assert!(state.session.authenticated);
            assert_eq!(state.session.character_guid, Some(8));
            assert!(state.inventory.items.is_empty());
            assert!(!state.inventory.instances_authoritative);
            assert!(!state.inventory.money_authoritative);
            assert!(state.quests.active.is_empty());
            assert!(state.quests.completed.is_empty());
            assert!(state.capabilities.spells.is_empty());
            assert!(state.capabilities.class_id.is_none());
            assert!(state.professions.skills.is_empty());
            assert!(!state.professions.known);
        }
    }

    #[test]
    fn environmental_damage_is_world_scoped_server_evidence_not_health() {
        use crate::environmental_damage::{EnvironmentalDamage, EnvironmentalDamageKind};
        let mut state = AuthoritativeState::default();
        let damage = EnvironmentalDamage {
            victim: EntityId(7),
            kind: EnvironmentalDamageKind::Fire,
            amount: 45,
            absorbed: 2,
            resisted: 3,
            map: 1,
            observed_at_ms: 100,
        };
        assert!(
            reduce(&mut state, ProtocolObservation::EnvironmentalDamage(damage))
                .changed
                .is_empty()
        );
        reduce(
            &mut state,
            ProtocolObservation::EnteredWorld {
                character_guid: 7,
                position: Some(WorldPosition {
                    map: 1,
                    ..Default::default()
                }),
            },
        );
        state.entities.0.insert(
            EntityId(7),
            EntityState {
                id: EntityId(7),
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        for rejected in [
            EnvironmentalDamage {
                victim: EntityId(8),
                ..damage
            },
            EnvironmentalDamage {
                victim: EntityId(0),
                ..damage
            },
            EnvironmentalDamage { map: 2, ..damage },
        ] {
            assert!(
                reduce(
                    &mut state,
                    ProtocolObservation::EnvironmentalDamage(rejected)
                )
                .changed
                .is_empty()
            );
        }
        assert!(
            reduce_with_movement_provenance(
                &mut state,
                ProtocolObservation::EnvironmentalDamage(damage),
                MovementProvenance::BotPrediction
            )
            .changed
            .is_empty()
        );
        assert!(state.last_environmental_damage.is_none());
        assert_eq!(
            reduce(&mut state, ProtocolObservation::EnvironmentalDamage(damage)).changed,
            ["environmental_damage"]
        );
        assert_eq!(state.last_environmental_damage, Some(damage));
        assert_eq!(state.entities.0[&EntityId(7)].health, Some((100, 100)));
        assert_eq!(state.entities.0.len(), 1);
        reduce(
            &mut state,
            ProtocolObservation::WorldChanged {
                character_guid: 7,
                position: WorldPosition {
                    map: 2,
                    ..Default::default()
                },
            },
        );
        assert!(state.last_environmental_damage.is_none());
        assert!(
            reduce(&mut state, ProtocolObservation::EnvironmentalDamage(damage))
                .changed
                .is_empty()
        );
        reduce(&mut state, ProtocolObservation::LeftWorld);
        assert!(state.last_environmental_damage.is_none());
        assert!(
            reduce(&mut state, ProtocolObservation::EnvironmentalDamage(damage))
                .changed
                .is_empty()
        );
    }

    #[test]
    fn repeated_world_entry_requires_fresh_character_and_world_observations() {
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(7);
        state.entities.0.insert(
            EntityId(99),
            EntityState {
                id: EntityId(99),
                ..Default::default()
            },
        );
        state.quests.active.insert(42, QuestProgress::default());
        state.position.moving = true;
        state.position.flags = 1;
        state.position.client_time = 250;

        reduce(
            &mut state,
            ProtocolObservation::EnteredWorld {
                character_guid: 7,
                position: Some(WorldPosition {
                    map: 2,
                    point: Vec3::new(10.0, 20.0, 30.0),
                    orientation: 1.0,
                }),
            },
        );

        assert!(state.entities.0.is_empty());
        assert!(state.quests.active.is_empty());
        assert!(!state.quests.journal_authoritative);
        assert!(!state.position.moving);
        assert_eq!(state.position.flags, 0);
        assert_eq!(state.position.client_time, 0);
    }

    #[test]
    fn post_leave_observations_cannot_reopen_session_or_survive_new_entry() {
        let mut state = AuthoritativeState::default();
        reduce(
            &mut state,
            ProtocolObservation::EnteredWorld {
                character_guid: 7,
                position: None,
            },
        );
        reduce(&mut state, ProtocolObservation::LeftWorld);
        assert!(state.session.awaiting_world_entry);
        reduce(
            &mut state,
            ProtocolObservation::WorldChanged {
                character_guid: 7,
                position: WorldPosition::default(),
            },
        );
        assert!(!state.session.in_world);
        assert_eq!(state.session.world_entry_revision, None);
        reduce(
            &mut state,
            ProtocolObservation::EntityUpsert {
                entity: EntityState {
                    id: EntityId(99),
                    ..Default::default()
                },
            },
        );
        reduce(
            &mut state,
            ProtocolObservation::InventoryCount { item: 99, count: 2 },
        );
        // An explicit fresh entry clears facts received in the closed interval.
        reduce(
            &mut state,
            ProtocolObservation::EnteredWorld {
                character_guid: 7,
                position: None,
            },
        );
        assert!(state.session.in_world);
        assert!(!state.session.awaiting_world_entry);
        assert!(state.entities.0.is_empty());
        assert!(state.inventory.items.is_empty());
        assert_eq!(state.session.world_entry_revision, Some(state.revision));
    }

    #[test]
    fn authentication_after_existing_world_invalidates_previous_observations() {
        let mut state = AuthoritativeState::default();
        reduce(
            &mut state,
            ProtocolObservation::EnteredWorld {
                character_guid: 7,
                position: Some(WorldPosition::default()),
            },
        );
        reduce(
            &mut state,
            ProtocolObservation::InventoryCount { item: 99, count: 2 },
        );
        let before = state.revision;
        reduce(
            &mut state,
            ProtocolObservation::Authenticated {
                realm: Some("synthetic".into()),
            },
        );
        assert_eq!(state.revision, before.next());
        assert!(state.session.authenticated);
        assert!(!state.session.in_world);
        assert!(state.session.awaiting_world_entry);
        assert_eq!(state.session.realm.as_deref(), Some("synthetic"));
        assert!(state.inventory.items.is_empty());
        assert!(state.position.player.is_none());
        assert!(state.session.world_entry_revision.is_none());
        reduce(
            &mut state,
            ProtocolObservation::EnteredWorld {
                character_guid: 7,
                position: None,
            },
        );
        assert!(state.session.authenticated && state.session.in_world);
        assert_eq!(state.session.realm.as_deref(), Some("synthetic"));
        assert!(!state.session.awaiting_world_entry);
    }

    #[test]
    fn leaving_world_removes_session_evidence_before_reentry() {
        let mut state = AuthoritativeState::default();
        let old_position = WorldPosition {
            map: 1,
            point: Vec3::new(1.0, 2.0, 3.0),
            orientation: 0.0,
        };
        reduce(
            &mut state,
            ProtocolObservation::Authenticated {
                realm: Some("old".into()),
            },
        );
        reduce(
            &mut state,
            ProtocolObservation::EnteredWorld {
                character_guid: 7,
                position: Some(old_position),
            },
        );
        reduce(
            &mut state,
            ProtocolObservation::EntityUpsert {
                entity: EntityState {
                    id: EntityId(9),
                    ..Default::default()
                },
            },
        );
        reduce(
            &mut state,
            ProtocolObservation::QuestProgress {
                quest: 42,
                objectives: vec![1],
                complete: false,
            },
        );
        reduce(
            &mut state,
            ProtocolObservation::InventoryCount { item: 99, count: 2 },
        );
        reduce(&mut state, ProtocolObservation::SpellKnown { spell: 123 });
        let before = state.revision;

        reduce(&mut state, ProtocolObservation::LeftWorld);
        assert_eq!(state.revision, before.next());
        assert!(!state.session.in_world);
        assert!(!state.session.authenticated);
        assert_eq!(state.session.character_guid, None);
        assert_eq!(state.position.player, None);
        assert!(state.entities.0.is_empty());
        assert!(state.quests.active.is_empty());
        assert!(state.inventory.items.is_empty());
        assert!(state.capabilities.spells.is_empty());

        reduce(
            &mut state,
            ProtocolObservation::EnteredWorld {
                character_guid: 8,
                position: None,
            },
        );
        assert!(state.session.in_world);
        assert_eq!(state.session.character_guid, Some(8));
        assert_eq!(state.position.player, None);
        assert!(state.entities.0.is_empty());
        assert!(state.quests.active.is_empty());
    }

    #[test]
    fn transport_observation_updates_and_clears_authoritative_state() {
        let mut state = AuthoritativeState::default();
        let attached = crate::transport::TransportState {
            attached: Some(true),
            transport: Some(EntityId(55)),
            relative_position: Some(Vec3::new(1.0, 2.0, 0.5)),
            relative_orientation: Some(0.25),
            transport_time: Some(300),
        };
        let delta = reduce(
            &mut state,
            ProtocolObservation::Transport {
                state: attached.clone(),
            },
        );
        assert_eq!(state.transport, attached);
        assert!(delta.changed.contains(&"transport".to_owned()));
        assert_eq!(
            reduce(
                &mut state,
                ProtocolObservation::Transport {
                    state: crate::transport::TransportState {
                        attached: Some(false),
                        ..Default::default()
                    },
                },
            )
            .changed,
            vec!["transport"]
        );
        assert_eq!(state.transport.attached, Some(false));
        assert_eq!(state.transport.transport, None);
    }

    #[test]
    fn inventory_instance_lookup_requires_fresh_world_evidence() {
        let mut state = AuthoritativeState::default();
        let item = InventoryItemInstance {
            item: 99,
            guid: EntityId(100),
            backpack_slot: 24,
            count: 1,
        };
        reduce(
            &mut state,
            ProtocolObservation::InventoryInstances {
                items: vec![item.clone()],
            },
        );
        assert_eq!(state.inventory.usable_instance(99), Some(&item));
        reduce(
            &mut state,
            ProtocolObservation::WorldChanged {
                character_guid: 7,
                position: WorldPosition {
                    map: 1,
                    point: Vec3::new(0.0, 0.0, 0.0),
                    orientation: 0.0,
                },
            },
        );
        assert!(state.inventory.instances.is_empty());
        assert_eq!(state.inventory.usable_instance(99), None);
        reduce(
            &mut state,
            ProtocolObservation::InventoryCount { item: 99, count: 2 },
        );
        assert_eq!(state.inventory.usable_instance(99), None);
        reduce(
            &mut state,
            ProtocolObservation::InventoryInstances {
                items: vec![item.clone()],
            },
        );
        assert_eq!(state.inventory.usable_instance(99), Some(&item));
    }

    #[test]
    fn inventory_snapshot_retains_each_stack_of_the_same_item() {
        let mut state = AuthoritativeState::default();
        let first = InventoryItemInstance {
            item: 99,
            guid: EntityId(10),
            backpack_slot: 3,
            count: 2,
        };
        let second = InventoryItemInstance {
            item: 99,
            guid: EntityId(11),
            backpack_slot: 1,
            count: 5,
        };
        reduce(
            &mut state,
            ProtocolObservation::InventoryInstances {
                items: vec![first, second.clone()],
            },
        );
        assert_eq!(state.inventory.instances.len(), 2);
        assert_eq!(state.inventory.usable_instance(99), Some(&second));
        assert!(state.inventory.instances_authoritative);
    }

    #[test]
    fn wallet_and_durability_evidence_can_be_lost_and_reacquired() {
        let mut state = AuthoritativeState::default();
        let condition = crate::inventory::EquipmentCondition {
            observed: true,
            lowest_durability_percent: Some(15),
            broken_items: 1,
        };
        for _ in 0..2 {
            reduce(&mut state, ProtocolObservation::Money { copper: 37 });
            reduce(
                &mut state,
                ProtocolObservation::EquipmentCondition(condition),
            );
            assert!(state.inventory.money_authoritative);
            assert_eq!(state.inventory.money, 37);
            assert_eq!(state.inventory.equipment_condition, condition);
            reduce(&mut state, ProtocolObservation::MoneyUnavailable);
            reduce(
                &mut state,
                ProtocolObservation::EquipmentCondition(Default::default()),
            );
            assert!(!state.inventory.money_authoritative);
            assert_eq!(state.inventory.money, 0);
            assert_eq!(state.inventory.equipment_condition, Default::default());
        }
        // An observed empty wallet is distinct from unknown funds.
        reduce(&mut state, ProtocolObservation::Money { copper: 0 });
        assert!(state.inventory.money_authoritative);
        assert_eq!(state.inventory.money, 0);
    }

    #[test]
    fn equipment_condition_is_authoritative_and_clears_on_world_reset() {
        let mut state = AuthoritativeState::default();
        let condition = crate::inventory::EquipmentCondition {
            observed: true,
            lowest_durability_percent: Some(0),
            broken_items: 1,
        };
        reduce(
            &mut state,
            ProtocolObservation::EquipmentCondition(condition),
        );
        assert_eq!(state.inventory.equipment_condition, condition);
        state.inventory.instances_authoritative = true;
        state.inventory.equipment_slots_authoritative = true;
        state.inventory.equipment_authoritative = true;

        reduce(
            &mut state,
            ProtocolObservation::WorldChanged {
                character_guid: 1,
                position: WorldPosition {
                    map: 1,
                    point: Vec3::new(0.0, 0.0, 0.0),
                    orientation: 0.0,
                },
            },
        );
        assert_eq!(
            state.inventory.equipment_condition,
            crate::inventory::EquipmentCondition::default()
        );
        assert!(!state.inventory.instances_authoritative);
        assert!(!state.inventory.equipment_slots_authoritative);
        assert!(!state.inventory.equipment_authoritative);
    }

    #[test]
    fn trainer_offers_are_authoritative_and_clear_with_the_trainer_entity() {
        let mut state = AuthoritativeState::default();
        let trainer = EntityId(77);
        let offer = crate::trainer::TrainerSpellOffer {
            spell: 1234,
            usable: 0,
            cost_copper: 100,
            required_level: 10,
            required_skill_line: 0,
            required_skill_rank: 0,
        };
        reduce(
            &mut state,
            ProtocolObservation::TrainerList {
                trainer,
                trainer_type: 0,
                offers: vec![offer.clone()],
            },
        );
        assert_eq!(state.trainer.trainer, Some(trainer));
        assert_eq!(state.trainer.offers, vec![offer]);

        reduce(
            &mut state,
            ProtocolObservation::EntityRemoved { entity: trainer },
        );
        assert_eq!(state.trainer, crate::trainer::TrainerState::default());
    }

    #[test]
    fn auction_owned_evidence_requires_exact_current_backpack_and_is_retired_on_change() {
        let mut state = AuthoritativeState::default();
        let item = crate::inventory::InventoryItemInstance {
            guid: EntityId(7),
            item: 2589,
            count: 5,
            backpack_slot: 23,
        };
        let evidence = crate::inventory::AuctionOwnedEvidence {
            guid: item.guid,
            item: item.item,
            count: item.count,
            backpack_slot: item.backpack_slot,
            created_at: 1,
            flags: 0,
            duration: 0,
            random_property: 0,
            has_enchant: false,
        };
        reduce(
            &mut state,
            ProtocolObservation::AuctionOwnedObserved {
                items: vec![evidence],
            },
        );
        assert!(state.inventory.auction_owned_evidence.is_empty());
        reduce(
            &mut state,
            ProtocolObservation::InventoryInstances {
                items: vec![item.clone()],
            },
        );
        reduce(
            &mut state,
            ProtocolObservation::AuctionOwnedObserved {
                items: vec![evidence],
            },
        );
        assert_eq!(
            state.inventory.auction_owned_evidence.get(&item.guid),
            Some(&evidence)
        );
        let changed = crate::inventory::InventoryItemInstance { count: 4, ..item };
        reduce(
            &mut state,
            ProtocolObservation::InventoryInstances {
                items: vec![changed],
            },
        );
        assert!(state.inventory.auction_owned_evidence.is_empty());
    }

    #[test]
    fn bank_open_observation_is_bound_to_the_banker_and_clears_when_it_is_removed() {
        let mut state = AuthoritativeState::default();
        let banker = EntityId(88);
        reduce(&mut state, ProtocolObservation::BankOpened { banker });
        assert!(state.inventory.bank.authoritative);
        assert_eq!(state.inventory.bank.banker, Some(banker));
        reduce(
            &mut state,
            ProtocolObservation::WorldChanged {
                character_guid: 1,
                position: wow_domain::WorldPosition {
                    map: 1,
                    point: wow_domain::Vec3::default(),
                    orientation: 0.0,
                },
            },
        );
        assert_eq!(state.inventory.bank, crate::inventory::BankState::default());
        reduce(&mut state, ProtocolObservation::BankOpened { banker });
        reduce(
            &mut state,
            ProtocolObservation::EntityRemoved { entity: banker },
        );
        assert_eq!(state.inventory.bank, crate::inventory::BankState::default());
    }

    #[test]
    fn trainer_offers_are_refreshed_after_an_authoritative_level_up() {
        let trainer = EntityId(77);
        let player = EntityId(7);
        let mut state = AuthoritativeState::default();
        state.session.character_guid = Some(player.0);
        state.entities.0.insert(
            player,
            crate::entities::EntityState {
                id: player,
                level: Some(10),
                ..Default::default()
            },
        );
        state.trainer = crate::trainer::TrainerState {
            trainer: Some(trainer),
            trainer_type: Some(0),
            offers: vec![crate::trainer::TrainerSpellOffer {
                spell: 1234,
                ..Default::default()
            }],
        };

        reduce(
            &mut state,
            ProtocolObservation::EntityUpsert {
                entity: crate::entities::EntityState {
                    id: player,
                    level: Some(11),
                    ..Default::default()
                },
            },
        );
        assert_eq!(state.trainer, crate::trainer::TrainerState::default());
    }

    #[test]
    fn vendor_offer_inventory_updates_only_from_matching_authoritative_vendor() {
        let mut state = AuthoritativeState::default();
        let vendor = EntityId(55);
        let offer = crate::inventory::VendorOffer {
            slot: 3,
            item: 6947,
            stock: Some(5),
            price_copper: 100,
            buy_count: 5,
            extended_cost: 0,
        };
        reduce(
            &mut state,
            ProtocolObservation::VendorInventory {
                vendor,
                offers: vec![offer.clone()],
            },
        );
        assert_eq!(state.inventory.vendor, Some(vendor));
        assert_eq!(
            state.inventory.vendor_inventory.as_ref().unwrap().offers,
            vec![offer]
        );

        reduce(
            &mut state,
            ProtocolObservation::VendorStockUpdated {
                vendor: EntityId(56),
                slot: 3,
                stock: Some(4),
                purchased_lots: 1,
            },
        );
        assert_eq!(
            state.inventory.vendor_inventory.as_ref().unwrap().offers[0].stock,
            Some(5)
        );
        reduce(
            &mut state,
            ProtocolObservation::VendorStockUpdated {
                vendor,
                slot: 3,
                stock: Some(4),
                purchased_lots: 1,
            },
        );
        assert_eq!(
            state.inventory.vendor_inventory.as_ref().unwrap().offers[0].stock,
            Some(4)
        );
        reduce(&mut state, ProtocolObservation::VendorClosed);
        assert!(state.inventory.vendor_inventory.is_none());
    }

    #[test]
    fn equipped_item_observation_tracks_guid_and_temporary_enchant_evidence() {
        let mut state = AuthoritativeState::default();
        let weapon = crate::inventory::EquippedItemInstance {
            item: 19019,
            guid: EntityId(0x1234),
            temporary_enchanted: Some(false),
        };
        reduce(
            &mut state,
            ProtocolObservation::EquippedItems {
                items: Some([(15, 19019)].into_iter().collect()),
                instances: Some([(15, weapon)].into_iter().collect()),
            },
        );
        assert_eq!(
            state.inventory.equipped_item_instances.get(&15),
            Some(&weapon)
        );
        assert_eq!(state.inventory.equipped_items.get(&15), Some(&19019));

        reduce(
            &mut state,
            ProtocolObservation::EquippedItems {
                items: Some(BTreeMap::new()),
                instances: Some(BTreeMap::new()),
            },
        );
        assert!(state.inventory.equipped_item_instances.is_empty());
    }
    #[test]
    fn removing_entity_clears_dependent_service_state() {
        let mut s = AuthoritativeState::default();
        let id = EntityId(7);
        s.entities.0.insert(
            id,
            EntityState {
                id,
                ..Default::default()
            },
        );
        s.inventory.vendor = Some(id);
        s.inventory.current_loot = Some(id);
        s.inventory.current_loot_owner = Some(crate::LootOwnership::Bot);
        s.inventory.trade.partner = Some(id);
        s.inventory.trade.open = true;
        s.auras.by_entity.insert(id, Default::default());
        s.active_casts.insert(
            id,
            crate::ActiveCastState {
                spell: 686,
                started_at_ms: 1,
                ends_at_ms: 99,
            },
        );
        s.capabilities.combo_points.insert(id, 4);

        let delta = reduce(&mut s, ProtocolObservation::EntityRemoved { entity: id });
        assert!(!s.entities.0.contains_key(&id));
        assert_eq!(s.inventory.vendor, None);
        assert_eq!(s.inventory.current_loot, None);
        assert_eq!(s.inventory.bot_loot_generation, 1);
        assert!(!s.inventory.trade.open);
        assert!(!s.auras.by_entity.contains_key(&id));
        assert!(!s.active_casts.contains_key(&id));
        assert!(!s.capabilities.combo_points.contains_key(&id));
        for changed in ["auras", "active_casts", "capabilities"] {
            assert!(delta.changed.iter().any(|domain| domain == changed));
        }
    }
    #[test]
    fn delayed_close_does_not_clear_a_different_owners_loot_or_advance_generation() {
        use crate::LootOwnership::{Bot, Player};
        for (active, delayed) in [(Bot, Player), (Player, Bot)] {
            let mut s = AuthoritativeState::default();
            let target = EntityId(9);
            reduce(
                &mut s,
                ProtocolObservation::LootOpened {
                    target,
                    ownership: active,
                },
            );
            let baseline = (s.inventory.loot_generation, s.inventory.bot_loot_generation);
            reduce(
                &mut s,
                ProtocolObservation::LootClosed { ownership: delayed },
            );
            assert_eq!(s.inventory.current_loot, Some(target));
            assert_eq!(s.inventory.current_loot_owner, Some(active));
            assert_eq!(
                (s.inventory.loot_generation, s.inventory.bot_loot_generation),
                baseline
            );
            reduce(
                &mut s,
                ProtocolObservation::LootClosed { ownership: active },
            );
            assert_eq!(s.inventory.current_loot, None);
            assert_eq!(s.inventory.current_loot_owner, None);
        }
    }

    #[test]
    fn player_loot_does_not_advance_bot_loot_generation() {
        let mut s = AuthoritativeState::default();
        let id = EntityId(9);
        reduce(
            &mut s,
            ProtocolObservation::LootOpened {
                target: id,
                ownership: crate::LootOwnership::Player,
            },
        );
        assert_eq!(s.inventory.loot_generation, 1);
        assert_eq!(s.inventory.bot_loot_generation, 0);
        reduce(
            &mut s,
            ProtocolObservation::LootClosed {
                ownership: crate::LootOwnership::Player,
            },
        );
        assert_eq!(s.inventory.loot_generation, 2);
        assert_eq!(s.inventory.bot_loot_generation, 0);
        reduce(
            &mut s,
            ProtocolObservation::LootOpened {
                target: id,
                ownership: crate::LootOwnership::Bot,
            },
        );
        reduce(
            &mut s,
            ProtocolObservation::LootClosed {
                ownership: crate::LootOwnership::Bot,
            },
        );
        assert_eq!(s.inventory.bot_loot_generation, 2);
    }

    #[test]
    fn inactive_talent_groups_are_retained_for_diagnostics_but_not_specialization() {
        use crate::capabilities::{TalentGroupSnapshot, TalentRank};
        let mut state = AuthoritativeState::default();
        reduce(
            &mut state,
            ProtocolObservation::EnteredWorld {
                character_guid: 7,
                position: None,
            },
        );
        reduce(&mut state, ProtocolObservation::PlayerClass { class_id: 8 });
        let active = TalentGroupSnapshot {
            talents: vec![TalentRank {
                talent_id: 74,
                rank: 0,
            }],
            glyph_properties: vec![1],
        };
        let inactive = TalentGroupSnapshot {
            talents: vec![TalentRank {
                talent_id: 27,
                rank: 1,
            }],
            glyph_properties: vec![2],
        };
        let both = vec![active.clone(), inactive];
        let observe = |groups| ProtocolObservation::PlayerTalents {
            unspent_points: Some(1),
            group_count: Some(2),
            active_group: Some(0),
            talents: active.talents.clone(),
            glyph_properties: Some(active.glyph_properties.clone()),
            groups,
        };
        reduce(&mut state, observe(Some(both.clone())));
        assert_eq!(state.capabilities.talent_groups, Some(both.clone()));
        assert_eq!(state.capabilities.active_talents, active.talents);
        assert_eq!(state.capabilities.specialization_tree, Some(0));

        let mut malformed = both;
        let duplicate = malformed[1].talents[0];
        malformed[1].talents.push(duplicate);
        reduce(&mut state, observe(Some(malformed)));
        assert!(state.capabilities.talent_groups.is_none());
        assert!(state.capabilities.talent_observation.is_none());
        assert!(state.capabilities.specialization_tree.is_none());

        reduce(&mut state, observe(None));
        assert!(state.capabilities.talent_groups.is_none());
        assert_eq!(state.capabilities.specialization_tree, Some(0));
    }

    #[test]
    fn talent_points_are_scoped_to_a_valid_character_session() {
        let mut state = AuthoritativeState::default();
        let enter = || ProtocolObservation::EnteredWorld {
            character_guid: 7,
            position: None,
        };
        let talents = |points| ProtocolObservation::PlayerTalents {
            group_count: Some(2),
            active_group: Some(1),
            unspent_points: points,
            groups: None,
            talents: vec![],
            glyph_properties: Some(vec![]),
        };
        reduce(&mut state, talents(Some(12)));
        assert!(state.capabilities.talent_observation.is_none());
        assert_eq!(state.capabilities.unspent_talent_points, None);
        reduce(&mut state, enter());
        reduce(&mut state, talents(Some(0)));
        let seen = state.capabilities.talent_observation.unwrap();
        assert_eq!(seen.character, EntityId(7));
        assert_eq!(seen.observation_revision, state.revision);
        assert_eq!(state.capabilities.unspent_talent_points, Some(0));
        reduce(&mut state, talents(None));
        assert_eq!(state.capabilities.unspent_talent_points, None);
        reduce(&mut state, enter());
        assert!(state.capabilities.talent_observation.is_none());
        reduce(&mut state, talents(Some(3)));
        assert_ne!(
            state
                .capabilities
                .talent_observation
                .unwrap()
                .world_entry_revision,
            seen.world_entry_revision
        );
        reduce(&mut state, ProtocolObservation::LeftWorld);
        assert!(state.capabilities.talent_observation.is_none());
        assert_eq!(state.capabilities.unspent_talent_points, None);
    }

    #[test]
    fn talent_tree_resolves_when_class_and_active_talents_are_authoritative() {
        let mut state = AuthoritativeState::default();
        reduce(
            &mut state,
            ProtocolObservation::PlayerTalents {
                unspent_points: None,
                groups: None,
                group_count: Some(2),
                active_group: Some(1),
                talents: vec![
                    crate::capabilities::TalentRank {
                        talent_id: 74,
                        rank: 0,
                    },
                    crate::capabilities::TalentRank {
                        talent_id: 27,
                        rank: 1,
                    },
                ],
                glyph_properties: Some(vec![871]),
            },
        );
        assert_eq!(state.capabilities.specialization_tree, None);
        reduce(&mut state, ProtocolObservation::PlayerClass { class_id: 8 });
        assert_eq!(state.capabilities.active_talent_group, Some(1));
        assert_eq!(state.capabilities.active_glyph_properties, Some(vec![871]));
        assert_eq!(state.capabilities.specialization_tree, Some(1));

        reduce(
            &mut state,
            ProtocolObservation::PlayerTalents {
                unspent_points: None,
                groups: None,
                group_count: None,
                active_group: None,
                talents: Vec::new(),
                glyph_properties: None,
            },
        );
        assert_eq!(state.capabilities.specialization_tree, None);
        assert_eq!(state.capabilities.active_glyph_properties, None);
    }
}

#[test]
fn capacity_invalidation_is_not_an_observed_full_backpack() {
    let mut state = AuthoritativeState::default();
    reduce(
        &mut state,
        ProtocolObservation::InventoryFreeSlots { count: 4 },
    );
    assert!(state.inventory.free_slots_authoritative);
    reduce(
        &mut state,
        ProtocolObservation::InventoryFreeSlotsUnavailable,
    );
    assert!(!state.inventory.free_slots_authoritative);
    reduce(
        &mut state,
        ProtocolObservation::InventoryFreeSlots { count: 0 },
    );
    assert!(state.inventory.free_slots_authoritative);
    assert_eq!(state.inventory.free_slots, 0);
    reduce(
        &mut state,
        ProtocolObservation::InventoryFreeSlots { count: 2 },
    );
    assert_eq!(state.inventory.free_slots, 2);
}

#[test]
fn changed_quest_requirement_retires_only_negative_dialog_not_reward_evidence() {
    use crate::quests::{QuestDefinition, QuestItemObjective, QuestTurnInDialog, QuestTurnInStage};
    let mut state = AuthoritativeState::default();
    let giver = EntityId(41);
    let definition = |quest| QuestDefinition {
        quest,
        title: String::new(),
        poi_map: None,
        poi_x: None,
        poi_y: None,
        targets: Vec::new(),
        items: vec![QuestItemObjective {
            item: 7,
            required: 2,
        }],
    };
    for quest in [1, 2] {
        reduce(
            &mut state,
            ProtocolObservation::QuestDefinition {
                definition: definition(quest),
            },
        );
        reduce(
            &mut state,
            ProtocolObservation::QuestProgress {
                quest,
                objectives: vec![1],
                complete: true,
            },
        );
    }
    reduce(
        &mut state,
        ProtocolObservation::QuestTurnInDialog {
            quest: 1,
            dialog: QuestTurnInDialog {
                giver,
                stage: QuestTurnInStage::RequestItems {
                    can_complete: false,
                },
            },
        },
    );
    reduce(
        &mut state,
        ProtocolObservation::QuestTurnInDialog {
            quest: 2,
            dialog: QuestTurnInDialog {
                giver,
                stage: QuestTurnInStage::RequestItems { can_complete: true },
            },
        },
    );
    reduce(
        &mut state,
        ProtocolObservation::QuestProgress {
            quest: 1,
            objectives: vec![1],
            complete: true,
        },
    );
    reduce(
        &mut state,
        ProtocolObservation::InventoryCount { item: 88, count: 2 },
    );
    assert!(state.quests.turn_in.contains_key(&1));
    reduce(
        &mut state,
        ProtocolObservation::InventoryCount { item: 7, count: 2 },
    );
    assert!(!state.quests.turn_in.contains_key(&1));
    assert!(matches!(
        state.quests.turn_in[&2].stage,
        QuestTurnInStage::RequestItems { can_complete: true }
    ));
    assert!(!state.quests.completed.contains(&1));
    reduce(
        &mut state,
        ProtocolObservation::QuestTurnInDialog {
            quest: 1,
            dialog: QuestTurnInDialog {
                giver,
                stage: QuestTurnInStage::RequestItems {
                    can_complete: false,
                },
            },
        },
    );
    reduce(&mut state, ProtocolObservation::Money { copper: 15 });
    assert!(!state.quests.turn_in.contains_key(&1));
}

#[test]
fn repeated_corpse_does_not_reset_attempts_and_next_death_retires_it() {
    let mut state = AuthoritativeState::default();
    state.session.character_guid = Some(1);
    let mut player = crate::entities::EntityState {
        id: EntityId(1),
        health: Some((10, 10)),
        ..Default::default()
    };
    reduce(
        &mut state,
        ProtocolObservation::EntityUpsert {
            entity: player.clone(),
        },
    );
    for _ in 0..2 {
        reduce(
            &mut state,
            ProtocolObservation::CorpseLocation {
                position: Some(Default::default()),
            },
        );
    }
    assert_eq!(state.life.recovery_generation, 1);
    player.mark_dead();
    reduce(
        &mut state,
        ProtocolObservation::EntityUpsert { entity: player },
    );
    assert!(state.life.corpse.is_none());
    assert_eq!(state.life.recovery_generation, 2);
}

#[cfg(test)]
mod carried_inventory_authority_tests {
    use super::*;
    use crate::inventory::InventoryItemInstance;

    #[test]
    fn unknown_carried_totals_preserve_current_backpack_lower_bound() {
        let mut state = AuthoritativeState::default();
        reduce(
            &mut state,
            ProtocolObservation::InventoryInstances {
                items: vec![InventoryItemInstance {
                    item: 11,
                    guid: EntityId(9),
                    backpack_slot: 23,
                    count: 2,
                }],
            },
        );
        reduce(
            &mut state,
            ProtocolObservation::InventoryTotals {
                items: [(11, 5), (12, 3)].into(),
            },
        );
        assert_eq!(state.inventory.carried_count(11), Some(5));
        reduce(&mut state, ProtocolObservation::InventoryTotalsUnavailable);
        assert_eq!(state.inventory.carried_count(11), None);
        assert_eq!(state.inventory.count(11), 2);
        assert_eq!(state.inventory.count(12), 0);
        reduce(
            &mut state,
            ProtocolObservation::InventoryInstancesUnavailable,
        );
        assert_eq!(state.inventory.count(11), 0);
    }
}
