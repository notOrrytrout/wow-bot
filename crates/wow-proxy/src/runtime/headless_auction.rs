//! Headless auction actor and exact protocol evidence, staged test-only.
//! Live dispatch remains disabled until scheduler/fee/source-fence integration.

const ROW_LEN: usize = 148;
#[derive(Debug, Eq, PartialEq)]
struct Row {
    id: u32,
    item: u32,
    count: u32,
    owner: u64,
    start_bid: u32,
    buyout: u32,
    expires_ms: u32,
    current_bid: u32,
    random_property: i32,
    suffix: u32,
    has_enchant: bool,
}
#[derive(Debug, Eq, PartialEq)]
struct Page {
    rows: Vec<Row>,
    total: u32,
    advertised_search_delay_ms: u32,
}
fn u32_at(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        b.get(i..i.checked_add(4)?)?.try_into().ok()?,
    ))
}
fn u64_at(b: &[u8], i: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        b.get(i..i.checked_add(8)?)?.try_into().ok()?,
    ))
}
fn page(b: &[u8]) -> Option<Page> {
    let n = usize::try_from(u32_at(b, 0)?).ok()?;
    let end = 4usize.checked_add(n.checked_mul(ROW_LEN)?)?;
    if end.checked_add(8)? != b.len() {
        return None;
    }
    let total = u32_at(b, end)?;
    if n > total as usize {
        return None;
    }
    let mut seen = std::collections::BTreeSet::new();
    let rows = b
        .get(4..end)?
        .chunks_exact(ROW_LEN)
        .map(|r| {
            let id = u32_at(r, 0)?;
            let item = u32_at(r, 4)?;
            let count = u32_at(r, 100)?;
            let owner = u64_at(r, 112)?;
            if id == 0 || item == 0 || count == 0 || owner == 0 || !seen.insert(id) {
                return None;
            }
            Some(Row {
                id,
                item,
                count,
                owner,
                start_bid: u32_at(r, 120)?,
                buyout: u32_at(r, 128)?,
                expires_ms: u32_at(r, 132)?,
                current_bid: u32_at(r, 144)?,
                random_property: u32_at(r, 92)? as i32,
                suffix: u32_at(r, 96)?,
                has_enchant: r[8..92].iter().any(|v| *v != 0),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Page {
        rows,
        total,
        advertised_search_delay_ms: u32_at(b, end + 4)?,
    })
}
#[derive(Debug, Eq, PartialEq)]
struct Hello {
    auctioneer: u64,
    house: u32,
}
fn hello(b: &[u8]) -> Option<Hello> {
    if b.len() != 13 || b[12] != 1 {
        return None;
    }
    let auctioneer = u64_at(b, 0)?;
    let house = u32_at(b, 8)?;
    if auctioneer == 0 || house == 0 {
        return None;
    }
    Some(Hello { auctioneer, house })
}
fn sell_payload(
    auctioneer: u64,
    item_guid: u64,
    count: u32,
    bid: u32,
    buyout: u32,
) -> Option<Vec<u8>> {
    // Only one whole stack, shortest server duration, same current seller.
    if auctioneer == 0
        || item_guid == 0
        || count == 0
        || count > 1000
        || bid == 0
        || bid > buyout
        || buyout > i32::MAX as u32
    {
        return None;
    }
    let mut b = Vec::with_capacity(36);
    b.extend(auctioneer.to_le_bytes());
    b.extend(1u32.to_le_bytes());
    b.extend(item_guid.to_le_bytes());
    b.extend(count.to_le_bytes());
    b.extend(bid.to_le_bytes());
    b.extend(buyout.to_le_bytes());
    b.extend(720u32.to_le_bytes());
    Some(b)
}
#[cfg(test)]
mod tests {
    use super::*;
    fn row(id: u32) -> Vec<u8> {
        let mut r = vec![0; ROW_LEN];
        for (offset, x) in [
            (0, id),
            (4, 2589),
            (100, 5),
            (120, 100),
            (128, 125),
            (132, 20000),
            (144, 101),
        ] {
            r[offset..offset + 4].copy_from_slice(&x.to_le_bytes());
        }
        r[112..120].copy_from_slice(&7u64.to_le_bytes());
        r
    }
    fn packet(rows: &[Vec<u8>], total: u32) -> Vec<u8> {
        let mut b = (rows.len() as u32).to_le_bytes().to_vec();
        for row in rows {
            b.extend(row)
        }
        b.extend(total.to_le_bytes());
        b.extend(300u32.to_le_bytes());
        b
    }
    #[test]
    fn exact_page() {
        let p = page(&packet(&[row(1)], 3)).unwrap();
        assert_eq!(p.total, 3);
        assert_eq!(
            p.rows[0],
            Row {
                id: 1,
                item: 2589,
                count: 5,
                owner: 7,
                start_bid: 100,
                buyout: 125,
                expires_ms: 20000,
                current_bid: 101,
                random_property: 0,
                suffix: 0,
                has_enchant: false
            }
        );
    }
    #[test]
    fn bad_page() {
        let mut b = packet(&[row(7)], 1);
        b.push(0);
        assert!(page(&b).is_none());
        b.pop();
        b.pop();
        assert!(page(&b).is_none());
        assert!(page(&packet(&[row(7), row(7)], 2)).is_none());
        assert!(page(&packet(&[row(1)], 0)).is_none());
    }
    #[test]
    fn packet_lengths_and_sale() {
        let mut h = 7u64.to_le_bytes().to_vec();
        h.extend(1u32.to_le_bytes());
        h.push(1);
        assert_eq!(
            hello(&h),
            Some(Hello {
                auctioneer: 7,
                house: 1
            })
        );
        h[12] = 0;
        assert!(hello(&h).is_none());
        let b = sell_payload(7, 9, 5, 100, 125).unwrap();
        assert_eq!(b.len(), 36);
        assert_eq!(u64_at(&b, 12), Some(9));
        assert_eq!(u32_at(&b, 20), Some(5));
        assert_eq!(u32_at(&b, 32), Some(720));
        assert!(sell_payload(7, 9, 0, 100, 125).is_none());
        assert!(sell_payload(7, 9, 5, 126, 125).is_none());
    }
}

// Session scope must be supplied by the same live headless reader/writer that
// sees banked inventory, movement, and auction packets; never by a planner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Scope {
    writer: u64,
    world: u64,
    owner: u64,
    house: u32,
    auctioneer: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Candidate {
    guid: u64,
    item: u32,
    count: u32,
    vendor_unit: u32,
    // Must come from complete actual item fields plus shared protected-item policy,
    // not quality/entry alone. No rare/epic, unknown collectible, or active-use item.
    ordinary_surplus_tradable: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FeeProof {
    house: u32,
    deposit_multiplier_percent: u32,
    cut_percent: u32,
    min_deposit: u32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Terms {
    bid: u32,
    buyout: u32,
    deposit: u32,
}
fn terms(
    s: Scope,
    c: Candidate,
    p: &Page,
    fees: FeeProof,
    wallet: u64,
    reserve: u64,
) -> Option<Terms> {
    if !c.ordinary_surplus_tradable
        || c.guid == 0
        || c.count == 0
        || c.vendor_unit == 0
        || s.house != fees.house
        || fees.cut_percent > 100
        || p.total as usize != p.rows.len()
    {
        return None;
    }
    // Exact same stack quantity and same item ID, no random or enchant
    // comparable, exclude own listings and expired/bid-only rows.
    let market = p
        .rows
        .iter()
        .filter(|r| {
            r.owner != s.owner
                && r.item == c.item
                && r.count == c.count
                && !r.has_enchant
                && r.random_property == 0
                && r.suffix == 0
                && r.buyout > 0
                && r.expires_ms > 0
        })
        .map(|r| r.buyout)
        .min()?;
    let vendor = u64::from(c.vendor_unit).checked_mul(u64::from(c.count))?;
    let raw_deposit = vendor.checked_mul(fees.deposit_multiplier_percent.into())?;
    if raw_deposit % 100 != 0 && raw_deposit / 100 >= u64::from(fees.min_deposit) {
        return None;
    }
    let deposit = raw_deposit.div_ceil(100).max(fees.min_deposit.into());
    let cut = u64::from(market)
        .checked_mul(fees.cut_percent.into())?
        .div_ceil(100);
    // Deliberately include the deposit as a possible loss on top of fee;
    // prove positive margin even after one failed listing deposit.
    if u64::from(market).checked_sub(cut)?.checked_sub(deposit)? <= vendor
        || wallet.checked_sub(deposit)? < reserve
    {
        return None;
    }
    Some(Terms {
        bid: market,
        buyout: market,
        deposit: u32::try_from(deposit).ok()?,
    })
}
#[derive(Debug)]
enum Phase {
    Query,
    Quoted(Page),
    Listing {
        terms: Terms,
        before_count: u32,
        before_money: u64,
        id: Option<u32>,
    },
    Done,
    Deferred(u32),
}
#[derive(Debug)]
struct Flow {
    scope: Scope,
    candidate: Candidate,
    phase: Phase,
}
impl Flow {
    // Sole outstanding query for this item; invalidation does not rebind raw
    // packets to a new session. Keep ambiguous physical sends quarantined.
    fn query_result(&mut self, s: Scope, p: Page) -> bool {
        if self.scope != s || !matches!(self.phase, Phase::Query) {
            return false;
        }
        self.phase = Phase::Quoted(p);
        true
    }
    fn list(
        &mut self,
        s: Scope,
        current: Candidate,
        fees: FeeProof,
        wallet: u64,
        reserve: u64,
        before_count: u32,
    ) -> Option<Vec<u8>> {
        let Phase::Quoted(p) = &self.phase else {
            return None;
        };
        if self.scope != s || self.candidate != current || before_count < current.count {
            return None;
        }
        let t = terms(s, current, p, fees, wallet, reserve)?;
        let body = sell_payload(s.auctioneer, current.guid, current.count, t.bid, t.buyout)?;
        self.phase = Phase::Listing {
            terms: t,
            before_count,
            before_money: wallet,
            id: None,
        };
        Some(body)
    }
    fn result(&mut self, s: Scope, b: &[u8]) -> bool {
        if self.scope != s || b.len() < 12 || u32_at(b, 4) != Some(0) {
            return false;
        }
        let Phase::Listing { id, .. } = &mut self.phase else {
            return false;
        };
        let (Some(result), Some(listing)) = (u32_at(b, 8), u32_at(b, 0)) else {
            return false;
        };
        if result == 0 && b.len() == 12 && listing != 0 && id.is_none() {
            *id = Some(listing);
            true
        }
        // A server error is not by itself proof that there was no previous
        // successful listing; do not allow automatic relist on this branch.
        else if result != 0 && (b.len() == 12 || (result == 1 && b.len() == 16)) && id.is_none() {
            self.phase = Phase::Deferred(result);
            true
        } else {
            false
        }
    }
    fn reconcile(
        &mut self,
        s: Scope,
        p: &Page,
        exact_guid_absent: bool,
        carried_after: u32,
        money_after: u64,
    ) -> Option<u32> {
        if self.scope != s || p.total as usize != p.rows.len() {
            return None;
        }
        let Phase::Listing {
            terms,
            before_count,
            before_money,
            id: Some(id),
        } = self.phase
        else {
            return None;
        };
        if !exact_guid_absent
            || before_count.checked_sub(carried_after) != Some(self.candidate.count)
            || before_money.checked_sub(money_after) != Some(terms.deposit.into())
            || !p.rows.iter().any(|r| {
                r.id == id
                    && r.owner == s.owner
                    && r.item == self.candidate.item
                    && r.count == self.candidate.count
                    && r.start_bid == terms.bid
                    && r.buyout == terms.buyout
            })
        {
            return None;
        }
        self.phase = Phase::Done;
        Some(id)
    }
}
#[cfg(test)]
mod lifecycle {
    use super::*;
    fn s() -> Scope {
        Scope {
            writer: 1,
            world: 2,
            owner: 3,
            house: 1,
            auctioneer: 4,
        }
    }
    fn c() -> Candidate {
        Candidate {
            guid: 9,
            item: 2589,
            count: 5,
            vendor_unit: 10,
            ordinary_surplus_tradable: true,
        }
    }
    fn f() -> FeeProof {
        FeeProof {
            house: 1,
            deposit_multiplier_percent: 15,
            cut_percent: 5,
            min_deposit: 100,
        }
    }
    fn row(id: u32, owner: u64, price: u32) -> Row {
        Row {
            id,
            item: 2589,
            count: 5,
            owner,
            start_bid: price,
            buyout: price,
            expires_ms: 12000,
            current_bid: 0,
            random_property: 0,
            suffix: 0,
            has_enchant: false,
        }
    }
    #[test]
    fn listing_requires_complete_quote_and_exact_settlement() {
        let scope = s();
        let candidate = c();
        let mut a = Flow {
            scope,
            candidate,
            phase: Phase::Query,
        };
        assert!(!a.query_result(
            Scope { writer: 2, ..scope },
            Page {
                rows: vec![row(4, 7, 1000)],
                total: 1,
                advertised_search_delay_ms: 300
            }
        ));
        assert!(a.query_result(
            scope,
            Page {
                rows: vec![row(4, 7, 1000)],
                total: 1,
                advertised_search_delay_ms: 300
            }
        ));
        let body = a.list(scope, candidate, f(), 1000, 500, 7).unwrap();
        assert_eq!(u32_at(&body, 24), Some(1000));
        assert!(a.list(scope, candidate, f(), 1000, 500, 7).is_none());
        let own = Page {
            rows: vec![row(11, scope.owner, 1000)],
            total: 1,
            advertised_search_delay_ms: 300,
        };
        assert!(a.reconcile(scope, &own, true, 2, 900).is_none());
        let mut ack = 11u32.to_le_bytes().to_vec();
        ack.extend([0u8; 8]);
        assert!(a.result(scope, &ack));
        assert!(a.reconcile(scope, &own, false, 2, 900).is_none());
        assert!(a.reconcile(scope, &own, true, 2, 901).is_none());
        assert!(a.reconcile(scope, &own, true, 3, 900).is_none());
        assert_eq!(a.reconcile(scope, &own, true, 2, 900), Some(11));
        assert!(matches!(a.phase, Phase::Done));
    }
    #[test]
    fn no_profit_no_sale() {
        let page = Page {
            rows: vec![row(1, 7, 125)],
            total: 1,
            advertised_search_delay_ms: 300,
        };
        assert!(terms(s(), c(), &page, f(), 1000, 500).is_none());
        let page = Page {
            rows: vec![row(1, 7, 1000)],
            total: 2,
            advertised_search_delay_ms: 300,
        };
        assert!(terms(s(), c(), &page, f(), 1000, 500).is_none());
        let page = Page {
            rows: vec![row(1, 7, 1000)],
            total: 1,
            advertised_search_delay_ms: 300,
        };
        assert!(
            terms(
                s(),
                Candidate {
                    ordinary_surplus_tradable: false,
                    ..c()
                },
                &page,
                f(),
                1000,
                500
            )
            .is_none()
        );
        assert!(terms(s(), c(), &page, FeeProof { house: 7, ..f() }, 1000, 500).is_none());
        assert!(terms(s(), c(), &page, f(), 550, 500).is_none());
    }
}

use crate::framing::ClientFrame;
use wow_domain::EntityId;
use wow_state::inventory::{
    AuctionInspection, AuctionMarketRow, AuctionSessionScope, ConfirmedAuctionListing,
};
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct WriterScope {
    writer: u64,
    world: u64,
    owner: u64,
    auctioneer: u64,
}
impl WriterScope {
    fn bind(self, house: u32) -> Scope {
        Scope {
            writer: self.writer,
            world: self.world,
            owner: self.owner,
            auctioneer: self.auctioneer,
            house,
        }
    }
}
impl Scope {
    fn observation(self) -> AuctionSessionScope {
        AuctionSessionScope {
            writer: self.writer,
            world: self.world,
            owner: EntityId(self.owner),
            auctioneer: EntityId(self.auctioneer),
            house: self.house,
        }
    }
}
#[derive(Debug)]
enum Actor {
    Idle,
    Hello {
        scope: WriterScope,
        candidate: Candidate,
        name: String,
    },
    Flow(Flow),
    Quarantined,
}
impl Actor {
    fn hello_written(
        &mut self,
        scope: WriterScope,
        candidate: Candidate,
        name: &str,
    ) -> Option<ClientFrame> {
        if !matches!(self, Actor::Idle)
            || scope.writer == 0
            || scope.owner == 0
            || scope.auctioneer == 0
            || candidate.guid == 0
            || candidate.item == 0
            || !candidate.ordinary_surplus_tradable
            || name.is_empty()
            || name.len() > 127
            || name.contains('\0')
        {
            return None;
        }
        *self = Self::Hello {
            scope,
            candidate,
            name: name.to_owned(),
        };
        Some(ClientFrame {
            opcode: 0x255,
            body: scope.auctioneer.to_le_bytes().to_vec(),
        })
    }
    // Must only run on the same headless reader/writer; caller writes the returned query
    // immediately, or quarantines. Unmatched responses never establish a view.
    fn hello_response(&mut self, current: WriterScope, body: &[u8]) -> Option<ClientFrame> {
        let Self::Hello {
            scope,
            candidate,
            name,
        } = self
        else {
            return None;
        };
        let h = hello(body)?;
        if *scope != current || h.auctioneer != scope.auctioneer {
            return None;
        }
        let mut query = h.auctioneer.to_le_bytes().to_vec();
        query.extend(0u32.to_le_bytes());
        query.extend(name.as_bytes());
        query.push(0);
        query.extend([0, 0]); // unrestricted level
        for field in [u32::MAX, u32::MAX, u32::MAX, u32::MAX] {
            query.extend(field.to_le_bytes());
        }
        query.extend([0, 0, 0]); // usable=false, getAll=false, no sort
        *self = Self::Flow(Flow {
            scope: current.bind(h.house),
            candidate: *candidate,
            phase: Phase::Query,
        });
        Some(ClientFrame {
            opcode: 0x258,
            body: query,
        })
    }
    fn quote_response(&mut self, current: WriterScope, body: &[u8]) -> Option<AuctionInspection> {
        let Self::Flow(flow) = self else { return None };
        let p = page(body)?;
        if p.total as usize != p.rows.len() || flow.scope != current.bind(flow.scope.house) {
            return None;
        }
        let view = AuctionInspection {
            scope: flow.scope.observation(),
            source_guid: EntityId(flow.candidate.guid),
            source_count: flow.candidate.count,
            source_created_at: 0, // wrapper attaches authoritative own creation before emission
            observed_at_ms: 0,
            item: flow.candidate.item,
            total: p.total,
            rows: p
                .rows
                .iter()
                .map(|r| AuctionMarketRow {
                    id: r.id,
                    item: r.item,
                    count: r.count,
                    owner: EntityId(r.owner),
                    bid: r.start_bid,
                    buyout: r.buyout,
                    expires_ms: r.expires_ms,
                    random_property: r.random_property,
                    suffix: r.suffix,
                    has_enchant: r.has_enchant,
                })
                .collect(),
        };
        flow.query_result(flow.scope, p).then_some(view)
    }
    fn list_frame(
        &mut self,
        current: WriterScope,
        source: Candidate,
        verified_fees: FeeProof,
        wallet: u64,
        reserve: u64,
        carried_before: u32,
    ) -> Option<ClientFrame> {
        let Self::Flow(flow) = self else { return None };
        let body = flow.list(
            current.bind(flow.scope.house),
            source,
            verified_fees,
            wallet,
            reserve,
            carried_before,
        )?;
        Some(ClientFrame {
            opcode: 0x256,
            body,
        })
    }
    fn sale_response(&mut self, current: WriterScope, body: &[u8]) -> Option<ClientFrame> {
        let Self::Flow(flow) = self else { return None };
        if !flow.result(current.bind(flow.scope.house), body) {
            return None;
        }
        if !matches!(flow.phase, Phase::Listing { id: Some(_), .. }) {
            return None;
        }
        let mut request = flow.scope.auctioneer.to_le_bytes().to_vec();
        request.extend(0u32.to_le_bytes());
        Some(ClientFrame {
            opcode: 0x259,
            body: request,
        })
    }
    fn owned_receipt(
        &mut self,
        current: WriterScope,
        body: &[u8],
        source_absent: bool,
        carried_after: u32,
        money_after: u64,
    ) -> Option<ConfirmedAuctionListing> {
        let Self::Flow(flow) = self else { return None };
        let Phase::Listing { terms, .. } = flow.phase else {
            return None;
        };
        let p = page(body)?;
        let id = flow.reconcile(
            current.bind(flow.scope.house),
            &p,
            source_absent,
            carried_after,
            money_after,
        )?;
        Some(ConfirmedAuctionListing {
            scope: flow.scope.observation(),
            id,
            item: flow.candidate.item,
            source_guid: EntityId(flow.candidate.guid),
            count: flow.candidate.count,
            bid: terms.bid,
            buyout: terms.buyout,
            deposit: terms.deposit,
        })
    }
    fn quarantine(&mut self) {
        *self = Self::Quarantined;
    }
}
#[test]
fn actual_actor_binds_hello_and_emits_quote_once() {
    let scope = WriterScope {
        writer: 1,
        world: 2,
        owner: 3,
        auctioneer: 4,
    };
    let candidate = Candidate {
        guid: 9,
        item: 2589,
        count: 5,
        vendor_unit: 10,
        ordinary_surplus_tradable: true,
    };
    let mut a = Actor::Idle;
    assert_eq!(
        a.hello_written(scope, candidate, "Linen Cloth")
            .unwrap()
            .opcode,
        0x255
    );
    assert!(a.hello_written(scope, candidate, "Linen Cloth").is_none());
    let mut h = 4u64.to_le_bytes().to_vec();
    h.extend(1u32.to_le_bytes());
    h.push(1);
    assert!(
        a.hello_response(WriterScope { world: 8, ..scope }, &h)
            .is_none()
    );
    assert_eq!(a.hello_response(scope, &h).unwrap().opcode, 0x258);
    let mut row = vec![0; 148];
    for (o, n) in [
        (0, 7u32),
        (4, 2589),
        (100, 5),
        (120, 1000),
        (128, 1000),
        (132, 2000),
    ] {
        row[o..o + 4].copy_from_slice(&n.to_le_bytes());
    }
    row[112..120].copy_from_slice(&22u64.to_le_bytes());
    let mut market = 1u32.to_le_bytes().to_vec();
    market.extend(&row);
    market.extend(1u32.to_le_bytes());
    market.extend(300u32.to_le_bytes());
    assert!(
        a.quote_response(WriterScope { writer: 2, ..scope }, &market)
            .is_none()
    );
    assert_eq!(a.quote_response(scope, &market).unwrap().item, 2589);
    assert!(a.quote_response(scope, &market).is_none());
    assert_eq!(
        a.list_frame(
            scope,
            candidate,
            FeeProof {
                house: 1,
                deposit_multiplier_percent: 15,
                cut_percent: 5,
                min_deposit: 100
            },
            1000,
            500,
            5
        )
        .unwrap()
        .opcode,
        0x256
    );
    let mut ack = 99u32.to_le_bytes().to_vec();
    ack.extend([0; 8]);
    assert_eq!(a.sale_response(scope, &ack).unwrap().opcode, 0x259);
    assert!(a.sale_response(scope, &ack).is_none());
    row[0..4].copy_from_slice(&99u32.to_le_bytes());
    row[112..120].copy_from_slice(&3u64.to_le_bytes());
    market[4..152].copy_from_slice(&row);
    assert!(a.owned_receipt(scope, &market, true, 0, 901).is_none());
    assert_eq!(
        a.owned_receipt(scope, &market, true, 0, 900).unwrap().id,
        99
    );
    a.quarantine();
    assert!(a.hello_written(scope, candidate, "Linen Cloth").is_none());
}

#[derive(Debug)]
pub(super) struct AuctionActor {
    actor: Actor,
    source: Option<wow_domain::AuctionSurplusWork>,
    owner_page: Option<Vec<u8>>,
    owner_refresh_sent: bool,
    quote_observed_at_ms: Option<u64>,
}
impl Default for AuctionActor {
    fn default() -> Self {
        Self {
            actor: Actor::Idle,
            source: None,
            owner_page: None,
            owner_refresh_sent: false,
            quote_observed_at_ms: None,
        }
    }
}
impl AuctionActor {
    fn scope(
        writer: u64,
        world: u64,
        player: EntityId,
        work: &wow_domain::AuctionSurplusWork,
    ) -> WriterScope {
        WriterScope {
            writer,
            world,
            owner: player.0,
            auctioneer: work.auctioneer.0,
        }
    }
    fn candidate(work: &wow_domain::AuctionSurplusWork) -> Candidate {
        Candidate {
            guid: work.item_guid.0,
            item: work.item,
            count: work.count,
            vendor_unit: work.vendor_unit,
            ordinary_surplus_tradable: true,
        }
    }
    pub(super) fn start(
        &mut self,
        writer: u64,
        world: u64,
        player: EntityId,
        work: &wow_domain::AuctionSurplusWork,
    ) -> Option<ClientFrame> {
        if matches!(&self.actor, Actor::Flow(flow) if matches!(flow.phase,Phase::Quoted(_)))
            && self.source.as_ref().is_some_and(|prior| {
                prior.item_guid != work.item_guid
                    || prior.count != work.count
                    || prior.created_at != work.created_at
            })
        {
            self.actor = Actor::Idle;
            self.source = None;
            self.owner_page = None;
            self.owner_refresh_sent = false;
            self.quote_observed_at_ms = None;
        }
        let frame = self.actor.hello_written(
            Self::scope(writer, world, player, work),
            Self::candidate(work),
            &work.name,
        )?;
        self.source = Some(work.clone());
        Some(frame)
    }
    pub(super) fn source(&self) -> Option<&wow_domain::AuctionSurplusWork> {
        self.source.as_ref()
    }
    pub(super) fn inspect_hello(
        &mut self,
        writer: u64,
        world: u64,
        player: EntityId,
        body: &[u8],
    ) -> Option<ClientFrame> {
        let work = self.source.as_ref()?;
        let response = hello(body)?;
        if response.house != work.house {
            self.actor.quarantine();
            return None;
        }
        self.actor
            .hello_response(Self::scope(writer, world, player, work), body)
    }
    pub(super) fn quote(
        &mut self,
        writer: u64,
        world: u64,
        player: EntityId,
        body: &[u8],
    ) -> Option<AuctionInspection> {
        let work = self.source.as_ref()?;
        let mut view = self
            .actor
            .quote_response(Self::scope(writer, world, player, work), body)?;
        view.source_created_at = work.created_at;
        let now = wow_domain::time::Millis::wall_clock_now().0;
        view.observed_at_ms = now;
        self.quote_observed_at_ms = Some(now);
        Some(view)
    }
    pub(super) fn list(
        &mut self,
        writer: u64,
        world: u64,
        player: EntityId,
        work: &wow_domain::AuctionSurplusWork,
    ) -> Option<ClientFrame> {
        let prior = self.source.as_ref()?;
        let comparison = wow_domain::AuctionSurplusWork {
            wallet: work.wallet,
            carried_before: work.carried_before,
            ..prior.clone()
        };
        if &comparison != work {
            return None;
        }
        let now = wow_domain::time::Millis::wall_clock_now().0;
        let elapsed =
            u32::try_from(now.checked_sub(self.quote_observed_at_ms?)?).unwrap_or(u32::MAX);
        let Actor::Flow(flow) = &mut self.actor else {
            return None;
        };
        let Phase::Quoted(page) = &mut flow.phase else {
            return None;
        };
        for row in &mut page.rows {
            row.expires_ms = row.expires_ms.saturating_sub(elapsed)
        }
        self.quote_observed_at_ms = Some(now);
        let frame = self.actor.list_frame(
            Self::scope(writer, world, player, work),
            Self::candidate(work),
            FeeProof {
                house: work.house,
                deposit_multiplier_percent: work.deposit_percent,
                cut_percent: work.cut_percent,
                min_deposit: work.minimum_deposit,
            },
            work.wallet,
            work.reserve,
            work.carried_before,
        )?;
        self.source = Some(work.clone());
        Some(frame)
    }
    pub(super) fn listed(
        &mut self,
        writer: u64,
        world: u64,
        player: EntityId,
        body: &[u8],
    ) -> Option<ClientFrame> {
        let work = self.source.as_ref()?;
        self.actor
            .sale_response(Self::scope(writer, world, player, work), body)
    }
    pub(super) fn owner_page(&mut self, body: &[u8]) {
        if matches!(&self.actor,Actor::Flow(flow) if matches!(flow.phase,Phase::Listing{id:Some(_),..}))
        {
            self.owner_page = Some(body.to_vec());
        }
    }
    pub(super) fn reconcile(
        &mut self,
        writer: u64,
        world: u64,
        player: EntityId,
        absent: bool,
        carried: u32,
        money: u64,
    ) -> Option<ConfirmedAuctionListing> {
        let work = self.source.as_ref()?;
        let page = self.owner_page.as_ref()?;
        let receipt = self.actor.owned_receipt(
            Self::scope(writer, world, player, work),
            page,
            absent,
            carried,
            money,
        )?;
        self.actor = Actor::Idle;
        self.source = None;
        self.owner_page = None;
        self.owner_refresh_sent = false;
        Some(receipt)
    }
    /// The search worker may not have indexed a newly listed auction when
    /// its first owner result arrives. One read-only refresh is justified by
    /// changed exact physical evidence, never by elapsed retry time.
    pub(super) fn refresh_owned_after_physical_evidence(
        &mut self,
        writer: u64,
        world: u64,
        player: EntityId,
        absent: bool,
        carried: u32,
        money: u64,
    ) -> Option<ClientFrame> {
        if self.owner_refresh_sent || !absent {
            return None;
        }
        let work = self.source.as_ref()?;
        let Actor::Flow(flow) = &self.actor else {
            return None;
        };
        if flow.scope != Self::scope(writer, world, player, work).bind(flow.scope.house) {
            return None;
        }
        let Phase::Listing {
            id: Some(id),
            terms,
            before_count,
            before_money,
        } = flow.phase
        else {
            return None;
        };
        let earlier = page(self.owner_page.as_ref()?)?;
        if earlier.rows.iter().any(|row| row.id == id)
            || before_count.checked_sub(carried) != Some(work.count)
            || before_money.checked_sub(money) != Some(terms.deposit.into())
        {
            return None;
        }
        self.owner_refresh_sent = true;
        self.owner_page = None;
        let mut request = work.auctioneer.0.to_le_bytes().to_vec();
        request.extend(0u32.to_le_bytes());
        Some(ClientFrame {
            opcode: 0x259,
            body: request,
        })
    }
    pub(super) fn rejected(
        &mut self,
        writer: u64,
        world: u64,
        player: EntityId,
        source_unchanged: bool,
        carried: u32,
        money: u64,
    ) -> Option<wow_state::inventory::RejectedAuctionListing> {
        if !source_unchanged {
            return None;
        }
        let work = self.source.as_ref()?;
        let Actor::Flow(flow) = &self.actor else {
            return None;
        };
        let Phase::Deferred(error) = flow.phase else {
            return None;
        };
        if flow.scope != Self::scope(writer, world, player, work).bind(flow.scope.house)
            || work.wallet != money
            || work.carried_before != carried
        {
            return None;
        }
        let evidence = wow_state::inventory::RejectedAuctionListing {
            scope: flow.scope.observation(),
            item: work.item,
            source_guid: work.item_guid,
            count: work.count,
            wallet: work.wallet,
            error,
        };
        self.actor = Actor::Idle;
        self.source = None;
        self.owner_page = None;
        self.owner_refresh_sent = false;
        Some(evidence)
    }
    pub(super) fn quarantine(&mut self) {
        self.actor.quarantine();
    }
}

#[test]
fn headless_facade_refreshes_owner_list_only_on_exact_physical_evidence_and_releases_confirmed_sale()
 {
    let work = wow_domain::AuctionSurplusWork {
        auctioneer: EntityId(4),
        item_guid: EntityId(9),
        item: 2589,
        count: 5,
        slot: 23,
        created_at: 1,
        name: "Linen Cloth".into(),
        vendor_unit: 10,
        realm: "Test".into(),
        house: 1,
        deposit_percent: 15,
        cut_percent: 5,
        minimum_deposit: 100,
        wallet: 1000,
        reserve: 500,
        carried_before: 5,
    };
    let mut actor = AuctionActor::default();
    assert_eq!(actor.start(1, 2, EntityId(3), &work).unwrap().opcode, 0x255);
    let mut hello = 4u64.to_le_bytes().to_vec();
    hello.extend(1u32.to_le_bytes());
    hello.push(1);
    assert_eq!(
        actor
            .inspect_hello(1, 2, EntityId(3), &hello)
            .unwrap()
            .opcode,
        0x258
    );
    let mut row = vec![0; 148];
    for (o, n) in [
        (0, 7u32),
        (4, 2589),
        (100, 5),
        (120, 1000),
        (128, 1000),
        (132, 2000),
    ] {
        row[o..o + 4].copy_from_slice(&n.to_le_bytes());
    }
    row[112..120].copy_from_slice(&22u64.to_le_bytes());
    let mut market = 1u32.to_le_bytes().to_vec();
    market.extend(&row);
    market.extend(1u32.to_le_bytes());
    market.extend(300u32.to_le_bytes());
    assert!(actor.quote(1, 2, EntityId(3), &market).is_some());
    assert!(actor.list(1, 3, EntityId(3), &work).is_none());
    assert_eq!(actor.list(1, 2, EntityId(3), &work).unwrap().opcode, 0x256);
    assert!(actor.list(1, 2, EntityId(3), &work).is_none());
    let mut ack = 99u32.to_le_bytes().to_vec();
    ack.extend([0; 8]);
    assert_eq!(actor.listed(1, 2, EntityId(3), &ack).unwrap().opcode, 0x259);
    let empty = [0; 12];
    actor.owner_page(&empty);
    assert!(
        actor
            .refresh_owned_after_physical_evidence(1, 2, EntityId(3), false, 0, 900)
            .is_none()
    );
    assert!(
        actor
            .refresh_owned_after_physical_evidence(1, 2, EntityId(3), true, 0, 901)
            .is_none()
    );
    assert_eq!(
        actor
            .refresh_owned_after_physical_evidence(1, 2, EntityId(3), true, 0, 900)
            .unwrap()
            .opcode,
        0x259
    );
    assert!(
        actor
            .refresh_owned_after_physical_evidence(1, 2, EntityId(3), true, 0, 900)
            .is_none()
    );
    row[0..4].copy_from_slice(&99u32.to_le_bytes());
    row[112..120].copy_from_slice(&3u64.to_le_bytes());
    market[4..152].copy_from_slice(&row);
    actor.owner_page(&market);
    assert_eq!(
        actor.reconcile(1, 2, EntityId(3), true, 0, 900).unwrap().id,
        99
    );
    let next = wow_domain::AuctionSurplusWork {
        item_guid: EntityId(10),
        wallet: 900,
        ..work
    };
    assert_eq!(actor.start(1, 2, EntityId(3), &next).unwrap().opcode, 0x255);
}
