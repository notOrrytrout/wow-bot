use wow_state::Snapshot;
#[derive(Clone, Copy, Debug)]
pub struct AuctionIntent {
    pub query_generation: u64,
    pub listing_id: u64,
    pub max_buyout: u64,
}
pub fn purchase_valid(
    state: &Snapshot,
    intent: AuctionIntent,
    asset_mutation_allowed: bool,
) -> bool {
    if !asset_mutation_allowed {
        return false;
    }
    let a = &state.state.inventory.auction;
    if a.query_generation != intent.query_generation {
        return false;
    }
    a.listings.get(&intent.listing_id).is_some_and(|l| {
        l.count > 0
            && l.buyout > 0
            && l.buyout <= intent.max_buyout
            && l.buyout <= state.state.inventory.money
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_state::{AuthoritativeState, inventory::AuctionListing};

    #[test]
    fn bid_only_listings_are_not_free_buyouts() {
        let mut state = AuthoritativeState::default();
        state.inventory.money = 5;
        let listing = AuctionListing {
            listing_id: 1,
            item: 10,
            count: 1,
            buyout: 0,
        };
        state.inventory.auction.listings.insert(1, listing);
        let intent = AuctionIntent {
            query_generation: 0,
            listing_id: 1,
            max_buyout: 5,
        };
        assert!(!purchase_valid(&Snapshot::from_state(&state), intent, true));
        state.inventory.auction.listings.get_mut(&1).unwrap().buyout = 5;
        assert!(purchase_valid(&Snapshot::from_state(&state), intent, true));
    }
}
