//! Maps the observed active talent tab's stock glyph-property IDs to their spell IDs.
use serde::Deserialize;
use std::{collections::BTreeMap, sync::OnceLock};
use wow_state::Snapshot;

#[derive(Clone, Debug, Deserialize)]
struct GlyphCatalog {
    glyphs: Vec<GlyphDefinition>,
}
#[derive(Clone, Copy, Debug, Deserialize)]
struct GlyphDefinition {
    property_id: u16,
    spell_id: u32,
}
static GLYPHS: OnceLock<BTreeMap<u16, u32>> = OnceLock::new();

fn glyph_catalog() -> &'static BTreeMap<u16, u32> {
    GLYPHS.get_or_init(|| {
        let catalog: GlyphCatalog =
            serde_json::from_str(include_str!("../data/glyph-properties.json"))
                .expect("embedded glyph catalog must parse");
        catalog
            .glyphs
            .into_iter()
            .map(|glyph| (glyph.property_id, glyph.spell_id))
            .collect()
    })
}

/// None means either the active glyph set or one of its properties is unknown.
pub(crate) fn has_active_spell(snapshot: &Snapshot, spell: u32) -> Option<bool> {
    let mut has_spell = false;
    for property in snapshot
        .state
        .capabilities
        .active_glyph_properties
        .as_ref()?
    {
        has_spell |= *glyph_catalog().get(property)? == spell;
    }
    Some(has_spell)
}
