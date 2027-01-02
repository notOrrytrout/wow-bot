use super::spatial;
use wow_domain::time::Millis;
use wow_domain::*;
use wow_infra::config::runtime_data::ProfessionTrainingSelection;
use wow_state::Snapshot;

pub struct ValidationContext {
    pub current: ValidityStamp,
    pub stage: ActivationStage,
    pub permissions: PermissionSet,
    pub bank_keep_item_ids: Vec<u32>,
    pub authorized_talent_tree: Option<u8>,
    pub auto_professions_enabled: bool,
    pub professions: ProfessionTrainingSelection,
    pub battleground_pvp_authorized: bool,
    /// Current explicitly named Grind mission; never derived from a proposal.
    pub named_grind_creature: Option<String>,
    pub fresh_group_loot_rolls: Vec<(EntityId, u32)>,
}

pub struct ActionValidator;

#[derive(Clone, Copy)]
enum NamedGrindAuthority<'a> {
    Inactive,
    Restricted,
    Authorized(&'a str),
}

impl<'a> NamedGrindAuthority<'a> {
    fn creature(self) -> Option<&'a str> {
        match self {
            Self::Authorized(creature) => Some(creature),
            Self::Inactive | Self::Restricted => None,
        }
    }

    fn active(self) -> bool {
        !matches!(self, Self::Inactive)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum LocalActionAuthority {
    None,
    Vendor,
    StationaryControl,
    ArrivedQuestContact(spatial::QuestContact),
}

impl ActionValidator {
    pub fn validate(
        snapshot: &Snapshot,
        context: ValidationContext,
        action: ProposedAction,
    ) -> ValidationOutcome {
        Self::validate_with_materials(snapshot, context, action, None)
    }

    pub(crate) fn validate_arrived_quest_contact(
        snapshot: &Snapshot,
        context: ValidationContext,
        action: ProposedAction,
        contact: spatial::QuestContact,
    ) -> ValidationOutcome {
        Self::validate_inner(
            snapshot,
            context,
            action,
            None,
            LocalActionAuthority::ArrivedQuestContact(contact),
            None,
            false,
        )
    }

    pub(crate) fn validate_with_materials(
        snapshot: &Snapshot,
        context: ValidationContext,
        action: ProposedAction,
        materials: Option<(u32, u64, wow_policy::gathering::materials::MaterialOffer)>,
    ) -> ValidationOutcome {
        Self::validate_inner(
            snapshot,
            context,
            action,
            materials,
            LocalActionAuthority::None,
            None,
            false,
        )
    }

    /// One explicit operator quote prepared by the opt-in local debug sender.
    /// The ordinary mission and planner entry points cannot grant this context.
    pub(crate) fn validate_debug_vendor(
        snapshot: &Snapshot,
        context: ValidationContext,
        action: ProposedAction,
    ) -> ValidationOutcome {
        Self::validate_inner(
            snapshot,
            context,
            action,
            None,
            LocalActionAuthority::Vendor,
            None,
            false,
        )
    }

    /// One typed, one-shot local debug stationary control. Operator origin by itself is
    /// not proof that the request came through the explicit debug endpoint.
    pub(crate) fn validate_debug_stationary_control(
        snapshot: &Snapshot,
        context: ValidationContext,
        action: ProposedAction,
    ) -> ValidationOutcome {
        Self::validate_inner(
            snapshot,
            context,
            action,
            None,
            LocalActionAuthority::StationaryControl,
            None,
            false,
        )
    }

    pub(crate) fn validate_bank_reagent(
        snapshot: &Snapshot,
        context: ValidationContext,
        action: ProposedAction,
        recipe: u32,
    ) -> ValidationOutcome {
        Self::validate_inner(
            snapshot,
            context,
            action,
            None,
            LocalActionAuthority::None,
            Some(recipe),
            false,
        )
    }

    pub(crate) fn validate_auction(
        snapshot: &Snapshot,
        context: ValidationContext,
        action: ProposedAction,
        fees: &wow_infra::config::runtime_data::AuctionFeeTerms,
        reserve: u64,
    ) -> ValidationOutcome {
        let allowed = match &action.command {
            GameplayCommand::AuctionInspect(work) | GameplayCommand::AuctionListSurplus(work) => {
                action.origin == PlanOrigin::SystemPolicy
                    && !context.bank_keep_item_ids.contains(&work.item)
                    && wow_policy::economy::auction::surplus_candidates(snapshot, fees, reserve)
                        .is_some_and(|candidates| candidates.contains(work))
                    && (!matches!(action.command, GameplayCommand::AuctionListSurplus(_))
                        || wow_policy::economy::auction::listing_profitable(snapshot, work))
            }
            _ => false,
        };
        Self::validate_inner(
            snapshot,
            context,
            action,
            None,
            LocalActionAuthority::None,
            None,
            allowed,
        )
    }

    fn validate_inner(
        snapshot: &Snapshot,
        context: ValidationContext,
        action: ProposedAction,
        materials: Option<(u32, u64, wow_policy::gathering::materials::MaterialOffer)>,
        debug_authority: LocalActionAuthority,
        bank_recipe: Option<u32>,
        auction_permit: bool,
    ) -> ValidationOutcome {
        if let GameplayCommand::BankWithdraw {
            banker,
            item,
            item_guid,
            bank_slot,
        } = action.command
            && (action.origin != PlanOrigin::SystemPolicy
                || !bank_recipe.is_some_and(|recipe| {
                    wow_policy::economy::bank::reagent_withdrawals(snapshot, recipe, banker)
                        .iter()
                        .any(|entry| {
                            entry.item == item
                                && entry.guid == item_guid
                                && entry.bank_slot == bank_slot
                        })
                }))
        {
            return reject(
                "unsafe_bank_withdrawal",
                "verified current recipe, banker and exact owned reagent stack are required",
                true,
            );
        }
        if matches!(
            action.command,
            GameplayCommand::AuctionInspect(_) | GameplayCommand::AuctionListSurplus(_)
        ) && !auction_permit
        {
            return reject(
                "auction_not_authorized",
                "verified current surplus, realm fees, and auction policy required",
                false,
            );
        }
        let current = context.current;
        if snapshot.revision != current.state || action.stamp.state != current.state {
            return reject("stale_state", "state revision changed", true);
        }
        if action.stamp.mission != current.mission {
            return reject("stale_mission", "mission revision changed", false);
        }
        if action.stamp.permission != current.permission {
            return reject("stale_permission", "permission revision changed", false);
        }
        if action.stamp.worker != current.worker {
            return reject("stale_worker", "worker generation changed", false);
        }
        if action.stamp.ownership != current.ownership {
            return reject("stale_ownership", "ownership generation changed", false);
        }
        if action.stamp.movement != current.movement && action.command.requires_movement_fence() {
            return reject("stale_movement", "movement epoch changed", false);
        }
        if snapshot.state.desync.suspect {
            return reject(
                "desynchronized",
                "required authoritative state is desynchronized",
                true,
            );
        }
        if !snapshot.state.session.in_world {
            return reject("not_in_world", "character is not in world", true);
        }
        if snapshot.state.taxi.blocks_commands() {
            return reject("taxi_in_transit", "server taxi transit owns movement", true);
        }
        if !origin_authorized(action.origin, &action.command) {
            return reject("origin_forbidden", "plan origin lacks authority", false);
        }
        if !stage_allows(context.stage, &action.command) {
            return reject(
                "activation_stage",
                "action is not enabled at the current activation stage",
                true,
            );
        }
        let stationary_debug_codes = match action.command {
            GameplayCommand::Emote { .. } => {
                Some(("debug_emote_required", "emote_character_unavailable"))
            }
            GameplayCommand::Posture { .. } => {
                Some(("debug_posture_required", "posture_character_unavailable"))
            }
            _ => None,
        };
        if let Some((authority_code, character_code)) = stationary_debug_codes {
            if debug_authority != LocalActionAuthority::StationaryControl
                || action.origin != PlanOrigin::Operator
            {
                return reject(
                    authority_code,
                    "requires the explicit local debug operator request",
                    false,
                );
            }
            if !debug_local_character_is_safe(snapshot, true) {
                return reject(
                    character_code,
                    "requires a confirmed living, calm, stationary, grounded own character",
                    true,
                );
            }
        }
        let debug_vendor = debug_authority == LocalActionAuthority::Vendor
            && action.origin == PlanOrigin::Operator
            && matches!(
                action.command,
                GameplayCommand::VendorBuy { .. } | GameplayCommand::VendorSell { .. }
            );
        let policy_gray_sale = action.origin == PlanOrigin::SystemPolicy
            && matches!(&action.command, GameplayCommand::VendorSell { .. });
        if policy_gray_sale
            && let GameplayCommand::VendorSell {
                vendor,
                item,
                item_guid,
                count,
            } = &action.command
            && (!snapshot.state.entities.0.get(vendor).is_some_and(|entity| {
                entity.interactable
                    && wow_infra::world_knowledge::embedded_azerothcore_catalog()
                        .vendor_offers_service(
                            entity.entry,
                            wow_infra::world_knowledge::VendorKind::Sell,
                        )
            }) || !wow_policy::economy::vendor::safe_bag_relief_sales(snapshot)
                .into_iter()
                .chain(wow_policy::economy::vendor::safe_nearby_vendor_sales(
                    snapshot,
                ))
                .any(|candidate| candidate.allows_sale(*item, *item_guid, *count)))
        {
            return reject(
                "unsafe_gray_sale",
                "automatic sales require a known vendor and proven safe backpack items",
                false,
            );
        }
        let gift_policy = action.origin == PlanOrigin::SystemPolicy
            && matches!(
                action.command,
                GameplayCommand::TradeRespond { .. }
                    | GameplayCommand::TradeAccept {
                        gift_only: true,
                        ..
                    }
            );
        let automated_mana_gem = action.origin != PlanOrigin::Operator
            && matches!(&action.command, GameplayCommand::UseItemInstance { item, .. }
                if wow_policy::combat::mana_gem::is_stock_mana_gem(*item));
        let automated_hearth = action.origin != PlanOrigin::Operator
            && matches!(&action.command, GameplayCommand::UseItemInstance { item, .. } if *item == wow_policy::travel::HEARTHSTONE_ITEM);
        if automated_hearth
            && (action.origin != PlanOrigin::SystemPolicy
                || snapshot.state.session.homebind.is_none_or(|home| {
                    wow_policy::travel::hearthstone_for_service(
                        snapshot,
                        home,
                        wow_domain::time::Millis::wall_clock_now().0,
                    )
                    .as_ref()
                        != Some(&action.command)
                }))
        {
            return reject(
                "hearth_not_available",
                "automatic Hearthstone requires an observed safe bind and ready item",
                true,
            );
        }
        let required = if automated_hearth {
            PermissionSet::MAINTENANCE | PermissionSet::MOVE
        } else if gift_policy {
            PermissionSet::empty()
        } else if debug_vendor || policy_gray_sale {
            // User-authorized, one-shot stock copper transaction. Do not grant
            // economy permissions to other actions or the active mission.
            PermissionSet::MAINTENANCE
        } else if automated_mana_gem {
            PermissionSet::MAINTENANCE
        } else {
            required_permission(&action.command)
        };
        if action.origin != PlanOrigin::Recovery
            && !required.is_empty()
            && !context.permissions.contains(required)
        {
            return reject(
                "permission_denied",
                "mission permissions do not authorize the action",
                false,
            );
        }

        if action.origin != PlanOrigin::Operator
            && let GameplayCommand::MaintainBuff { spell, .. } = &action.command
            && wow_policy::maintenance::warlock_stone_creation_allowed(snapshot, *spell)
                == Some(false)
        {
            return reject(
                "warlock_shard_reserve",
                "optional Warlock stones require observed shards above the recovery reserve",
                true,
            );
        }

        // This is a recovery policy constraint, not a ban on deliberate
        // operator use. Explicit item requests keep normal slot/GUID validation.
        if automated_mana_gem
            && let GameplayCommand::UseItemInstance {
                item,
                item_guid,
                backpack_slot,
                spell,
                target,
                ..
            } = &action.command
            && !target.is_some_and(|player| {
                wow_policy::combat::mana_gem::validates(
                    snapshot,
                    player,
                    *item,
                    *item_guid,
                    *backpack_slot,
                    *spell,
                    Millis::wall_clock_now().0,
                )
            })
        {
            return reject(
                "mana_gem_not_ready",
                "mana gem recovery needs a safe low-mana mage and a confirmed stock instance",
                true,
            );
        }

        if !talent_authorization_allows(snapshot, context.authorized_talent_tree, &action.command) {
            return reject(
                "talent_purchase_not_authoritative",
                "learning requires the authorized next talent point and current idle character evidence",
                true,
            );
        }

        if matches!(action.command, GameplayCommand::Gather(_)) {
            return reject(
                "gather_dispatch_unavailable",
                "generic gathering has no verified proxy action",
                false,
            );
        }
        if let GameplayCommand::GatherResource { spell, target } = action.command
            && !wow_policy::gathering::resource::ready_to_gather(snapshot, target, spell)
        {
            return reject(
                "gather_resource_not_ready",
                "resource needs current lock, profession, tool, and safe player evidence",
                true,
            );
        }
        if let GameplayCommand::SkinCorpse { spell, target } = action.command
            && wow_policy::gathering::skinning::ready_skinning_spell(snapshot, target)
                .is_none_or(|(observed, _)| observed != spell)
        {
            return reject(
                "skinning_corpse_not_ready",
                "skinning needs the current ready corpse, skill, spell, and tool",
                true,
            );
        }
        let arrived_contact = matches!(debug_authority,LocalActionAuthority::ArrivedQuestContact(contact)
            if action.origin==PlanOrigin::SystemPolicy && spatial::arrived_quest_contact(snapshot,&action.command,&contact));
        if !arrived_contact
            && let Some(movement) = spatial::movement_requirement(snapshot, &action.command)
        {
            return ValidationOutcome::NeedsMovement(movement);
        }
        // No movement requirement can also mean missing or incompatible
        // positions. Require positive range evidence before sending loot.
        if matches!(action.command, GameplayCommand::Loot(_))
            && spatial::is_in_range(snapshot, &action.command) != Some(true)
        {
            return reject(
                "loot_range_unconfirmed",
                "loot requires a confirmed target within reach on the same map",
                true,
            );
        }
        if let Some(facing) = spatial::facing_requirement(snapshot, &action.command) {
            return ValidationOutcome::NeedsFacing(facing);
        }

        if !context.auto_professions_enabled
            && matches!(
                action.command,
                GameplayCommand::TrainerBuy { trainer, .. }
                    if wow_policy::gathering::professions::is_current_profession_trainer(
                        snapshot, trainer
                    )
            )
        {
            return reject(
                "profession_training_disabled",
                "automatic profession training is disabled",
                false,
            );
        }

        let craft_material = materials.is_some_and(|(recipe, budget, offer)| {
            action.origin == PlanOrigin::SystemPolicy
                && action.command == offer.command()
                && wow_policy::gathering::materials::shopping_plan(
                    snapshot,
                    recipe,
                    offer.vendor,
                    budget,
                ) == Some(offer)
        });
        if materials.is_some() && !craft_material {
            return reject(
                "invalid_craft_material_offer",
                "purchase no longer matches reviewed recipe deficit and budget",
                true,
            );
        }
        if let Err(outcome) = validate_command_with_battleground(
            snapshot,
            &action.command,
            context.battleground_pvp_authorized,
            match context
                .named_grind_creature
                .as_deref()
                .filter(|name| !name.trim().is_empty())
            {
                Some(creature)
                    if action.origin == PlanOrigin::SystemPolicy
                        && context.permissions.contains(PermissionSet::COMBAT) =>
                {
                    NamedGrindAuthority::Authorized(creature)
                }
                Some(_) => NamedGrindAuthority::Restricted,
                None => NamedGrindAuthority::Inactive,
            },
            &context.fresh_group_loot_rolls,
            &context.professions,
            if debug_vendor {
                VendorPurchaseSource::Operator
            } else if craft_material {
                VendorPurchaseSource::Craft
            } else {
                VendorPurchaseSource::Maintenance
            },
        ) {
            return outcome;
        }
        if let GameplayCommand::PetFollow { pet } = &action.command
            && action.origin == PlanOrigin::SystemPolicy
            && wow_policy::combat::pets::escape_recall_pet(snapshot) != Some(*pet)
        {
            return reject(
                "pet_follow_defense",
                "automatic pet follow would interrupt unconfirmed or owner defense combat",
                true,
            );
        }
        if let Err(outcome) =
            validate_bank_keep_item_ids(snapshot, &action.command, &context.bank_keep_item_ids)
        {
            return outcome;
        }
        send(action)
    }
}

fn validate_bank_keep_item_ids(
    snapshot: &Snapshot,
    command: &GameplayCommand,
    keep_item_ids: &[u32],
) -> Result<(), ValidationOutcome> {
    let keep = wow_policy::economy::bank::protected_item_id_set(keep_item_ids);
    match command {
        GameplayCommand::BankActivate { banker }
            if wow_policy::economy::bank::profession_material_deposit_candidates(
                snapshot, *banker, &keep,
            )
            .is_empty() =>
        {
            Err(reject(
                "unsafe_bank_item",
                "no safe backpack profession material remains after configured keep IDs",
                true,
            ))
        }
        GameplayCommand::BankDeposit { item, .. } if keep.contains(item) => Err(reject(
            "protected_bank_item",
            "configured keep IDs cannot be deposited",
            true,
        )),
        _ => Ok(()),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VendorPurchaseSource {
    Maintenance,
    Craft,
    Operator,
}

impl VendorPurchaseSource {
    fn copper_reserve(self) -> u64 {
        if self == Self::Operator {
            // The typed operator request already validates a fresh quote and
            // an explicit max_total_copper for one stock lot.
            0
        } else {
            wow_domain::MAINTENANCE_PURCHASE_MONEY_RESERVE_COPPER
        }
    }
}

#[cfg(test)]
fn validate_command(
    snapshot: &Snapshot,
    command: &GameplayCommand,
) -> Result<(), ValidationOutcome> {
    validate_command_with_battleground(
        snapshot,
        command,
        false,
        NamedGrindAuthority::Inactive,
        &[],
        &Default::default(),
        VendorPurchaseSource::Maintenance,
    )
}

fn validate_command_with_battleground(
    snapshot: &Snapshot,
    command: &GameplayCommand,
    battleground_pvp_authorized: bool,
    named_grind: NamedGrindAuthority<'_>,
    fresh_group_loot_rolls: &[(EntityId, u32)],
    professions: &ProfessionTrainingSelection,
    vendor_purchase_source: VendorPurchaseSource,
) -> Result<(), ValidationOutcome> {
    match command {
        GameplayCommand::TaxiMenu { flightmaster }
            if !wow_policy::taxi::can_prepare(snapshot, *flightmaster) =>
        {
            return Err(reject(
                "unsafe_taxi_menu",
                "requires an observed nearby flightmaster and supported taxi client",
                true,
            ));
        }
        GameplayCommand::TaxiActivate {
            flightmaster,
            source,
            destination,
            goal,
        } if wow_policy::taxi::select_direct(snapshot, *flightmaster, *goal)
            != Some((*source, *destination)) =>
        {
            return Err(reject(
                "unsafe_taxi_route",
                "requires current server menu, affordable reviewed same-map path",
                true,
            ));
        }
        _ => {}
    }
    validate_spatial_command(snapshot, command, battleground_pvp_authorized, named_grind)?;
    validate_battleground_command(snapshot, command)?;
    validate_group_loot_command(snapshot, command, fresh_group_loot_rolls)?;
    validate_quest_command(snapshot, command)?;
    validate_economy_command_for_selection(snapshot, command, professions, vendor_purchase_source)
}

fn validate_battleground_command(
    snapshot: &Snapshot,
    command: &GameplayCommand,
) -> Result<(), ValidationOutcome> {
    use wow_state::battleground::BattlegroundQueueStatus as Status;

    let queues = &snapshot.state.battleground.queues;
    let current_type = |status: Status, type_id: u32| {
        queues
            .values()
            .any(|queue| queue.status == status && queue.battleground_type_id == Some(type_id))
    };
    let invalid = match command {
        GameplayCommand::BattlegroundJoinRandom => !queues.is_empty(),
        GameplayCommand::BattlegroundPort {
            battleground_type_id,
            enter: true,
        } => !queues.values().any(|queue| {
            queue.battleground_type_id == Some(*battleground_type_id)
                && queue.invitation_is_live(wow_domain::time::Millis::wall_clock_now().0)
        }),
        GameplayCommand::BattlegroundPort {
            battleground_type_id,
            enter: false,
        } => ![Status::WaitQueue, Status::WaitJoin]
            .into_iter()
            .any(|status| current_type(status, *battleground_type_id)),
        GameplayCommand::BattlegroundLeave {
            battleground_type_id,
        } => ![Status::InProgress, Status::WaitLeave]
            .into_iter()
            .any(|status| current_type(status, *battleground_type_id)),
        GameplayCommand::BattlegroundStatus => false,
        _ => return Ok(()),
    };
    if invalid {
        return Err(reject(
            "battleground_state",
            "action does not match current authoritative battleground queue state",
            true,
        ));
    }
    Ok(())
}

fn validate_group_loot_command(
    snapshot: &Snapshot,
    command: &GameplayCommand,
    fresh_rolls: &[(EntityId, u32)],
) -> Result<(), ValidationOutcome> {
    let GameplayCommand::LootRollVote {
        item,
        item_slot,
        choice,
    } = command
    else {
        return Ok(());
    };
    let choice = choice.wire_value();
    let method_allows_roll = matches!(
        snapshot.state.group.loot_method,
        Some(
            wow_state::group::GroupLootMethod::GroupLoot
                | wow_state::group::GroupLootMethod::NeedBeforeGreed
        )
    );
    let request_allows_vote = snapshot.state.group.loot_rolls.iter().any(|request| {
        request.item == *item && request.item_slot == *item_slot && request.allows(choice)
    });
    if !method_allows_roll || !request_allows_vote || !fresh_rolls.contains(&(*item, *item_slot)) {
        return Err(reject(
            "group_loot_roll_state",
            "vote does not match a fresh, active server roll request",
            true,
        ));
    }
    Ok(())
}

fn validate_spatial_command(
    snapshot: &Snapshot,
    command: &GameplayCommand,
    battleground_pvp_authorized: bool,
    named_grind: NamedGrindAuthority<'_>,
) -> Result<(), ValidationOutcome> {
    if snapshot.state.transport.attached == Some(true)
        && matches!(
            command,
            GameplayCommand::MoveTo(_)
                | GameplayCommand::FaceDirection { .. }
                | GameplayCommand::StopMovement
        )
    {
        return Err(reject(
            "transport_passenger",
            "ordinary ground movement is unavailable to an attached passenger",
            true,
        ));
    }
    match command {
        GameplayCommand::MoveTo(point) if !point.is_finite() => {
            return Err(reject(
                "bad_position",
                "movement destination is invalid",
                false,
            ));
        }
        GameplayCommand::MoveTo(_) => {
            let controlled = snapshot.state.control.mover.is_some();
            let flags = if controlled {
                snapshot.state.control.movement_flags
            } else {
                snapshot.state.position.flags
            };
            if wow_navigation::LocomotionMode::from_server_flags(controlled, flags)
                .blocks_ground_steps(flags)
            {
                return Err(reject(
                    "airborne_ground_move",
                    "observed falling state cannot authorize a ground step",
                    true,
                ));
            }
        }
        GameplayCommand::FaceDirection { orientation } if !orientation.is_finite() => {
            return Err(reject(
                "bad_orientation",
                "facing orientation is invalid",
                false,
            ));
        }
        GameplayCommand::Attack(entity)
            if !attack_authorized(
                snapshot,
                *entity,
                battleground_pvp_authorized,
                named_grind.creature(),
            ) =>
        {
            return Err(reject(
                "combat_authority",
                "target is not an authoritative hostile, active quest target, engaged survival attacker, or eligible named grind target",
                false,
            ));
        }
        GameplayCommand::SelfResurrect {
            player,
            observed_spell,
        } => {
            if wow_state::life::observed_self_resurrection(&snapshot.state, *player)
                != Some(*observed_spell)
            {
                return Err(reject(
                    "self_resurrection_not_offered",
                    "current dead player has no matching server-selected self-resurrection",
                    true,
                ));
            }
        }
        GameplayCommand::PetAttack { pet, target } => {
            if snapshot.state.pet.guid != Some(*pet)
                || snapshot
                    .state
                    .entities
                    .0
                    .get(pet)
                    .is_some_and(|entity| entity.is_dead())
                || !has_entity(snapshot, *target)
            {
                return Err(reject(
                    "stale_pet_attack",
                    "pet or target state is not authoritative",
                    true,
                ));
            }
            if !attack_authorized(
                snapshot,
                *target,
                battleground_pvp_authorized,
                named_grind.creature(),
            ) {
                return Err(reject(
                    "combat_authority",
                    "target is not authorized for pet attack",
                    false,
                ));
            }
        }
        GameplayCommand::UseGameObject(target) | GameplayCommand::Gather(target)
            if snapshot
                .state
                .entities
                .0
                .get(target)
                .is_some_and(wow_policy::gathering::fishing::is_fishing_bobber) =>
        {
            return Err(reject(
                "fishing_bobber_action_required",
                "generic object interactions cannot use a fishing bobber",
                false,
            ));
        }
        GameplayCommand::Loot(target) => {
            let Some(entity) = snapshot.state.entities.0.get(target) else {
                return Err(reject(
                    "unknown_entity",
                    "loot target is not authoritative",
                    true,
                ));
            };
            if !wow_policy::economy::loot::can_attempt_observed_loot(entity) {
                return Err(reject(
                    "loot_target_not_dead",
                    "a creature must be confirmed dead before looting",
                    true,
                ));
            }
        }
        GameplayCommand::Interact(entity)
        | GameplayCommand::UseGameObject(entity)
        | GameplayCommand::CastGameObject { target: entity, .. }
        | GameplayCommand::Gather(entity)
        | GameplayCommand::EnterVehicle(entity) => {
            require_authoritative_entity(
                snapshot,
                Some(*entity),
                "unknown_entity",
                "target is not authoritative",
            )?;
        }
        GameplayCommand::ExploreFrostmaneHold { player } => {
            if !wow_policy::questing::frostmane::can_activate(snapshot, *player) {
                return Err(reject(
                    "frostmane_location_not_authorized",
                    "Frostmane Hold needs confirmed quest kills and the living stationary player inside the verified trigger",
                    true,
                ));
            }
        }
        GameplayCommand::Cast { spell, target } => {
            if wow_policy::combat::life_tap::is_rank(*spell) {
                return Err(reject(
                    "typed_life_tap_required",
                    "Life Tap recovery uses the guarded maintenance cast",
                    false,
                ));
            }
            if wow_policy::gathering::crafting::craft_recipe(*spell).is_some() {
                return Err(reject(
                    "typed_craft_required",
                    "production recipes use the typed craft command",
                    false,
                ));
            }
            if !snapshot.state.capabilities.spells.contains(spell)
                && !(*spell == 5019 && wow_policy::combat::selector::has_equipped_wand(snapshot))
            {
                return Err(reject(
                    "unknown_spell",
                    "spell is not an authoritative known capability or equipped-wand Shoot",
                    false,
                ));
            }
            require_authoritative_entity(
                snapshot,
                *target,
                "unknown_entity",
                "spell target is not authoritative",
            )?;
            if let Some(target) = target {
                validate_combat_spell_target(
                    snapshot,
                    *spell,
                    *target,
                    battleground_pvp_authorized,
                    named_grind,
                )?;
            }
        }
        GameplayCommand::VehicleCast {
            target: Some(target),
            ..
        } => validate_hostile_player_spell_target(snapshot, *target, battleground_pvp_authorized)?,
        GameplayCommand::EnchantEquipment {
            spell,
            item_guid,
            expected_current_enchant,
        } => {
            if let Err(reason) = wow_policy::gathering::enchanting::ready(
                snapshot,
                *spell,
                *item_guid,
                *expected_current_enchant,
            ) {
                return Err(reject(
                    reason,
                    "permanent enchant needs confirmed recipe, owned target and supplies",
                    true,
                ));
            }
        }
        GameplayCommand::CastOnItem { spell, item_guid } => {
            if wow_domain::gathering::is_processing_spell(*spell)
                || snapshot.state.capabilities.class_id != Some(7)
                || !snapshot.state.capabilities.spells.contains(spell)
            {
                return Err(reject(
                    "invalid_item_cast",
                    "item-targeted imbue is not a known Shaman spell",
                    false,
                ));
            }
            if !snapshot
                .state
                .inventory
                .equipped_item_instances
                .iter()
                .any(|(slot, item)| {
                    matches!(*slot, 15 | 16)
                        && item.guid == *item_guid
                        && item.temporary_enchanted == Some(false)
                })
            {
                return Err(reject(
                    "invalid_item_target",
                    "target is not an observed unenchanted main-hand or off-hand weapon",
                    true,
                ));
            }
            if let Err(reason) = wow_policy::combat::readiness::check_spell_readiness(
                snapshot,
                *spell,
                snapshot.state.session.character_guid.map(EntityId),
                Millis::wall_clock_now().0,
            ) {
                return Err(reject(
                    "spell_unavailable",
                    &format!("weapon imbue is not ready: {reason:?}"),
                    true,
                ));
            }
        }
        GameplayCommand::MaintainBuff { spell, target } => {
            if wow_policy::maintenance::confirmed_self_buff_maintenance_ready(
                snapshot,
                *target,
                *spell,
                Millis::wall_clock_now().0,
            ) == Some(false)
            {
                return Err(reject(
                    "self_buff_not_needed",
                    "Automatic self buff requires a ready learned rank and current authoritative aura need",
                    true,
                ));
            }
            if wow_policy::maintenance::hunter_ranged_aspect_maintenance_ready(
                snapshot,
                *target,
                *spell,
                Millis::wall_clock_now().0,
            ) == Some(false)
            {
                return Err(reject(
                    "hunter_aspect_not_needed",
                    "Automatic Hunter aspect requires a ready cast and confirmed empty aspect slot",
                    true,
                ));
            }
            if wow_policy::maintenance::is_hunter_pet_recovery_spell(*spell)
                && wow_policy::maintenance::ready_hunter_pet_recovery(
                    snapshot,
                    *target,
                    Millis::wall_clock_now().0,
                ) != Some(*spell)
            {
                return Err(reject(
                    "unsafe_hunter_pet_recovery",
                    "Call or Revive Pet requires a safe window and confirmed missing or dead pet",
                    true,
                ));
            }
            if wow_policy::combat::life_tap::is_rank(*spell)
                && wow_policy::combat::life_tap::safe_cost(
                    snapshot,
                    *spell,
                    *target,
                    Millis::wall_clock_now().0,
                )
                .is_none()
            {
                return Err(reject(
                    "life_tap_not_safe",
                    "Life Tap requires a confirmed safe stock health cost and low mana outside combat",
                    true,
                ));
            }
            if *spell == wow_policy::maintenance::BATTLE_STANCE_SPELL {
                if !wow_policy::maintenance::battle_stance_missing(snapshot, *target) {
                    return Err(reject(
                        "stance_not_needed",
                        "Battle Stance maintenance needs a warrior confirmed to have no active stance",
                        true,
                    ));
                }
                if let Err(reason) = wow_policy::combat::readiness::check_spell_readiness(
                    snapshot,
                    *spell,
                    Some(*target),
                    Millis::wall_clock_now().0,
                ) {
                    return Err(reject(
                        "spell_unavailable",
                        &format!("Battle Stance is not ready: {reason:?}"),
                        true,
                    ));
                }
            }
            if !snapshot.state.capabilities.spells.contains(spell) {
                return Err(reject(
                    "unknown_spell",
                    "maintenance spell is not an authoritative known capability",
                    false,
                ));
            }
            let self_guid = snapshot.state.session.character_guid.map(EntityId);
            if Some(*target) != self_guid {
                require_authoritative_entity(
                    snapshot,
                    Some(*target),
                    "unknown_entity",
                    "maintenance target is not authoritative",
                )?;
            }
        }
        GameplayCommand::SummonPet { spell, player } => {
            if snapshot.state.capabilities.class_id != Some(9)
                || !wow_policy::maintenance::is_warlock_persistent_demon_summon(*spell)
            {
                return Err(reject(
                    "invalid_pet_summon",
                    "pet summon is not an allowed persistent Warlock demon spell",
                    false,
                ));
            }
            if snapshot.state.session.character_guid != Some(player.0) {
                return Err(reject(
                    "invalid_pet_summon_target",
                    "pet summon correlation target must be the current character",
                    false,
                ));
            }
            if !snapshot.state.capabilities.spells.contains(spell) {
                return Err(reject(
                    "unknown_spell",
                    "pet summon is not an authoritative known capability",
                    false,
                ));
            }
            if !wow_policy::maintenance::warlock_companion_recovery_is_safe(snapshot, *player) {
                return Err(reject(
                    "unsafe_companion_recovery",
                    "demon summon requires confirmed absent or dead pet and calm stationary player",
                    true,
                ));
            }
            if let Err(reason) = wow_policy::combat::readiness::check_spell_readiness(
                snapshot,
                *spell,
                None,
                Millis::wall_clock_now().0,
            ) {
                return Err(reject(
                    "spell_unavailable",
                    &format!("pet summon is not ready: {reason:?}"),
                    true,
                ));
            }
        }
        GameplayCommand::ProcessProfessionItem {
            operation,
            selection,
        } => {
            if let Err(code) =
                wow_policy::gathering::processing::ready(snapshot, *operation, *selection)
            {
                return Err(reject(
                    code,
                    "processing requires the verified current owned stack, stock profession and safe player",
                    true,
                ));
            }
        }
        GameplayCommand::CraftRecipe { recipe } => {
            if let Err(code) = wow_policy::gathering::craft_action::ready(snapshot, *recipe) {
                return Err(reject(
                    code,
                    "crafting requires the reviewed recipe, current skill, materials and a safe crafting location",
                    true,
                ));
            }
        }
        GameplayCommand::Fish => {
            if !wow_policy::gathering::fishing::stationary_angling_player(snapshot).is_some_and(
                |(owner, _)| wow_policy::gathering::fishing::can_start_cast(snapshot, owner),
            ) {
                return Err(reject(
                    "fishing_not_ready",
                    "fishing requires a known spell, stationary player, and equipped fishing pole",
                    true,
                ));
            }
        }
        GameplayCommand::UseFishingBobber(target) => {
            let ready = wow_policy::gathering::fishing::stationary_angling_player(snapshot)
                .is_some_and(|(owner, position)| {
                    snapshot.state.entities.0.get(target).is_some_and(|bobber| {
                        wow_policy::gathering::fishing::ready_owned_bobber(bobber, owner, position)
                    })
                });
            if !ready {
                return Err(reject(
                    "fishing_bobber_not_ready",
                    "fishing requires a nearby ready bobber owned by the current character",
                    true,
                ));
            }
        }
        GameplayCommand::UseItem { item, target } => {
            if !snapshot.state.inventory.has(*item, 1) {
                return Err(reject("missing_item", "item is no longer present", false));
            }
            require_authoritative_entity(
                snapshot,
                *target,
                "unknown_entity",
                "item target is not authoritative",
            )?;
        }
        GameplayCommand::UseItemInstance {
            item,
            item_guid,
            backpack_slot,
            target,
            ..
        } => {
            let matches = snapshot
                .state
                .inventory
                .instances
                .get(item_guid)
                .is_some_and(|instance| {
                    instance.item == *item
                        && instance.backpack_slot == *backpack_slot
                        && instance.count > 0
                });
            if !matches {
                return Err(reject(
                    "stale_item_instance",
                    "item slot/GUID is no longer authoritative",
                    true,
                ));
            }
            require_authoritative_entity(
                snapshot,
                *target,
                "unknown_entity",
                "item target is not authoritative",
            )?;
        }
        GameplayCommand::UseItemOnItem {
            item,
            item_guid,
            backpack_slot,
            spell,
            target_item_guid,
        } => {
            let matches = snapshot
                .state
                .inventory
                .instances
                .get(item_guid)
                .is_some_and(|instance| {
                    instance.item == *item
                        && instance.backpack_slot == *backpack_slot
                        && instance.count > 0
                });
            let poison_template = snapshot
                .state
                .inventory
                .item_metadata
                .get(item)
                .is_some_and(|metadata| {
                    metadata.item_class == 0
                        && metadata.subclass == 6
                        && metadata.use_spell_id == *spell
                });
            let valid_target =
                snapshot
                    .state
                    .inventory
                    .equipped_item_instances
                    .iter()
                    .any(|(slot, equipped)| {
                        matches!(*slot, 15 | 16)
                            && equipped.guid == *target_item_guid
                            && equipped.temporary_enchanted == Some(false)
                    });
            if snapshot.state.capabilities.class_id != Some(4)
                || !matches
                || !poison_template
                || !valid_target
            {
                return Err(reject(
                    "invalid_poison_application",
                    "poison and weapon instances must match authoritative inventory state",
                    true,
                ));
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_quest_command(
    snapshot: &Snapshot,
    command: &GameplayCommand,
) -> Result<(), ValidationOutcome> {
    match command {
        GameplayCommand::AcceptQuest { quest, giver } => {
            if snapshot.state.quests.is_log_full() {
                return Err(reject(
                    "quest_log_full",
                    "quest log has no available slot",
                    true,
                ));
            }
            require_authoritative_entity(
                snapshot,
                Some(*giver),
                "unknown_quest_giver",
                "quest giver is not authoritative",
            )?;
            if snapshot.state.quests.active.contains_key(quest)
                || snapshot.state.quests.completed.contains(quest)
            {
                return Err(reject(
                    "quest_not_available",
                    "quest is already active or complete",
                    false,
                ));
            }
        }
        GameplayCommand::TurnInQuest { quest, giver }
        | GameplayCommand::RequestQuestReward { quest, giver }
        | GameplayCommand::ChooseQuestReward { quest, giver, .. } => {
            require_authoritative_entity(
                snapshot,
                Some(*giver),
                "unknown_quest_giver",
                "quest giver is not authoritative",
            )?;
            if !snapshot
                .state
                .quests
                .active
                .get(quest)
                .is_some_and(|q| q.complete)
            {
                return Err(reject(
                    "quest_not_complete",
                    "authoritative quest state is not complete",
                    true,
                ));
            }
            if let GameplayCommand::ChooseQuestReward { reward, .. } = command
                && !snapshot
                    .state
                    .quests
                    .turn_in
                    .get(quest)
                    .is_some_and(|dialog| {
                        dialog.giver == *giver && dialog.stage.valid_reward_index(*reward)
                    })
            {
                return Err(reject(
                    "quest_reward_offer_invalid",
                    "reward choice requires a matching authoritative offer and valid index",
                    true,
                ));
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
fn validate_economy_command(
    snapshot: &Snapshot,
    command: &GameplayCommand,
) -> Result<(), ValidationOutcome> {
    validate_economy_command_for_selection(
        snapshot,
        command,
        &Default::default(),
        VendorPurchaseSource::Maintenance,
    )
}

fn validate_economy_command_for_selection(
    snapshot: &Snapshot,
    command: &GameplayCommand,
    professions: &ProfessionTrainingSelection,
    vendor_purchase_source: VendorPurchaseSource,
) -> Result<(), ValidationOutcome> {
    match command {
        GameplayCommand::SetAmmo { item } => {
            let inventory = &snapshot.state.inventory;
            let present_in_bags = inventory.instances_authoritative
                && inventory.instances.values().any(|instance| {
                    instance.item == *item && instance.backpack_slot >= 23 && instance.count > 0
                });
            if !present_in_bags
                || !wow_policy::maintenance::ranged_ammo_item_is_compatible(snapshot, *item)
            {
                return Err(reject(
                    "invalid_ammo_selection",
                    "compatible ammo is not present in authoritative inventory",
                    true,
                ));
            }
        }
        GameplayCommand::EquipItem {
            item_guid,
            destination_slot,
        } => {
            let inventory = &snapshot.state.inventory;
            let Some(instance) = inventory
                .instances
                .get(item_guid)
                .filter(|instance| wow_policy::gear::backpack_equip_candidate(inventory, instance))
            else {
                return Err(reject(
                    "stale_equipment",
                    "item is not confirmed in the backpack and unequipped",
                    true,
                ));
            };
            let Some(metadata) = snapshot.state.inventory.item_metadata.get(&instance.item) else {
                return Err(reject(
                    "missing_item_metadata",
                    "item metadata is not authoritative",
                    true,
                ));
            };
            let player_level = snapshot
                .state
                .session
                .character_guid
                .and_then(|guid| snapshot.state.entities.0.get(&EntityId(guid)))
                .and_then(|player| player.level)
                .unwrap_or_default()
                .min(255) as u8;
            let Some(class) = snapshot.state.capabilities.class_id else {
                return Err(reject(
                    "unknown_player_class",
                    "player class is not authoritative",
                    true,
                ));
            };
            let bag_candidate = (19..=22).contains(destination_slot)
                && wow_policy::gear::container_can_equip(metadata, class, player_level);
            let gear_candidate =
                wow_policy::gear::equipment_blocker(&snapshot.state, metadata, class, player_level)
                    .is_none()
                    && wow_policy::gear::equipment_slot_allowed(
                        &snapshot.state,
                        metadata,
                        *destination_slot,
                    );
            if !bag_candidate && !gear_candidate {
                return Err(reject(
                    "invalid_equipment_target",
                    "item cannot equip to the selected authoritative slot",
                    false,
                ));
            }
        }
        GameplayCommand::PetFollow { pet } => {
            if !wow_policy::combat::pets::pet_follow_is_ready(snapshot, *pet) {
                return Err(reject(
                    "stale_pet_follow",
                    "pet follow requires an observed living owned pet on the current floor",
                    true,
                ));
            }
        }
        GameplayCommand::PetSetReaction { pet, reaction } => {
            if snapshot.state.pet.guid != Some(*pet)
                || *reaction > 2
                || snapshot
                    .state
                    .entities
                    .0
                    .get(pet)
                    .is_some_and(|entity| entity.is_dead())
            {
                return Err(reject("stale_pet", "pet control state changed", true));
            }
        }
        GameplayCommand::PetSetAutocast { pet, spell, .. } => {
            if snapshot.state.pet.guid != Some(*pet)
                || snapshot
                    .state
                    .entities
                    .0
                    .get(pet)
                    .is_some_and(|entity| entity.is_dead())
                || !snapshot
                    .state
                    .pet
                    .abilities
                    .iter()
                    .any(|ability| ability.spell == *spell && ability.autocast.is_some())
            {
                return Err(reject(
                    "stale_pet_ability",
                    "pet ability is not authoritatively autocastable",
                    true,
                ));
            }
        }
        GameplayCommand::VendorBuy { vendor, .. } | GameplayCommand::VendorSell { vendor, .. }
            if snapshot.state.inventory.vendor != Some(*vendor) =>
        {
            return Err(reject(
                "vendor_not_open",
                "vendor interaction is not currently authoritative",
                true,
            ));
        }
        GameplayCommand::TrainerList { trainer } => {
            if !is_nearby_class_trainer(snapshot, *trainer)
                && !wow_policy::gathering::professions::is_nearby_profession_trainer(
                    snapshot,
                    *trainer,
                    professions,
                )
            {
                return Err(reject(
                    "trainer_not_available",
                    "class trainer is not currently observed and in interaction range",
                    true,
                ));
            }
        }
        GameplayCommand::TrainerBuy { trainer, spell } => {
            let offer = snapshot
                .state
                .trainer
                .offers
                .iter()
                .find(|offer| offer.spell == *spell);
            let player_level = snapshot
                .state
                .session
                .character_guid
                .map(EntityId)
                .and_then(|player| snapshot.state.entities.0.get(&player))
                .and_then(|player| player.level);
            let required_skill_is_known = offer.is_some_and(|offer| {
                offer.required_skill_line == 0
                    || (snapshot.state.professions.known
                        && u32::from(snapshot.state.professions.skill(offer.required_skill_line))
                            >= offer.required_skill_rank)
            });
            let class_trainer = snapshot.state.trainer.trainer_type == Some(0)
                && is_nearby_class_trainer(snapshot, *trainer);
            let profession_trainer =
                wow_policy::gathering::professions::is_current_profession_trainer(
                    snapshot, *trainer,
                ) && wow_policy::gathering::professions::training_state_safe(snapshot);
            let required_budget = |offer: &wow_state::trainer::TrainerSpellOffer, level: u32| {
                if class_trainer {
                    wow_policy::maintenance::class_training_required_budget(offer, level)
                } else {
                    u64::from(offer.cost_copper)
                        .saturating_add(wow_domain::MAINTENANCE_PURCHASE_MONEY_RESERVE_COPPER)
                }
            };
            let valid = snapshot.state.trainer.trainer == Some(*trainer)
                && (class_trainer || profession_trainer)
                && offer.is_some_and(|offer| {
                    offer.usable == 0
                        && !snapshot.state.capabilities.spells.contains(&offer.spell)
                        && player_level.is_some_and(|level| {
                            offer.required_level as u32 <= level
                                && required_budget(offer, level) <= snapshot.state.inventory.money
                        })
                })
                && required_skill_is_known
                && (class_trainer
                    || offer.is_some_and(|offer| {
                        wow_policy::gathering::professions::offer_skill(
                            snapshot,
                            *trainer,
                            offer.spell,
                            professions,
                        )
                        .is_some()
                    }));
            if !valid {
                return Err(reject(
                    "invalid_trainer_offer",
                    "training purchase is not in the current affordable and eligible trainer list",
                    true,
                ));
            }
        }
        GameplayCommand::VendorBuy {
            vendor,
            item,
            slot,
            count,
        } => {
            let offer = snapshot
                .state
                .inventory
                .vendor_inventory
                .as_ref()
                .filter(|inventory| inventory.vendor == *vendor)
                .and_then(|inventory| inventory.offers.iter().find(|offer| offer.slot == *slot));
            let valid = offer.is_some_and(|offer| {
                offer.item == *item
                    && (1..=wow_domain::MAX_MAINTENANCE_VENDOR_BUY_LOTS).contains(count)
                    && offer.buy_count > 0
                    && offer.extended_cost == 0
                    && offer.stock.is_none_or(|stock| {
                        offer
                            .buy_count
                            .checked_mul(*count)
                            .is_some_and(|required_stock| stock >= required_stock)
                    })
                    && u64::from(offer.price_copper)
                        .saturating_mul(u64::from(*count))
                        .saturating_add(vendor_purchase_source.copper_reserve())
                        <= snapshot.state.inventory.money
            });
            let metadata = snapshot.state.inventory.item_metadata.get(item);
            let poison = metadata.is_some_and(|metadata| {
                metadata.item_class == 0
                    && metadata.subclass == 6
                    && {
                        let name = metadata.name.to_ascii_lowercase();
                        name.contains("instant poison") || name.contains("deadly poison")
                    }
                    && metadata.required_level
                        <= snapshot
                            .state
                            .session
                            .character_guid
                            .map(EntityId)
                            .and_then(|player| snapshot.state.entities.0.get(&player))
                            .and_then(|player| player.level)
                            .unwrap_or(0)
                    && (metadata.allowable_class == 0
                        || metadata.allowable_class == u32::MAX
                        || metadata.allowable_class & (1 << (4 - 1)) != 0)
            });
            let recovery_supply = snapshot.state.inventory.money_authoritative
                && metadata.is_some_and(|metadata| {
                    wow_policy::maintenance::recovery_supply_item_is_eligible(snapshot, metadata)
                });
            let ranged_ammo =
                wow_policy::maintenance::ranged_ammo_item_is_compatible(snapshot, *item);
            let vendor_gear = snapshot
                .state
                .session
                .character_guid
                .map(EntityId)
                .is_some_and(|player| {
                    wow_policy::maintenance::vendor_gear_purchase_allowed(snapshot, player)
                })
                && offer.is_some_and(|offer| offer.buy_count == 1)
                && u64::from(offer.map_or(0, |offer| offer.price_copper))
                    <= wow_policy::maintenance::vendor_gear_purchase_budget_for_level(
                        snapshot.state.inventory.money,
                        snapshot
                            .state
                            .session
                            .character_guid
                            .map(EntityId)
                            .and_then(|player| wow_policy::gear::player_level(snapshot, player)),
                    )
                && wow_policy::maintenance::vendor_gear_upgrade_destination(snapshot, *item)
                    .is_some();
            let trusted_seller = snapshot.state.entities.0.get(vendor).is_some_and(|entity| {
                snapshot.state.position.player.is_some_and(|player| {
                    wow_policy::interaction::is_nearby_interactable_unit(entity, player, 5.0)
                }) && wow_infra::world_knowledge::embedded_azerothcore_catalog()
                    .vendor_offers_service(
                        entity.entry,
                        wow_infra::world_knowledge::VendorKind::Sell,
                    )
            });
            let needs_maintenance_category =
                vendor_purchase_source == VendorPurchaseSource::Maintenance;
            if !valid
                || (needs_maintenance_category
                    && !poison
                    && !recovery_supply
                    && !ranged_ammo
                    && !vendor_gear)
                || (needs_maintenance_category
                    && poison
                    && snapshot.state.capabilities.class_id != Some(4))
                || !trusted_seller
            {
                return Err(reject(
                    "invalid_vendor_offer",
                    "purchase does not match an affordable, observed vendor offer",
                    true,
                ));
            }
        }
        GameplayCommand::VendorSell {
            item,
            item_guid,
            count,
            ..
        } if !snapshot
            .state
            .inventory
            .instances
            .get(item_guid)
            .is_some_and(|instance| instance.item == *item && instance.count >= *count) =>
        {
            return Err(reject(
                "missing_item",
                "sale item instance or quantity is no longer present",
                false,
            ));
        }
        GameplayCommand::BindInn { innkeeper } => {
            if wow_policy::travel::nearby_bind_inn(
                snapshot,
                wow_domain::time::Millis::wall_clock_now().0,
            ) != Some(*innkeeper)
            {
                return Err(reject(
                    "inn_not_available",
                    "innkeeper or safe bind state is no longer authoritative",
                    true,
                ));
            }
        }
        GameplayCommand::RepairEquipment { vendor } => {
            let Some(entity) = snapshot.state.entities.0.get(vendor) else {
                return Err(reject(
                    "unknown_repair_vendor",
                    "repair vendor is not currently observed",
                    true,
                ));
            };
            let is_repair_vendor = entity.kind == wow_state::entities::EntityKind::Unit
                && entity.interactable
                && wow_infra::world_knowledge::embedded_azerothcore_catalog()
                    .vendor_offers_service(
                        entity.entry,
                        wow_infra::world_knowledge::VendorKind::Repair,
                    );
            if !is_repair_vendor {
                return Err(reject(
                    "not_a_repair_vendor",
                    "current entity data and trusted service catalog do not establish repair service",
                    false,
                ));
            }
            let condition = snapshot.state.inventory.equipment_condition;
            if !condition.observed {
                return Err(reject(
                    "unknown_equipment_condition",
                    "current equipment durability is not authoritative",
                    true,
                ));
            }
            if !wow_policy::maintenance::equipment_needs_repair(condition) {
                return Err(reject(
                    "repair_not_needed",
                    "authoritative equipment durability does not require repair",
                    false,
                ));
            }
        }
        GameplayCommand::BankActivate { banker } => {
            if !wow_policy::economy::bank::bag_pressure_requires_bank(snapshot)
                || wow_policy::economy::bank::profession_material_deposit_candidates(
                    snapshot,
                    *banker,
                    &Default::default(),
                )
                .is_empty()
                || !wow_policy::economy::bank::trusted_nearby_bankers(snapshot).contains(banker)
            {
                return Err(reject(
                    "bank_not_available",
                    "severe bag pressure, a safe deposit item, and a nearby observed banker are required",
                    true,
                ));
            }
        }
        GameplayCommand::BankDeposit {
            banker,
            item,
            item_guid,
            backpack_slot,
        } => {
            if !snapshot.state.inventory.bank.authoritative
                || snapshot.state.inventory.bank.banker != Some(*banker)
                || !wow_policy::economy::bank::bag_pressure_requires_bank(snapshot)
                || !wow_policy::economy::bank::trusted_nearby_bankers(snapshot).contains(banker)
            {
                return Err(reject(
                    "stale_bank",
                    "the same banker must remain open and in interaction range under severe bag pressure",
                    true,
                ));
            }
            let candidate = wow_policy::economy::bank::profession_material_deposit_candidates(
                snapshot,
                *banker,
                &Default::default(),
            )
            .into_iter()
            .any(|candidate| {
                candidate.item == *item
                    && candidate.item_guid == *item_guid
                    && candidate.backpack_slot == *backpack_slot
            });
            if !candidate {
                return Err(reject(
                    "unsafe_bank_item",
                    "item is not a current unprotected backpack profession material",
                    true,
                ));
            }
        }
        GameplayCommand::TradeRespond { generation, open }
            if snapshot.state.inventory.trade.generation != *generation
                || snapshot.state.inventory.trade.partner.is_none()
                || (*open
                    && (snapshot.state.inventory.trade.open
                        || !snapshot
                            .state
                            .inventory
                            .trade
                            .partner
                            .is_some_and(|partner| {
                                wow_policy::economy::trade::partner_nearby(snapshot, partner)
                            }))) =>
        {
            return Err(reject(
                "stale_trade",
                "trade response is no longer current or in range",
                true,
            ));
        }
        GameplayCommand::TradeAccept { generation, .. }
            if snapshot.state.inventory.trade.generation != *generation
                || !snapshot.state.inventory.trade.open =>
        {
            return Err(reject("stale_trade", "trade generation changed", true));
        }
        GameplayCommand::TradeAccept {
            generation,
            gift_only: true,
        } if !snapshot
            .state
            .inventory
            .trade
            .partner
            .is_some_and(|partner| {
                wow_policy::economy::trade::clear_gift_acceptable(snapshot, *generation, partner)
            }) =>
        {
            return Err(reject(
                "not_clear_gift",
                "trade is not a current, confirmed, safe gift",
                false,
            ));
        }
        GameplayCommand::AuctionBuy {
            query_generation,
            listing_id,
            max_buyout,
        } => {
            if snapshot.state.inventory.auction.query_generation != *query_generation {
                return Err(reject(
                    "stale_auction",
                    "auction query generation changed",
                    true,
                ));
            }
            let Some(listing) = snapshot.state.inventory.auction.listings.get(listing_id) else {
                return Err(reject(
                    "listing_missing",
                    "auction listing is no longer current",
                    true,
                ));
            };
            if listing.buyout > *max_buyout || listing.buyout > snapshot.state.inventory.money {
                return Err(reject(
                    "auction_price",
                    "listing exceeds authorized buyout or current funds",
                    false,
                ));
            }
        }
        GameplayCommand::MailboxList { mailbox } => {
            if crate::trusted::unique_nearby_mailbox(snapshot) != Some(*mailbox) {
                return Err(reject(
                    "mailbox_not_available",
                    "mailbox is not a trusted observed object in interaction range",
                    true,
                ));
            }
        }
        GameplayCommand::MailTake {
            mailbox_generation,
            mailbox,
            mail_id,
            target,
        } => {
            if snapshot.state.inventory.mailbox.generation != *mailbox_generation
                || !snapshot.state.inventory.mailbox.authoritative
            {
                return Err(reject("stale_mail", "mailbox contents changed", true));
            }
            if crate::trusted::unique_nearby_mailbox(snapshot) != Some(*mailbox) {
                return Err(reject(
                    "mailbox_not_available",
                    "mailbox is not a trusted observed object in interaction range",
                    true,
                ));
            }
            let Some(mail) = snapshot.state.inventory.mailbox.mails.get(mail_id) else {
                return Err(reject("stale_mail", "mail is no longer present", true));
            };
            if mail.cod_copper != Some(0) {
                return Err(reject(
                    "mail_cod_unknown_or_present",
                    "mail COD status is not authoritatively zero",
                    false,
                ));
            }
            match target {
                MailTakeTarget::Money if mail.money == 0 => {
                    return Err(reject(
                        "mail_money_missing",
                        "mail has no attached money",
                        true,
                    ));
                }
                MailTakeTarget::Attachment { low_guid } => {
                    if snapshot.state.inventory.free_slots == 0 {
                        return Err(reject("mail_no_bag_space", "no free backpack slot", true));
                    }
                    if !mail.attachments.contains_key(low_guid) {
                        return Err(reject(
                            "mail_attachment_missing",
                            "mail attachment is no longer present",
                            true,
                        ));
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
    Ok(())
}

fn require_authoritative_entity(
    snapshot: &Snapshot,
    target: Option<EntityId>,
    code: &str,
    message: &str,
) -> Result<(), ValidationOutcome> {
    if target.is_none_or(|entity| has_entity(snapshot, entity)) {
        Ok(())
    } else {
        Err(reject(code, message, true))
    }
}

fn has_entity(snapshot: &Snapshot, entity: EntityId) -> bool {
    snapshot.state.entities.0.contains_key(&entity)
}

fn is_nearby_class_trainer(snapshot: &Snapshot, trainer: EntityId) -> bool {
    let Some(entity) = snapshot.state.entities.0.get(&trainer) else {
        return false;
    };
    let Some(player_position) = snapshot.state.position.player else {
        return false;
    };
    wow_policy::interaction::is_nearby_interactable_unit(entity, player_position, 5.0)
        && entity
            .npc_flags
            .is_some_and(|flags| flags & 0x20 != 0 || (flags & 0x10 != 0 && flags & 0x40 == 0))
}

fn attack_authorized(
    snapshot: &Snapshot,
    target: EntityId,
    battleground_pvp_authorized: bool,
    named_grind_creature: Option<&str>,
) -> bool {
    if wow_policy::combat::engagement::pve_target_explicitly_disqualified(&snapshot.state, target) {
        return false;
    }
    snapshot
        .state
        .entities
        .0
        .get(&target)
        .is_some_and(|entity| {
            let engaged =
                wow_policy::combat::engagement::is_attacking_player_or_group(snapshot, target);
            if entity.kind == wow_state::entities::EntityKind::Player {
                return engaged
                    || (battleground_pvp_authorized
                        && entity.hostile
                        && snapshot.state.position.player.is_some_and(|position| {
                            wow_policy::battleground::is_wotlk_battleground_map(position.map)
                        }));
            }
            entity.hostile
                || active_quest_authorizes_attack(snapshot, entity.entry)
                || engaged
                || named_grind_creature.is_some_and(|creature| {
                    wow_policy::missions::grind::named_neutral_grind_target_is_eligible(
                        snapshot, creature, target,
                    )
                })
        })
}

fn validate_hostile_player_spell_target(
    snapshot: &Snapshot,
    target: EntityId,
    battleground_pvp_authorized: bool,
) -> Result<(), ValidationOutcome> {
    if snapshot
        .state
        .entities
        .0
        .get(&target)
        .is_some_and(|entity| {
            entity.kind == wow_state::entities::EntityKind::Player && entity.hostile
        })
        && !attack_authorized(snapshot, target, battleground_pvp_authorized, None)
    {
        return Err(reject(
            "combat_authority",
            "hostile player spell target is not authorized for battleground combat",
            false,
        ));
    }
    Ok(())
}

/// Keep the existing hostile-player and named Grind guards. Explicit
/// current NPC disqualification vetoes known ordinary damage in any mission;
/// otherwise legacy non-Grind, beneficial, unclassified and vehicle casts
/// retain their existing spell validation.
fn validate_combat_spell_target(
    snapshot: &Snapshot,
    spell: u32,
    target: EntityId,
    battleground_pvp_authorized: bool,
    named_grind: NamedGrindAuthority<'_>,
) -> Result<(), ValidationOutcome> {
    validate_hostile_player_spell_target(snapshot, target, battleground_pvp_authorized)?;
    let damage = wow_policy::combat::engagement::known_offensive_spell(spell);
    if damage
        && wow_policy::combat::engagement::pve_target_explicitly_disqualified(
            &snapshot.state,
            target,
        )
    {
        return Err(reject(
            "combat_authority",
            "explicit current PvE target disqualification",
            false,
        ));
    }
    if named_grind.active()
        && damage
        && snapshot
            .state
            .entities
            .0
            .get(&target)
            .is_some_and(|entity| entity.kind == wow_state::entities::EntityKind::Unit)
        && !attack_authorized(
            snapshot,
            target,
            battleground_pvp_authorized,
            named_grind.creature(),
        )
    {
        return Err(reject(
            "combat_authority",
            "damaging spell target is not authorized for combat",
            false,
        ));
    }
    Ok(())
}

fn send(action: ProposedAction) -> ValidationOutcome {
    ValidationOutcome::Sendable(SendableAction::from_validated(ValidatedAction {
        id: action.id,
        task: action.task,
        origin: action.origin,
        stamp: action.stamp,
        command: action.command,
    }))
}

fn required_permission(command: &GameplayCommand) -> PermissionSet {
    match command {
        GameplayCommand::MoveTo(_)
        | GameplayCommand::FaceDirection { .. }
        | GameplayCommand::StopMovement
        | GameplayCommand::CancelMount
        | GameplayCommand::CancelAura { .. } => PermissionSet::MOVE,
        GameplayCommand::ReleaseSpirit
        | GameplayCommand::SelfResurrect { .. }
        | GameplayCommand::QueryCorpse
        | GameplayCommand::ReclaimCorpse { .. } => PermissionSet::empty(),
        GameplayCommand::Attack(_)
        | GameplayCommand::PetAttack { .. }
        | GameplayCommand::PetFollow { .. }
        | GameplayCommand::Cast { .. }
        | GameplayCommand::EnterVehicle(_)
        | GameplayCommand::VehicleCast { .. } => PermissionSet::COMBAT,
        GameplayCommand::MaintainBuff { .. } | GameplayCommand::SummonPet { .. } => {
            PermissionSet::MAINTENANCE
        }
        GameplayCommand::CastOnItem { .. }
        | GameplayCommand::UseItemOnItem { .. }
        | GameplayCommand::EnchantEquipment { .. } => PermissionSet::MAINTENANCE,
        GameplayCommand::CraftRecipe { .. }
        | GameplayCommand::EquipItem { .. }
        | GameplayCommand::SetAmmo { .. } => PermissionSet::MAINTENANCE,
        GameplayCommand::RepairEquipment { .. } => PermissionSet::MAINTENANCE,
        GameplayCommand::BindInn { .. } => PermissionSet::MAINTENANCE | PermissionSet::MOVE,
        GameplayCommand::PetSetReaction { .. } | GameplayCommand::PetSetAutocast { .. } => {
            PermissionSet::MAINTENANCE
        }
        GameplayCommand::ProcessProfessionItem { .. } => {
            PermissionSet::MAINTENANCE | PermissionSet::LOOT
        }
        GameplayCommand::Loot(_) => PermissionSet::LOOT,
        GameplayCommand::Gather(_) | GameplayCommand::Fish => PermissionSet::GATHER,
        // The matched loot window is automatically serviced by the proxy.
        GameplayCommand::UseFishingBobber(_)
        | GameplayCommand::GatherResource { .. }
        | GameplayCommand::SkinCorpse { .. } => PermissionSet::GATHER | PermissionSet::LOOT,
        GameplayCommand::ExploreFrostmaneHold { .. }
        | GameplayCommand::QueryQuestGivers
        | GameplayCommand::QueryQuest { .. }
        | GameplayCommand::AcceptQuest { .. }
        | GameplayCommand::TurnInQuest { .. }
        | GameplayCommand::RequestQuestReward { .. }
        | GameplayCommand::ChooseQuestReward { .. } => PermissionSet::QUEST,
        GameplayCommand::QueryItem { .. }
        | GameplayCommand::Emote { .. }
        | GameplayCommand::Posture { .. } => PermissionSet::empty(),
        GameplayCommand::TaxiMenu { .. } | GameplayCommand::TaxiActivate { .. } => {
            PermissionSet::MOVE | PermissionSet::MAINTENANCE
        }
        GameplayCommand::VendorList { .. }
        | GameplayCommand::VendorBuy { .. }
        | GameplayCommand::TrainerList { .. }
        | GameplayCommand::TrainerBuy { .. }
        | GameplayCommand::LearnTalent { .. } => PermissionSet::MAINTENANCE,
        GameplayCommand::VendorSell { .. } => PermissionSet::ECONOMY,
        GameplayCommand::TradeRespond { .. }
        | GameplayCommand::TradeAccept { .. }
        | GameplayCommand::AuctionBuy { .. }
        | GameplayCommand::AuctionInspect(_)
        | GameplayCommand::AuctionListSurplus(_)
        | GameplayCommand::MailTake { .. } => {
            PermissionSet::ECONOMY | PermissionSet::ASSET_TRANSFER
        }
        GameplayCommand::MailboxList { .. } => PermissionSet::ECONOMY,
        GameplayCommand::BankActivate { .. } => PermissionSet::MAINTENANCE,
        GameplayCommand::BankDeposit { .. } | GameplayCommand::BankWithdraw { .. } => {
            PermissionSet::MAINTENANCE
        }
        GameplayCommand::BattlegroundJoinRandom
        | GameplayCommand::BattlegroundStatus
        | GameplayCommand::BattlegroundPort { .. }
        | GameplayCommand::BattlegroundLeave { .. } => PermissionSet::GROUP,
        GameplayCommand::LootRollVote { .. } => PermissionSet::GROUP,
        GameplayCommand::Chat { .. } => PermissionSet::CHAT,
        GameplayCommand::Raw { .. } => PermissionSet::SERVER_COMMAND,
        GameplayCommand::Interact(_)
        | GameplayCommand::UseGameObject(_)
        | GameplayCommand::CastGameObject { .. }
        | GameplayCommand::UseItem { .. }
        | GameplayCommand::UseItemInstance { .. } => PermissionSet::empty(),
    }
}

/// The debug action has no target or arbitrary text. It still requires
/// positive character/session evidence and the shared travel safety flags,
/// rather than treating unobserved combat/mount/transport state as safe.
pub(crate) fn debug_local_character_is_safe(snapshot: &Snapshot, require_stationary: bool) -> bool {
    use wow_policy::travel::{SurfaceSafety, surface_safety};
    let state = &snapshot.state;
    let Some(character) = state
        .session
        .character_guid
        .filter(|id| *id != 0)
        .map(EntityId)
    else {
        return false;
    };
    let Some(player) = state.entities.0.get(&character) else {
        return false;
    };
    let Some(position) = state
        .position
        .player
        .filter(|position| position.point.is_finite() && position.orientation.is_finite())
    else {
        return false;
    };
    state.session.in_world
        && !state.session.awaiting_world_entry
        && state
            .session
            .world_entry_revision
            .is_some_and(|entry| entry <= snapshot.revision)
        && player.id == character
        && player.kind == wow_state::entities::EntityKind::Player
        && player
            .position
            .is_some_and(|observed| observed.map == position.map && observed.point.is_finite())
        && player
            .health
            .is_some_and(|(health, maximum)| health > 0 && maximum >= health)
        && player.in_combat() == Some(false)
        && player.mounted() == Some(false)
        && !state
            .auras
            .has_any(character, &[wow_state::life::GHOST_AURA_SPELL_ID])
        && (!require_stationary || !state.position.moving)
        && state.control.mover.is_none()
        && state.transport.attached == Some(false)
        && !state.taxi.blocks_commands()
        && surface_safety(Some(state.position.flags), None) != SurfaceSafety::Unsafe
        && player
            .movement_flags
            .is_some_and(|flags| surface_safety(Some(flags), None) != SurfaceSafety::Unsafe)
        && !state.active_casts.contains_key(&character)
        && wow_policy::combat::engagement::attackers(snapshot).is_empty()
        && {
            use wow_policy::risk::ground_effects::{
                GroundEffectRisk, observed_hostile_ground_effects_from_state,
            };
            let effects =
                observed_hostile_ground_effects_from_state(state, Millis::wall_clock_now().0);
            effects.position_risk(position) != GroundEffectRisk::Intersects
                && !effects.needs_fresh_observation_at(position)
        }
}

pub(crate) fn talent_spend_is_idle(
    state: &wow_state::AuthoritativeState,
    character: EntityId,
) -> bool {
    state.entities.0.get(&character).is_some_and(|player| {
        player
            .health
            .is_some_and(|(health, maximum)| health > 0 && maximum >= health)
            && player.kind == wow_state::entities::EntityKind::Player
            && player.in_combat() == Some(false)
    }) && state.auras.by_entity.contains_key(&character)
        && !state
            .auras
            .has_any(character, &[wow_state::life::GHOST_AURA_SPELL_ID])
        && !state.position.moving
        && state.control.mover.is_none()
        && state.transport.attached != Some(true)
        && !state.active_casts.contains_key(&character)
}

fn talent_authorization_allows(
    snapshot: &Snapshot,
    authorized_tree: Option<u8>,
    command: &GameplayCommand,
) -> bool {
    use wow_policy::talents::{
        TalentGate, TalentPoint, next_point, reviewed_build, stock_catalog, talent_evidence,
    };
    let GameplayCommand::LearnTalent {
        character,
        talent,
        rank,
        tree,
        active_group,
        observation_revision,
    } = *command
    else {
        return true;
    };
    let state = &snapshot.state;
    let Some(evidence) = talent_evidence(state) else {
        return false;
    };
    if authorized_tree != Some(tree)
        || evidence.scope.character != character
        || evidence.scope.group != active_group
        || evidence.revision != observation_revision.get()
        || !talent_spend_is_idle(state, character)
        || evidence.ranks.is_some_and(|ranks| !ranks.is_empty())
            && state.capabilities.specialization_tree != Some(tree)
    {
        return false;
    }
    let Some(build) = reviewed_build(evidence.scope.class, tree) else {
        return false;
    };
    next_point(
        evidence,
        TalentGate {
            enabled: true,
            permitted: true,
            alive_and_idle: true,
            ..TalentGate::default()
        },
        stock_catalog(),
        &build.targets,
    ) == Ok(TalentPoint {
        talent_id: talent,
        requested_rank: rank,
    })
}

fn origin_authorized(origin: PlanOrigin, command: &GameplayCommand) -> bool {
    if matches!(command, GameplayCommand::EnchantEquipment { .. }) {
        return origin == PlanOrigin::Operator;
    }

    match command {
        GameplayCommand::Fish => {
            return matches!(origin, PlanOrigin::SystemPolicy | PlanOrigin::Operator);
        }
        GameplayCommand::UseFishingBobber(_) => return origin == PlanOrigin::SystemPolicy,
        _ => {}
    }
    if matches!(
        command,
        GameplayCommand::CancelMount
            | GameplayCommand::CancelAura { .. }
            | GameplayCommand::EquipItem { .. }
            | GameplayCommand::RepairEquipment { .. }
            | GameplayCommand::SetAmmo { .. }
            | GameplayCommand::PetSetReaction { .. }
            | GameplayCommand::PetSetAutocast { .. }
            | GameplayCommand::CastOnItem { .. }
            | GameplayCommand::UseItemOnItem { .. }
            | GameplayCommand::VendorList { .. }
            | GameplayCommand::VendorBuy { .. }
            | GameplayCommand::TrainerList { .. }
            | GameplayCommand::TrainerBuy { .. }
            | GameplayCommand::MailboxList { .. }
            | GameplayCommand::MailTake { .. }
            | GameplayCommand::BankActivate { .. }
            | GameplayCommand::BankDeposit { .. }
            | GameplayCommand::BankWithdraw { .. }
            | GameplayCommand::BattlegroundJoinRandom
            | GameplayCommand::BattlegroundStatus
            | GameplayCommand::BattlegroundPort { .. }
            | GameplayCommand::BattlegroundLeave { .. }
            | GameplayCommand::LootRollVote { .. }
            | GameplayCommand::PetAttack { .. }
            | GameplayCommand::PetFollow { .. }
    ) && !matches!(origin, PlanOrigin::SystemPolicy | PlanOrigin::Operator)
    {
        return false;
    }
    origin.permits(command)
}

fn stage_allows(stage: ActivationStage, command: &GameplayCommand) -> bool {
    match stage {
        ActivationStage::Observe => matches!(command, GameplayCommand::Chat { .. }),
        ActivationStage::Maintain => matches!(
            command,
            GameplayCommand::Chat { .. }
                | GameplayCommand::UseItem { .. }
                | GameplayCommand::UseItemInstance { .. }
                | GameplayCommand::MaintainBuff { .. }
                | GameplayCommand::SummonPet { .. }
                | GameplayCommand::EquipItem { .. }
                | GameplayCommand::RepairEquipment { .. }
                | GameplayCommand::BankActivate { .. }
                | GameplayCommand::BankDeposit { .. }
                | GameplayCommand::BankWithdraw { .. }
                | GameplayCommand::SetAmmo { .. }
                | GameplayCommand::PetSetReaction { .. }
                | GameplayCommand::PetSetAutocast { .. }
                | GameplayCommand::CastOnItem { .. }
                | GameplayCommand::UseItemOnItem { .. }
                | GameplayCommand::VendorList { .. }
                | GameplayCommand::VendorBuy { .. }
                | GameplayCommand::TrainerList { .. }
                | GameplayCommand::TrainerBuy { .. }
                | GameplayCommand::MailboxList { .. }
                | GameplayCommand::QueryItem { .. }
                | GameplayCommand::CancelMount
                | GameplayCommand::CancelAura { .. }
        ),
        ActivationStage::Move => matches!(
            command,
            GameplayCommand::Chat { .. }
                | GameplayCommand::UseItem { .. }
                | GameplayCommand::UseItemInstance { .. }
                | GameplayCommand::MaintainBuff { .. }
                | GameplayCommand::SummonPet { .. }
                | GameplayCommand::EquipItem { .. }
                | GameplayCommand::RepairEquipment { .. }
                | GameplayCommand::BankActivate { .. }
                | GameplayCommand::BankDeposit { .. }
                | GameplayCommand::BankWithdraw { .. }
                | GameplayCommand::SetAmmo { .. }
                | GameplayCommand::PetSetReaction { .. }
                | GameplayCommand::PetSetAutocast { .. }
                | GameplayCommand::CastOnItem { .. }
                | GameplayCommand::UseItemOnItem { .. }
                | GameplayCommand::VendorList { .. }
                | GameplayCommand::VendorBuy { .. }
                | GameplayCommand::TrainerList { .. }
                | GameplayCommand::TrainerBuy { .. }
                | GameplayCommand::MailboxList { .. }
                | GameplayCommand::QueryItem { .. }
                | GameplayCommand::MoveTo(_)
                | GameplayCommand::FaceDirection { .. }
                | GameplayCommand::StopMovement
                | GameplayCommand::CancelMount
                | GameplayCommand::CancelAura { .. }
        ),
        ActivationStage::Act => true,
    }
}

fn active_quest_authorizes_attack(snapshot: &Snapshot, entry: u32) -> bool {
    active_quest_definitions(snapshot).any(|(progress, definition)| {
        let incomplete_creature_target = definition.targets.iter().any(|target| {
            target.kind == wow_state::quests::QuestTargetKind::Creature
                && target.entry == entry
                && progress
                    .objectives
                    .get(target.slot)
                    .copied()
                    .unwrap_or_default()
                    < target.required
        });
        let unmet_creature_item_source = definition.items.iter().any(|item| {
            let current = snapshot.state.inventory.count(item.item);
            current < item.required
                && wow_policy::questing::static_hints::item_source_entries(item.item)
                    .iter()
                    .any(|(kind, source_entry)| {
                        *kind == wow_state::quests::QuestTargetKind::Creature
                            && *source_entry == entry
                    })
        });
        incomplete_creature_target || unmet_creature_item_source
    })
}

fn active_quest_definitions(
    snapshot: &Snapshot,
) -> impl Iterator<
    Item = (
        &wow_state::quests::QuestProgress,
        &wow_state::quests::QuestDefinition,
    ),
> {
    snapshot
        .state
        .quests
        .active
        .iter()
        .filter(|(_, progress)| !progress.complete)
        .filter_map(|(quest, progress)| {
            snapshot
                .state
                .quests
                .definitions
                .get(quest)
                .map(|definition| (progress, definition))
        })
}

fn reject(code: &str, message: &str, retryable: bool) -> ValidationOutcome {
    ValidationOutcome::Rejected(ActionFailure {
        code: code.into(),
        message: message.into(),
        retryable,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn ground_move_does_not_dispatch_while_falling_but_controlled_flight_remains_allowed() {
        let mut s = wow_state::AuthoritativeState::default();
        s.position.flags = 0x2000;
        let step = wow_domain::GameplayCommand::MoveTo(wow_domain::Vec3::new(1., 2., 3.));
        assert!(
            super::validate_spatial_command(
                &wow_state::Snapshot::from_state(&s),
                &step,
                false,
                NamedGrindAuthority::Inactive
            )
            .is_err()
        );
        s.control.mover = Some(wow_domain::EntityId(10));
        s.control.movement_flags = 0x0200_0000 | 0x2000;
        assert!(
            super::validate_spatial_command(
                &wow_state::Snapshot::from_state(&s),
                &step,
                false,
                NamedGrindAuthority::Inactive
            )
            .is_ok()
        );
    }

    use super::*;
    use wow_state::{
        AuthoritativeState,
        entities::{EntityKind, EntityState},
    };

    #[test]
    fn quest_reward_requires_matching_authoritative_offer_and_choice_index() {
        use wow_state::quests::{QuestProgress, QuestTurnInDialog, QuestTurnInStage};
        let mut state = in_world_state();
        let giver = EntityId(77);
        state.entities.0.insert(
            giver,
            EntityState {
                id: giver,
                kind: EntityKind::Unit,
                interactable: true,
                ..Default::default()
            },
        );
        state.quests.active.insert(
            3905,
            QuestProgress {
                complete: true,
                objectives: vec![],
            },
        );
        let command = |reward| GameplayCommand::ChooseQuestReward {
            quest: 3905,
            giver,
            reward,
        };
        assert!(validate_quest_command(&Snapshot::from_state(&state), &command(0)).is_err());
        state.quests.turn_in.insert(
            3905,
            QuestTurnInDialog {
                giver,
                stage: QuestTurnInStage::OfferReward {
                    reward_items: vec![11475, 2690],
                    reward_counts: vec![1, 1],
                    fixed_rewards: None,
                    itemless: false,
                },
            },
        );
        assert!(validate_quest_command(&Snapshot::from_state(&state), &command(1)).is_ok());
        assert!(validate_quest_command(&Snapshot::from_state(&state), &command(2)).is_err());
        state.quests.turn_in.get_mut(&3905).unwrap().giver = EntityId(88);
        assert!(validate_quest_command(&Snapshot::from_state(&state), &command(0)).is_err());
    }

    fn base_stamp() -> ValidityStamp {
        ValidityStamp {
            state: StateRevision(7),
            mission: MissionRevision(3),
            permission: PermissionRevision(2),
            worker: WorkerGeneration(4),
            ownership: OwnershipGeneration(5),
            movement: MovementEpoch(6),
        }
    }

    fn in_world_state() -> AuthoritativeState {
        let mut state = AuthoritativeState {
            revision: StateRevision(7),
            ..Default::default()
        };
        state.session.in_world = true;
        state
    }

    fn snapshot() -> Snapshot {
        Snapshot::from_state(&in_world_state())
    }

    fn emote_validation_state() -> AuthoritativeState {
        let mut state = in_world_state();
        let player = EntityId(1);
        let position = WorldPosition {
            map: 1,
            ..Default::default()
        };
        state.session.character_guid = Some(player.0);
        state.session.world_entry_revision = Some(state.revision);
        state.position.player = Some(position);
        state.transport.attached = Some(false);
        state.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: EntityKind::Player,
                position: Some(position),
                health: Some((100, 100)),
                unit_flags: Some(0),
                mount_display_id: Some(0),
                movement_flags: Some(0),
                ..Default::default()
            },
        );
        state
    }

    fn emote_validation_context() -> ValidationContext {
        ValidationContext {
            current: base_stamp(),
            stage: ActivationStage::Act,
            permissions: PermissionSet::empty(),
            bank_keep_item_ids: Vec::new(),
            authorized_talent_tree: None,
            auto_professions_enabled: false,
            professions: Default::default(),
            battleground_pvp_authorized: false,
            named_grind_creature: None,
            fresh_group_loot_rolls: Vec::new(),
        }
    }

    fn emote_proposal(origin: PlanOrigin) -> ProposedAction {
        ProposedAction {
            id: ActionId(1),
            task: TaskId(1),
            origin,
            stamp: base_stamp(),
            command: GameplayCommand::Emote {
                emote: DebugEmote::Wave,
            },
        }
    }

    #[test]
    fn emotes_need_explicit_local_debug_authority_and_fresh_movement_stamp() {
        let snapshot = Snapshot::from_state(&emote_validation_state());
        let operator = emote_proposal(PlanOrigin::Operator);
        assert!(
            matches!(ActionValidator::validate(&snapshot, emote_validation_context(), operator.clone()),
            ValidationOutcome::Rejected(ActionFailure { code, .. }) if code == "debug_emote_required")
        );
        assert!(matches!(
            ActionValidator::validate_debug_stationary_control(
                &snapshot,
                emote_validation_context(),
                operator.clone()
            ),
            ValidationOutcome::Sendable(_)
        ));
        for origin in [
            PlanOrigin::Llm,
            PlanOrigin::SystemPolicy,
            PlanOrigin::Recovery,
            PlanOrigin::Dialogue,
        ] {
            assert!(
                matches!(ActionValidator::validate_debug_stationary_control(&snapshot, emote_validation_context(), emote_proposal(origin)),
                ValidationOutcome::Rejected(ActionFailure { code, .. }) if code == "origin_forbidden")
            );
        }
        let mut stale = operator.clone();
        stale.stamp.movement = MovementEpoch(5);
        assert!(
            matches!(ActionValidator::validate_debug_stationary_control(&snapshot, emote_validation_context(), stale),
            ValidationOutcome::Rejected(ActionFailure { code, .. }) if code == "stale_movement")
        );
        let mut stage = emote_validation_context();
        stage.stage = ActivationStage::Move;
        assert!(
            matches!(ActionValidator::validate_debug_stationary_control(&snapshot, stage, operator),
            ValidationOutcome::Rejected(ActionFailure { code, .. }) if code == "activation_stage")
        );
    }

    #[test]
    fn debug_emote_rejects_unknown_or_unsafe_current_character_evidence() {
        let safe = emote_validation_state();
        let mut probes: Vec<AuthoritativeState> = Vec::new();
        for attached in [None, Some(true)] {
            let mut state = safe.clone();
            state.transport.attached = attached;
            probes.push(state);
        }
        for flag in [0x0000_1000, 0x0020_0000, 0x0200_0000] {
            let mut state = safe.clone();
            state.position.flags = flag;
            probes.push(state);
        }
        let mut moving = safe.clone();
        moving.position.moving = true;
        probes.push(moving);
        let mut controlled = safe.clone();
        controlled.control.mover = Some(EntityId(6));
        probes.push(controlled);
        let mut stale_world = safe.clone();
        stale_world.session.world_entry_revision = None;
        probes.push(stale_world);
        let mut wrong_kind = safe.clone();
        wrong_kind.entities.0.get_mut(&EntityId(1)).unwrap().kind = EntityKind::Unit;
        probes.push(wrong_kind);
        let mut dead = safe.clone();
        dead.entities.0.get_mut(&EntityId(1)).unwrap().health = Some((0, 100));
        probes.push(dead);
        let mut combat = safe.clone();
        combat.entities.0.get_mut(&EntityId(1)).unwrap().unit_flags = Some(0x0008_0000);
        probes.push(combat);
        let mut mounted = safe.clone();
        mounted
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .mount_display_id = Some(7);
        probes.push(mounted);
        let mut unknown_mount = safe.clone();
        unknown_mount
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .mount_display_id = None;
        probes.push(unknown_mount);
        let mut cast = safe.clone();
        cast.active_casts.insert(
            EntityId(1),
            wow_state::ActiveCastState {
                spell: 7,
                started_at_ms: 1,
                ends_at_ms: u64::MAX,
            },
        );
        probes.push(cast);
        let mut direct_attacker = safe.clone();
        direct_attacker.entities.0.insert(
            EntityId(2),
            EntityState {
                id: EntityId(2),
                kind: EntityKind::Unit,
                hostile: true,
                target: Some(EntityId(1)),
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        probes.push(direct_attacker);
        for state in probes {
            let snapshot = Snapshot::from_state(&state);
            assert!(
                matches!(ActionValidator::validate_debug_stationary_control(&snapshot, emote_validation_context(), emote_proposal(PlanOrigin::Operator)),
                ValidationOutcome::Rejected(ActionFailure { code, .. }) if code == "emote_character_unavailable")
            );
        }
        let mut taxi = safe;
        taxi.taxi.in_flight = true;
        assert!(
            matches!(ActionValidator::validate_debug_stationary_control(&Snapshot::from_state(&taxi), emote_validation_context(), emote_proposal(PlanOrigin::Operator)),
            ValidationOutcome::Rejected(ActionFailure { code, .. }) if code == "taxi_in_transit")
        );
    }

    #[test]
    fn debug_emote_rejects_confirmed_hostile_ground_exposure_without_direct_attacker() {
        let mut state = emote_validation_state();
        let position = state.position.player.unwrap();
        let caster = EntityId(2);
        state.entities.0.insert(
            caster,
            EntityState {
                id: caster,
                kind: EntityKind::Unit,
                hostile: true,
                ..Default::default()
            },
        );
        state.entities.0.insert(
            EntityId(3),
            EntityState {
                id: EntityId(3),
                position: Some(position),
                ground_effect: Some(Box::new(
                    wow_state::ground_effects::GroundEffectObservation {
                        caster,
                        spell_id: 5740,
                        position,
                        radius_yards: 5.,
                        damage: None,
                        ticks: None,
                        server_cast_time_ms: None,
                        observed_at_ms: Millis::wall_clock_now().0,
                        expires_at_ms: None,
                    },
                )),
                ..Default::default()
            },
        );
        let snapshot = Snapshot::from_state(&state);
        assert!(wow_policy::combat::engagement::attackers(&snapshot).is_empty());
        assert!(
            matches!(ActionValidator::validate_debug_stationary_control(&snapshot, emote_validation_context(), emote_proposal(PlanOrigin::Operator)),
            ValidationOutcome::Rejected(ActionFailure { code, .. }) if code == "emote_character_unavailable")
        );
        // A stale classified hostile envelope at the player is not clear
        // merely because it no longer proves current damage. A still-visible
        // object past its explicit expiry also needs fresh evidence.
        for expired in [false, true] {
            let mut probe = state.clone();
            let effect = probe
                .entities
                .0
                .get_mut(&EntityId(3))
                .unwrap()
                .ground_effect
                .as_mut()
                .unwrap();
            let now = Millis::wall_clock_now().0;
            if expired {
                effect.observed_at_ms = now.saturating_sub(2);
                effect.expires_at_ms = Some(now.saturating_sub(1));
            } else {
                effect.observed_at_ms = now
                    .saturating_sub(wow_policy::risk::ground_effects::GROUND_EFFECT_MAX_AGE_MS + 1);
            }
            let snapshot = Snapshot::from_state(&probe);
            assert!(
                matches!(ActionValidator::validate_debug_stationary_control(&snapshot, emote_validation_context(), emote_proposal(PlanOrigin::Operator)),
                    ValidationOutcome::Rejected(ActionFailure { code, .. }) if code == "emote_character_unavailable")
            );
            // Unclassified spell evidence does not establish known harm.
            probe
                .entities
                .0
                .get_mut(&EntityId(3))
                .unwrap()
                .ground_effect
                .as_mut()
                .unwrap()
                .spell_id = u32::MAX;
            assert!(matches!(
                ActionValidator::validate_debug_stationary_control(
                    &Snapshot::from_state(&probe),
                    emote_validation_context(),
                    emote_proposal(PlanOrigin::Operator)
                ),
                ValidationOutcome::Sendable(_)
            ));
        }
        state.entities.0.remove(&caster);
        assert!(matches!(
            ActionValidator::validate_debug_stationary_control(
                &Snapshot::from_state(&state),
                emote_validation_context(),
                emote_proposal(PlanOrigin::Operator)
            ),
            ValidationOutcome::Sendable(_)
        ));
    }

    #[test]
    fn transport_passenger_rejects_ordinary_motion_even_without_a_route() {
        let mut state = in_world_state();
        state.transport.attached = Some(true);
        for command in [
            GameplayCommand::MoveTo(Vec3::new(1., 2., 3.)),
            GameplayCommand::FaceDirection { orientation: 1. },
            GameplayCommand::StopMovement,
        ] {
            assert!(
                matches!(validate_spatial_command(&Snapshot::from_state(&state), &command, false, NamedGrindAuthority::Inactive),
                Err(ValidationOutcome::Rejected(ActionFailure { code, .. })) if code == "transport_passenger")
            );
        }
    }

    #[test]
    fn mage_armor_dispatch_rechecks_actual_self_aura_and_learned_rank() {
        use wow_state::{ProtocolObservation, auras::AuraInstance, reduce};
        let mage = EntityId(7);
        let mut state = in_world_state();
        state.session.in_world = true;
        state.session.character_guid = Some(mage.0);
        state.capabilities.class_id = Some(8);
        state.capabilities.spells.insert(168);
        state.entities.0.insert(
            mage,
            EntityState {
                id: mage,
                kind: EntityKind::Player,
                level: Some(1),
                unit_flags: Some(0),
                mount_display_id: Some(0),
                health: Some((100, 100)),
                power_type: Some(0),
                power: Some((1000, 1000)),
                base_mana: Some(1000),
                power_cost_modifiers: Some([0; 7]),
                power_cost_multipliers: Some([0.; 7]),
                shapeshift_form: Some(0),
                ..Default::default()
            },
        );
        state.auras.by_entity.entry(mage).or_default();
        state
            .auras
            .full_snapshot_revision
            .insert(mage, state.revision);
        let command = GameplayCommand::MaintainBuff {
            spell: 168,
            target: mage,
        };
        assert!(validate_command(&Snapshot::from_state(&state), &command).is_ok());
        reduce(
            &mut state,
            ProtocolObservation::AuraSlot {
                entity: mage,
                slot: 0,
                aura: Some(AuraInstance {
                    slot: 0,
                    spell: 6117,
                    positive: Some(true),
                    caster: Some(mage),
                    max_duration_ms: None,
                    remaining_ms: None,
                    observed_at_ms: None,
                }),
            },
        );
        assert!(
            matches!(validate_command(&Snapshot::from_state(&state), &command), Err(ValidationOutcome::Rejected(failure)) if failure.code == "self_buff_not_needed")
        );
    }

    #[test]
    fn hunter_default_aspect_rechecks_aura_state_before_dispatch() {
        use wow_state::{
            ProtocolObservation, auras::AuraInstance, inventory::ItemTemplateMetadata, reduce,
        };
        let mut state = in_world_state();
        let hunter = EntityId(7);
        state.session.character_guid = Some(hunter.0);
        state.position.player = Some(Default::default());
        state.capabilities.class_id = Some(3);
        state.capabilities.spells.insert(61_847);
        state.entities.0.insert(
            hunter,
            EntityState {
                id: hunter,
                kind: EntityKind::Player,
                level: Some(80),
                unit_flags: Some(0),
                mount_display_id: Some(0),
                health: Some((100, 100)),
                power_type: Some(0),
                power: Some((1_000, 1_000)),
                base_mana: Some(1_000),
                power_cost_modifiers: Some([0; 7]),
                power_cost_multipliers: Some([0.0; 7]),
                shapeshift_form: Some(0),
                ..Default::default()
            },
        );
        state.inventory.equipment_slots_authoritative = true;
        state.inventory.equipped_items.insert(17, 101);
        state.inventory.item_metadata.insert(
            101,
            ItemTemplateMetadata {
                item_class: 2,
                subclass: 2,
                delay_ms: 2000,
                ..Default::default()
            },
        );
        state.auras.by_entity.entry(hunter).or_default();
        state
            .auras
            .full_snapshot_revision
            .insert(hunter, state.revision);
        let command = GameplayCommand::MaintainBuff {
            spell: 61_847,
            target: hunter,
        };
        assert!(validate_command(&Snapshot::from_state(&state), &command).is_ok());

        reduce(
            &mut state,
            ProtocolObservation::AuraSlot {
                entity: hunter,
                slot: 0,
                aura: Some(AuraInstance {
                    slot: 0,
                    spell: 34_074, // Aspect of the Viper selected after the proposal.
                    positive: Some(true),
                    caster: Some(hunter),
                    max_duration_ms: None,
                    remaining_ms: None,
                    observed_at_ms: None,
                }),
            },
        );
        let rejected = validate_command(&Snapshot::from_state(&state), &command)
            .expect_err("maintenance must not replace an existing aspect");
        assert!(matches!(rejected, ValidationOutcome::Rejected(failure)
            if failure.code == "hunter_aspect_not_needed"));
    }

    #[test]
    fn equip_validation_requires_an_authoritative_unequipped_backpack_instance() {
        use wow_state::inventory::{
            EquippedItemInstance, InventoryItemInstance, ItemTemplateMetadata,
        };
        let mut state = in_world_state();
        let player = EntityId(7);
        let ring = EntityId(44);
        state.session.character_guid = Some(player.0);
        state.capabilities.class_id = Some(8);
        state.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: EntityKind::Player,
                level: Some(20),
                ..Default::default()
            },
        );
        state.inventory.equipment_slots_authoritative = true;
        state.inventory.instances_authoritative = true;
        state.inventory.item_metadata.insert(
            100,
            ItemTemplateMetadata {
                item_class: 4,
                inventory_type: 11,
                ..Default::default()
            },
        );
        state.inventory.instances.insert(
            ring,
            InventoryItemInstance {
                item: 100,
                guid: ring,
                backpack_slot: 23,
                count: 1,
            },
        );
        let command = GameplayCommand::EquipItem {
            item_guid: ring,
            destination_slot: 11,
        };
        assert!(validate_economy_command(&Snapshot::from_state(&state), &command).is_ok());
        state.inventory.equipped_items.insert(10, 100);
        state.inventory.equipped_item_instances.insert(
            10,
            EquippedItemInstance {
                item: 100,
                guid: ring,
                ..Default::default()
            },
        );
        assert!(validate_economy_command(&Snapshot::from_state(&state), &command).is_err());
    }

    #[test]
    fn talent_learning_requires_approved_current_idle_next_point() {
        use wow_state::{ProtocolObservation, reduce};
        let character = EntityId(71);
        let mut state = in_world_state();
        reduce(
            &mut state,
            ProtocolObservation::EnteredWorld {
                character_guid: character.0,
                position: None,
            },
        );
        reduce(&mut state, ProtocolObservation::PlayerClass { class_id: 1 });
        reduce(
            &mut state,
            ProtocolObservation::PlayerTalents {
                unspent_points: Some(1),
                groups: None,
                group_count: Some(1),
                active_group: Some(0),
                talents: vec![],
                glyph_properties: Some(vec![]),
            },
        );
        state.entities.0.insert(
            character,
            EntityState {
                id: character,
                kind: EntityKind::Player,
                level: Some(10),
                health: Some((10, 10)),
                unit_flags: Some(0),
                ..Default::default()
            },
        );
        state.auras.by_entity.entry(character).or_default();
        let observation_revision = state
            .capabilities
            .talent_observation
            .unwrap()
            .observation_revision;
        let build = wow_policy::talents::reviewed_build(1, 0).unwrap();
        let talent = build.targets[0].0;
        let check = |state: &AuthoritativeState,
                     authorized_talent_tree,
                     rank,
                     group,
                     revision,
                     origin,
                     permissions| {
            let current = ValidityStamp {
                state: state.revision,
                ..base_stamp()
            };
            ActionValidator::validate(
                &Snapshot::from_state(state),
                ValidationContext {
                    current,
                    stage: ActivationStage::Act,
                    permissions,
                    bank_keep_item_ids: vec![],
                    authorized_talent_tree,
                    auto_professions_enabled: false,
                    professions: ProfessionTrainingSelection::default(),
                    battleground_pvp_authorized: false,
                    named_grind_creature: None,
                    fresh_group_loot_rolls: vec![],
                },
                ProposedAction {
                    id: ActionId(1),
                    task: TaskId(1),
                    origin,
                    stamp: current,
                    command: GameplayCommand::LearnTalent {
                        character,
                        talent,
                        rank,
                        tree: 0,
                        active_group: group,
                        observation_revision: revision,
                    },
                },
            )
        };
        let approved = |state: &AuthoritativeState| {
            check(
                state,
                Some(0),
                0,
                0,
                observation_revision,
                PlanOrigin::SystemPolicy,
                PermissionSet::MAINTENANCE,
            )
        };
        assert!(matches!(approved(&state), ValidationOutcome::Sendable(_)));
        assert!(matches!(
            check(&state, Some(1), 0, 0, observation_revision, PlanOrigin::SystemPolicy, PermissionSet::MAINTENANCE),
            ValidationOutcome::Rejected(failure)
                if failure.code == "talent_purchase_not_authoritative" && failure.retryable
        ));
        for (tree, rank, group, revision, origin, permissions) in [
            (
                None,
                0,
                0,
                observation_revision,
                PlanOrigin::SystemPolicy,
                PermissionSet::MAINTENANCE,
            ),
            (
                Some(1),
                0,
                0,
                observation_revision,
                PlanOrigin::SystemPolicy,
                PermissionSet::MAINTENANCE,
            ),
            (
                Some(0),
                1,
                0,
                observation_revision,
                PlanOrigin::SystemPolicy,
                PermissionSet::MAINTENANCE,
            ),
            (
                Some(0),
                0,
                1,
                observation_revision,
                PlanOrigin::SystemPolicy,
                PermissionSet::MAINTENANCE,
            ),
            (
                Some(0),
                0,
                0,
                observation_revision.next(),
                PlanOrigin::SystemPolicy,
                PermissionSet::MAINTENANCE,
            ),
            (
                Some(0),
                0,
                0,
                observation_revision,
                PlanOrigin::Operator,
                PermissionSet::MAINTENANCE,
            ),
            (
                Some(0),
                0,
                0,
                observation_revision,
                PlanOrigin::SystemPolicy,
                PermissionSet::empty(),
            ),
        ] {
            assert!(matches!(
                check(&state, tree, rank, group, revision, origin, permissions),
                ValidationOutcome::Rejected(_)
            ));
        }
        state.position.moving = true;
        assert!(matches!(approved(&state), ValidationOutcome::Rejected(_)));
        state.position.moving = false;
        state.entities.0.get_mut(&character).unwrap().level = Some(0);
        assert!(matches!(approved(&state), ValidationOutcome::Rejected(_)));
    }

    #[test]
    fn pet_follow_final_validation_requires_live_owned_pet_and_preserves_defense() {
        let mut state = in_world_state();
        let owner = EntityId(1);
        let pet = EntityId(2);
        let enemy = EntityId(3);
        let at = WorldPosition {
            map: 1,
            ..Default::default()
        };
        state.session.character_guid = Some(owner.0);
        state.position.player = Some(at);
        state.pet.control_known = true;
        state.pet.guid = Some(pet);
        for (id, kind, target) in [
            (owner, EntityKind::Player, None),
            (pet, EntityKind::Unit, Some(enemy)),
            (enemy, EntityKind::Unit, Some(pet)),
        ] {
            state.entities.0.insert(
                id,
                EntityState {
                    id,
                    kind,
                    target,
                    position: Some(at),
                    health: Some((10, 10)),
                    summoned_by: (id == pet).then_some(owner),
                    ..Default::default()
                },
            );
        }
        let validate = |state: &AuthoritativeState, origin, target_pet| {
            ActionValidator::validate(
                &Snapshot::from_state(state),
                ValidationContext {
                    current: base_stamp(),
                    stage: ActivationStage::Act,
                    permissions: PermissionSet::COMBAT,
                    bank_keep_item_ids: Vec::new(),
                    authorized_talent_tree: None,
                    auto_professions_enabled: true,
                    professions: Default::default(),
                    battleground_pvp_authorized: false,
                    named_grind_creature: None,
                    fresh_group_loot_rolls: Vec::new(),
                },
                ProposedAction {
                    id: ActionId(1),
                    task: TaskId(1),
                    origin,
                    stamp: base_stamp(),
                    command: GameplayCommand::PetFollow { pet: target_pet },
                },
            )
        };

        assert!(matches!(
            validate(&state, PlanOrigin::SystemPolicy, pet),
            ValidationOutcome::Sendable(_)
        ));
        assert!(
            matches!(validate(&state, PlanOrigin::Llm, pet), ValidationOutcome::Rejected(failure)
            if failure.code == "origin_forbidden")
        );
        assert!(
            matches!(validate(&state, PlanOrigin::Operator, enemy), ValidationOutcome::Rejected(failure)
            if failure.code == "stale_pet_follow")
        );

        let hostile_player = EntityId(4);
        state.entities.0.insert(
            hostile_player,
            EntityState {
                id: hostile_player,
                kind: EntityKind::Player,
                hostile: true,
                target: Some(owner),
                health: Some((10, 10)),
                position: Some(at),
                ..Default::default()
            },
        );
        assert!(
            matches!(validate(&state, PlanOrigin::SystemPolicy, pet), ValidationOutcome::Rejected(failure)
            if failure.code == "pet_follow_defense")
        );
        state.entities.0.remove(&hostile_player);

        state.entities.0.get_mut(&enemy).unwrap().target = Some(owner);
        assert!(
            matches!(validate(&state, PlanOrigin::SystemPolicy, pet), ValidationOutcome::Rejected(failure)
            if failure.code == "pet_follow_defense")
        );
        assert!(matches!(
            validate(&state, PlanOrigin::Operator, pet),
            ValidationOutcome::Sendable(_)
        ));
        state.entities.0.get_mut(&pet).unwrap().mark_dead();
        assert!(
            matches!(validate(&state, PlanOrigin::Operator, pet), ValidationOutcome::Rejected(failure)
            if failure.code == "stale_pet_follow")
        );
    }

    fn battleground_snapshot(
        status: wow_state::battleground::BattlegroundQueueStatus,
        battleground_type_id: Option<u32>,
    ) -> Snapshot {
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.battleground.queues.insert(
            0,
            wow_state::battleground::BattlegroundQueueState {
                queue_slot: 0,
                battleground_type_id,
                status,
                map_id: None,
                invite_timeout_ms: Some(60_000),
                invite_expires_at_ms: Some(wow_domain::time::Millis::wall_clock_now().0 + 60_000),
                elapsed_time_ms: None,
                auto_leave_time_ms: None,
                team_alliance: None,
            },
        );
        Snapshot::from_state(&state)
    }

    #[test]
    fn battleground_commands_require_matching_observed_queue_state() {
        use wow_state::battleground::BattlegroundQueueStatus as Status;

        assert!(
            validate_battleground_command(&snapshot(), &GameplayCommand::BattlegroundStatus)
                .is_ok()
        );
        assert!(
            validate_battleground_command(&snapshot(), &GameplayCommand::BattlegroundJoinRandom)
                .is_ok()
        );
        assert!(
            validate_battleground_command(
                &battleground_snapshot(Status::WaitQueue, Some(32)),
                &GameplayCommand::BattlegroundJoinRandom
            )
            .is_err()
        );
        assert!(
            validate_battleground_command(
                &battleground_snapshot(Status::WaitJoin, Some(32)),
                &GameplayCommand::BattlegroundPort {
                    battleground_type_id: 31,
                    enter: true,
                }
            )
            .is_err()
        );
        let mut invitation = battleground_snapshot(Status::WaitJoin, Some(32));
        let enter = GameplayCommand::BattlegroundPort {
            battleground_type_id: 32,
            enter: true,
        };
        assert!(validate_battleground_command(&invitation, &enter).is_ok());
        invitation
            .state
            .battleground
            .queues
            .get_mut(&0)
            .unwrap()
            .invite_expires_at_ms = Some(wow_domain::time::Millis::wall_clock_now().0);
        assert!(validate_battleground_command(&invitation, &enter).is_err());
        assert!(
            validate_battleground_command(
                &battleground_snapshot(Status::InProgress, Some(32)),
                &GameplayCommand::BattlegroundPort {
                    battleground_type_id: 32,
                    enter: false,
                }
            )
            .is_err()
        );
        assert!(
            validate_battleground_command(
                &battleground_snapshot(Status::WaitQueue, Some(32)),
                &GameplayCommand::BattlegroundPort {
                    battleground_type_id: 32,
                    enter: false,
                }
            )
            .is_ok()
        );
        assert!(
            validate_battleground_command(
                &battleground_snapshot(Status::InProgress, Some(32)),
                &GameplayCommand::BattlegroundLeave {
                    battleground_type_id: 32,
                }
            )
            .is_ok()
        );
    }

    fn named_grind_validation_state() -> AuthoritativeState {
        use wow_state::entities::FactionReaction;
        let mut state = emote_validation_state();
        let player = state.entities.0.get_mut(&EntityId(1)).unwrap();
        player.level = Some(5);
        player.power_type = Some(1);
        state.entities.0.insert(
            EntityId(44),
            EntityState {
                id: EntityId(44),
                entry: 113,
                name: Some("Stonetusk Boar".into()),
                kind: EntityKind::Unit,
                faction_reaction: FactionReaction::Neutral,
                unit_flags: Some(0),
                npc_flags: Some(0),
                level: Some(5),
                health: Some((100, 100)),
                position: Some(WorldPosition {
                    map: 1,
                    point: Vec3::new(2.0, 0.0, 0.0),
                    orientation: 0.0,
                }),
                ..Default::default()
            },
        );
        state.capabilities.spells.insert(116);
        state
    }

    fn validate_named_grind_command(
        state: &AuthoritativeState,
        creature: Option<&str>,
        origin: PlanOrigin,
        command: GameplayCommand,
    ) -> ValidationOutcome {
        let mut context = emote_validation_context();
        context.permissions = PermissionSet::COMBAT;
        context.named_grind_creature = creature.map(str::to_owned);
        ActionValidator::validate(
            &Snapshot::from_state(state),
            context,
            ProposedAction {
                id: ActionId(1),
                task: TaskId(1),
                origin,
                stamp: base_stamp(),
                command,
            },
        )
    }

    #[test]
    fn named_grind_neutral_attack_and_damage_require_current_exact_mission() {
        let state = named_grind_validation_state();
        for command in [
            GameplayCommand::Attack(EntityId(44)),
            GameplayCommand::Cast {
                spell: 116,
                target: Some(EntityId(44)),
            },
        ] {
            let validate = |creature, origin| {
                validate_named_grind_command(&state, creature, origin, command.clone())
            };
            assert!(matches!(
                validate(Some(" stonetusk boar "), PlanOrigin::SystemPolicy),
                ValidationOutcome::Sendable(_)
            ));
            for creature in [Some("Boar"), Some("Young Wolf")] {
                assert!(
                    matches!(validate(creature, PlanOrigin::SystemPolicy), ValidationOutcome::Rejected(failure) if failure.code == "combat_authority")
                );
            }
            assert!(
                matches!(validate(Some("Stonetusk Boar"), PlanOrigin::Operator), ValidationOutcome::Rejected(failure) if failure.code == "combat_authority")
            );
            for creature in [None, Some("")] {
                let outcome = validate(creature, PlanOrigin::SystemPolicy);
                if matches!(command, GameplayCommand::Attack(_)) {
                    assert!(
                        matches!(outcome, ValidationOutcome::Rejected(failure) if failure.code == "combat_authority")
                    );
                } else {
                    assert!(
                        matches!(outcome, ValidationOutcome::Sendable(_)),
                        "legacy non-Grind cast validation is unchanged"
                    );
                }
            }
        }
    }

    #[test]
    fn named_grind_revalidates_neutral_evidence_and_ordinary_defense() {
        use wow_state::entities::FactionReaction;
        let base = named_grind_validation_state();
        let validates = |state: &AuthoritativeState| {
            attack_authorized(
                &Snapshot::from_state(state),
                EntityId(44),
                false,
                Some("Stonetusk Boar"),
            )
        };
        for (reaction, flags, level, health) in [
            (FactionReaction::Unknown, Some(0), Some(5), Some((100, 100))),
            (
                FactionReaction::Friendly,
                Some(0),
                Some(5),
                Some((100, 100)),
            ),
            (FactionReaction::Neutral, Some(2), Some(5), Some((100, 100))),
            (FactionReaction::Neutral, None, Some(5), Some((100, 100))),
            (FactionReaction::Neutral, Some(0), Some(4), Some((100, 100))),
            (FactionReaction::Neutral, Some(0), Some(5), None),
        ] {
            let mut state = base.clone();
            let target = state.entities.0.get_mut(&EntityId(44)).unwrap();
            target.faction_reaction = reaction;
            target.unit_flags = flags;
            target.level = level;
            target.health = health;
            assert!(!validates(&state));
        }
        let mut state = base.clone();
        state.entities.0.remove(&EntityId(44));
        assert!(!validates(&state));
        let mut state = base.clone();
        state
            .entities
            .0
            .get_mut(&EntityId(44))
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .map = 2;
        assert!(!validates(&state));
        let mut state = base;
        let target = state.entities.0.get_mut(&EntityId(44)).unwrap();
        target.target = Some(EntityId(1));
        target.unit_flags = Some(0x0008_0000);
        target.level = Some(1);
        assert!(attack_authorized(
            &Snapshot::from_state(&state),
            EntityId(44),
            false,
            None
        ));
        state.entities.0.get_mut(&EntityId(44)).unwrap().hostile = true;
        assert!(attack_authorized(
            &Snapshot::from_state(&state),
            EntityId(44),
            false,
            None
        ));
    }

    // All three legacy positive authority predicates deliberately agree:
    // observed hostile, active exact quest creature, and raw engagement.
    // Explicit negative target evidence must still veto ordinary offense.
    fn pve_disqualifier_validation_state() -> AuthoritativeState {
        let mut state = named_grind_validation_state();
        let player = EntityId(1);
        let position = state.position.player;
        let pet = EntityId(2);
        state.pet.guid = Some(pet);
        state.pet.control_known = true;
        state.entities.0.insert(
            pet,
            EntityState {
                id: pet,
                kind: EntityKind::Unit,
                health: Some((100, 100)),
                summoned_by: Some(player),
                position,
                ..Default::default()
            },
        );
        state.entities.0.insert(
            EntityId(3),
            EntityState {
                id: EntityId(3),
                kind: EntityKind::Player,
                health: Some((100, 100)),
                position,
                ..Default::default()
            },
        );
        state.entities.0.insert(
            EntityId(4),
            EntityState {
                id: EntityId(4),
                kind: EntityKind::Unit,
                health: Some((100, 100)),
                position,
                ..Default::default()
            },
        );
        let target = state.entities.0.get_mut(&EntityId(44)).unwrap();
        target.hostile = true;
        target.faction_reaction = wow_state::entities::FactionReaction::Hostile;
        target.target = Some(player);
        target.unit_flags = Some(0x0008_0000);
        state.quests.journal_authoritative = true;
        state.quests.active.insert(
            98765,
            wow_state::quests::QuestProgress {
                complete: false,
                objectives: vec![0],
            },
        );
        state.quests.definitions.insert(
            98765,
            wow_state::quests::QuestDefinition {
                quest: 98765,
                title: "Explicit target authority fixture".into(),
                poi_map: None,
                poi_x: None,
                poi_y: None,
                targets: vec![wow_state::quests::QuestTargetObjective {
                    slot: 0,
                    kind: wow_state::quests::QuestTargetKind::Creature,
                    entry: 113,
                    required: 2,
                    item_drop: 0,
                    text: String::new(),
                }],
                items: vec![],
            },
        );
        state.capabilities.spells.extend([5019, 17, 999999]);
        state
    }

    fn pve_offensive_test_commands() -> [GameplayCommand; 4] {
        [
            GameplayCommand::Attack(EntityId(44)),
            GameplayCommand::PetAttack {
                pet: EntityId(2),
                target: EntityId(44),
            },
            GameplayCommand::Cast {
                spell: 116,
                target: Some(EntityId(44)),
            },
            GameplayCommand::Cast {
                spell: 5019,
                target: Some(EntityId(44)),
            },
        ]
    }

    #[test]
    fn pve_explicit_disqualifier_vetoes_final_offense_despite_existing_authority() {
        let base = pve_disqualifier_validation_state();
        assert!(active_quest_authorizes_attack(
            &Snapshot::from_state(&base),
            113
        ));
        assert!(
            wow_policy::combat::engagement::is_attacking_player_or_group(
                &Snapshot::from_state(&base),
                EntityId(44)
            )
        );
        let mut failures = Vec::new();
        // Configured server ordinary attackability bits, followed by
        // explicit player-controlled/possessed PvE policy exclusions.
        for (flag, owner) in [
            (0x00000002, None),
            (0x00000080, None),
            (0x00000100, None),
            (0x00010000, None),
            (0x00100000, None),
            (0x02000000, None),
            (0x00000008, None),
            (0x01000000, None),
            (0, Some(EntityId(3))),
            (0, Some(EntityId(1))),
        ] {
            let mut state = base.clone();
            let target = state.entities.0.get_mut(&EntityId(44)).unwrap();
            target.unit_flags = Some(0x0008_0000 | flag);
            target.summoned_by = owner;
            assert!(
                wow_policy::combat::engagement::attackers(&Snapshot::from_state(&state))
                    .contains(&EntityId(44))
            );
            // Ordinary non-Grind and exact named-Grind authorization are
            // both tested at the real final validator, not helper only.
            for (creature, origin) in [
                (None, PlanOrigin::Recovery),
                (None, PlanOrigin::SystemPolicy),
                (Some("Stonetusk Boar"), PlanOrigin::SystemPolicy),
            ] {
                for command in pve_offensive_test_commands() {
                    let outcome =
                        validate_named_grind_command(&state, creature, origin, command.clone());
                    if origin == PlanOrigin::Recovery
                        && matches!(command, GameplayCommand::PetAttack { .. })
                    {
                        // Recovery never authorizes PetAttack; the ordinary
                        // and named SystemPolicy paths test its target veto.
                        assert!(
                            matches!(&outcome, ValidationOutcome::Rejected(failure) if failure.code == "origin_forbidden")
                        );
                        continue;
                    }
                    if !matches!(&outcome, ValidationOutcome::Rejected(failure) if failure.code == "combat_authority")
                    {
                        failures.push((flag, owner, creature, origin, command));
                    }
                }
            }
        }
        assert!(
            failures.is_empty(),
            "explicit invalid PvE target accepted for offense: {failures:?}"
        );
    }

    #[test]
    fn pve_explicit_disqualifier_preserves_unknown_and_nonoffensive_legacy_controls() {
        let base = pve_disqualifier_validation_state();
        for (flags, owner) in [
            (None, None),
            (Some(0x0008_0000), Some(EntityId(4))), // observed NPC owner
            (Some(0x0008_0000), Some(EntityId(999))), // unknown owner
            (Some(0x0008_0200), None),              // immune to NPC, not to PC
            (Some(0x000a_0000), None),              // pacified affects attacker's behavior
            (Some(0x0008_1000), None),              // PvP flag alone is not proven player control
        ] {
            let mut state = base.clone();
            let target = state.entities.0.get_mut(&EntityId(44)).unwrap();
            target.unit_flags = flags;
            target.summoned_by = owner;
            for command in pve_offensive_test_commands() {
                assert!(
                    matches!(
                        validate_named_grind_command(
                            &state,
                            None,
                            PlanOrigin::SystemPolicy,
                            command.clone()
                        ),
                        ValidationOutcome::Sendable(_)
                    ),
                    "legacy control flags={flags:?} owner={owner:?} command={command:?}"
                );
            }
        }
        let mut state = base;
        state.entities.0.get_mut(&EntityId(44)).unwrap().unit_flags = Some(0x0008_0002);
        assert!(
            !wow_policy::combat::spells::metadata(17)
                .unwrap()
                .attack_spell
        );
        assert!(wow_policy::combat::spells::metadata(999999).is_none());
        for spell in [17, 999999] {
            assert!(
                matches!(
                    validate_named_grind_command(
                        &state,
                        None,
                        PlanOrigin::SystemPolicy,
                        GameplayCommand::Cast {
                            spell,
                            target: Some(EntityId(44))
                        }
                    ),
                    ValidationOutcome::Sendable(_)
                ),
                "beneficial or metadata-unclassified known cast remains legacy"
            );
        }
    }

    #[test]
    fn named_grind_does_not_bypass_mission_permission_or_stale_stamp() {
        let state = named_grind_validation_state();
        let mut context = emote_validation_context();
        context.named_grind_creature = Some("Stonetusk Boar".into());
        let mut action = ProposedAction {
            id: ActionId(1),
            task: TaskId(1),
            origin: PlanOrigin::SystemPolicy,
            stamp: base_stamp(),
            command: GameplayCommand::Attack(EntityId(44)),
        };
        assert!(
            matches!(ActionValidator::validate(&Snapshot::from_state(&state), context, action.clone()), ValidationOutcome::Rejected(failure) if failure.code == "permission_denied")
        );
        let mut context = emote_validation_context();
        context.named_grind_creature = Some("Stonetusk Boar".into());
        context.permissions = PermissionSet::COMBAT;
        action.stamp.mission = MissionRevision(1);
        assert!(
            matches!(ActionValidator::validate(&Snapshot::from_state(&state), context, action), ValidationOutcome::Rejected(failure) if failure.code == "stale_mission")
        );
    }

    #[test]
    fn proactive_player_attacks_require_authorized_battleground_context() {
        let mut state = in_world_state();
        state.position.player = Some(WorldPosition {
            map: 489,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        state.entities.0.insert(
            EntityId(44),
            EntityState {
                id: EntityId(44),
                kind: EntityKind::Player,
                hostile: true,
                position: Some(WorldPosition {
                    map: 489,
                    point: Vec3::new(2.0, 0.0, 0.0),
                    orientation: 0.0,
                }),
                ..EntityState::default()
            },
        );
        let snapshot = Snapshot::from_state(&state);
        let action = ProposedAction {
            id: ActionId(1),
            task: TaskId(1),
            origin: PlanOrigin::SystemPolicy,
            stamp: base_stamp(),
            command: GameplayCommand::Attack(EntityId(44)),
        };
        let context = |battleground_pvp_authorized| ValidationContext {
            current: base_stamp(),
            stage: ActivationStage::Act,
            bank_keep_item_ids: Vec::new(),
            authorized_talent_tree: None,
            auto_professions_enabled: true,
            professions: Default::default(),
            battleground_pvp_authorized,
            named_grind_creature: None,
            fresh_group_loot_rolls: Vec::new(),
            permissions: PermissionSet::COMBAT,
        };
        assert!(matches!(
            ActionValidator::validate(&snapshot, context(false), action.clone()),
            ValidationOutcome::Rejected(ActionFailure { code, .. }) if code == "combat_authority"
        ));
        assert!(matches!(
            ActionValidator::validate(&snapshot, context(true), action.clone()),
            ValidationOutcome::Sendable(_)
        ));

        let mut arena = state;
        arena.position.player.as_mut().unwrap().map = 559;
        arena
            .entities
            .0
            .get_mut(&EntityId(44))
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .map = 559;
        assert!(matches!(
            ActionValidator::validate(&Snapshot::from_state(&arena), context(true), action),
            ValidationOutcome::Rejected(ActionFailure { code, .. }) if code == "combat_authority"
        ));
    }

    #[test]
    fn group_loot_vote_requires_a_fresh_server_request_and_allowed_choice() {
        let mut state = in_world_state();
        state.group.loot_method = Some(wow_state::group::GroupLootMethod::NeedBeforeGreed);
        state
            .group
            .loot_rolls
            .push(wow_state::group::GroupLootRollRequest {
                item: EntityId(77),
                map_id: 571,
                item_slot: 2,
                item_id: 123,
                item_count: 1,
                countdown_ms: 30_000,
                vote_mask: 0b1001,
            });
        let snapshot = Snapshot::from_state(&state);
        let action = ProposedAction {
            id: ActionId(1),
            task: TaskId(1),
            origin: PlanOrigin::SystemPolicy,
            stamp: base_stamp(),
            command: GameplayCommand::LootRollVote {
                item: EntityId(77),
                item_slot: 2,
                choice: LootRollChoice::Pass,
            },
        };
        let context = |fresh_group_loot_rolls| ValidationContext {
            current: base_stamp(),
            stage: ActivationStage::Act,
            bank_keep_item_ids: Vec::new(),
            authorized_talent_tree: None,
            auto_professions_enabled: true,
            professions: Default::default(),
            battleground_pvp_authorized: false,
            named_grind_creature: None,
            fresh_group_loot_rolls,
            permissions: PermissionSet::GROUP,
        };
        assert!(matches!(
            ActionValidator::validate(&snapshot, context(vec![(EntityId(77), 2)]), action.clone()),
            ValidationOutcome::Sendable(_)
        ));
        assert!(matches!(
            ActionValidator::validate(&snapshot, context(Vec::new()), action.clone()),
            ValidationOutcome::Rejected(ActionFailure { code, .. }) if code == "group_loot_roll_state"
        ));
        let invalid_choice = ProposedAction {
            command: GameplayCommand::LootRollVote {
                item: EntityId(77),
                item_slot: 2,
                choice: LootRollChoice::Need,
            },
            ..action
        };
        assert!(matches!(
            ActionValidator::validate(&snapshot, context(vec![(EntityId(77), 2)]), invalid_choice),
            ValidationOutcome::Rejected(ActionFailure { code, .. }) if code == "group_loot_roll_state"
        ));
    }

    #[test]
    fn battleground_commands_require_group_permission_and_system_policy_origin() {
        assert_eq!(
            required_permission(&GameplayCommand::BattlegroundJoinRandom),
            PermissionSet::GROUP
        );
        assert!(!origin_authorized(
            PlanOrigin::Llm,
            &GameplayCommand::BattlegroundJoinRandom
        ));
        assert!(!origin_authorized(
            PlanOrigin::GroupPolicy,
            &GameplayCommand::BattlegroundStatus
        ));
        assert!(origin_authorized(
            PlanOrigin::SystemPolicy,
            &GameplayCommand::BattlegroundStatus
        ));
    }

    fn mailbox_snapshot(cod: Option<u64>, free_slots: u16) -> Snapshot {
        use wow_state::inventory::{MailAttachment, MailEntry};

        let mut state = in_world_state();
        state.position.player = Some(WorldPosition {
            map: 1,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        state.inventory.free_slots = free_slots;
        state.inventory.mailbox.generation = 8;
        state.inventory.mailbox.authoritative = true;
        state.inventory.mailbox.mails.insert(
            77,
            MailEntry {
                mail_id: 77,
                money: 12_345,
                cod_copper: cod,
                attachments: [(
                    9001,
                    MailAttachment {
                        item_id: 4306,
                        count: 4,
                    },
                )]
                .into_iter()
                .collect(),
            },
        );
        state.entities.0.insert(
            EntityId(99),
            EntityState {
                id: EntityId(99),
                entry: 32349,
                kind: EntityKind::GameObject,
                position: state.position.player,
                interactable: true,
                ..EntityState::default()
            },
        );
        Snapshot::from_state(&state)
    }

    fn bank_snapshot(open: bool, free_slots: u16) -> (Snapshot, EntityId, EntityId) {
        use wow_state::inventory::{InventoryItemInstance, ItemTemplateMetadata};

        let banker = EntityId(44);
        let item_guid = EntityId(90);
        let position = WorldPosition {
            map: 1,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        };
        let mut state = in_world_state();
        state.session.character_guid = Some(1);
        state.position.player = Some(position);
        state.inventory.instances_authoritative = true;
        state.inventory.free_slots = free_slots;
        state.inventory.free_slots_authoritative = true;
        state.inventory.bank = wow_state::inventory::BankState {
            authoritative: open,
            banker: open.then_some(banker),
        };
        state.inventory.instances.insert(
            item_guid,
            InventoryItemInstance {
                item: 2589,
                guid: item_guid,
                backpack_slot: 23,
                count: 4,
            },
        );
        state.inventory.item_metadata.insert(
            2589,
            ItemTemplateMetadata {
                item_class: 7,
                ..Default::default()
            },
        );
        state.entities.0.insert(
            EntityId(1),
            EntityState {
                id: EntityId(1),
                kind: EntityKind::Player,
                health: Some((100, 100)),
                position: Some(position),
                ..Default::default()
            },
        );
        state.entities.0.insert(
            banker,
            EntityState {
                id: banker,
                kind: EntityKind::Unit,
                npc_flags: Some(0x0002_0000),
                interactable: true,
                position: Some(position),
                ..Default::default()
            },
        );
        (Snapshot::from_state(&state), banker, item_guid)
    }

    #[test]
    fn stale_state_is_rejected_before_sendable_creation() {
        let mut stamp = base_stamp();
        stamp.state = StateRevision(6);
        let action = ProposedAction {
            id: ActionId(1),
            task: TaskId(1),
            origin: PlanOrigin::Operator,
            stamp,
            command: GameplayCommand::StopMovement,
        };
        let outcome = ActionValidator::validate(
            &snapshot(),
            ValidationContext {
                current: base_stamp(),
                stage: ActivationStage::Act,
                bank_keep_item_ids: Vec::new(),
                authorized_talent_tree: None,
                auto_professions_enabled: true,
                professions: Default::default(),
                battleground_pvp_authorized: false,
                named_grind_creature: None,
                fresh_group_loot_rolls: Vec::new(),
                permissions: PermissionSet::ALL,
            },
            action,
        );
        assert!(
            matches!(outcome, ValidationOutcome::Rejected(ActionFailure { code, .. }) if code == "stale_state")
        );
    }

    #[test]
    fn a_movement_fence_retires_movement_actions_even_when_state_is_unchanged() {
        let current = base_stamp();
        let stamp = ValidityStamp {
            movement: MovementEpoch(5),
            ..current
        };
        let action = ProposedAction {
            id: ActionId(1),
            task: TaskId(1),
            origin: PlanOrigin::Operator,
            stamp,
            command: GameplayCommand::StopMovement,
        };
        let outcome = ActionValidator::validate(
            &snapshot(),
            ValidationContext {
                current,
                stage: ActivationStage::Act,
                bank_keep_item_ids: Vec::new(),
                authorized_talent_tree: None,
                auto_professions_enabled: true,
                professions: Default::default(),
                battleground_pvp_authorized: false,
                named_grind_creature: None,
                fresh_group_loot_rolls: Vec::new(),
                permissions: PermissionSet::ALL,
            },
            action,
        );
        assert!(
            matches!(outcome, ValidationOutcome::Rejected(ActionFailure { code, .. }) if code == "stale_movement")
        );
    }

    #[test]
    fn unknown_spell_is_rejected_before_cast_dispatch() {
        let action = ProposedAction {
            id: ActionId(3),
            task: TaskId(3),
            origin: PlanOrigin::Operator,
            stamp: base_stamp(),
            command: GameplayCommand::Cast {
                spell: 172,
                target: None,
            },
        };
        let outcome = ActionValidator::validate(
            &snapshot(),
            ValidationContext {
                current: base_stamp(),
                stage: ActivationStage::Act,
                bank_keep_item_ids: Vec::new(),
                authorized_talent_tree: None,
                auto_professions_enabled: true,
                professions: Default::default(),
                battleground_pvp_authorized: false,
                named_grind_creature: None,
                fresh_group_loot_rolls: Vec::new(),
                permissions: PermissionSet::ALL,
            },
            action,
        );
        assert!(
            matches!(outcome, ValidationOutcome::Rejected(ActionFailure { code, .. }) if code == "unknown_spell")
        );
    }

    #[test]
    fn mail_collection_requires_known_non_cod_and_current_contents() {
        let mailbox = EntityId(99);
        let money_action = GameplayCommand::MailTake {
            mailbox_generation: 8,
            mailbox,
            mail_id: 77,
            target: MailTakeTarget::Money,
        };
        let safe = mailbox_snapshot(Some(0), 1);
        assert!(validate_command(&safe, &money_action).is_ok());

        for cod in [None, Some(1)] {
            assert!(matches!(
                validate_command(&mailbox_snapshot(cod, 1), &money_action),
                Err(ValidationOutcome::Rejected(ActionFailure {
                    code,
                    ..
                })) if code == "mail_cod_unknown_or_present"
            ));
        }

        let attachment_action = GameplayCommand::MailTake {
            mailbox_generation: 8,
            mailbox,
            mail_id: 77,
            target: MailTakeTarget::Attachment { low_guid: 9001 },
        };
        assert!(validate_command(&safe, &attachment_action).is_ok());
        assert!(matches!(
            validate_command(&mailbox_snapshot(Some(0), 0), &attachment_action),
            Err(ValidationOutcome::Rejected(ActionFailure { code, .. }))
                if code == "mail_no_bag_space"
        ));

        let stale = GameplayCommand::MailTake {
            mailbox_generation: 7,
            mailbox,
            mail_id: 77,
            target: MailTakeTarget::Money,
        };
        assert!(matches!(
            validate_command(&safe, &stale),
            Err(ValidationOutcome::Rejected(ActionFailure { code, .. }))
                if code == "stale_mail"
        ));
    }

    #[test]
    fn mail_collection_requires_the_unique_trusted_mailbox_in_range() {
        let mailbox = EntityId(99);
        let action = GameplayCommand::MailTake {
            mailbox_generation: 8,
            mailbox,
            mail_id: 77,
            target: MailTakeTarget::Money,
        };
        let mut far = mailbox_snapshot(Some(0), 1);
        far.state
            .entities
            .0
            .get_mut(&mailbox)
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point
            .x = 6.0;
        assert!(matches!(
            validate_command(&far, &action),
            Err(ValidationOutcome::Rejected(ActionFailure { code, .. }))
                if code == "mailbox_not_available"
        ));
        let mut untrusted = mailbox_snapshot(Some(0), 1);
        untrusted.state.entities.0.get_mut(&mailbox).unwrap().entry = 123;
        assert!(matches!(
            validate_command(&untrusted, &action),
            Err(ValidationOutcome::Rejected(ActionFailure { code, .. }))
                if code == "mailbox_not_available"
        ));
        let mut ambiguous = mailbox_snapshot(Some(0), 1);
        ambiguous.state.entities.0.insert(
            EntityId(100),
            EntityState {
                id: EntityId(100),
                entry: 32349,
                kind: EntityKind::GameObject,
                position: ambiguous.state.position.player,
                interactable: true,
                ..EntityState::default()
            },
        );
        assert!(matches!(
            validate_command(&ambiguous, &action),
            Err(ValidationOutcome::Rejected(ActionFailure { code, .. }))
                if code == "mailbox_not_available"
        ));

        let wrong_mailbox = GameplayCommand::MailTake {
            mailbox_generation: 8,
            mailbox: EntityId(100),
            mail_id: 77,
            target: MailTakeTarget::Money,
        };
        assert!(matches!(
            validate_command(&mailbox_snapshot(Some(0), 1), &wrong_mailbox),
            Err(ValidationOutcome::Rejected(ActionFailure { code, .. }))
                if code == "mailbox_not_available"
        ));
    }

    #[test]
    fn bank_actions_require_bag_pressure_live_banker_and_matching_open_state() {
        let (closed, banker, item_guid) = bank_snapshot(false, 2);
        assert!(validate_command(&closed, &GameplayCommand::BankActivate { banker }).is_ok());
        let open_action = GameplayCommand::BankDeposit {
            banker,
            item: 2589,
            item_guid,
            backpack_slot: 23,
        };
        assert!(validate_command(&closed, &open_action).is_err());

        let (open, _, _) = bank_snapshot(true, 2);
        assert!(validate_command(&open, &open_action).is_ok());
        let mut unknown = open.clone();
        unknown.state.inventory.free_slots = 0;
        unknown.state.inventory.free_slots_authoritative = false;
        assert!(validate_command(&unknown, &open_action).is_err());
        assert!(validate_command(&unknown, &GameplayCommand::BankActivate { banker }).is_err());
        assert!(matches!(
            validate_bank_keep_item_ids(&open, &open_action, &[2589]),
            Err(ValidationOutcome::Rejected(ActionFailure { code, .. }))
                if code == "protected_bank_item"
        ));
        assert!(matches!(
            validate_bank_keep_item_ids(&closed, &GameplayCommand::BankActivate { banker }, &[2589]),
            Err(ValidationOutcome::Rejected(ActionFailure { code, .. }))
                if code == "unsafe_bank_item"
        ));
        let (wrong_banker, _, _) = bank_snapshot(true, 2);
        let stale = GameplayCommand::BankDeposit {
            banker: EntityId(45),
            item: 2589,
            item_guid,
            backpack_slot: 23,
        };
        assert!(validate_command(&wrong_banker, &stale).is_err());
        let (no_pressure, _, _) = bank_snapshot(true, 3);
        assert!(validate_command(&no_pressure, &open_action).is_err());
        let mut combat_state = open.state.clone();
        combat_state
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .unit_flags = Some(0x0008_0000);
        assert!(validate_command(&Snapshot::from_state(&combat_state), &open_action).is_err());
        combat_state
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .unit_flags = Some(0);
        combat_state.position.moving = true;
        assert!(validate_command(&Snapshot::from_state(&combat_state), &open_action).is_err());
        let mut far_state = open.state.clone();
        far_state.entities.0.get_mut(&banker).unwrap().position = Some(WorldPosition {
            point: Vec3::new(6.0, 0.0, 0.0),
            ..far_state.position.player.unwrap()
        });
        assert!(validate_command(&Snapshot::from_state(&far_state), &open_action).is_err());
    }

    #[test]
    fn configured_bank_keep_ids_are_rechecked_by_final_action_validation() {
        let (open, banker, item_guid) = bank_snapshot(true, 2);
        let action = ProposedAction {
            id: ActionId(11),
            task: TaskId(12),
            origin: PlanOrigin::SystemPolicy,
            stamp: base_stamp(),
            command: GameplayCommand::BankDeposit {
                banker,
                item: 2589,
                item_guid,
                backpack_slot: 23,
            },
        };
        let result = ActionValidator::validate(
            &open,
            ValidationContext {
                current: base_stamp(),
                stage: ActivationStage::Maintain,
                permissions: PermissionSet::MAINTENANCE,
                bank_keep_item_ids: vec![2589],
                authorized_talent_tree: None,
                auto_professions_enabled: true,
                professions: Default::default(),
                battleground_pvp_authorized: false,
                named_grind_creature: None,
                fresh_group_loot_rolls: Vec::new(),
            },
            action,
        );
        assert!(matches!(
            result,
            ValidationOutcome::Rejected(ActionFailure { code, .. })
                if code == "protected_bank_item"
        ));
    }

    #[test]
    fn mail_take_requires_the_asset_transfer_permission() {
        let snapshot = mailbox_snapshot(Some(0), 1);
        let action = ProposedAction {
            id: ActionId(30),
            task: TaskId(30),
            origin: PlanOrigin::SystemPolicy,
            stamp: base_stamp(),
            command: GameplayCommand::MailTake {
                mailbox_generation: 8,
                mailbox: EntityId(99),
                mail_id: 77,
                target: MailTakeTarget::Money,
            },
        };
        let restricted = ActionValidator::validate(
            &snapshot,
            ValidationContext {
                current: base_stamp(),
                stage: ActivationStage::Act,
                bank_keep_item_ids: Vec::new(),
                authorized_talent_tree: None,
                auto_professions_enabled: true,
                professions: Default::default(),
                battleground_pvp_authorized: false,
                named_grind_creature: None,
                fresh_group_loot_rolls: Vec::new(),
                permissions: PermissionSet::ECONOMY,
            },
            action.clone(),
        );
        assert!(matches!(
            restricted,
            ValidationOutcome::Rejected(ActionFailure { code, .. })
                if code == "permission_denied"
        ));
        let allowed = ActionValidator::validate(
            &snapshot,
            ValidationContext {
                current: base_stamp(),
                stage: ActivationStage::Act,
                bank_keep_item_ids: Vec::new(),
                authorized_talent_tree: None,
                auto_professions_enabled: true,
                professions: Default::default(),
                battleground_pvp_authorized: false,
                named_grind_creature: None,
                fresh_group_loot_rolls: Vec::new(),
                permissions: PermissionSet::ECONOMY | PermissionSet::ASSET_TRANSFER,
            },
            action,
        );
        assert!(matches!(allowed, ValidationOutcome::Sendable(_)));
    }

    #[test]
    fn trainer_purchase_requires_a_current_nearby_affordable_class_offer() {
        let trainer = EntityId(22);
        let player_position = WorldPosition {
            map: 1,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        };
        let mut state = AuthoritativeState::default();
        state.revision = base_stamp().state;
        state.session.in_world = true;
        state.session.character_guid = Some(7);
        state.position.player = Some(player_position);
        state.inventory.money = 2_000;
        state.entities.0.insert(
            EntityId(7),
            EntityState {
                id: EntityId(7),
                level: Some(20),
                health: Some((100, 100)),
                position: Some(player_position),
                ..Default::default()
            },
        );
        state.entities.0.insert(
            trainer,
            EntityState {
                id: trainer,
                kind: EntityKind::Unit,
                npc_flags: Some(0x30),
                interactable: true,
                position: Some(player_position),
                ..Default::default()
            },
        );
        state.trainer = wow_state::trainer::TrainerState {
            trainer: Some(trainer),
            trainer_type: Some(0),
            offers: vec![wow_state::trainer::TrainerSpellOffer {
                spell: 1234,
                usable: 0,
                cost_copper: 1_000,
                required_level: 20,
                required_skill_line: 0,
                required_skill_rank: 0,
            }],
        };
        let command = GameplayCommand::TrainerBuy {
            trainer,
            spell: 1234,
        };
        let snapshot = Snapshot::from_state(&state);
        assert!(validate_command(&snapshot, &command).is_ok());

        state.inventory.money = 1_999;
        assert!(validate_command(&Snapshot::from_state(&state), &command).is_err());
        state.inventory.money = 2_000;
        state.capabilities.spells.insert(1234);
        assert!(validate_command(&Snapshot::from_state(&state), &command).is_err());
        state.capabilities.spells.clear();
        state.entities.0.get_mut(&trainer).unwrap().position = Some(WorldPosition {
            point: Vec3::new(6.0, 0.0, 0.0),
            ..player_position
        });
        assert!(validate_command(&Snapshot::from_state(&state), &command).is_err());
    }

    #[test]
    fn class_training_validation_matches_level_reserve_boundaries() {
        let trainer = EntityId(17379390977860436595);
        let player = EntityId(3178);
        let player_position = WorldPosition {
            map: 0,
            point: Vec3::default(),
            orientation: 0.0,
        };
        let mut state = AuthoritativeState::default();
        state.revision = base_stamp().state;
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.position.player = Some(player_position);
        state.entities.0.insert(
            player,
            EntityState {
                id: player,
                level: Some(3),
                health: Some((82, 82)),
                position: Some(player_position),
                ..Default::default()
            },
        );
        state.entities.0.insert(
            trainer,
            EntityState {
                id: trainer,
                kind: EntityKind::Unit,
                npc_flags: Some(0x30),
                interactable: true,
                position: Some(player_position),
                ..Default::default()
            },
        );
        state.trainer = wow_state::trainer::TrainerState {
            trainer: Some(trainer),
            trainer_type: Some(0),
            offers: vec![wow_state::trainer::TrainerSpellOffer {
                spell: 1459,
                usable: 0,
                cost_copper: 9,
                required_level: 1,
                required_skill_line: 0,
                required_skill_rank: 0,
            }],
        };
        let command = GameplayCommand::TrainerBuy {
            trainer,
            spell: 1459,
        };

        // Level 3 Mage: 108c allows 9c purchase; 8c fails.
        state.inventory.money = 108;
        assert!(validate_command(&Snapshot::from_state(&state), &command).is_ok());
        state.inventory.money = 8;
        assert!(validate_command(&Snapshot::from_state(&state), &command).is_err());

        // Level 9 exact boundary: 50c allowed, 49c rejected.
        state.entities.0.get_mut(&player).unwrap().level = Some(9);
        state.trainer.offers[0].cost_copper = 50;
        state.inventory.money = 50;
        assert!(validate_command(&Snapshot::from_state(&state), &command).is_ok());
        state.inventory.money = 49;
        assert!(validate_command(&Snapshot::from_state(&state), &command).is_err());

        // Level 10 exact boundary: reserve + 50c allowed, reserve + 49c rejected.
        let reserve = wow_domain::MAINTENANCE_PURCHASE_MONEY_RESERVE_COPPER;
        state.entities.0.get_mut(&player).unwrap().level = Some(10);
        state.inventory.money = reserve + 50;
        assert!(validate_command(&Snapshot::from_state(&state), &command).is_ok());
        state.inventory.money = reserve + 49;
        assert!(validate_command(&Snapshot::from_state(&state), &command).is_err());
    }

    #[test]
    fn profession_purchase_requires_catalog_mapped_spell_and_profession_flags() {
        let catalog = wow_infra::world_knowledge::embedded_azerothcore_catalog();
        let (service, mapping) = catalog
            .world()
            .trainer_services
            .iter()
            .find_map(|service| {
                service
                    .spell_skills
                    .iter()
                    .find(|mapping| mapping.skill == 185)
                    .map(|mapping| (service, mapping))
            })
            .expect("cooking trainer spell mapping");
        let trainer = EntityId(22);
        let player_position = WorldPosition {
            map: 0,
            point: Vec3::default(),
            orientation: 0.0,
        };
        let mut state = AuthoritativeState::default();
        state.revision = base_stamp().state;
        state.session.in_world = true;
        state.session.character_guid = Some(7);
        state.position.player = Some(player_position);
        state.professions.known = true;
        state.inventory.money = 2_000;
        state.entities.0.insert(
            EntityId(7),
            EntityState {
                id: EntityId(7),
                level: Some(20),
                health: Some((100, 100)),
                position: Some(player_position),
                ..Default::default()
            },
        );
        state.entities.0.insert(
            trainer,
            EntityState {
                id: trainer,
                entry: service.entry_id,
                kind: EntityKind::Unit,
                npc_flags: Some(0x50),
                interactable: true,
                position: Some(player_position),
                ..Default::default()
            },
        );
        state.trainer = wow_state::trainer::TrainerState {
            trainer: Some(trainer),
            trainer_type: Some(2),
            offers: vec![wow_state::trainer::TrainerSpellOffer {
                spell: mapping.spell,
                usable: 0,
                cost_copper: 500,
                required_level: 1,
                ..Default::default()
            }],
        };
        let command = GameplayCommand::TrainerBuy {
            trainer,
            spell: mapping.spell,
        };
        assert!(validate_command(&Snapshot::from_state(&state), &command).is_ok());
        let action = ProposedAction {
            id: ActionId(31),
            task: TaskId(32),
            origin: PlanOrigin::SystemPolicy,
            stamp: base_stamp(),
            command: command.clone(),
        };
        let disabled = ActionValidator::validate(
            &Snapshot::from_state(&state),
            ValidationContext {
                current: base_stamp(),
                stage: ActivationStage::Maintain,
                permissions: PermissionSet::MAINTENANCE,
                bank_keep_item_ids: Vec::new(),
                authorized_talent_tree: None,
                auto_professions_enabled: false,
                professions: Default::default(),
                battleground_pvp_authorized: false,
                named_grind_creature: None,
                fresh_group_loot_rolls: Vec::new(),
            },
            action,
        );
        assert!(matches!(
            disabled,
            ValidationOutcome::Rejected(ActionFailure { code, .. })
                if code == "profession_training_disabled"
        ));
        state.trainer.offers[0].spell = u32::MAX;
        assert!(validate_command(&Snapshot::from_state(&state), &command).is_err());
        state.trainer.offers[0].spell = mapping.spell;
        state.entities.0.get_mut(&trainer).unwrap().npc_flags = Some(0x40);
        assert!(validate_command(&Snapshot::from_state(&state), &command).is_err());

        use wow_infra::config::runtime_data::PrimaryProfession::Jewelcrafting;
        let (service, mapping) = catalog
            .world()
            .trainer_services
            .iter()
            .find_map(|service| {
                service
                    .spell_skills
                    .iter()
                    .find(|mapping| mapping.skill == Jewelcrafting.skill())
                    .map(|mapping| (service, mapping))
            })
            .unwrap();
        let entity = state.entities.0.get_mut(&trainer).unwrap();
        entity.npc_flags = Some(0x50);
        entity.entry = service.entry_id;
        state.trainer.offers[0].spell = mapping.spell;
        let command = GameplayCommand::TrainerBuy {
            trainer,
            spell: mapping.spell,
        };
        let permitted = ProfessionTrainingSelection {
            primary: Some(vec![Jewelcrafting]),
            first_aid: false,
        };
        let validate_purchase = |state: &AuthoritativeState, professions| {
            ActionValidator::validate(
                &Snapshot::from_state(state),
                ValidationContext {
                    current: base_stamp(),
                    stage: ActivationStage::Maintain,
                    permissions: PermissionSet::MAINTENANCE,
                    bank_keep_item_ids: Vec::new(),
                    authorized_talent_tree: None,
                    auto_professions_enabled: true,
                    professions,
                    battleground_pvp_authorized: false,
                    named_grind_creature: None,
                    fresh_group_loot_rolls: Vec::new(),
                },
                ProposedAction {
                    id: ActionId(31),
                    task: TaskId(32),
                    origin: PlanOrigin::SystemPolicy,
                    stamp: base_stamp(),
                    command: command.clone(),
                },
            )
        };
        assert!(matches!(
            validate_purchase(&state, Default::default()),
            ValidationOutcome::Rejected(_)
        ));
        assert!(matches!(
            validate_purchase(&state, permitted.clone()),
            ValidationOutcome::Sendable(_)
        ));
        state.professions.skills.insert(164, (1, 75));
        state.professions.slots.insert(1, 186);
        assert!(matches!(
            validate_purchase(&state, permitted),
            ValidationOutcome::Rejected(_)
        ));
    }

    #[test]
    fn repair_requires_observed_durability_that_needs_repair() {
        use wow_state::{
            entities::{EntityKind, EntityState},
            inventory::EquipmentCondition,
        };

        let repair_entry = wow_infra::world_knowledge::embedded_azerothcore_catalog()
            .world()
            .vendor_services
            .iter()
            .find(|service| service.can_repair)
            .expect("repair vendor catalog entry")
            .entry_id;
        let mut state = AuthoritativeState::default();
        state.revision = base_stamp().state;
        state.session.in_world = true;
        state.position.player = Some(WorldPosition {
            map: 0,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        state.inventory.equipment_condition = EquipmentCondition {
            observed: true,
            lowest_durability_percent: Some(100),
            broken_items: 0,
        };
        state.entities.0.insert(
            EntityId(2),
            EntityState {
                id: EntityId(2),
                kind: EntityKind::Unit,
                entry: repair_entry,
                interactable: true,
                position: state.position.player,
                ..Default::default()
            },
        );
        let action = ProposedAction {
            id: ActionId(4),
            task: TaskId(4),
            origin: PlanOrigin::SystemPolicy,
            stamp: base_stamp(),
            command: GameplayCommand::RepairEquipment {
                vendor: EntityId(2),
            },
        };
        let outcome = ActionValidator::validate(
            &Snapshot::from_state(&state),
            ValidationContext {
                current: base_stamp(),
                stage: ActivationStage::Act,
                bank_keep_item_ids: Vec::new(),
                authorized_talent_tree: None,
                auto_professions_enabled: true,
                professions: Default::default(),
                battleground_pvp_authorized: false,
                named_grind_creature: None,
                fresh_group_loot_rolls: Vec::new(),
                permissions: PermissionSet::MAINTENANCE,
            },
            action,
        );
        assert!(matches!(
            outcome,
            ValidationOutcome::Rejected(ActionFailure { code, .. }) if code == "repair_not_needed"
        ));
    }

    #[test]
    fn item_instance_validation_accepts_each_observed_stack() {
        use wow_state::inventory::InventoryItemInstance;
        let mut state = AuthoritativeState::default();
        state.revision = base_stamp().state;
        state.session.in_world = true;
        for (guid, slot) in [(10, 3), (11, 1)] {
            state.inventory.instances.insert(
                EntityId(guid),
                InventoryItemInstance {
                    item: 99,
                    guid: EntityId(guid),
                    backpack_slot: slot,
                    count: 1,
                },
            );
        }
        let snapshot = Snapshot::from_state(&state);
        let validate = |guid, slot| {
            ActionValidator::validate(
                &snapshot,
                ValidationContext {
                    current: base_stamp(),
                    stage: ActivationStage::Act,
                    bank_keep_item_ids: Vec::new(),
                    authorized_talent_tree: None,
                    auto_professions_enabled: true,
                    professions: Default::default(),
                    battleground_pvp_authorized: false,
                    named_grind_creature: None,
                    fresh_group_loot_rolls: Vec::new(),
                    permissions: PermissionSet::ALL,
                },
                ProposedAction {
                    id: ActionId(1),
                    task: TaskId(1),
                    origin: PlanOrigin::Operator,
                    stamp: base_stamp(),
                    command: GameplayCommand::UseItemInstance {
                        item: 99,
                        item_guid: EntityId(guid),
                        backpack_slot: slot,
                        spell: 0,
                        target: None,
                        cast_count: 0,
                    },
                },
            )
        };
        assert!(matches!(validate(10, 3), ValidationOutcome::Sendable(_)));
        assert!(matches!(validate(11, 1), ValidationOutcome::Sendable(_)));
        assert!(
            matches!(validate(12, 1), ValidationOutcome::Rejected(ActionFailure { code, .. }) if code == "stale_item_instance")
        );
    }

    #[test]
    fn automatic_mana_gem_gate_does_not_replace_operator_item_validation() {
        use wow_state::inventory::InventoryItemInstance;
        let guid = EntityId(10);
        let mut state = AuthoritativeState::default();
        state.revision = base_stamp().state;
        state.session.in_world = true;
        state.inventory.instances.insert(
            guid,
            InventoryItemInstance {
                item: 33312,
                guid,
                backpack_slot: 23,
                count: 1,
            },
        );
        let snapshot = Snapshot::from_state(&state);
        let validate = |origin, permissions, item_guid| {
            ActionValidator::validate(
                &snapshot,
                ValidationContext {
                    current: base_stamp(),
                    stage: ActivationStage::Act,
                    bank_keep_item_ids: Vec::new(),
                    authorized_talent_tree: None,
                    auto_professions_enabled: true,
                    professions: Default::default(),
                    battleground_pvp_authorized: false,
                    named_grind_creature: None,
                    fresh_group_loot_rolls: Vec::new(),
                    permissions,
                },
                ProposedAction {
                    id: ActionId(1),
                    task: TaskId(1),
                    origin,
                    stamp: base_stamp(),
                    command: GameplayCommand::UseItemInstance {
                        item: 33312,
                        item_guid,
                        backpack_slot: 23,
                        spell: 42987,
                        target: None,
                        cast_count: 0,
                    },
                },
            )
        };
        assert!(matches!(
            validate(PlanOrigin::Operator, PermissionSet::empty(), guid),
            ValidationOutcome::Sendable(_)
        ));
        assert!(matches!(
            validate(PlanOrigin::Operator, PermissionSet::empty(), EntityId(11)),
            ValidationOutcome::Rejected(ActionFailure { code, .. }) if code == "stale_item_instance"
        ));
        assert!(matches!(
            validate(PlanOrigin::SystemPolicy, PermissionSet::MAINTENANCE, guid),
            ValidationOutcome::Rejected(ActionFailure { code, .. }) if code == "mana_gem_not_ready"
        ));
        assert!(matches!(
            validate(PlanOrigin::SystemPolicy, PermissionSet::empty(), guid),
            ValidationOutcome::Rejected(ActionFailure { code, .. }) if code == "permission_denied"
        ));
    }

    #[test]
    fn vendor_buy_requires_matching_safe_offer_and_preserves_money_reserve() {
        let vendor = EntityId(55);
        let player_position = WorldPosition {
            map: 1,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        };
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(7);
        state.capabilities.class_id = Some(4);
        state.position.player = Some(player_position);
        state.inventory.vendor = Some(vendor);
        state.inventory.money = 1_120;
        state.inventory.vendor_inventory = Some(wow_state::inventory::VendorInventory {
            vendor,
            offers: vec![wow_state::inventory::VendorOffer {
                slot: 3,
                item: 6947,
                stock: Some(5),
                price_copper: 120,
                buy_count: 5,
                extended_cost: 0,
            }],
        });
        state.inventory.item_metadata.insert(
            6947,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Instant Poison IX".into(),
                item_class: 0,
                subclass: 6,
                allowable_class: 1 << 3,
                required_level: 60,
                ..Default::default()
            },
        );
        state.entities.0.insert(
            EntityId(7),
            wow_state::entities::EntityState {
                id: EntityId(7),
                level: Some(80),
                ..Default::default()
            },
        );
        let seller_entry = wow_infra::world_knowledge::embedded_azerothcore_catalog()
            .world()
            .vendor_services
            .iter()
            .find(|service| service.can_sell)
            .expect("catalog has a seller")
            .entry_id;
        state.entities.0.insert(
            vendor,
            wow_state::entities::EntityState {
                id: vendor,
                entry: seller_entry,
                kind: wow_state::entities::EntityKind::Unit,
                interactable: true,
                position: Some(player_position),
                ..Default::default()
            },
        );
        let command = GameplayCommand::VendorBuy {
            vendor,
            item: 6947,
            slot: 3,
            count: 1,
        };
        assert!(validate_economy_command(&Snapshot::from_state(&state), &command).is_ok());

        state.inventory.vendor_inventory.as_mut().unwrap().offers[0].item = 6948;
        assert!(validate_economy_command(&Snapshot::from_state(&state), &command).is_err());
        state.inventory.vendor_inventory.as_mut().unwrap().offers[0].item = 6947;

        let oversized = GameplayCommand::VendorBuy {
            vendor,
            item: 6947,
            slot: 3,
            count: wow_domain::MAX_MAINTENANCE_VENDOR_BUY_LOTS + 1,
        };
        assert!(validate_economy_command(&Snapshot::from_state(&state), &oversized).is_err());

        state.inventory.money = 1_119;
        assert!(validate_economy_command(&Snapshot::from_state(&state), &command).is_err());
        state.inventory.money = 2_000;
        state.inventory.vendor_inventory.as_mut().unwrap().offers[0].stock = Some(4);
        assert!(validate_economy_command(&Snapshot::from_state(&state), &command).is_err());

        state.inventory.vendor_inventory.as_mut().unwrap().offers[0].stock = Some(5);
        state.capabilities.class_id = Some(1);
        state.inventory.item_metadata.insert(
            6947,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Linen Bandage".into(),
                item_class: 0,
                subclass: 7,
                allowable_class: 0,
                required_level: 1,
                use_spell_id: 102,
                ..Default::default()
            },
        );
        assert!(
            validate_economy_command(&Snapshot::from_state(&state), &command).is_err(),
            "no supported automatic bandage use"
        );

        state.inventory.item_metadata.insert(
            6947,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Mana Potion".into(),
                item_class: 0,
                subclass: 1,
                allowable_class: 0,
                required_level: 1,
                use_spell_id: 103,
                ..Default::default()
            },
        );
        assert!(
            validate_economy_command(&Snapshot::from_state(&state), &command).is_err(),
            "non-mana classes must not buy mana potions"
        );
        state.capabilities.class_id = Some(2);
        let player = state.entities.0.get_mut(&EntityId(7)).unwrap();
        player.power_type = Some(0);
        player.power = Some((50, 100));
        assert!(
            validate_economy_command(&Snapshot::from_state(&state), &command).is_err(),
            "a retained numeric wallet is not authority to purchase recovery items"
        );
        state.inventory.money_authoritative = true;
        assert!(
            validate_economy_command(&Snapshot::from_state(&state), &command).is_ok(),
            "a mana class with observed mana and funds can purchase an eligible potion"
        );

        state.inventory.item_metadata.insert(
            6947,
            wow_state::inventory::ItemTemplateMetadata {
                name: "Unrelated Consumable".into(),
                item_class: 0,
                subclass: 0,
                use_spell_id: 102,
                ..Default::default()
            },
        );
        assert!(validate_economy_command(&Snapshot::from_state(&state), &command).is_err());

        state.capabilities.class_id = Some(8);
        state.inventory.money = 2_000;
        state.inventory.free_slots = 1;
        state.inventory.instances_authoritative = true;
        state.inventory.equipment_slots_authoritative = true;
        state.inventory.item_metadata.insert(
            6947,
            wow_state::inventory::ItemTemplateMetadata {
                item_class: 4,
                inventory_type: 1,
                quality: 1,
                item_level: 10,
                allowable_class: 0,
                required_level: 1,
                ..Default::default()
            },
        );
        assert!(validate_economy_command(&Snapshot::from_state(&state), &command).is_err());
        state.inventory.vendor_inventory.as_mut().unwrap().offers[0].buy_count = 1;
        assert!(validate_economy_command(&Snapshot::from_state(&state), &command).is_ok());
        state.inventory.vendor_inventory.as_mut().unwrap().offers[0].price_copper = 501;
        assert!(validate_economy_command(&Snapshot::from_state(&state), &command).is_err());

        // Final purchase validation uses the same real equip-school gain as
        // the policy, not a separate generic item level heuristic.
        state.inventory.vendor_inventory.as_mut().unwrap().offers[0].price_copper = 200;
        let school_gear = |spell| wow_state::inventory::ItemTemplateMetadata {
            item_class: 4,
            subclass: 1,
            inventory_type: 1,
            item_level: 20,
            quality: 2,
            required_level: 1,
            stats: vec![(45, 4)],
            equip_spell_ids: vec![spell],
            ..Default::default()
        };
        state
            .inventory
            .item_metadata
            .insert(6947, school_gear(7689)); // Fire +10
        state
            .inventory
            .item_metadata
            .insert(9001, school_gear(4870)); // Frost +10
        state.inventory.equipped_items.insert(0, 9001);
        state.capabilities.specialization_tree = Some(1);
        assert!(validate_economy_command(&Snapshot::from_state(&state), &command).is_ok());
        state.capabilities.specialization_tree = Some(2);
        assert!(validate_economy_command(&Snapshot::from_state(&state), &command).is_err());
    }

    #[test]
    fn ammo_selection_requires_authoritative_compatible_bag_evidence() {
        let mut state = in_world_state();
        state.session.character_guid = Some(7);
        state.capabilities.class_id = Some(3);
        state.inventory.equipment_slots_authoritative = true;
        state.inventory.instances_authoritative = true;
        state.inventory.equipped_items.insert(17, 10_001);
        state.inventory.item_metadata.insert(
            10_001,
            wow_state::inventory::ItemTemplateMetadata {
                item_class: 2,
                ammo_type: 2,
                delay_ms: 3_000,
                ..Default::default()
            },
        );
        state.inventory.item_metadata.insert(
            2512,
            wow_state::inventory::ItemTemplateMetadata {
                item_class: 6,
                subclass: 2,
                required_level: 1,
                ..Default::default()
            },
        );
        state.inventory.instances.insert(
            EntityId(90),
            wow_state::inventory::InventoryItemInstance {
                item: 2512,
                guid: EntityId(90),
                backpack_slot: 23,
                count: 20,
            },
        );
        state.entities.0.insert(
            EntityId(7),
            EntityState {
                level: Some(20),
                ..Default::default()
            },
        );
        let command = GameplayCommand::SetAmmo { item: 2512 };
        assert!(validate_economy_command(&Snapshot::from_state(&state), &command).is_ok());

        state.inventory.instances.remove(&EntityId(90));
        assert!(validate_economy_command(&Snapshot::from_state(&state), &command).is_err());
    }

    #[test]
    fn recovery_attack_is_authorized_for_npc_targeting_player_without_pull_ownership() {
        use wow_state::entities::{EntityKind, EntityState};
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.entities.0.insert(
            EntityId(1),
            EntityState {
                id: EntityId(1),
                kind: EntityKind::Player,
                ..Default::default()
            },
        );
        state.entities.0.insert(
            EntityId(9),
            EntityState {
                id: EntityId(9),
                kind: EntityKind::Unit,
                health: Some((10, 10)),
                target: Some(EntityId(1)),
                ..Default::default()
            },
        );
        let snapshot = Snapshot::from_state(&state);
        let stamp = ValidityStamp::default();
        let action = ProposedAction {
            id: ActionId(1),
            task: TaskId(1),
            origin: PlanOrigin::Recovery,
            stamp,
            command: GameplayCommand::Attack(EntityId(9)),
        };
        let result = ActionValidator::validate(
            &snapshot,
            ValidationContext {
                current: stamp,
                stage: ActivationStage::Act,
                bank_keep_item_ids: Vec::new(),
                authorized_talent_tree: None,
                auto_professions_enabled: true,
                professions: Default::default(),
                battleground_pvp_authorized: false,
                named_grind_creature: None,
                fresh_group_loot_rolls: Vec::new(),
                permissions: PermissionSet::empty(),
            },
            action,
        );
        assert!(matches!(result, ValidationOutcome::Sendable(_)));
    }

    #[test]
    fn controlled_vehicle_cast_requests_movement_from_controlled_mover() {
        use wow_state::entities::{EntityKind, EntityState};
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.position.player = Some(WorldPosition {
            map: 609,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        state.control.mover = Some(EntityId(500));
        state.control.mover_position = Some(WorldPosition {
            map: 609,
            point: Vec3::new(0.0, 0.0, 40.0),
            orientation: 0.0,
        });
        state.entities.0.insert(
            EntityId(900),
            EntityState {
                id: EntityId(900),
                entry: 28525,
                kind: EntityKind::Unit,
                position: Some(WorldPosition {
                    map: 609,
                    point: Vec3::new(50.0, 0.0, 40.0),
                    orientation: 0.0,
                }),
                ..Default::default()
            },
        );
        let snapshot = Snapshot::from_state(&state);
        let requirement = spatial::movement_requirement(
            &snapshot,
            &GameplayCommand::VehicleCast {
                spell: 51858,
                target: Some(EntityId(900)),
            },
        )
        .expect("out-of-range controlled spell should request movement");
        assert_eq!(requirement.destination, Vec3::new(50.0, 0.0, 40.0));
        assert_eq!(requirement.acceptable_range, 18.0);
    }

    #[test]
    fn dialogue_cannot_escape_chat_authority() {
        let action = ProposedAction {
            id: ActionId(2),
            task: TaskId(2),
            origin: PlanOrigin::Dialogue,
            stamp: base_stamp(),
            command: GameplayCommand::Raw {
                opcode: 1,
                body: vec![],
            },
        };
        let outcome = ActionValidator::validate(
            &snapshot(),
            ValidationContext {
                current: base_stamp(),
                stage: ActivationStage::Act,
                bank_keep_item_ids: Vec::new(),
                authorized_talent_tree: None,
                auto_professions_enabled: true,
                professions: Default::default(),
                battleground_pvp_authorized: false,
                named_grind_creature: None,
                fresh_group_loot_rolls: Vec::new(),
                permissions: PermissionSet::ALL,
            },
            action,
        );
        assert!(
            matches!(outcome, ValidationOutcome::Rejected(ActionFailure { code, .. }) if code == "origin_forbidden")
        );
    }

    #[test]
    fn travel_cleanup_commands_are_reserved_for_policy_or_operator_actions() {
        assert!(origin_authorized(
            PlanOrigin::SystemPolicy,
            &GameplayCommand::CancelMount
        ));
        assert!(origin_authorized(
            PlanOrigin::Operator,
            &GameplayCommand::CancelAura { spell: 783 }
        ));
        assert!(!origin_authorized(
            PlanOrigin::Llm,
            &GameplayCommand::CancelAura { spell: 783 }
        ));
        assert!(!origin_authorized(
            PlanOrigin::Recovery,
            &GameplayCommand::CancelMount
        ));

        let system_action = ProposedAction {
            id: ActionId(1),
            task: TaskId(1),
            origin: PlanOrigin::SystemPolicy,
            stamp: base_stamp(),
            command: GameplayCommand::CancelMount,
        };
        let context = ValidationContext {
            current: base_stamp(),
            stage: ActivationStage::Act,
            bank_keep_item_ids: Vec::new(),
            authorized_talent_tree: None,
            auto_professions_enabled: true,
            professions: Default::default(),
            battleground_pvp_authorized: false,
            named_grind_creature: None,
            fresh_group_loot_rolls: Vec::new(),
            permissions: PermissionSet::MOVE,
        };
        assert!(matches!(
            ActionValidator::validate(
                &snapshot(),
                ValidationContext {
                    current: base_stamp(),
                    stage: ActivationStage::Act,
                    bank_keep_item_ids: Vec::new(),
                    authorized_talent_tree: None,
                    auto_professions_enabled: true,
                    professions: Default::default(),
                    battleground_pvp_authorized: false,
                    named_grind_creature: None,
                    fresh_group_loot_rolls: Vec::new(),
                    permissions: PermissionSet::MOVE,
                },
                system_action,
            ),
            ValidationOutcome::Sendable(_)
        ));

        let llm_action = ProposedAction {
            id: ActionId(2),
            task: TaskId(2),
            origin: PlanOrigin::Llm,
            stamp: base_stamp(),
            command: GameplayCommand::CancelAura { spell: 783 },
        };
        assert!(matches!(
            ActionValidator::validate(&snapshot(), context, llm_action),
            ValidationOutcome::Rejected(ActionFailure { code, .. }) if code == "origin_forbidden"
        ));
    }
}
