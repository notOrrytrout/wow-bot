//! An enchanting cast is confirmed only by the selected owned item's slot.
use wow_domain::EntityId;
use wow_policy::gathering::enchanting;
use wow_state::{AuthoritativeState, Snapshot};

pub(super) struct EnchantEvidence {
    pub(super) guid: EntityId,
    item: u32,
    enchant: u32,
}

impl EnchantEvidence {
    pub(super) fn prepare(
        snapshot: &Snapshot,
        spell: u32,
        guid: EntityId,
        expected_current: u32,
    ) -> Result<Self, &'static str> {
        let recipe = enchanting::ready(snapshot, spell, guid, expected_current)?;
        let item = enchanting::owned_enchant_target(&snapshot.state.inventory, guid)
            .ok_or("enchant_item_unowned_or_unobserved")?;
        Ok(Self {
            guid,
            item,
            enchant: recipe.enchant,
        })
    }

    pub(super) fn finished(&self, state: &AuthoritativeState) -> bool {
        let inventory = &state.inventory;
        enchanting::owned_enchant_target(inventory, self.guid) == Some(self.item)
            && inventory.owned_item_permanent_enchants.get(&self.guid) == Some(&self.enchant)
    }
}
