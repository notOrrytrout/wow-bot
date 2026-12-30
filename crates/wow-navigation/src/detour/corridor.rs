//! Advisory ordered corridor captured at the actual Detour route generation.
//! Never an executable path or evidence that an actor crossed a portal.
use super::format::*;
use super::graph::{loaded_polygon_center, portal_midpoint};
use super::*;
use crate::asset::MetadataIdentity as AssetIdentity;
use wow_domain::Vec3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectedCorridorSource {
    DirectSamples,
    OrderedGraph,
}

#[derive(Clone, Debug)]
pub(super) struct RouteBuildTrace {
    pub source: DirectedCorridorSource,
    pub nodes: Vec<PolygonRef>,
    pub crossings: Vec<Option<[DetourPoint; 2]>>,
    // Direct-search samples only, before final endpoint normalization. These
    // describe the source algorithm, not accepted movement or a checked seam.
    pub sample_brackets: Vec<Option<[DetourPoint; 2]>>,
}

impl RouteBuildTrace {
    pub fn direct(start: PolygonRef) -> Self {
        Self {
            source: DirectedCorridorSource::DirectSamples,
            nodes: vec![start],
            crossings: Vec::new(),
            sample_brackets: Vec::new(),
        }
    }

    pub fn graph(nodes: Vec<PolygonRef>, graph: &HashMap<PolygonRef, Vec<GraphEdge>>) -> Self {
        let crossings = nodes
            .windows(2)
            .map(|pair| {
                let mut matches = graph
                    .get(&pair[0])
                    .into_iter()
                    .flatten()
                    .filter(|edge| edge.to == pair[1]);
                let boundary = matches.next()?.portal;
                matches.next().is_none().then_some(boundary)
            })
            .collect();
        Self {
            source: DirectedCorridorSource::OrderedGraph,
            sample_brackets: vec![None; nodes.len().saturating_sub(1)],
            nodes,
            crossings,
        }
    }
}

/// Logical ground identity: never a local loaded-window tile index.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct DirectedCorridorSurface {
    pub identity: SurfaceIdentity,
    pub flags: u16,
    pub area: u8,
    pub agent: [f32; 4],
    asset: AssetIdentity,
}

