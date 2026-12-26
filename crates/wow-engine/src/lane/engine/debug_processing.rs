//! Evidence for one explicit destructive profession cast. Never retry implicitly.
use super::*;
use wow_domain::gathering::{ProfessionItemSelection, ProfessionProcess};
use wow_state::LootOwnership;

pub(super) struct ProcessingEvidence {
    operation: ProfessionProcess,
    selection: ProfessionItemSelection,
    player: EntityId,
    baseline_total: u32,
    cast_finished: bool,
    opened: bool,
    closed: bool,
}

impl ProcessingEvidence {
    pub(super) fn new(
        operation: ProfessionProcess,
        selection: ProfessionItemSelection,
        player: EntityId,
        state: &LaneState,
    ) -> Self {
        Self {
            operation,
            selection,
            player,
            baseline_total: state.authoritative.inventory.count(selection.item),
            cast_finished: false,
            opened: false,
            closed: false,
        }
    }

    pub(super) fn matches_loot_target(&self, target: EntityId) -> bool {
        self.selection.item_guid == target
    }

    /// The stock proxy reports bot-owned loot only after matching GUID and
    /// profession loot type. Input consumption does not prove specific output.
    pub(super) fn observe(
        &mut self,
        observation: &ProtocolObservation,
    ) -> Option<(&'static str, &'static str)> {
        match observation {
            ProtocolObservation::CastFinished { caster, spell }
                if *caster == self.player && *spell == self.operation.spell() =>
            {
                self.cast_finished = true;
            }
            ProtocolObservation::CastFailed { spell, target, .. }
                if *spell == self.operation.spell()
                    && target.is_none_or(|target| target == self.selection.item_guid) =>
            {
                return Some(("cast_failed_observed", "matching_processing_cast_failure"));
            }
            ProtocolObservation::LootOpened {
                target,
                ownership: LootOwnership::Bot,
            } if *target == self.selection.item_guid => {
                self.opened = true;
            }
            ProtocolObservation::LootClosed {
                ownership: LootOwnership::Bot,
            } if self.opened => {
                self.closed = true;
            }
            ProtocolObservation::LootRejected { target, .. }
            | ProtocolObservation::LootReleasedWithoutWindow { target, .. }
                if *target == self.selection.item_guid =>
            {
                return Some(("processing_unconfirmed", "processing_loot_rejected"));
            }
            ProtocolObservation::LootOpened { .. } => {
                return Some((
                    "processing_unconfirmed",
                    "processing_loot_window_superseded",
                ));
            }
            ProtocolObservation::WorldChanged { .. }
            | ProtocolObservation::EnteredWorld { .. }
            | ProtocolObservation::LeftWorld => {
                return Some(("cancelled", "world_session_changed"));
            }
            _ => {}
        }
        None
    }

    pub(super) fn finished(&self, state: &LaneState) -> bool {
        let inventory = &state.authoritative.inventory;
        if !self.cast_finished
            || !self.closed
            || !inventory.instances_authoritative
            || inventory.trade.open
        {
            return false;
        }
        let used = self.operation.input_count();
        let remainder = self.selection.stack_count - used;
        let stack_matches = match inventory.instances.get(&self.selection.item_guid) {
            None => remainder == 0,
            Some(stack) => {
                stack.item == self.selection.item
                    && stack.backpack_slot == self.selection.backpack_slot
                    && stack.count == remainder
            }
        };
        stack_matches && inventory.count(self.selection.item) == self.baseline_total - used
    }
}
