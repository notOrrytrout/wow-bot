use std::{collections::BTreeMap, sync::OnceLock};
use wow_infra::world_knowledge::{GatherNode, embedded_azerothcore_catalog};

pub fn normalized_name(value: &str) -> String {
    wow_domain::text::normalize_name(value)
}

#[derive(Default)]
struct StockNodes {
    names: BTreeMap<String, Vec<&'static GatherNode>>,
    entries: BTreeMap<u32, &'static GatherNode>,
}

fn stock_index() -> &'static StockNodes {
    static INDEX: OnceLock<StockNodes> = OnceLock::new();
    INDEX.get_or_init(|| {
        let mut index = StockNodes::default();
        for node in &embedded_azerothcore_catalog().world().gather_nodes {
            index
                .names
                .entry(normalized_name(&node.name))
                .or_default()
                .push(node);
            index.entries.insert(node.entry_id, node);
        }
        index
    })
}

/// Bind a user-facing resource's exact normalized name to stock entry IDs.
pub fn stock_nodes(resource: &str) -> &'static [&'static GatherNode] {
    stock_index()
        .names
        .get(&normalized_name(resource))
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

pub(super) fn stock_node(entry: u32) -> Option<&'static GatherNode> {
    stock_index().entries.get(&entry).copied()
}
