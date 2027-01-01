//! Offline entrance catalog. Every direction is advisory until the current
//! route worker revalidates the executable ground segment.
use super::*;
use crate::{
    detour::{SurfaceIdentity, SurfaceKind},
    environment::{EnvironmentTables, LocalEnvironment},
    terrain::{AssetIdentity, asset_identity, grid_coordinate},
    vmap::{WmoArea, WmoPlacementIdentity},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Component, PathBuf},
};

const CATALOG_VERSION: u32 = 2;
const MAX_CATALOG_BYTES: u64 = 8 * 1024 * 1024;
const MAX_SITES: usize = 32;
const MAX_ENTRANCES: usize = 4096;
const CATALOG_FILE: &str = "entrance-catalog.json";

#[derive(Clone, Debug)]
pub struct EntranceSurveySite {
    pub map: u32,
    pub grid: [u32; 2],
    pub model: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CatalogAsset {
    relative: PathBuf,
    identity: AssetIdentity,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EntranceCatalog {
    version: u32,
    sites: Vec<EntranceSite>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct EntranceSite {
    map: u32,
    grid: [u32; 2],
    model: String,
    assets: Vec<CatalogAsset>,
    candidates: Vec<EntranceCandidate>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct EntranceCandidate {
    placement: WmoPlacementIdentity,
    boundary: [Vec3; 2],
    sides: [Vec3; 2], // Outdoor, Indoor. Neither side is semantic arrival.
    areas: [WmoArea; 2],
    surfaces: Option<[SurfaceIdentity; 2]>,
    reciprocal_portal: Option<[Vec3; 2]>,
    agent: Option<[f32; 4]>,
    // Index 0 is outdoor -> indoor; index 1 the reverse. Absence is unknown.
    directional_steps: [Option<Vec<Vec3>>; 2],
    directional_status: [String; 2],
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct EntranceHint {
    sides: [Vec3; 2],
    boundary: [Vec3; 2],
    site: usize,
    candidate: usize,
    direction: usize,
    origin: WorldPosition,
    goal: Vec3,
}
impl EntranceHint {
    pub fn entry_point(self) -> Vec3 {
        self.sides[0]
    }

    #[cfg(test)]
    pub(super) fn crossed_by(self, path: &[WorldPosition]) -> bool {
        crosses_exact_ground_portal(path, self.boundary)
    }
}
fn agent_profile(agent: crate::vmap::GroundAgent) -> [f32; 4] {
    [agent.radius, agent.height, agent.climb, agent.slope_degrees]
}

impl EntranceCatalog {
    pub fn candidate_count(&self) -> usize {
        self.sites.iter().map(|site| site.candidates.len()).sum()
    }
    pub fn verified_direction_count(&self) -> usize {
        self.sites
            .iter()
            .flat_map(|site| &site.candidates)
            .flat_map(|candidate| &candidate.directional_steps)
            .filter(|proof| proof.is_some())
            .count()
    }
    pub fn write_new(&self, path: &Path) -> anyhow::Result<()> {
        let file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(path)?;
        serde_json::to_writer_pretty(file, self)?;
        Ok(())
    }
    fn read(root: &Path) -> Option<Self> {
        let path = root.join(CATALOG_FILE);
        if std::fs::metadata(&path).ok()?.len() > MAX_CATALOG_BYTES {
            return None;
        }
        let catalog: Self = serde_json::from_reader(std::fs::File::open(&path).ok()?).ok()?;
        (catalog.version == CATALOG_VERSION
            && catalog.sites.len() <= MAX_SITES
            && catalog.candidate_count() <= MAX_ENTRANCES)
            .then_some(catalog)
    }
}

impl EntranceSite {
    fn current(&self, root: &Path) -> bool {
        !self.assets.is_empty()
            && self.assets.iter().all(|asset| {
                !asset.relative.as_os_str().is_empty()
                    && asset
                        .relative
                        .components()
                        .all(|component| matches!(component, Component::Normal(_)))
                    && asset_identity(&root.join(&asset.relative)) == Some(asset.identity)
            })
    }
}

fn world(map: u32, point: Vec3) -> WorldPosition {
    WorldPosition {
        map,
        point,
        orientation: 0.,
    }
}

impl MovementController {
    pub(super) fn load_entrance_catalog(&mut self) {
        let Some(root) = self.terrain.maps_dir().parent() else {
            return;
        };
        if self.vmaps_dir != root.join("vmaps")
            || self
                .navigation
                .as_ref()
                .is_none_or(|nav| nav.mmaps_dir() != root.join("mmaps"))
        {
            return;
        }
        self.entrance_catalog = EntranceCatalog::read(root).map(Arc::new);
    }

    /// Test or inspect the loaded site's asset evidence without selecting a route.
    /// A current catalog alone is never movement or directional crossing authority.
    pub fn entrance_site_current(&self, map: u32, grid: [u32; 2], model: &str) -> bool {
        self.terrain.maps_dir().parent().is_some_and(|root| {
            self.entrance_catalog.as_ref().is_some_and(|catalog| {
                catalog.sites.iter().any(|site| {
                    site.map == map
                        && site.grid == grid
                        && site.model == model
                        && site.current(root)
                })
            })
        })
    }

    /// Explicit offline operation. Use the same parsed assets and exact
    /// positive ground executor, not a separate geometry implementation.
    pub fn generate_entrance_catalog(
        &self,
        sites: &[EntranceSurveySite],
        tables: &EnvironmentTables,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> anyhow::Result<EntranceCatalog> {
        anyhow::ensure!(sites.len() <= MAX_SITES, "too many entrance survey sites");
        let nav = self
            .navigation
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing navigation data"))?;
        let root = self
            .terrain
            .maps_dir()
            .parent()
            .ok_or_else(|| anyhow::anyhow!("no data root"))?;
        let mut catalog = EntranceCatalog {
            version: CATALOG_VERSION,
            sites: Vec::new(),
        };
        for site in sites {
            if cancelled() {
                anyhow::bail!("entrance survey cancelled");
            }
            let [x, y] = site.grid;
            let source_paths = [
                root.join(format!("mmaps/{:03}.mmap", site.map)),
                root.join(format!("mmaps/{:03}{x:02}{y:02}.mmtile", site.map)),
                root.join(format!("maps/{:03}{x:02}{y:02}.map", site.map)),
                root.join("dbc/AreaTable.dbc"),
                root.join("dbc/WMOAreaTable.dbc"),
            ];
            let mut assets = source_paths
                .iter()
                .filter_map(|path| asset_identity(path).map(|id| (path.clone(), id)))
                .collect::<BTreeMap<_, _>>();
            let sources_complete = assets.len() == source_paths.len();
            let seams = {
                let mut floors = lock_recover(&self.floors);
                floors.begin_catalog_assets();
                floors.entrance_seams(
                    &self.vmaps_dir,
                    site.map,
                    site.grid,
                    &site.model,
                    tables,
                    cancelled,
                )
            };
            let mut candidates = Vec::new();
            for seam in seams {
                if cancelled() {
                    break;
                }
                if candidates.len() >= MAX_ENTRANCES {
                    break;
                }
                let mut candidate = EntranceCandidate {
                    placement: seam.placement,
                    boundary: seam.boundary,
                    sides: seam.sides,
                    areas: seam.areas,
                    surfaces: None,
                    reciprocal_portal: None,
                    agent: None,
                    directional_steps: [None, None],
                    directional_status: [
                        "unmatched_ground_surfaces".into(),
                        "unmatched_ground_surfaces".into(),
                    ],
                };
                let points = candidate.sides.map(|p| [p.x, p.y, p.z]);
                let surfaces = nav.route_surfaces(site.map, &points);
                if let [Some(a), Some(b)] = surfaces.as_slice()
                    && a.kind == SurfaceKind::Ground
                    && b.kind == SurfaceKind::Ground
                    && let Some(portal) =
                        nav.adjacent_ground_surfaces(site.map, points, [a.identity, b.identity])
                {
                    candidate.surfaces = Some([a.identity, b.identity]);
                    candidate.reciprocal_portal = portal;
                    candidate.agent = nav.ground_agent(site.map, &points).map(agent_profile);
                    if candidate.agent.is_none() {
                        candidates.push(candidate);
                        continue;
                    }
                    for direction in 0..2 {
                        match self.prove_entrance_direction(
                            site.map,
                            &candidate,
                            direction,
                            tables,
                            &mut assets,
                            cancelled,
                        ) {
                            Ok(path) => {
                                candidate.directional_steps[direction] = Some(path);
                                candidate.directional_status[direction] =
                                    "verified_clear_crossing".into();
                            }
                            Err(reason) => candidate.directional_status[direction] = reason,
                        }
                    }
                }
                candidates.push(candidate);
            }
            assets.extend(lock_recover(&self.floors).finish_catalog_assets());
            if cancelled() {
                anyhow::bail!("entrance survey cancelled");
            }
            // The shared MMAP graph relation above is on the exact site tile.
            // Record map parameters and all supporting static data used.
            if !sources_complete {
                for candidate in &mut candidates {
                    candidate.directional_steps = [None, None];
                    candidate.directional_status =
                        ["source_asset_missing".into(), "source_asset_missing".into()];
                }
            }
            let stamps = assets
                .into_iter()
                .map(|(path, identity)| {
                    let relative = path.strip_prefix(root).ok()?.to_path_buf();
                    Some(CatalogAsset { relative, identity })
                })
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| anyhow::anyhow!("catalog source outside configured data root"))?;
            let mut entry = EntranceSite {
                map: site.map,
                grid: site.grid,
                model: site.model.clone(),
                assets: stamps,
                candidates,
            };
            if !entry.current(root) {
                for candidate in &mut entry.candidates {
                    candidate.directional_steps = [None, None];
                }
            }
            catalog.sites.push(entry);
        }
        Ok(catalog)
    }

    // The generic outdoor classifier also protects outdoor-only abilities
    // against competing terrain. For a catalog seam, use exact local WMO
    // group contact independently; do not promote this to an outdoor claim.
    fn entrance_group_contact(
        &self,
        pose: WorldPosition,
        placement: &WmoPlacementIdentity,
        area: WmoArea,
        assets: &mut BTreeMap<PathBuf, AssetIdentity>,
    ) -> Result<(), String> {
        let evidence = self
            .floors
            .try_lock()
            .ok()
            .and_then(|mut floors| floors.area_floor(&self.vmaps_dir, pose.map, pose.point))
            .ok_or("wmo_contact_unavailable")?;
        let (height, current) = evidence.contact.ok_or("wmo_contact_missing")?;
        if current != area
            || evidence.placement.as_ref() != Some(placement)
            || (height - pose.point.z).abs() > crate::vmap::FLOOR_MATCH_YARDS
        {
            return Err(format!(
                "wmo_contact_mismatch observed={current:?} height={height} placement_match={}",
                evidence.placement.as_ref() == Some(placement)
            ));
        }
        assets.extend(evidence.assets);
        Ok(())
    }

    fn prove_entrance_direction(
        &self,
        map: u32,
        candidate: &EntranceCandidate,
        direction: usize,
        tables: &EnvironmentTables,
        assets: &mut BTreeMap<PathBuf, AssetIdentity>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Vec<Vec3>, String> {
        let surfaces = candidate.surfaces.ok_or("unmatched_surfaces")?;
        let from = world(map, candidate.sides[direction]);
        let target = candidate.sides[1 - direction];
        let labels = [LocalEnvironment::Outdoor, LocalEnvironment::Indoor];
        if tables.wmo(candidate.areas[direction]) != labels[direction]
            || tables.wmo(candidate.areas[1 - direction]) != labels[1 - direction]
        {
            return Err("group_label_mismatch".into());
        }
        self.entrance_group_contact(
            from,
            &candidate.placement,
            candidate.areas[direction],
            assets,
        )
        .map_err(|reason| format!("origin:{reason}"))?;
        let probe = self.isolated_probe(0.5);
        let plan = probe
            .plan_route_cancellable(from, target, cancelled)
            .map_err(|e| format!("route:{e:?}"))?;
        if let Some(reason) = plan.integrity_issue() {
            return Err(format!("route_integrity:{reason}"));
        }
        if plan
            .measurements(from)
            .ok_or("measurement")?
            .planned_polyline
            .three_d_yards
            > 6.
        {
            return Err("route_too_long".into());
        }
        probe.install_route(plan, from.point);
        let revision = probe.installed_route_revision().ok_or("no_revision")?;
        let mut pose = from;
        let mut path = vec![pose];
        let mut walked = 0.;
        for _ in 0..16 {
            if cancelled() {
                return Err("cancelled".into());
            }
            if path.len() > 1
                && (pose.point.x - target.x).hypot(pose.point.y - target.y) <= 0.15
                && (pose.point.z - target.z).abs() <= crate::vmap::FLOOR_MATCH_YARDS
            {
                probe
                    .entrance_group_contact(
                        pose,
                        &candidate.placement,
                        candidate.areas[1 - direction],
                        assets,
                    )
                    .map_err(|reason| format!("destination:{reason}"))?;
                if probe.ground_surface_identity(pose) != Some(surfaces[1 - direction]) {
                    return Err("destination_surface_mismatch".into());
                }
                if !crosses_exact_ground_portal(&path, candidate.boundary) {
                    return Err("missing_boundary_crossing".into());
                }
                let root = self.terrain.maps_dir().parent().ok_or("data_root")?;
                for point in &path {
                    let x = grid_coordinate(point.point.x).map_err(|_| "grid")? as u32;
                    let y = grid_coordinate(point.point.y).map_err(|_| "grid")? as u32;
                    for path in [
                        root.join(format!("mmaps/{map:03}{x:02}{y:02}.mmtile")),
                        root.join(format!("maps/{map:03}{x:02}{y:02}.map")),
                    ] {
                        assets
                            .entry(path.clone())
                            .or_insert(asset_identity(&path).ok_or("missing_asset")?);
                    }
                }
                return Ok(path.into_iter().map(|pose| pose.point).collect());
            }
            let step = probe
                .next_step_with_3d_arrival(pose, target, 0.1, LocomotionMode::Ground, true)
                .map_err(|e| {
                    format!(
                        "checked_step:{e:?} pose={:?} evidence={:?}",
                        pose.point,
                        probe.geometry_snapshot()
                    )
                })?
                .ok_or("mesh_arrival_without_crossing")?;
            if probe.installed_route_revision() != Some(revision) {
                return Err("route_replanned".into());
            }
            if !probe.positively_checked_ground_step(pose, step.next)
                || !lock_recover(&probe.geometry)
                    .as_ref()
                    .is_some_and(|evidence| {
                        evidence.static_clearance == Some(StaticClearance::Clear)
                    })
            {
                return Err(format!(
                    "leg_not_positive pose={:?} to={:?} evidence={:?}",
                    pose.point,
                    step.next,
                    probe.geometry_snapshot()
                ));
            }
            let distance = pose.point.distance(step.next);
            if !distance.is_finite() || distance <= 0.001 || distance > 0.501 {
                return Err(format!("step_length:{distance}"));
            }
            walked += distance;
            if walked > 6. {
                return Err("walked_limit".into());
            }
            pose.point = step.next;
            path.push(pose);
        }
        Err("step_budget".into())
    }

    fn entrance_context(
        &self,
        pose: WorldPosition,
        tables: &EnvironmentTables,
    ) -> (LocalEnvironment, Option<WmoPlacementIdentity>) {
        let general = self.local_environment(pose, tables);
        if general.environment != LocalEnvironment::Unknown
            && general.is_fresh(Instant::now(), pose)
        {
            return (general.environment, general.placement);
        }
        // Only entrance guidance may use exact group evidence when the
        // generic outdoors classification deliberately remains Unknown.
        let group = self
            .floors
            .try_lock()
            .ok()
            .and_then(|mut floors| floors.area_floor(&self.vmaps_dir, pose.map, pose.point));
        if let Some(group) = group
            && let Some((height, area)) = group.contact
            && (height - pose.point.z).abs() <= crate::vmap::FLOOR_MATCH_YARDS
            && group.placement.is_some()
        {
            return (tables.wmo(area), group.placement);
        }
        (LocalEnvironment::Unknown, None)
    }

    /// Advisory entrances for the exact placed WMO of an indoor endpoint.
    /// Both direction proof and current assets are required; unknown returns
    /// no suggestion, never an exclusion of ordinary ground planning.
    pub fn entrance_hints(
        &self,
        current: WorldPosition,
        goal: Vec3,
        acceptable_range: f32,
        tables: &EnvironmentTables,
        retained: Option<&PlannedRoute>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Vec<EntranceHint> {
        let Some(catalog) = &self.entrance_catalog else {
            return Vec::new();
        };
        let Some(root) = self.terrain.maps_dir().parent() else {
            return Vec::new();
        };
        let Some(nav) = self.navigation.as_ref() else {
            return Vec::new();
        };
        if cancelled() {
            return Vec::new();
        }
        let (from_label, from_placement) = self.entrance_context(current, tables);
        let (to_label, to_placement) = self.entrance_context(world(current.map, goal), tables);
        let (placement, direction) = match (from_label, to_label) {
            (LocalEnvironment::Outdoor, LocalEnvironment::Indoor) => (to_placement, 0),
            (LocalEnvironment::Indoor, LocalEnvironment::Outdoor) => (from_placement, 1),
            _ => return Vec::new(),
        };
        let Some(placement) = placement else {
            return Vec::new();
        };
        let mut hints = Vec::new();
        for (site_index, site) in catalog.sites.iter().enumerate() {
            if cancelled() {
                return Vec::new();
            }
            if site.map != current.map
                || !site
                    .candidates
                    .iter()
                    .any(|candidate| candidate.placement == placement)
                || !site.current(root)
            {
                continue;
            }
            for (candidate_index, candidate) in site.candidates.iter().enumerate() {
                let Some(proof) = candidate.directional_steps[direction].as_ref() else {
                    continue;
                };
                let Some(surfaces) = candidate.surfaces else {
                    continue;
                };
                if candidate.placement != placement
                    || proof.len() < 2
                    || proof.len() > 17
                    || proof.iter().any(|point| !point.is_finite())
                    || !proof
                        .windows(2)
                        .all(|pair| pair[0].distance(pair[1]) <= 0.501)
                {
                    continue;
                }
                let points = candidate.sides.map(|point| [point.x, point.y, point.z]);
                let actual_surfaces = nav.route_surfaces(current.map, &points);
                if candidate.agent.is_none()
                    || nav.ground_agent(current.map, &points).map(agent_profile) != candidate.agent
                    || actual_surfaces.len() != surfaces.len()
                    || !actual_surfaces
                        .iter()
                        .zip(surfaces)
                        .all(|(actual, expected)| {
                            actual.is_some_and(|actual| {
                                actual.identity == expected && actual.kind == SurfaceKind::Ground
                            })
                        })
                {
                    continue;
                }
                let sides = [candidate.sides[direction], candidate.sides[1 - direction]];
                if sides.iter().any(|point| !point.is_finite()) {
                    continue;
                }
                hints.push(EntranceHint {
                    sides,
                    boundary: candidate.boundary,
                    site: site_index,
                    candidate: candidate_index,
                    direction,
                    origin: current,
                    goal,
                });
            }
        }
        hints.sort_by(|a, b| {
            (current.point.distance(a.sides[0]) + a.sides[1].distance(goal))
                .total_cmp(&(current.point.distance(b.sides[0]) + b.sides[1].distance(goal)))
        });
        hints.truncate(4);
        let points = hints.iter().map(|hint| hint.sides[1]).collect::<Vec<_>>();
        let ranked = self.rank_goal_openings(
            current,
            goal,
            acceptable_range,
            retained,
            &points,
            cancelled,
        );
        ranked
            .into_iter()
            .filter(|entry| entry.connection != crate::detour::GoalConnection::ProvenDisconnected)
            .filter_map(|entry| {
                hints
                    .iter()
                    .find(|hint| hint.sides[1] == entry.point)
                    .copied()
            })
            .collect()
    }

    /// Anchor a quest entrance to the actual observed giver, not just the
    /// projected NPC-front approach. A valid same-floor approach remains the
    /// route goal; the giver is only an advisory classification reference.
    pub fn entrance_hints_for_giver(
        &self,
        current: WorldPosition,
        goal: Vec3,
        acceptable_range: f32,
        giver: (WorldPosition, f32),
        tables: &EnvironmentTables,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Vec<EntranceHint> {
        let (giver, interaction_range) = giver;
        let approach = world(current.map, goal);
        if giver.map != current.map
            || !giver.point.is_finite()
            || !goal.is_finite()
            || !acceptable_range.is_finite()
            || acceptable_range < 0.
            || !interaction_range.is_finite()
            || goal.distance(giver.point) + acceptable_range > interaction_range
            || cancelled()
        {
            return Vec::new();
        }
        let (giver_label, giver_placement) = self.entrance_context(giver, tables);
        let (goal_label, goal_placement) = self.entrance_context(approach, tables);
        if giver_label == LocalEnvironment::Unknown
            || giver_label != goal_label
            || (giver_label == LocalEnvironment::Indoor
                && (giver_placement.is_none() || giver_placement != goal_placement))
        {
            return Vec::new();
        }
        let Some(nav) = self.navigation.as_ref() else {
            return Vec::new();
        };
        let points = [giver.point, goal].map(|p| [p.x, p.y, p.z]);
        let (Some(giver_surface), Some(goal_surface)) = (
            self.ground_surface_identity(giver),
            self.ground_surface_identity(approach),
        ) else {
            return Vec::new();
        };
        if nav
            .adjacent_ground_surfaces(current.map, points, [giver_surface, goal_surface])
            .is_none()
        {
            return Vec::new();
        }
        // Existing entrance planner still independently proves the current
        // placement, directional portal, floor, agent, and candidate path.
        self.entrance_hints(current, goal, acceptable_range, tables, None, cancelled)
    }
    fn entrance_hints_for_request(
        &self,
        request: GroundStaticJoinRequest,
        giver: Option<(WorldPosition, f32)>,
        tables: &EnvironmentTables,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Vec<EntranceHint> {
        if let Some(giver) = giver {
            self.entrance_hints_for_giver(
                request.current,
                request.destination,
                request.acceptable_range,
                giver,
                tables,
                stop,
            )
        } else {
            self.entrance_hints(
                request.current,
                request.destination,
                request.acceptable_range,
                tables,
                None,
                stop,
            )
        }
    }

    // Current strict proof of the same passage from the supplied prospective
    // contact. The result is only advisory for the candidate that gets there.
    fn checked_entrance_crossing(
        &self,
        request: GroundStaticJoinRequest,
        previous: EntranceHint,
        giver: Option<(WorldPosition, f32)>,
        tables: &EnvironmentTables,
        stop: &(dyn Fn() -> bool + Sync),
        allow_step: &impl Fn(WorldPosition, Vec3) -> bool,
    ) -> bool {
        let Some(hint) = self
            .entrance_hints_for_request(request, giver, tables, stop)
            .into_iter()
            .find(|h| {
                h.site == previous.site
                    && h.candidate == previous.candidate
                    && h.direction == previous.direction
            })
        else {
            return false;
        };
        let Some(root) = self.terrain.maps_dir().parent() else {
            return false;
        };
        let Some(site) = self
            .entrance_catalog
            .as_ref()
            .and_then(|c| c.sites.get(hint.site))
            .filter(|s| s.current(root))
        else {
            return false;
        };
        let Some(candidate) = site.candidates.get(hint.candidate) else {
            return false;
        };
        let Ok(plan) = self.plan_entrance_hint(request.current, request.destination, hint, stop)
        else {
            return false;
        };
        let Some(proof) = self.checked_ground_horizon(&plan, request, stop, allow_step) else {
            return false;
        };
        let path = proof
            .segment
            .points()
            .iter()
            .copied()
            .map(|point| WorldPosition {
                point,
                ..request.current
            })
            .collect::<Vec<_>>();
        let (label, placement) = self.entrance_context(proof.endpoint, tables);
        let expected = [LocalEnvironment::Indoor, LocalEnvironment::Outdoor][hint.direction];
        path.first()
            .is_some_and(|p| p.point == request.current.point)
            && crosses_exact_ground_portal(&path, hint.boundary)
            && label == expected
            && (label != LocalEnvironment::Indoor
                || placement.as_ref() == Some(&candidate.placement))
            && self.ground_surface_identity(proof.endpoint).is_some()
            && proof.captured_assets_current()
            && site.current(root)
            && !stop()
    }

    /// Semantic recovery is already authorized by its actual typed witness.
    /// The entrance is a different local geometric objective: derive a new
    /// zero-positive witness from that exact current contact, then search
    /// aligned to the entrance, not the distant NPC chord. This does not
    /// change the movement goal or install prospective onward geometry.
    #[allow(clippy::too_many_arguments)]
    pub fn plan_current_entrance_separation_preference(
        &self,
        semantic_witness: GroundSeparationWitness,
        request: GroundStaticJoinRequest,
        giver: Option<(WorldPosition, f32)>,
        tables: &EnvironmentTables,
        stop: &(dyn Fn() -> bool + Sync),
        allow_step: impl Fn(WorldPosition, Vec3) -> bool,
        prefer_step: impl Fn(&PlannedRoute, Vec3) -> bool,
    ) -> Result<Option<(Vec3, PlannedRoute)>, NavigationError> {
        if !self.revalidate_separation_witness(
            semantic_witness,
            request.context,
            request.current,
            request.destination,
            stop,
        ) {
            return Ok(None);
        }
        let root = self
            .terrain
            .maps_dir()
            .parent()
            .ok_or(NavigationError::MissingNavigationData)?;
        for hint in self.entrance_hints_for_request(request, giver, tables, stop) {
            if stop() {
                return Ok(None);
            }
            let Some(site) = self
                .entrance_catalog
                .as_ref()
                .and_then(|c| c.sites.get(hint.site))
                .filter(|s| s.current(root))
            else {
                continue;
            };
            let Some(candidate) = site.candidates.get(hint.candidate) else {
                continue;
            };
            let Some(entry_surface) = candidate
                .surfaces
                .and_then(|surfaces| surfaces.get(hint.direction).copied())
            else {
                continue;
            };
            if self.ground_surface_identity(request.current) != Some(entry_surface) {
                continue;
            }
            let entry = hint.entry_point();
            let approach = GroundStaticJoinRequest {
                destination: entry,
                acceptable_range: 0.1,
                ..request
            };
            let Ok(raw) = self.plan_route_cancellable(request.current, entry, stop) else {
                continue;
            };
            let mut diagnostic = GroundHorizonDiagnostic::default();
            if self
                .checked_ground_horizon_observed(&raw, approach, stop, &allow_step, &mut diagnostic)
                .is_some()
                || diagnostic.checked_steps != 0
                || diagnostic.positive_arc_yards != 0.
            {
                continue;
            }
            let Some(witness) = diagnostic.separation else {
                continue;
            };
            // One independently witnessed aligned search. If it cannot
            // prove a preferred Clear alternative, the caller retains
            // mandatory legacy escape; don't multiply optional searches.
            return self.plan_entrance_separation_preference(
                witness,
                request,
                entry,
                giver,
                tables,
                stop,
                &allow_step,
                &prefer_step,
            );
        }
        // No matching entry witness: preserve the previous semantic
        // preference attempt and mandatory caller fallback.
        self.plan_entrance_separation_preference(
            semantic_witness,
            request,
            request.destination,
            giver,
            tables,
            stop,
            allow_step,
            prefer_step,
        )
    }

    /// Reuse exact, current separating evidence only to prefer an ordinary
    /// Clear recovery step that has a separately checked continuation across
    /// the same current WMO passage. The future continuation is advisory;
    /// return the existing single recovery plan, never install its suffix.
    #[allow(clippy::too_many_arguments)]
    pub fn plan_entrance_separation_preference(
        &self,
        witness: GroundSeparationWitness,
        request: GroundStaticJoinRequest,
        recovery_goal: Vec3,
        giver: Option<(WorldPosition, f32)>,
        tables: &EnvironmentTables,
        stop: &(dyn Fn() -> bool + Sync),
        allow_step: impl Fn(WorldPosition, Vec3) -> bool,
        prefer_step: impl Fn(&PlannedRoute, Vec3) -> bool,
    ) -> Result<Option<(Vec3, PlannedRoute)>, NavigationError> {
        if stop()
            || !request.use_3d_arrival
            || !witness.matches(request.context, request.current, recovery_goal)
        {
            return Ok(None);
        }
        let Some(root) = self.terrain.maps_dir().parent() else {
            return Ok(None);
        };
        let hints = self.entrance_hints_for_request(request, giver, tables, stop);
        for hint in hints {
            if recovery_goal != request.destination && hint.entry_point() != recovery_goal {
                continue;
            }
            if stop() {
                break;
            }
            let Some(site) = self
                .entrance_catalog
                .as_ref()
                .and_then(|catalog| catalog.sites.get(hint.site))
                .filter(|site| site.current(root))
            else {
                continue;
            };
            let Some(candidate) = site.candidates.get(hint.candidate) else {
                continue;
            };
            let Some(surfaces) = candidate.surfaces else {
                continue;
            };
            let Some(&entry_surface) = surfaces.get(hint.direction) else {
                continue;
            };
            if self.ground_surface_identity(request.current) != Some(entry_surface) {
                continue;
            }
            // The same exact local contact must still be on the original
            // WMO side; otherwise an unrelated separating escape must not
            // be promoted to doorway preference.
            let (start_label, start_placement) = self.entrance_context(request.current, tables);
            let labels = [LocalEnvironment::Outdoor, LocalEnvironment::Indoor];
            if start_label != labels[hint.direction]
                || start_placement.as_ref() != Some(&candidate.placement)
            {
                continue;
            }
            let result = self.plan_separation_recovery(
                witness,
                request.context,
                request.current,
                recovery_goal,
                stop,
                |plan, next| {
                    if stop()
                        || !prefer_step(plan, next)
                        || !allow_step(request.current, next)
                        || plan.integrity_issue().is_some()
                    {
                        return false;
                    }
                    // The ranked recovery executor uses this same 0.7 yd
                    // probe and arrival range. Require Clear, not just the
                    // existing legal Separating result.
                    let probe = self.isolated_probe(0.7);
                    probe.install_route(plan.clone(), request.current.point);
                    let revision = probe.installed_route_revision();
                    let Ok(Some(step)) = probe.next_step(
                        request.current,
                        plan.destination,
                        0.05,
                        LocomotionMode::Ground,
                    ) else {
                        return false;
                    };
                    if step.next != next
                        || probe.installed_route_revision() != revision
                        || !probe.strictly_clear_ground_step(request.current, next)
                    {
                        return false;
                    }
                    let mut next_pose = request.current;
                    next_pose.point = next;
                    let dx = next.x - request.current.point.x;
                    let dy = next.y - request.current.point.y;
                    if dx.hypot(dy) > 0.01 {
                        next_pose.orientation = dy.atan2(dx);
                    }
                    let (next_label, next_placement) = self.entrance_context(next_pose, tables);
                    if self.ground_surface_identity(next_pose) != Some(entry_surface)
                        || next_label != start_label
                        || next_placement.as_ref() != start_placement.as_ref()
                    {
                        return false;
                    }
                    self.checked_entrance_crossing(
                        GroundStaticJoinRequest {
                            current: next_pose,
                            ..request
                        },
                        hint,
                        giver,
                        tables,
                        stop,
                        &allow_step,
                    ) && probe.strictly_clear_ground_step(request.current, next)
                        && site.current(root)
                },
            )?;
            if result.is_some() {
                return Ok(result);
            }
        }
        Ok(None)
    }

    /// A projected start can land one mesh cell behind the observed feet.
    /// Only after a physical obstruction, try the existing contact fractions on the next
    /// portal from the occupied cell. The graph nominates the contacts;
    /// measured support, clearance and risk still authorize every step.
    pub(super) fn checked_portal_leg(
        &self,
        hint: &PlannedRoute,
        request: GroundStaticJoinRequest,
        stop: &(dyn Fn() -> bool + Sync),
        allowed: &impl Fn(WorldPosition, Vec3) -> bool,
    ) -> Option<CheckedGroundHorizon> {
        let mut diagnostic = GroundHorizonDiagnostic::default();
        if let Some(proof) =
            self.checked_ground_horizon_observed(hint, request, stop, allowed, &mut diagnostic)
        {
            return Some(proof);
        }
        if stop()
            || diagnostic.observed_negative?.key.kind != GroundKnownNegativeKind::StaticBlocked
        {
            return None;
        }
        let current = request.current;
        let nav = self.navigation.as_ref()?;
        let [corridor] = hint.directed_corridor()? else {
            return None;
        };
        let [projected, exit, ..] = corridor.edges.as_slice() else {
            return None;
        };
        let samples = [[current.point.x, current.point.y, current.point.z]];
        let from = nav
            .route_surfaces_cancellable(current.map, &samples, stop)
            .ok()?
            .pop()??;
        if !corridor.assets_current()
            || current.point != corridor.requested_origin
            || current.map != corridor.map
            || corridor.requested_goal != request.destination
            || projected.to != exit.from
            || projected.from.identity == from.identity
            || !exit.from.matches_checked(from)
            || exit.to.identity == from.identity
            || !nav.contained_in_ground_footprint(current.map, from, &[current.point])
        {
            return None;
        }
        let boundary = exit.boundary?;
        let [a, b] = boundary;
        for fraction in PORTAL_CONTACT_FRACTIONS {
            let vertex = Vec3::new(
                a.x + (b.x - a.x) * fraction,
                a.y + (b.y - a.y) * fraction,
                a.z + (b.z - a.z) * fraction,
            );
            if stop() {
                return None;
            }
            let Some(agent) = nav.ground_agent(
                current.map,
                &[current.point, vertex].map(|p| [p.x, p.y, p.z]),
            ) else {
                continue;
            };
            let Ok(contact) = self.resolve_ground_z(
                WorldPosition {
                    point: vertex,
                    ..current
                },
                GroundZMode::PhysicalSupport(agent),
                stop,
            ) else {
                continue;
            };
            let points = vec![current.point, contact.point, request.destination];
            let xyz = points.iter().map(|p| [p.x, p.y, p.z]).collect::<Vec<_>>();
            let Ok(surfaces) = nav.route_surfaces_cancellable(current.map, &xyz, stop) else {
                continue;
            };
            let Ok(candidate) = planned_route(current.map, request.destination, points, surfaces)
            else {
                continue;
            };
            let mut alternative = GroundHorizonDiagnostic::default();
            let Some(proof) = self.checked_ground_horizon_observed(
                &candidate,
                request,
                stop,
                allowed,
                &mut alternative,
            ) else {
                if alternative.step_reason == Some("step_risk") {
                    return None;
                }
                continue;
            };
            let pts = proof.segment.points();
            let Some(to) = proof
                .segment
                .checked_segment_surfaces()
                .and_then(|s| *s.last()?)
            else {
                continue;
            };
            if exit.to.matches_checked(to)
                && let Some(i) = pts.windows(2).position(|w| {
                    crosses_exact_ground_portal(
                        &[
                            WorldPosition {
                                point: w[0],
                                ..current
                            },
                            WorldPosition {
                                point: w[1],
                                ..current
                            },
                        ],
                        boundary,
                    )
                })
                && i + 2 < pts.len()
                && nav.supported_portal_chord(current.map, [from, to], [pts[i], pts[i + 1]])
                && nav.contained_in_ground_footprint(current.map, from, &pts[..=i])
                && nav.contained_in_ground_footprint(current.map, to, &pts[i + 1..])
                && proof.captured_assets_current()
                && corridor.assets_current()
                && !stop()
            {
                return Some(proof);
            }
        }
        None
    }

    // Propose a connected approach only when the entire catalogued directional
    // contact sequence has a fresh strict replay. Local movement is still
    // submitted and reconciled one checked horizon at a time.
    #[allow(clippy::too_many_arguments)]
    fn plan_connected_portal_approach(
        &self,
        request: GroundStaticJoinRequest,
        hint: EntranceHint,
        site: &EntranceSite,
        candidate: &EntranceCandidate,
        tables: &EnvironmentTables,
        stop: &(dyn Fn() -> bool + Sync),
        allow_step: &impl Fn(WorldPosition, Vec3) -> bool,
        allow_route: &impl Fn(&PlannedRoute) -> bool,
        reverses: &impl Fn(&PlannedRoute) -> bool,
    ) -> Option<PlannedRoute> {
        const MAX_EXPANDED: usize = 48;
        const MAX_NODES: usize = 192;
        let entry = hint.entry_point();
        let initial = request.current;
        if stop() || initial.point.distance(entry) > 20. {
            return None;
        }
        let root = self.terrain.maps_dir().parent()?;
        let nav = self.navigation.as_ref()?;
        let contacts = candidate
            .directional_steps
            .get(hint.direction)?
            .as_deref()?;
        let exit = *contacts.last()?;
        if contacts.first() != Some(&entry) || contacts.len() < 2 {
            return None;
        }
        let from_label = [LocalEnvironment::Outdoor, LocalEnvironment::Indoor][hint.direction];
        let to_label = [LocalEnvironment::Indoor, LocalEnvironment::Outdoor][hint.direction];
        let join = |prior: Option<&PlannedRoute>, mut leg: PlannedRoute| -> Option<PlannedRoute> {
            leg.destination = request.destination;
            leg.corridor = None;
            leg.independent_legs = None;
            leg.pending_suffix = None;
            leg.replan_at_end = true;
            leg.exact_connector_terminal = true;
            leg.connector_prefix_len = leg.points.len();
            let combined = match prior {
                None => leg,
                Some(p) => append_local_connector_leg(p, leg)?,
            };
            (combined.integrity_issue().is_none()
                && !reverses(&combined)
                && allow_route(&combined)
                && combined.points.windows(3).all(|w| {
                    let (a, b) = (w[1].x - w[0].x, w[1].y - w[0].y);
                    let (x, y) = (w[2].x - w[1].x, w[2].y - w[1].y);
                    a * x + b * y >= -0.65 * a.hypot(b) * x.hypot(y)
                }))
            .then_some(combined)
        };
        let strict_crossing = |current: WorldPosition| -> Option<PlannedRoute> {
            let mut points = vec![current.point];
            for &p in contacts {
                if points.last() != Some(&p) {
                    points.push(p);
                }
            }
            let xyz = points.iter().map(|p| [p.x, p.y, p.z]).collect::<Vec<_>>();
            let surfaces = nav
                .route_surfaces_cancellable(current.map, &xyz, stop)
                .ok()?;
            if surfaces
                .iter()
                .any(|s| s.is_none_or(|s| s.kind != SurfaceKind::Ground))
            {
                return None;
            }
            let mut plan =
                planned_route(current.map, request.destination, points, surfaces).ok()?;
            plan.connector_prefix_len = plan.points.len();
            plan.exact_connector_terminal = true;
            plan.replan_at_end = true;
            let proof = self.checked_ground_horizon(
                &plan,
                GroundStaticJoinRequest { current, ..request },
                stop,
                allow_step,
            )?;
            let mut actual = proof.segment.points().iter();
            if !contacts
                .iter()
                .all(|c| actual.any(|p| checked_horizon_contact_matches(*p, *c)))
                || !checked_horizon_contact_matches(proof.endpoint.point, exit)
                || !proof.captured_assets_current()
            {
                return None;
            }
            let path = proof
                .segment
                .points()
                .iter()
                .map(|&p| world(current.map, p))
                .collect::<Vec<_>>();
            let (label, placement) = self.entrance_context(proof.endpoint, tables);
            if !crosses_exact_ground_portal(&path, hint.boundary)
                || label != to_label
                || (label == LocalEnvironment::Indoor
                    && placement.as_ref() != Some(&candidate.placement))
                || self.ground_surface_identity(proof.endpoint)
                    != Some(candidate.surfaces?[1 - hint.direction])
                || !site.current(root)
                || stop()
            {
                return None;
            }
            Some(proof.segment)
        };
        struct Node {
            pose: WorldPosition,
            chain: Option<PlannedRoute>,
            cost: f32,
        }
        let mut open = vec![Node {
            pose: initial,
            chain: None,
            cost: 0.,
        }];
        let mut seen = vec![(initial.point, self.ground_surface_identity(initial))];
        for _ in 0..MAX_EXPANDED {
            if stop() {
                return None;
            }
            let index = open
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| {
                    let score = |n: &Node| n.pose.point.distance(entry) + 0.08 * n.cost;
                    score(a).total_cmp(&score(b))
                })?
                .0;
            let node = open.swap_remove(index);
            if node.pose.point.distance(entry) < 9.
                && let Some(crossing) = strict_crossing(node.pose)
                && let Some(complete) = join(node.chain.as_ref(), crossing)
            {
                return Some(complete);
            }
            let heading = (entry.y - node.pose.point.y).atan2(entry.x - node.pose.point.x);
            for reach in [6., 3.] {
                for angle in [
                    0_f32, 30., -30., 60., -60., 90., -90., 120., -120., 150., -150., 180.,
                ] {
                    if stop() {
                        return None;
                    }
                    if seen.len() >= MAX_NODES {
                        break;
                    }
                    let (y, x) = (heading + angle.to_radians()).sin_cos();
                    let point = Vec3::new(
                        node.pose.point.x + x * reach,
                        node.pose.point.y + y * reach,
                        node.pose.point.z,
                    );
                    let Ok(via) = self.project_grounded_waypoint_until(
                        WorldPosition { point, ..node.pose },
                        stop,
                    ) else {
                        continue;
                    };
                    let Ok(raw) = self.plan_route_cancellable(node.pose, via.point, stop) else {
                        continue;
                    };
                    let leg_request = GroundStaticJoinRequest {
                        current: node.pose,
                        destination: via.point,
                        acceptable_range: 0.1,
                        ..request
                    };
                    let Some(proof) = self.checked_portal_leg(&raw, leg_request, stop, allow_step)
                    else {
                        continue;
                    };
                    let next = proof.endpoint;
                    let Some(surface) = proof
                        .segment
                        .checked_segment_surfaces()
                        .and_then(|s| *s.last()?)
                        .filter(|s| s.kind == SurfaceKind::Ground)
                        .map(|s| s.identity)
                    else {
                        continue;
                    };
                    if next.point.distance(initial.point) > 20.
                        || seen
                            .iter()
                            .any(|(p, s)| *s == Some(surface) && p.distance(next.point) < 1.)
                        || !proof.captured_assets_current()
                        || self.entrance_context(next, tables).0 != from_label
                    {
                        continue;
                    }
                    let Some(chain) = join(node.chain.as_ref(), proof.segment) else {
                        continue;
                    };
                    seen.push((next.point, Some(surface)));
                    open.push(Node {
                        pose: next,
                        chain: Some(chain),
                        cost: node.cost + node.pose.point.distance(next.point),
                    });
                }
            }
        }
        None
    }

    /// Propose a finite checked approach toward a current verified passage,
    /// keeping the caller's real objective and authority. No unsupported
    /// segment or predicted continuation is installed. This is only a
    /// fallback after an ordinary/full-passage candidate was rejected.
    #[allow(clippy::too_many_arguments)]
    pub fn plan_checked_entrance_prefix(
        &self,
        request: GroundStaticJoinRequest,
        hint: EntranceHint,
        giver: Option<(WorldPosition, f32)>,
        tables: &EnvironmentTables,
        stop: &(dyn Fn() -> bool + Sync),
        allow_step: impl Fn(WorldPosition, Vec3) -> bool,
        allow_route: impl Fn(&PlannedRoute) -> bool,
        reverses: impl Fn(&PlannedRoute) -> bool,
    ) -> Option<PlannedRoute> {
        if stop()
            || !request.use_3d_arrival
            || hint.origin != request.current
            || hint.goal != request.destination
        {
            return None;
        }
        let root = self.terrain.maps_dir().parent()?;
        let site = self.entrance_catalog.as_ref()?.sites.get(hint.site)?;
        let candidate = site.candidates.get(hint.candidate)?;
        let surfaces = candidate.surfaces?;
        let entry_surface = *surfaces.get(hint.direction)?;
        if site.map != request.current.map
            || !site.current(root)
            || candidate.directional_steps[hint.direction].is_none()
            || hint.sides
                != [
                    candidate.sides[hint.direction],
                    candidate.sides[1 - hint.direction],
                ]
        {
            return None;
        }
        let expected = [LocalEnvironment::Outdoor, LocalEnvironment::Indoor][hint.direction];
        let start_environment = self.local_environment(request.current, tables);
        if !start_environment.is_fresh(Instant::now(), request.current)
            || start_environment.environment != expected
        {
            return None;
        }
        let entry = hint.entry_point();
        let approach = GroundStaticJoinRequest {
            destination: entry,
            acceptable_range: 0.1,
            ..request
        };
        let raw = self
            .plan_route_cancellable(request.current, entry, stop)
            .ok()?;
        let independent_continuation = |endpoint: WorldPosition, prefix: &PlannedRoute| {
            if stop() {
                return false;
            }
            let environment = self.local_environment(endpoint, tables);
            if !environment.is_fresh(Instant::now(), endpoint)
                || environment.environment != expected
                || self.ground_surface_identity(endpoint).is_none()
            {
                return false;
            }
            // An entry prefix farther from the portal must have a second
            // independently positive strip. This is not crossing evidence.
            if self.ground_surface_identity(endpoint) != Some(entry_surface) {
                let onward = GroundStaticJoinRequest {
                    current: endpoint,
                    ..approach
                };
                return self
                    .plan_route_cancellable(endpoint, entry, stop)
                    .ok()
                    .and_then(|plan| self.checked_ground_horizon(&plan, onward, stop, &allow_step))
                    .is_some_and(|proof| {
                        proof.captured_assets_current()
                            && proof.endpoint.point.distance(entry) < endpoint.point.distance(entry)
                    });
            }
            let semantic = GroundStaticJoinRequest {
                current: endpoint,
                ..request
            };
            if self.checked_entrance_crossing(semantic, hint, giver, tables, stop, &allow_step) {
                return true;
            }
            // At the prospective exact entry floor, ordinary direct motion
            // may be a typed Separating witness. Prove a separate Clear
            // departure and onward crossing, but don't retain or issue it.
            let seam_request = GroundStaticJoinRequest {
                current: endpoint,
                ..approach
            };
            let Ok(plan) = self.plan_route_cancellable(endpoint, entry, stop) else {
                return false;
            };
            let mut diagnostic = GroundHorizonDiagnostic::default();
            if self
                .checked_ground_horizon_observed(
                    &plan,
                    seam_request,
                    stop,
                    &allow_step,
                    &mut diagnostic,
                )
                .is_some()
            {
                return false;
            }
            let Some(witness) = diagnostic.separation else {
                return false;
            };
            self.plan_entrance_separation_preference(
                witness,
                semantic,
                entry,
                giver,
                tables,
                stop,
                &allow_step,
                |_, next| !prefix.points().contains(&next),
            )
            .ok()
            .flatten()
            .is_some()
        };
        let from_horizon =
            |horizon: CheckedGroundHorizon| -> Option<(PlannedRoute, CheckedGroundHorizon)> {
                let endpoint = horizon.endpoint;
                if !horizon.captured_assets_current()
                    || endpoint.point == request.current.point
                    || endpoint.point.distance(entry) >= request.current.point.distance(entry)
                {
                    return None;
                }
                let mut prefix = horizon.segment;
                // The contact route's graph describes a different goal. Keep
                // only its actual checked geometry, not invalid suffix metadata.
                prefix.destination = request.destination;
                prefix.replan_at_end = true;
                prefix.exact_connector_terminal = true;
                prefix.connector_prefix_len = prefix.points.len();
                prefix.corridor = None;
                prefix.independent_legs = None;
                prefix.pending_suffix = None;
                if prefix.integrity_issue().is_some()
                    || !allow_route(&prefix)
                    || reverses(&prefix)
                    || !independent_continuation(endpoint, &prefix)
                    || !site.current(root)
                {
                    return None;
                }
                let verified = self.checked_ground_horizon(&prefix, request, stop, &allow_step)?;
                (verified.endpoint.point == endpoint.point
                    && verified.segment.requires_replan_at_end()
                    && verified.captured_assets_current()
                    && site.current(root))
                .then_some((prefix, verified))
            };
        let mut diagnostic = GroundHorizonDiagnostic::default();
        let direct = self.checked_ground_horizon_observed(
            &raw,
            approach,
            stop,
            &allow_step,
            &mut diagnostic,
        );
        let direct_blocked = direct.is_none();
        if let Some((prefix, _)) = direct.and_then(&from_horizon) {
            return Some(prefix);
        }
        // Existing connector search bounds admission calls; cache only
        // positive exact candidates from that bounded pass. Do not rerun
        // route search and onward proof on a selected candidate.
        let admitted =
            std::cell::RefCell::new(
                Vec::<(PlannedRoute, PlannedRoute, CheckedGroundHorizon)>::new(),
            );
        let admit = |plan: &PlannedRoute| {
            if let Some((_, _, proof)) = admitted
                .borrow()
                .iter()
                .find(|(old, _, _)| old.same_admission_candidate(plan))
            {
                return proof.captured_assets_current() && site.current(root) && !stop();
            }
            let Some((prefix, proof)) = self
                .checked_ground_horizon(plan, approach, stop, &allow_step)
                .and_then(&from_horizon)
            else {
                return false;
            };
            admitted.borrow_mut().push((plan.clone(), prefix, proof));
            true
        };
        let selected = |plan: &PlannedRoute| {
            admitted
                .borrow()
                .iter()
                .find(|(old, _, proof)| {
                    old.same_admission_candidate(plan)
                        && proof.captured_assets_current()
                        && site.current(root)
                        && !stop()
                })
                .map(|(_, prefix, _)| prefix.clone())
        };
        let (_, blocked) = self.preview_ground_bypass_candidate(&raw, approach, false, stop);
        if let Some(blocked) = blocked {
            // Keep the exact static-blocker prerequisite.
            if let Some(result) = self
                .plan_local_bypass_admitted(&blocked, stop, &allow_step, |_| true, admit)
                .ok()
                .flatten()
                && let Some(plan) = selected(&result.plan)
            {
                return Some(plan);
            }
            return self.plan_connected_portal_approach(
                request,
                hint,
                site,
                candidate,
                tables,
                stop,
                &allow_step,
                &allow_route,
                &reverses,
            );
        }
        // The permissive ordinary preview can accept a non-Clear step
        // even where the strict physical replay has an actual static blocker.
        // That is a search trigger only; it cannot authorize any step.
        if direct_blocked
            && diagnostic.step_geometry.as_ref().is_some_and(|e| {
                e["static_clearance"] == "blocked" && e["static_blocker"].is_string()
            })
        {
            return self.plan_connected_portal_approach(
                request,
                hint,
                site,
                candidate,
                tables,
                stop,
                &allow_step,
                &allow_route,
                &reverses,
            );
        }
        // Missing support is not a positive static collision. Only probe
        // the existing independently checked progress-connector mechanism.
        if direct_blocked
            && diagnostic.step_geometry.as_ref().is_some_and(|e| {
                e["assessment"] == "blocked"
                    && e["static_clearance"] == "unknown"
                    && e["static_blocker"].is_null()
            })
        {
            let plan = self.plan_progress_connector_with_history(
                approach,
                stop,
                &allow_step,
                admit,
                &reverses,
            )?;
            return selected(&plan);
        }
        None
    }

    pub fn plan_entrance_hint(
        &self,
        current: WorldPosition,
        goal: Vec3,
        hint: EntranceHint,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<PlannedRoute, NavigationError> {
        let root = self
            .terrain
            .maps_dir()
            .parent()
            .ok_or(NavigationError::MissingNavigationData)?;
        let site = self
            .entrance_catalog
            .as_ref()
            .and_then(|catalog| catalog.sites.get(hint.site))
            .filter(|site| site.map == current.map && site.current(root))
            .ok_or(NavigationError::MissingNavigationData)?;
        let candidate = site
            .candidates
            .get(hint.candidate)
            .ok_or(NavigationError::MissingNavigationData)?;
        if hint.origin != current
            || hint.goal != goal
            || hint.direction >= 2
            || candidate.directional_steps[hint.direction].is_none()
            || [
                candidate.sides[hint.direction],
                candidate.sides[1 - hint.direction],
            ] != hint.sides
        {
            return Err(NavigationError::RetryExhausted);
        }
        let plan = within_route_planning_budget(cancelled, |stop| {
            let projected = hint
                .sides
                .iter()
                .map(|&point| {
                    self.project_grounded_waypoint_until(WorldPosition { point, ..current }, stop)
                        .map(|pose| pose.point)
                })
                .collect::<Result<Vec<_>, _>>()?;
            self.plan_route_through_until(current, &projected, goal, stop, true)
        })?;
        let path = plan
            .points()
            .iter()
            .map(|&point| world(current.map, point))
            .collect::<Vec<_>>();
        if !crosses_exact_ground_portal(&path, hint.boundary) {
            return Err(NavigationError::RetryExhausted);
        }
        Ok(plan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires deployed assets and exact Durnan terminal pose"]
    fn terminal_checked_horizon_reaches_semantic_range_not_endpoint_range() {
        let root = PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let c = MovementController::new_with_mmaps_and_vmaps(
            TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap()
        .with_maximum_step(0.7);
        let current = world(0, Vec3::new(-6058.8003, 385.75867, 392.76242));
        let destination = Vec3::new(-6058.379, 385.14322, 393.05124);
        let request = GroundStaticJoinRequest {
            context: GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 1,
            },
            current,
            destination,
            maximum_step: 0.7,
            acceptable_range: 0.6,
            use_3d_arrival: true,
        };
        assert!(current.point.distance(destination) > 0.6);
        let raw = c
            .plan_route_cancellable(current, destination, &|| false)
            .unwrap();
        let checked = c
            .checked_ground_horizon(&raw, request, &|| false, |_, _| true)
            .unwrap();
        assert!(!checked.segment.requires_replan_at_end());
        assert!(checked.endpoint.point.distance(destination) <= 0.6);
        assert!(checked.endpoint.point.distance(destination) > 0.5);
        assert!(current.point.distance(checked.endpoint.point) < 0.6);
        c.install_route(checked.segment, current.point);
        let step = c
            .next_step_with_3d_arrival(current, destination, 0.6, LocomotionMode::Ground, true)
            .unwrap()
            .expect("outside actual semantic range: execute exact proof endpoint");
        assert_eq!(step.next, checked.endpoint.point);
        assert!(c.positively_checked_ground_step(current, step.next));
        assert_eq!(
            lock_recover(&c.geometry).as_ref().unwrap().static_clearance,
            Some(StaticClearance::Clear)
        );
        let at_end = WorldPosition {
            point: step.next,
            ..current
        };
        assert!(
            c.next_step_with_3d_arrival(at_end, destination, 0.6, LocomotionMode::Ground, true)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            c.next_step_with_3d_arrival(at_end, destination, 0.5, LocomotionMode::Ground, true),
            Err(NavigationError::RouteCursorMissing)
        );
    }

    #[test]
    #[ignore = "requires deployed assets and exact recorded zero-step origins"]
    fn recorded_durnan_separation_recovery_is_one_fresh_checked_step() {
        let root = PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let c = MovementController::new_with_mmaps_and_vmaps(
            TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap()
        .with_maximum_step(0.7);
        let destination = Vec3::new(-6058.379, 385.14322, 393.05124);
        for point in [
            Vec3::new(-6156.3125, 381.87698, 395.54242),
            Vec3::new(-6156.327, 384.7875, 395.54242),
        ] {
            let current = world(0, point);
            let context = GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 1,
            };
            let request = GroundStaticJoinRequest {
                context,
                current,
                destination,
                maximum_step: 0.7,
                acceptable_range: 0.6,
                use_3d_arrival: true,
            };
            let plan = c
                .plan_route_cancellable(current, destination, &|| false)
                .unwrap();
            let mut diagnostic = GroundHorizonDiagnostic::default();
            assert!(
                c.checked_ground_horizon_observed(
                    &plan,
                    request,
                    &|| false,
                    |_, _| true,
                    &mut diagnostic
                )
                .is_none()
            );
            let witness = diagnostic
                .separation
                .expect("exact zero-step Separating witness");
            assert_eq!(diagnostic.checked_steps, 0);
            assert!(witness.matches(context, current, destination));
            assert!(!witness.matches(
                GroundPreviewContext {
                    character: 2,
                    ..context
                },
                current,
                destination
            ));
            assert!(!witness.matches(
                context,
                WorldPosition {
                    point: Vec3::new(point.x + 0.25, point.y, point.z),
                    ..current
                },
                destination
            ));
            assert!(
                c.plan_separation_recovery(
                    witness,
                    context,
                    current,
                    destination,
                    &|| true,
                    |_, _| panic!("cancelled")
                )
                .unwrap()
                .is_none()
            );
            assert!(
                c.plan_separation_recovery(
                    witness,
                    context,
                    current,
                    destination,
                    &|| false,
                    |_, _| false
                )
                .unwrap()
                .is_none()
            );
            let (target, plan) = c
                .plan_separation_recovery(
                    witness,
                    context,
                    current,
                    destination,
                    &|| false,
                    |_, _| true,
                )
                .unwrap()
                .expect("fresh checked recovery");
            let probe = c.isolated_probe(0.7);
            probe.install_route(plan, point);
            let step = probe
                .next_step_with_3d_arrival(current, target, 0.05, LocomotionMode::Ground, true)
                .unwrap()
                .unwrap();
            assert!(probe.positively_checked_ground_step(current, step.next));
            assert!(step.next.distance(point) <= 0.701);
            assert!(step.next.distance(destination) > 0.6);
            eprintln!(
                "recorded separation {point:?} recovered toward {:?} geometry={:?}",
                step.next,
                probe.geometry_snapshot()
            );
        }
    }

    #[test]
    #[ignore = "requires deployed assets and exact offline traversal terminal positions"]
    fn recorded_internal_traversal_terminal_geometry() {
        let root = PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let c = MovementController::new_with_mmaps_and_vmaps(
            TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap()
        .with_maximum_step(0.7);
        let durnan = Vec3::new(-6058.379, 385.14322, 393.05124);
        let cave = Vec3::new(-6508.82, 300.758, 370.446);
        for (name, point, goal, range) in [
            (
                "durnan_road",
                Vec3::new(-6156.245, 383.1538, 395.54242),
                durnan,
                0.6,
            ),
            (
                "durnan_south",
                Vec3::new(-6128.255, 383.98257, 395.5434),
                durnan,
                0.6,
            ),
            (
                "durnan_upper",
                Vec3::new(-6084.7036, 387.49838, 395.54224),
                durnan,
                0.6,
            ),
            (
                "durnan_wall",
                Vec3::new(-6065.6045, 390.7747, 392.76257),
                durnan,
                0.6,
            ),
            (
                "cave_internal",
                Vec3::new(-6470.0537, 351.01093, 378.36942),
                cave,
                18.,
            ),
            (
                "cave_exterior",
                Vec3::new(-6471.993, 363.69327, 377.3817),
                cave,
                18.,
            ),
        ] {
            let start = world(0, point);
            let request = GroundStaticJoinRequest {
                context: GroundPreviewContext {
                    stamp: ValidityStamp::default(),
                    character: 1,
                },
                current: start,
                destination: goal,
                maximum_step: 0.7,
                acceptable_range: range,
                use_3d_arrival: true,
            };
            let plan = c.plan_route_cancellable(start, goal, &|| false).unwrap();
            let (preview, blocked) =
                c.preview_ground_bypass_candidate(&plan, request, false, &|| false);
            let mut diagnostic = GroundHorizonDiagnostic::default();
            let horizon = c.checked_ground_horizon_observed(
                &plan,
                request,
                &|| false,
                |_, _| true,
                &mut diagnostic,
            );
            eprintln!(
                "{name}: raw_identity={} horizon_diagnostic={diagnostic:?}",
                plan.rejection_identity()
            );
            if name == "durnan_upper" {
                let checked = horizon
                    .as_ref()
                    .expect("shorter exact trackable upper prefix");
                assert_eq!(diagnostic.shortened_from_steps, Some(14));
                assert_eq!(diagnostic.checked_steps, 8);
                assert!(checked.segment.requires_replan_at_end());
                assert_eq!(checked.segment.destination, goal);
                assert_eq!(
                    checked.full_hint_cost,
                    plan.measurements(start)
                        .unwrap()
                        .planned_polyline
                        .three_d_yards
                );
                let tail = checked
                    .continuation_hint
                    .as_ref()
                    .expect("retained raw suffix");
                let mut index = diagnostic.cursor_indices[diagnostic.checked_steps - 1].unwrap();
                if plan.points.get(index) == Some(&checked.endpoint.point) {
                    index += 1;
                }
                assert_eq!(tail.points[0], checked.endpoint.point);
                assert_eq!(tail.points[1..], plan.points[index..]);
                assert_eq!(tail.destination, goal);
                assert_eq!(tail.surfaces[1..], plan.surfaces[index..]);
            }
            if name == "durnan_wall" || name.starts_with("cave_") {
                assert!(
                    horizon.is_none(),
                    "zero-step blocked routes cannot be shortened"
                );
                assert_eq!(diagnostic.checked_steps, 0);
                assert_eq!(diagnostic.shortened_from_steps, None);
            }
            if horizon.is_none() {
                // Diagnostic only: keep the exact source route, and search
                // shorter subsets of its already positively checked chain.
                if let Some((segments, _, _, _)) = c.prove_static_join_prefix(
                    &plan,
                    request,
                    StaticJoinProofLimits {
                        allow_connector_end: true,
                        require_clear: true,
                        required: 1,
                        preferred: 14,
                        cancelled: &|| false,
                        optional_cutoff: &|_| false,
                    },
                    &|_, _| true,
                ) {
                    for length in (1..segments.len()).rev() {
                        let prefix = segments[..length].to_vec();
                        let Some(mut shorter) = c.checked_connector_segments(
                            start,
                            goal,
                            prefix.clone(),
                            &plan,
                            &|| false,
                        ) else {
                            continue;
                        };
                        shorter.connector_prefix_len = shorter.points.len();
                        shorter.replan_at_end = true;
                        if shorter.integrity_issue().is_some()
                            || !RouteCursor::tracks_connector(&shorter)
                        {
                            continue;
                        }
                        if c.prove_static_join_prefix(
                            &shorter,
                            request,
                            StaticJoinProofLimits {
                                allow_connector_end: true,
                                require_clear: true,
                                required: length,
                                preferred: length,
                                cancelled: &|| false,
                                optional_cutoff: &|_| false,
                            },
                            &|_, _| true,
                        )
                        .is_some_and(|(replay, _, _, _)| replay == prefix)
                        {
                            eprintln!(
                                "{name}: shorter exact replay steps={length} arc={} endpoint={:?}",
                                prefix
                                    .iter()
                                    .map(|(from, to)| from.point.distance(*to))
                                    .sum::<f32>(),
                                shorter.points.last()
                            );
                            break;
                        }
                    }
                }
            }
            let bypass = blocked.as_ref().map(|blocked| {
                c.plan_local_bypass(blocked, &|| false, |_, _| true, |_| true)
                    .map(|plan| plan.is_some())
            });
            eprintln!(
                "{name}: fresh preview={preview:?} fresh positive horizon={} exact retained blocker={} bypass={bypass:?}",
                horizon.is_some(),
                blocked.is_some()
            );
            let probe = c.isolated_probe(0.7);
            probe.install_route(plan, point);
            let mut pose = start;
            for _ in 0..20 {
                let next = probe.next_step_with_3d_arrival(
                    pose,
                    goal,
                    range,
                    LocomotionMode::Ground,
                    true,
                );
                let clear = lock_recover(&probe.geometry)
                    .as_ref()
                    .is_some_and(|e| e.static_clearance == Some(StaticClearance::Clear));
                if !clear || next.as_ref().is_err() {
                    eprintln!(
                        "{name}: preview={preview:?} horizon={} blocked={} pose={:?} next={next:?} geometry={:?}",
                        horizon.is_some(),
                        blocked.is_some(),
                        pose.point,
                        probe.geometry_snapshot()
                    );
                    break;
                }
                let Some(step) = next.unwrap() else {
                    break;
                };
                pose.point = step.next;
            }
        }
    }
}