impl DirectedCorridorSurface {
    pub(crate) fn diagnostic_route_reference(&self, height: f32) -> RouteSurface {
        RouteSurface {
            identity: self.identity,
            asset_identity: self.asset,
            height,
            kind: SurfaceKind::Ground,
            flags: self.flags,
            area: self.area,
        }
    }
    pub(crate) fn matches_checked(&self, surface: RouteSurface) -> bool {
        surface.kind == SurfaceKind::Ground
            && self.identity == surface.identity
            && self.flags == surface.flags
            && self.area == surface.area
            && self.asset == surface.asset_identity
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct DirectedCorridorEdge {
    pub from: DirectedCorridorSurface,
    pub to: DirectedCorridorSurface,
    pub boundary: Option<[Vec3; 2]>,
    pub source_sample_bracket: Option<[Vec3; 2]>,
    pub estimated_weighted_cost: Option<f32>,
}

/// Captured from the winning route builder before flattening its points.
/// Graph center/portal costs are advisory; the geometric path cost is a
/// distinct measurement. Neither makes any unchecked tail traversable.
#[derive(Clone, Debug)]
pub struct DirectedCorridor {
    pub source: DirectedCorridorSource,
    pub map: u32,
    pub requested_origin: Vec3,
    pub requested_goal: Vec3,
    pub projected_origin: Vec3,
    pub projected_goal: Vec3,
    pub start: DirectedCorridorSurface,
    pub goal: DirectedCorridorSurface,
    pub edges: Vec<DirectedCorridorEdge>,
    pub geometric_length: f32,
    pub geometric_weighted_cost: f32,
    pub graph_weighted_cost: Option<f32>,
    pub diagnostic_digest: u64,
    remaining_graph_cost: Vec<Option<f32>>,
    assets: crate::controller::VisionAssetEvidence,
}

impl DirectedCorridor {
    pub fn assets_current(&self) -> bool {
        self.assets.current()
    }

    /// Advisory weighted graph cost at an ordered occurrence. The graph
    /// measure is not checked remaining movement distance.
    pub fn remaining_graph_cost(&self, occurrence: usize) -> Option<f32> {
        self.remaining_graph_cost.get(occurrence).copied().flatten()
    }

    pub fn occurrence_summary(&self, occurrence: usize) -> serde_json::Value {
        serde_json::json!({"digest":self.diagnostic_digest,"occurrence":occurrence,
            "remaining_graph_cost_advisory":self.remaining_graph_cost(occurrence),
            "nearby_edges":self.edges.iter().enumerate().skip(occurrence.saturating_sub(1)).take(3).collect::<Vec<_>>()})
    }

    /// Bounded diagnostic. Full exact ordered edges stay in the route data.
    pub fn summary(&self) -> serde_json::Value {
        serde_json::json!({
            "source": self.source, "map": self.map,
            "requested_origin": self.requested_origin, "requested_goal": self.requested_goal,
            "projected_origin": self.projected_origin, "projected_goal": self.projected_goal,
            "start": self.start, "goal": self.goal, "edge_count": self.edges.len(),
            "ordered_logical_digest": self.diagnostic_digest,
            "first_edges": self.edges.iter().take(4).collect::<Vec<_>>(),
            "last_edges": self.edges.iter().rev().take(2).collect::<Vec<_>>(),
            "graph_weighted_cost_advisory": self.graph_weighted_cost,
            "geometric_length": self.geometric_length, "geometric_weighted_cost": self.geometric_weighted_cost,
            "asset_state": "captured_at_generation_not_revalidated",
            "actor_crossing_evidence": false,
        })
    }
}

// Fixed byte-order diagnostic identity, not a safety/equality authority.
fn logical_digest(
    start: &DirectedCorridorSurface,
    goal: &DirectedCorridorSurface,
    edges: &[DirectedCorridorEdge],
) -> u64 {
    struct Digest(u64);
    impl Digest {
        fn bytes(&mut self, bytes: &[u8]) {
            for byte in bytes {
                self.0 ^= u64::from(*byte);
                self.0 = self.0.wrapping_mul(1099511628211);
            }
        }
        fn surface(&mut self, s: &DirectedCorridorSurface) {
            self.bytes(&s.identity.map_id.to_le_bytes());
            for part in s.identity.tile {
                self.bytes(&part.to_le_bytes());
            }
            self.bytes(&(s.identity.polygon as u64).to_le_bytes());
            self.bytes(&s.flags.to_le_bytes());
            self.bytes(&[s.area]);
            for a in s.agent {
                self.bytes(&a.to_bits().to_le_bytes());
            }
            self.bytes(&s.asset.0.to_le_bytes());
            let (negative, duration) = match s.asset.1.duration_since(std::time::UNIX_EPOCH) {
                Ok(d) => (false, d),
                Err(e) => (true, e.duration()),
            };
            self.bytes(&[u8::from(negative)]);
            self.bytes(&duration.as_secs().to_le_bytes());
            self.bytes(&duration.subsec_nanos().to_le_bytes());
        }
    }
    let mut out = Digest(14695981039346656037);
    out.surface(start);
    out.surface(goal);
    out.bytes(&(edges.len() as u64).to_le_bytes());
    for e in edges {
        out.surface(&e.from);
        out.surface(&e.to);
        out.bytes(&[u8::from(e.boundary.is_some())]);
        if let Some(points) = e.boundary {
            for p in points {
                for x in [p.x, p.y, p.z] {
                    out.bytes(&x.to_bits().to_le_bytes());
                }
            }
        }
    }
    out.0
}

#[allow(clippy::too_many_arguments)]
pub(super) fn capture_corridor(
    trace: RouteBuildTrace,
    map: u32,
    tiles: &[DetourTile],
    identities: &[(String, u64, std::time::SystemTime)],
    directory: &Path,
    params: AssetIdentity,
    requested: [DetourPoint; 2],
    points: &[DetourPoint],
    stopped: &(dyn Fn() -> bool + Sync),
) -> Option<DirectedCorridor> {
    if stopped()
        || trace.nodes.is_empty()
        || trace.crossings.len() != trace.nodes.len() - 1
        || trace.sample_brackets.len() != trace.crossings.len()
        || identities.len() != tiles.len()
    {
        return None;
    }
    let surface = |node: PolygonRef| -> Option<DirectedCorridorSurface> {
        let tile = tiles.get(node.tile)?;
        let p = tile.polygons.get(node.polygon)?;
        let agent = crate::vmap::GroundAgent::from_header(&tile.header)?;
        if SurfaceKind::from_flags(p.flags) != SurfaceKind::Ground {
            return None;
        }
        let (_, size, changed) = identities.get(node.tile)?;
        Some(DirectedCorridorSurface {
            identity: SurfaceIdentity {
                map_id: map,
                tile: [tile.header.x, tile.header.y, tile.header.layer],
                polygon: node.polygon,
            },
            flags: p.flags,
            area: p.area,
            agent: [agent.radius, agent.height, agent.slope_degrees, agent.climb],
            asset: (*size, *changed),
        })
    };
    let start = surface(*trace.nodes.first()?)?;
    let goal = surface(*trace.nodes.last()?)?;
    let mut edges = Vec::with_capacity(trace.crossings.len());
    let mut graph_cost = Some(0.);
    for ((pair, boundary), bracket) in trace
        .nodes
        .windows(2)
        .zip(trace.crossings)
        .zip(trace.sample_brackets)
    {
        if stopped() {
            return None;
        }
        let from = surface(pair[0])?;
        let to = surface(pair[1])?;
        let cost = boundary.and_then(|portal| {
            let a = loaded_polygon_center(tiles, pair[0]).ok()?.world_point();
            let b = loaded_polygon_center(tiles, pair[1]).ok()?.world_point();
            let mid = portal_midpoint(portal).world_point();
            let cost = crate::route::GroundCost::segment(a, mid)
                + crate::route::GroundCost::segment(mid, b);
            cost.is_finite().then_some(cost)
        });
        graph_cost = graph_cost.zip(cost).map(|(a, b)| a + b);
        edges.push(DirectedCorridorEdge {
            from,
            to,
            boundary: boundary.map(|p| p.map(DetourPoint::world_point)),
            source_sample_bracket: bracket.map(|p| p.map(DetourPoint::world_point)),
            estimated_weighted_cost: cost,
        });
    }
    let assets = crate::controller::VisionAssetEvidence::from_exact_assets(
        std::iter::once((directory.join(format!("{map:03}.mmap")), params)).chain(
            identities
                .iter()
                .map(|(name, size, changed)| (directory.join(name), (*size, *changed))),
        ),
    )?;
    let cost = crate::route::GroundCost::measure(points, DetourPoint::world_point);
    let diagnostic_digest = logical_digest(&start, &goal, &edges);
    let mut remaining_graph_cost = vec![None; edges.len() + 1];
    remaining_graph_cost[edges.len()] = Some(0.0);
    for i in (0..edges.len()).rev() {
        remaining_graph_cost[i] = remaining_graph_cost[i + 1]
            .zip(edges[i].estimated_weighted_cost)
            .map(|(a, b)| a + b)
            .filter(|v| v.is_finite());
    }
    Some(DirectedCorridor {
        source: trace.source,
        map,
        requested_origin: requested[0].world_point(),
        requested_goal: requested[1].world_point(),
        projected_origin: points.first()?.world_point(),
        projected_goal: points.last()?.world_point(),
        start,
        goal,
        edges,
        geometric_length: cost.length(),
        geometric_weighted_cost: cost.weighted(),
        graph_weighted_cost: graph_cost.filter(|v| v.is_finite()),
        diagnostic_digest,
        remaining_graph_cost,
        assets,
    })
}
