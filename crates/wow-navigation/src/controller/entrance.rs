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
                return Err("deadline".into());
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
        let plan = within_route_planning_budget(cancelled, Instant::now(), |stop| {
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
                c.plan_local_bypass(
                    blocked,
                    Instant::now() + Duration::from_secs(3),
                    &|| false,
                    |_, _| true,
                    |_| true,
                )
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
