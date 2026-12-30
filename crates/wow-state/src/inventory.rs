use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use wow_domain::EntityId;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ItemStack {
    pub item: u32,
    pub count: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InventoryItemInstance {
    pub item: u32,
    pub guid: EntityId,
    pub backpack_slot: u8,
    pub count: u32,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct EquippedItemInstance {
    pub item: u32,
    pub guid: EntityId,
    /// None means the item update did not prove whether its temporary enchant is active.
    #[serde(default)]
    pub temporary_enchanted: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ItemTemplateMetadata {
    /// Complete query-tail evidence; legacy/partial queries cannot prove auction eligibility.
    #[serde(default)]
    pub auction_template: Option<AuctionTemplateEvidence>,
    #[serde(default)]
    pub name: String,
    pub item_class: u32,
    #[serde(default)]
    pub subclass: u32,
    pub quality: u32,
    pub sell_price: u32,
    #[serde(default)]
    pub inventory_type: u32,
    #[serde(default)]
    pub allowable_class: u32,
    #[serde(default)]
    pub item_level: u32,
    #[serde(default)]
    pub required_level: u32,
    #[serde(default)]
    pub stats: Vec<(i32, i32)>,
    #[serde(default)]
    pub armor: u32,
    #[serde(default)]
    pub damage_min: f32,
    #[serde(default)]
    pub damage_max: f32,
    #[serde(default)]
    pub delay_ms: u32,
    #[serde(default)]
    pub container_slots: u32,
    #[serde(default)]
    pub ammo_type: u32,
    #[serde(default)]
    pub use_spell_id: u32,
    /// Positive spell IDs with the server item-query OnEquip trigger, not use/proc spells.
    #[serde(default)]
    pub equip_spell_ids: Vec<u32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AuctionTemplateEvidence {
    pub flags: u32,
    pub flags2: u32,
    pub max_count: i32,
    pub stackable: i32,
    pub bonding: u32,
}

/// Exact owned backpack object observed through a full server create and current values.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AuctionOwnedEvidence {
    pub guid: EntityId,
    pub item: u32,
    pub count: u32,
    pub backpack_slot: u8,
    pub created_at: u64,
    pub flags: u32,
    pub duration: u32,
    pub random_property: i32,
    pub has_enchant: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct EquipmentCondition {
    #[serde(default)]
    pub observed: bool,
    #[serde(default)]
    pub lowest_durability_percent: Option<u8>,
    #[serde(default)]
    pub broken_items: u8,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VendorOffer {
    pub slot: u32,
    pub item: u32,
    pub stock: Option<u32>,
    pub price_copper: u32,
    /// Number of items granted by one purchase lot.
    pub buy_count: u32,
    pub extended_cost: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VendorInventory {
    pub vendor: EntityId,
    pub offers: Vec<VendorOffer>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TradeState {
    pub generation: u64,
    pub partner: Option<EntityId>,
    pub our_items: BTreeMap<u32, u32>,
    pub their_items: BTreeMap<u32, u32>,
    pub our_money: u64,
    pub their_money: u64,
    #[serde(default)]
    pub partner_accepted: bool,
    #[serde(default)]
    pub offer_authoritative: bool,
    #[serde(default)]
    pub nontraded_item: bool,
    pub open: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AuctionListing {
    pub listing_id: u64,
    pub item: u32,
    pub count: u32,
    pub buyout: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AuctionState {
    /// Separate session-bound inspection, never confused with legacy purchase listings.
    #[serde(default)]
    pub inspection: Option<AuctionInspection>,
    #[serde(default)]
    pub last_listing: Option<ConfirmedAuctionListing>,
    #[serde(default)]
    pub last_rejected_listing: Option<RejectedAuctionListing>,
    pub query_generation: u64,
    pub listings: BTreeMap<u64, AuctionListing>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AuctionSessionScope {
    pub writer: u64,
    pub world: u64,
    pub owner: EntityId,
    pub auctioneer: EntityId,
    pub house: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AuctionMarketRow {
    pub id: u32,
    pub item: u32,
    pub count: u32,
    pub owner: EntityId,
    pub bid: u32,
    pub buyout: u32,
    pub expires_ms: u32,
    pub random_property: i32,
    pub suffix: u32,
    pub has_enchant: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AuctionInspection {
    pub scope: AuctionSessionScope,
    pub source_guid: EntityId,
    pub source_count: u32,
    pub source_created_at: u64,
    pub observed_at_ms: u64,
    pub item: u32,
    pub rows: Vec<AuctionMarketRow>,
    pub total: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ConfirmedAuctionListing {
    pub scope: AuctionSessionScope,
    pub id: u32,
    pub item: u32,
    pub source_guid: EntityId,
    pub count: u32,
    pub bid: u32,
    pub buyout: u32,
    pub deposit: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RejectedAuctionListing {
    pub scope: AuctionSessionScope,
    pub item: u32,
    pub source_guid: EntityId,
    pub count: u32,
    pub wallet: u64,
    pub error: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MailEntry {
    pub mail_id: u32,
    pub money: u64,
    /// `None` means the protocol observation did not prove that this mail is non-COD.
    #[serde(default)]
    pub cod_copper: Option<u64>,
    pub attachments: BTreeMap<u32, MailAttachment>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MailAttachment {
    pub item_id: u32,
    pub count: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MailboxState {
    pub generation: u64,
    #[serde(default)]
    pub authoritative: bool,
    pub mails: BTreeMap<u32, MailEntry>,
}

/// Exact owned base-bank item from the local player update, not carried stock.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BankItemInstance {
    pub bank_slot: u8,
    pub guid: EntityId,
    pub item: u32,
    pub count: u32,
}

/// Server-confirmed banker context. Deposits must match this banker.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BankState {
    #[serde(default)]
    pub authoritative: bool,
    pub banker: Option<EntityId>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct InventoryState {
    #[serde(default)]
    pub auction_owned_evidence: BTreeMap<EntityId, AuctionOwnedEvidence>,
    /// None when any observed occupied slot cannot be resolved authoritatively.
    #[serde(default)]
    pub bank_items: Option<BTreeMap<u8, BankItemInstance>>,
    #[serde(default)]
    pub totals_authoritative: bool,
    pub items: BTreeMap<u32, u32>,
    pub instances: BTreeMap<EntityId, InventoryItemInstance>,
    #[serde(default)]
    pub instances_authoritative: bool,
    #[serde(default)]
    pub item_metadata: BTreeMap<u32, ItemTemplateMetadata>,
    pub free_slots: u16,
    #[serde(default)]
    pub free_slots_authoritative: bool,
    pub equipped_ranged_item: Option<u32>,
    pub equipped_items: BTreeMap<u8, u32>,
    #[serde(default)]
    pub equipped_item_instances: BTreeMap<u8, EquippedItemInstance>,
    /// Stock permanent-slot IDs on currently observed owned equipment or backpack items.
    /// A missing GUID is unknown; zero is a server-proven empty slot.
    #[serde(default)]
    pub owned_item_permanent_enchants: BTreeMap<EntityId, u32>,
    pub equipment_slots_authoritative: bool,
    pub equipment_authoritative: bool,
    #[serde(default)]
    pub equipment_condition: EquipmentCondition,
    pub money: u64,
    #[serde(default)]
    pub money_authoritative: bool,
    pub loot_generation: u64,
    pub bot_loot_generation: u64,
    pub current_loot: Option<EntityId>,
    pub current_loot_owner: Option<crate::observation::LootOwnership>,
    pub vendor: Option<EntityId>,
    #[serde(default)]
    pub vendor_inventory: Option<VendorInventory>,
    pub trade: TradeState,
    pub auction: AuctionState,
    pub mailbox: MailboxState,
    #[serde(default)]
    pub bank: BankState,
}

impl InventoryState {
    pub fn carried_count(&self, item: u32) -> Option<u32> {
        self.totals_authoritative.then(|| self.count(item))
    }

    pub fn count(&self, item: u32) -> u32 {
        self.items.get(&item).copied().unwrap_or_default()
    }

    pub fn has(&self, item: u32, count: u32) -> bool {
        self.count(item) >= count
    }

    /// Select an instance only from the current authoritative backpack snapshot.
    pub fn usable_instance(&self, item: u32) -> Option<&InventoryItemInstance> {
        if !self.instances_authoritative {
            return None;
        }
        self.instances
            .values()
            .filter(|instance| instance.item == item && instance.count > 0)
            .min_by_key(|instance| (instance.backpack_slot, instance.guid))
    }
}

#[cfg(test)]
mod tests {
    use super::InventoryState;

    #[test]
    fn item_count_is_shared_by_presence_checks() {
        let mut inventory = InventoryState::default();
        assert_eq!(inventory.count(7), 0);
        inventory.items.insert(7, 3);
        assert_eq!(inventory.count(7), 3);
        assert!(inventory.has(7, 3));
        assert!(!inventory.has(7, 4));
    }
}
