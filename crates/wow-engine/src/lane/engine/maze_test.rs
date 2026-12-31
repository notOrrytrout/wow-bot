// Isolated tests only. Synthetic, fully parsed MMAP/VMAP fixtures and actual
// movement-owner lifecycle. No quest selection, injected route or server claim.
use super::*;
use std::{collections::HashMap, fs, path::PathBuf};

// Bound test-fixture reconstruction only; not a production planning deadline.
const FIXTURE_RECONSTRUCTION_GUARD: Duration = Duration::from_secs(12);

struct Maze {
    root: PathBuf,
    cells: Vec<(i32, i32)>,
    elevations: Vec<[f32; 4]>,
    walls: Vec<([f32; 2], [f32; 2])>,
    start: WorldPosition,
    goal: WorldPosition,
    prewarm_real_vision: bool,
}
impl Drop for Maze {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
fn u32b(b: &mut Vec<u8>, v: u32) {
    b.extend(v.to_le_bytes());
}
fn u16b(b: &mut Vec<u8>, v: u16) {
    b.extend(v.to_le_bytes());
}
fn f32b(b: &mut Vec<u8>, v: f32) {
    b.extend(v.to_le_bytes());
}
const X: f32 = 10.;
const Y: f32 = -60.;
const CELL: f32 = 4.;
fn center(c: (i32, i32)) -> Vec3 {
    Vec3::new(
        X + (c.0 as f32 + 0.5) * CELL,
        Y + (c.1 as f32 + 0.5) * CELL,
        0.,
    )
}
fn place(p: Vec3) -> WorldPosition {
    WorldPosition {
        map: 0,
        point: p,
        orientation: 0.,
    }
}
fn cell_vertices((cx, cy): (i32, i32), heights: &[f32; 4]) -> [[f32; 3]; 4] {
    let x = X + cx as f32 * CELL;
    let y = Y + cy as f32 * CELL;
    [
        [x, y, heights[0]],
        [x + CELL, y, heights[1]],
        [x + CELL, y + CELL, heights[2]],
        [x, y + CELL, heights[3]],
    ]
}

fn write_fixture_model(
    root: &std::path::Path,
    name: &str,
    quads: impl ExactSizeIterator<Item = [[f32; 3]; 4]>,
) {
    let quad_count = quads.len();
    let mut model = b"VMAP_4.8WMOD".to_vec();
    model.extend([0; 8]);
    model.extend(b"GMOD");
    u32b(&mut model, 1);
    model.extend([0; 32]);
    model.extend(b"VERT");
    u32b(&mut model, 0);
    u32b(&mut model, (quad_count * 4) as u32);
    for quad in quads {
        for [x, y, z] in quad {
            for v in [-x, -y, z] {
                f32b(&mut model, v);
            }
        }
    }
    model.extend(b"TRIM");
    u32b(&mut model, 0);
    u32b(&mut model, (quad_count * 2) as u32);
    for i in 0..quad_count {
        for j in [0, 1, 2, 0, 2, 3] {
            u32b(&mut model, (i * 4 + j) as u32);
        }
    }
    model.extend(b"MBIH");
    model.extend([0; 32]);
    model.extend(b"LIQU");
    u32b(&mut model, 0);
    fs::write(root.join(format!("vmaps/{name}.vmo")), model).unwrap();
}

fn push_fixture_placement(tile: &mut Vec<u8>, name: &str, flags: u32, min_z: f32, max_z: f32) {
    let org = 32.0_f32 * 533.3333;
    u32b(tile, flags);
    tile.extend([0; 6]);
    for v in [org, org, 0., 0., 0., 0., 1.] {
        f32b(tile, v);
    }
    for v in [
        org - (X + 49.),
        org - (Y + 17.),
        min_z,
        org - (X - 1.),
        org - (Y - 1.),
        max_z,
    ] {
        f32b(tile, v);
    }
    u32b(tile, name.len() as u32);
    tile.extend(name.as_bytes());
    u32b(tile, 0);
}

#[derive(Clone, Copy)]
enum FixtureSupport {
    TerrainOnly,
    LayeredWmo,
}

fn connected_corridor_walls(cells: &[(i32, i32)]) -> Vec<([f32; 2], [f32; 2])> {
    let mut walls = Vec::new();
    // MMAP is inset from collision by 0.75 yd. It models radius-baked
    // walkability like extracted assets, not a zero-radius corridor.
    for &(cx, cy) in cells {
        let x = X + cx as f32 * CELL;
        let y = Y + cy as f32 * CELL;
        for (dx, dy, a, b) in [
            (0, -1, [x - 0.75, y - 0.75], [x + CELL + 0.75, y - 0.75]),
            (
                1,
                0,
                [x + CELL + 0.75, y - 0.75],
                [x + CELL + 0.75, y + CELL + 0.75],
            ),
            (
                0,
                1,
                [x - 0.75, y + CELL + 0.75],
                [x + CELL + 0.75, y + CELL + 0.75],
            ),
            (-1, 0, [x - 0.75, y - 0.75], [x - 0.75, y + CELL + 0.75]),
        ] {
            if !cells.contains(&(cx + dx, cy + dy)) {
                walls.push((a, b));
            }
        }
    }
    walls
}
impl Maze {
    fn create(known_corridor: bool, closed: bool) -> Self {
        let root = Self::fixture_root();
        let mut cells = vec![];
        let mut walls = vec![];
        let (start, goal) = if known_corridor {
            // A linked corridor with four 90-degree corners and no alternate
            // exit; all non-neighbour edges also have VMAP physical walls.
            cells.extend((0..=3).map(|x| (x, 0)));
            cells.extend((1..=3).map(|y| (3, y)));
            cells.extend((4..=6).map(|x| (x, 3)));
            cells.extend((0..=2).rev().map(|y| (6, y)));
            cells.extend((7..=10).map(|x| (x, 0)));
            walls = connected_corridor_walls(&cells);
            (center((0, 0)), center((10, 0)))
        } else {
            // Full rectangular mesh; walls exist ONLY in VMAP. Three
            // alternating gaps force left/right/left steering. Global MMAP
            // straight-line path cannot know the walls.
            cells.extend((0..12).flat_map(|x| (0..4).map(move |y| (x, y))));
            let xl = X - 0.75;
            let xr = X + 48. + 0.75;
            let yl = Y - 0.75;
            let yr = Y + 16. + 0.75;
            walls.extend([
                ([xl, yl], [xr, yl]),
                ([xr, yl], [xr, yr]),
                ([xr, yr], [xl, yr]),
                ([xl, yr], [xl, yl]),
            ]);
            walls.push(([X + 12., yl], [X + 12., if closed { yr } else { Y + 12. }]));
            walls.push(([X + 24., Y + 4.], [X + 24., yr]));
            walls.push(([X + 36., yl], [X + 36., Y + 12.]));
            (center((0, 0)), center((11, 0)))
        };
        Self::write_fixture(root, cells, walls, start, goal)
    }

    fn create_blind_switchback() -> Self {
        // Straight ahead turns into a blind, closed branch. The only route
        // to the goal goes east first, bends north, and then returns west.
        let cells = (0..=5)
            .map(|x| (x, 0))
            .chain([(5, 1), (3, 1), (3, 2), (3, 3), (2, 3), (1, 3)])
            .collect::<Vec<_>>();
        let walls = connected_corridor_walls(&cells);
        Self::write_fixture(
            Self::fixture_root(),
            cells,
            walls,
            center((0, 0)),
            center((1, 3)),
        )
    }

    fn create_upper_return() -> Self {
        Self::create_upper_return_with_support(FixtureSupport::LayeredWmo)
    }

    fn create_upper_return_with_support(support: FixtureSupport) -> Self {
        // Goal is directly above the start, but the only connected ascent
        // must go away from it and around the landing. Two graded polygons
        // model the stair flight's walkable surface; the two floors share
        // the exact start/goal XY but not a polygon or height.
        const UPPER: f32 = 3.5;
        let (cells, elevations) = (0..=3)
            .map(|x| ((x, 0), [0.; 4]))
            .chain([
                ((3, 1), [0., 0., 1.75, 1.75]),
                ((3, 2), [1.75, 1.75, UPPER, UPPER]),
                ((3, 3), [UPPER; 4]),
                ((2, 3), [UPPER; 4]),
                ((1, 3), [UPPER; 4]),
                ((0, 3), [UPPER; 4]),
                ((0, 2), [UPPER; 4]),
                ((0, 1), [UPPER; 4]),
                ((0, 0), [UPPER; 4]),
            ])
            .unzip();
        let xl = X - 0.75;
        let xr = X + 16.75;
        let yl = Y - 0.75;
        let yr = Y + 16.75;
        Self::write_fixture_with_elevations(
            Self::fixture_root(),
            cells,
            elevations,
            vec![
                ([xl, yl], [xr, yl]),
                ([xr, yl], [xr, yr]),
                ([xr, yr], [xl, yr]),
                ([xl, yr], [xl, yl]),
            ],
            center((0, 0)),
            Vec3 {
                z: UPPER,
                ..center((0, 0))
            },
            support,
        )
    }

    fn fixture_root() -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "wow-synthetic-maze-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        for d in ["maps", "mmaps", "vmaps"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        root
    }

    fn create_short_wall() -> Self {
        let root = Self::fixture_root();
        let cells = (0..4)
            .flat_map(|x| (0..4).map(move |y| (x, y)))
            .collect::<Vec<_>>();
        let xl = X - 0.75;
        let xr = X + 16. + 0.75;
        let yl = Y - 0.75;
        let yr = Y + 16. + 0.75;
        let walls = vec![
            ([xl, yl], [xr, yl]),
            ([xr, yl], [xr, yr]),
            ([xr, yr], [xl, yr]),
            ([xl, yr], [xl, yl]),
            ([X + 4., yl], [X + 4., Y + 2.8]),
        ];
        let mut fixture = Self::write_fixture(
            root,
            cells,
            walls,
            Vec3::new(X + 2., Y + 2., 0.),
            Vec3::new(X + 8., Y + 2.5, 0.),
        );
        fixture.prewarm_real_vision = true;
        fixture
    }

    fn create_later_wall() -> Self {
        let root = Self::fixture_root();
        // First 10 yards lie on the supported lower row. A finite physical
        // wall is beyond that prefix. The real accepted heading is slightly
        // offset from the path; missing support below the row can be seen
        // by the existing polar fan without inventing collision observations.
        let cells = (0..6)
            .flat_map(|x| (1..4).map(move |y| (x, y)))
            .collect::<Vec<_>>();
        let xl = X - 0.75;
        let xr = X + 24. + 0.75;
        let yl = Y + 4. - 0.75;
        let yr = Y + 16. + 0.75;
        let walls = vec![
            ([xl, yl], [xr, yl]),
            ([xr, yl], [xr, yr]),
            ([xr, yr], [xl, yr]),
            ([xl, yr], [xl, yl]),
            ([X + 13.5, yl], [X + 13.5, Y + 5.]),
        ];
        let mut fixture = Self::write_fixture(
            root,
            cells,
            walls,
            Vec3::new(X + 2., Y + 4.55, 0.),
            Vec3::new(X + 18., Y + 4.55, 0.),
        );
        fixture.start.orientation = -0.085;
        fixture.prewarm_real_vision = true;
        fixture
    }

    fn write_fixture(
        root: PathBuf,
        cells: Vec<(i32, i32)>,
        walls: Vec<([f32; 2], [f32; 2])>,
        start: Vec3,
        goal: Vec3,
    ) -> Self {
        let elevations = vec![[0.; 4]; cells.len()];
        Self::write_fixture_with_elevations(
            root,
            cells,
            elevations,
            walls,
            start,
            goal,
            FixtureSupport::TerrainOnly,
        )
    }

    fn write_fixture_with_elevations(
        root: PathBuf,
        cells: Vec<(i32, i32)>,
        elevations: Vec<[f32; 4]>,
        walls: Vec<([f32; 2], [f32; 2])>,
        start: Vec3,
        goal: Vec3,
        support: FixtureSupport,
    ) -> Self {
        assert_eq!(cells.len(), elevations.len());
        let min_z = elevations.iter().flatten().copied().fold(0., f32::min);
        let max_z = elevations.iter().flatten().copied().fold(0., f32::max);
        let graded = |height: &[f32; 4]| height.iter().skip(1).any(|z| *z != height[0]);
        let detail_triangles = 2 * elevations.iter().filter(|height| graded(height)).count() as u32;
        let mut params = vec![];
        for v in [Y, 0., X, 533.3333, 533.3333] {
            f32b(&mut params, v);
        }
        u32b(&mut params, 1);
        u32b(&mut params, 1024);
        fs::write(root.join("mmaps/000.mmap"), params).unwrap();
        let mut tile = vec![];
        let n = cells.len() as u32;
        for v in [
            0x444e4156,
            7,
            0,
            0,
            0,
            0,
            n,
            n * 4,
            0,
            n,
            0,
            detail_triangles,
            0,
            0,
            n,
        ] {
            u32b(&mut tile, v);
        }
        for v in [1.6, 0.5, 0.4, Y, min_z, X, Y + 16., max_z, X + 48., 1.] {
            f32b(&mut tile, v);
        }
        for (&cell, heights) in cells.iter().zip(&elevations) {
            // Detour coordinate ordering [WoW y, height, WoW x].
            for [x, y, z] in cell_vertices(cell, heights) {
                for v in [y, z, x] {
                    f32b(&mut tile, v);
                }
            }
        }
        let mut ids: HashMap<_, Vec<_>> = HashMap::new();
        for (i, c) in cells.iter().copied().enumerate() {
            ids.entry(c).or_default().push(i);
        }
        for (i, &(cx, cy)) in cells.iter().enumerate() {
            u32b(&mut tile, 0);
            for j in 0..6 {
                u16b(&mut tile, if j < 4 { (i * 4 + j) as u16 } else { 0 });
            }
            for (dx, dy, [a, b], [c, d]) in [
                (0, -1, [0, 1], [3, 2]),
                (1, 0, [1, 2], [0, 3]),
                (0, 1, [3, 2], [0, 1]),
                (-1, 0, [0, 3], [1, 2]),
            ] {
                let id = ids
                    .get(&(cx + dx, cy + dy))
                    .and_then(|neighbors| {
                        neighbors.iter().copied().find(|&j| {
                            elevations[i][a] == elevations[j][c]
                                && elevations[i][b] == elevations[j][d]
                        })
                    })
                    .map_or(0, |j| (j + 1) as u16);
                u16b(&mut tile, id);
            }
            u16b(&mut tile, 0);
            u16b(&mut tile, 0);
            u16b(&mut tile, 1);
            tile.extend([4, 1]);
        }
        // Actual Detour detail triangles for a graded support polygon.
        // Without them the parser uses the mean Z of all four vertices.
        let mut triangle_base = 0;
        for height in &elevations {
            u32b(&mut tile, 0);
            u32b(&mut tile, triangle_base);
            let count = if graded(height) { 2 } else { 0 };
            tile.extend([0, count, 0, 0]);
            triangle_base += u32::from(count);
        }
        for height in &elevations {
            if graded(height) {
                tile.extend([0, 1, 2, 0, 0, 2, 3, 0]);
            }
        }
        let mut mmap = vec![];
        for v in [0x4d4d4150, 7, 19, tile.len() as u32] {
            u32b(&mut mmap, v);
        }
        mmap.extend([0; 4]);
        f32b(&mut mmap, 45.);
        mmap.extend([0; 32]);
        assert_eq!(mmap.len(), 56);
        mmap.extend(tile);
        fs::write(root.join("mmaps/0003132.mmtile"), mmap).unwrap();
        let mut height = vec![0_u8; 60];
        height[..4].copy_from_slice(b"MAPS");
        height[4..8].copy_from_slice(&9_u32.to_le_bytes());
        height[20..24].copy_from_slice(&44_u32.to_le_bytes());
        height[24..28].copy_from_slice(&16_u32.to_le_bytes());
        height[44..48].copy_from_slice(b"MHGT");
        height[48..52].copy_from_slice(&1_u32.to_le_bytes());
        fs::write(root.join("maps/0003132.map"), height).unwrap();
        // The vertical walls stay M2 obstacles; they are not floor evidence.
        write_fixture_model(
            &root,
            "fixture.m2",
            walls.iter().map(|&([ax, ay], [bx, by])| {
                [[ax, ay, 0.], [bx, by, 0.], [bx, by, 3.], [ax, ay, 3.]]
            }),
        );
        let layered = matches!(support, FixtureSupport::LayeredWmo);
        let mut placement = b"VMAP_4.8".to_vec();
        u32b(&mut placement, 1 + u32::from(layered));
        push_fixture_placement(&mut placement, "fixture.m2", 5, 0., 3.);
        if layered {
            // A terrain raster can describe the ground beneath these stairs,
            // but not two surfaces at the same XY. Encode the physical ramp
            // and both decks as WMO floor triangles matching the MMAP cells.
            write_fixture_model(
                &root,
                "floor.wmo",
                cells
                    .iter()
                    .zip(&elevations)
                    .map(|(&cell, heights)| cell_vertices(cell, heights)),
            );
            push_fixture_placement(&mut placement, "floor.wmo", 4, min_z, max_z);
        }
        fs::write(root.join("vmaps/000.vmtree"), b"VMAP_4.8\x01NODE").unwrap();
        fs::write(root.join("vmaps/000_32_31.vmtile"), placement).unwrap();
        Self {
            root,
            cells,
            elevations,
            walls,
            start: place(start),
            goal: place(goal),
            prewarm_real_vision: false,
        }
    }
    fn controller(&self) -> wow_navigation::MovementController {
        wow_navigation::MovementController::new_with_mmaps_and_vmaps(
            wow_navigation::TerrainSampler::new(self.root.join("maps")).unwrap(),
            self.root.join("mmaps"),
            self.root.join("vmaps"),
        )
        .unwrap()
        .with_maximum_step(0.7)
    }
    // Independent fixture-space collision oracle (distance to finite vertical wall
    // segments); actual controller proof is also asserted after each emitted step.
    fn step_clear(&self, a: Vec3, b: Vec3) -> bool {
        let n = (a.distance(b) / 0.02).ceil().max(1.) as usize;
        for i in 0..=n {
            let f = i as f32 / n as f32;
            let x = a.x + (b.x - a.x) * f;
            let y = a.y + (b.y - a.y) * f;
            let z = a.z + (b.z - a.z) * f;
            if !self
                .cells
                .iter()
                .zip(&self.elevations)
                .any(|(&(cx, cy), h)| {
                    let l = X + cx as f32 * CELL;
                    let d = Y + cy as f32 * CELL;
                    if !(x >= l - 0.001
                        && x <= l + CELL + 0.001
                        && y >= d - 0.001
                        && y <= d + CELL + 0.001)
                    {
                        return false;
                    }
                    let u = ((x - l) / CELL).clamp(0., 1.);
                    let v = ((y - d) / CELL).clamp(0., 1.);
                    let south = h[0] + (h[1] - h[0]) * u;
                    let north = h[3] + (h[2] - h[3]) * u;
                    (z - (south + (north - south) * v)).abs() <= 0.18
                })
            {
                return false;
            }
            for &(p, q) in &self.walls {
                let dx = q[0] - p[0];
                let dy = q[1] - p[1];
                let t = (((x - p[0]) * dx + (y - p[1]) * dy) / (dx * dx + dy * dy)).clamp(0., 1.);
                if (x - p[0] - dx * t).hypot(y - p[1] - dy * t) < 0.49 {
                    return false;
                }
            }
        }
        true
    }
}

#[derive(Debug, Default)]
struct Metrics {
    moves: usize,
    stops_before_exit: usize,
    arc: f32,
    left: usize,
    right: usize,
    arrived: bool,
    first_stop: Option<Vec3>,
    first_route_endpoint: Option<Vec3>,
    directed_max: usize,
    directed_after_rollover: usize,
    directed_fault_tested: bool,
    entered_at: Option<usize>,
    farthest_x: f32,
    maximum_z: f32,
    reversals: usize,
}
#[derive(Clone, Copy, Debug)]
enum DirectedReceiptFault {
    AssetChanged,
    OwnerChanged,
    IndependentServer,
    TransportRejected,
}

async fn drive(maze: &Maze, take_over: bool, limit: Duration) -> Metrics {
    Box::pin(drive_with_directed_fault(
        maze, take_over, limit, None, None,
    ))
    .await
}
async fn drive_with_directed_fault(
    maze: &Maze,
    take_over: bool,
    limit: Duration,
    fault: Option<DirectedReceiptFault>,
    via: Option<Vec3>,
) -> Metrics {
    Box::pin(drive_case(maze, take_over, limit, fault, via, None)).await
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Trap {
    Cross,
    InsideLoss,
    Manual,
    HealthLoss,
    ShieldLoss,
    Vanish,
}

async fn drive_case(
    maze: &Maze,
    take_over: bool,
    limit: Duration,
    fault: Option<DirectedReceiptFault>,
    via: Option<Vec3>,
    trap: Option<Trap>,
) -> Metrics {
    let controller = maze.controller();
    let mut state = wow_state::AuthoritativeState::default();
    state.session.in_world = true;
    state.session.character_guid = Some(1);
    state.session.world_entry_revision = Some(StateRevision(0));
    state.position.player = Some(maze.start);
    state.position.client_time = 100;
    state.position.run_speed_yards_per_second = Some(7.);
    state.position.provenance = MovementProvenance::Server;
    state.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
    state.transport.attached = Some(false);
    state.entities.0.insert(
        EntityId(1),
        wow_state::entities::EntityState {
            id: EntityId(1),
            kind: wow_state::entities::EntityKind::Player,
            position: Some(maze.start),
            health: Some((100, 100)),
            ..Default::default()
        },
    );
    if let Some(case) = trap {
        use wow_state::{
            auras::{AuraInstance, ConfirmedProtection},
            entities::EntityState,
            ground_effects::{GroundEffectObservation, PeriodicDamage},
        };
        let now = Millis::wall_clock_now().0;
        let caster = EntityId(2);
        state.entities.0.insert(
            caster,
            EntityState {
                id: caster,
                hostile: true,
                ..Default::default()
            },
        );
        state.entities.0.insert(
            EntityId(3),
            EntityState {
                id: EntityId(3),
                ground_effect: Some(Box::new(GroundEffectObservation {
                    caster,
                    spell_id: 5740,
                    position: place(center((3, 0))),
                    radius_yards: 1.5,
                    damage: Some(PeriodicDamage {
                        max_per_tick: 15,
                        min_interval_ms: 1000,
                    }),
                    ticks: None,
                    server_cast_time_ms: Some(1),
                    observed_at_ms: now,
                    expires_at_ms: Some(now + 30000),
                })),
                ..Default::default()
            },
        );
        if case == Trap::ShieldLoss {
            let me = EntityId(1);
            state.entities.0.get_mut(&me).unwrap().health = Some((50, 100));
            state.auras.by_entity.entry(me).or_default().insert(
                1,
                AuraInstance {
                    slot: 1,
                    spell: 17,
                    positive: Some(true),
                    caster: None,
                    max_duration_ms: Some(30000),
                    remaining_ms: Some(30000),
                    observed_at_ms: Some(now),
                },
            );
            state.auras.confirmed_protection = Some(ConfirmedProtection {
                owner: me,
                revision: state.revision,
                slot: 1,
                spell: 17,
                remaining_absorb: 40,
                mana_required: 0,
            });
        }
    }
    // The planar controls intentionally use a quest-zero dummy key.
    // For stacked ground, model an active travel objective so the production
    // SearchArea gate applies its real 3D arrival rule.
    let objective_quest = u32::from(maze.start.point.z != maze.goal.point.z);
    if objective_quest != 0 {
        state.quests.journal_authoritative = true;
        state
            .quests
            .active
            .insert(objective_quest, wow_state::quests::QuestProgress::default());
    }
    let (mut engine, mut output) = test_engine(
        Mission::goal(MissionId(1), "walk through synthetic maze"),
        state,
    );
    engine.movement_controller = Some(controller.clone());
    let _logger = std::env::var_os("WOW_SYNTHETIC_MAZE_DIAGNOSTICS").map(|path| {
        let path =
            PathBuf::from(path).join(format!("maze-{}-{}.jsonl", maze.cells.len(), take_over));
        DiagnosticLogger::new(
            "synthetic-maze",
            [(DiagnosticStream::Navigation, LaneId(1), path)],
        )
    });
    if let Some(logger) = &_logger {
        engine = engine.with_diagnostics(logger.clone());
    }
    engine.observe_vision_player_pose(maze.start, 100, true);
    // Drive the real movement lifecycle, not quest selection or interaction.
    let work = engine.set_work(QuestWorkKey::TravelToObjective {
        quest: objective_quest,
        objective: 0,
        destination: maze.goal,
    });
    engine.queue_world_movement(
        maze.goal,
        0.6,
        None,
        if trap.is_some() {
            PlanOrigin::Recovery
        } else {
            PlanOrigin::SystemPolicy
        },
        work,
        if trap.is_some() {
            MovementPurpose::Escape
        } else {
            MovementPurpose::SearchArea
        },
    );
    if objective_quest != 0 {
        assert!(
            engine
                .pending_movement
                .as_ref()
                .unwrap()
                .uses_3d_arrival(false),
            "a stacked quest fixture must not use planar arrival"
        );
    }
    if let Some(via) = via {
        // Test-only exact initial actual proof, subsequent steps and receipts
        // still go through the ordinary lane. No raw-tail actuation.
        let raw = controller
            .plan_ground_route_via(maze.start, via, maze.goal.point, &|| false)
            .unwrap();
        let mut movement = engine.pending_movement.take().unwrap();
        let context = engine
            .ordinary_ground_prefix_context(&movement, wow_navigation::LocomotionMode::Ground)
            .unwrap();
        let request = wow_navigation::GroundStaticJoinRequest {
            context,
            current: maze.start,
            destination: maze.goal.point,
            maximum_step: 0.7,
            acceptable_range: 0.6,
            use_3d_arrival: true,
        };
        let risk = engine.ground_route_risk(&movement, wow_navigation::LocomotionMode::Ground);
        let proof = controller
            .checked_ground_horizon(&raw, request, &|| false, |a, b| risk.allows_step(a, b))
            .unwrap();
        let tracker = wow_navigation::DirectedCorridorTrack::from_horizon(&proof)
            .expect("actual source legs tracked");
        assert!(
            movement.runtime.replace_route(
                wow_navigation::Route {
                    points: proof.segment.points().to_vec(),
                    cost: proof
                        .segment
                        .measurements(maze.start)
                        .unwrap()
                        .planned_polyline
                        .three_d_yards
                },
                engine.state.movement_epoch
            )
        );
        let token = proof.checked_install_proof();
        controller.install_checked_horizon_route_with_proof(proof.segment, maze.start.point, token);
        let revision = controller.installed_route_revision().unwrap();
        movement.bind_directed_corridor(Some(tracker), Some(revision));
        movement.installed_route_evidence = Some(InstalledRouteEvidence {
            revision,
            stamp: engine.state.stamp(),
            character: engine.state.authoritative.session.character_guid,
            mover: engine.state.authoritative.control.mover,
        });
        movement.horizon_route = true;
        movement.rolling_horizon = Some(RollingHorizonState {
            endpoint: proof.endpoint,
            revision,
            requires_successor: true,
            hint: proof.continuation_hint,
            attempted_hint: false,
            attempted_opening: false,
            prepared: None,
            incumbent: None,
            protect_retained_turn: false,
            retreat_origin: None,
            residual_dispatch: None,
            last_turn_residual_index: 0,
            contact_split_index: 0,
            contact_split: None,
            stage_handoff: None,
            stage_prepared: None,
        });
        engine.pending_movement = Some(movement);
    }
    if maze.prewarm_real_vision {
        // Test setup only: wait for the real existing worker's sampled
        // MMAP/VMAP frame before the first scheduler tick, not a fake frame.
        let started = Instant::now();
        loop {
            let context = engine
                .navigation_vision_context(
                    engine.pending_movement.as_ref().unwrap(),
                    maze.start,
                    wow_navigation::LocomotionMode::Ground,
                )
                .expect("current ordinary vision scope");
            Box::pin(engine.local_vision.update(
                &controller,
                context,
                local_vision::EnvironmentRequest::default(),
            ))
            .await;
            if engine
                .fresh_vision_route_frame(engine.pending_movement.as_ref().unwrap(), maze.start)
                .is_some()
            {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_millis(500),
                "real sensor not ready"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
    let mut metric = Metrics {
        farthest_x: maze.start.point.x,
        maximum_z: maze.start.point.z,
        ..Metrics::default()
    };
    let mut previous_delta: Option<(f32, f32)> = None;
    let mut history = ground_history::Trail::default();
    history.observe(maze.start.point);
    let began = Instant::now();
    let mut prior_heading = maze.start.orientation;
    let mut first_directed_revision = None;
    while began.elapsed() < limit && metric.moves < 400 {
        if engine.pending_movement.is_none() {
            break;
        }
        if let Some(case) = trap {
            let state = &mut engine.state.authoritative;
            let inside = state
                .position
                .player
                .unwrap()
                .point
                .distance(center((3, 0)))
                <= 1.5;
            if inside && metric.entered_at.is_none() {
                metric.entered_at = Some(metric.moves);
                // One modeled damage receipt, or a newly lethal health drop.
                state.entities.0.get_mut(&EntityId(1)).unwrap().health =
                    Some((if case == Trap::InsideLoss { 30 } else { 85 }, 100));
            }
            if metric.moves == 3 {
                match case {
                    Trap::HealthLoss => {
                        state.entities.0.get_mut(&EntityId(1)).unwrap().health = Some((30, 100))
                    }
                    Trap::ShieldLoss => state.auras.by_entity.clear(),
                    Trap::Vanish => {
                        state.entities.0.remove(&EntityId(3));
                    }
                    Trap::Cross | Trap::InsideLoss | Trap::Manual => {}
                }
            }
            if let Some(p) = state.auras.confirmed_protection.as_mut() {
                p.revision = state.revision;
            }
        }
        if trap.is_some() {
            let snapshot = Snapshot::from_state(&engine.state.authoritative);
            Box::pin(engine.tick_environmental_safety(&snapshot)).await;
        }
        assert!(Box::pin(engine.tick_movement()).await);
        if let Some(tracker) = engine
            .pending_movement
            .as_ref()
            .and_then(|m| m.directed_corridor.as_ref())
            && let Some(occurrence) = tracker.track.observed_occurrence()
        {
            metric.directed_max = metric.directed_max.max(occurrence);
            let first = *first_directed_revision.get_or_insert(tracker.revision);
            if tracker.revision != first {
                metric.directed_after_rollover = metric.directed_after_rollover.max(occurrence);
            }
        }
        let Ok(WorkerToProxy::Action(action)) = output.try_recv() else {
            tokio::time::sleep(Duration::from_millis(10)).await;
            continue;
        };
        let current = engine.state.authoritative.position.player.unwrap();
        let time = engine
            .state
            .authoritative
            .position
            .client_time
            .wrapping_add(100);
        match *action.command() {
            GameplayCommand::FaceDirection { orientation } => {
                let position = WorldPosition {
                    orientation,
                    ..current
                };
                assert!(
                    Box::pin(engine.handle(local_prediction_message(
                        &engine,
                        MovementProvenance::BotPrediction,
                        EntityId(1),
                        time,
                        ProtocolObservation::FacingWritten {
                            action: action.id(),
                            mover: EntityId(1),
                            position
                        }
                    )))
                    .await
                );
            }
            GameplayCommand::MoveTo(point) => {
                if metric.first_route_endpoint.is_none() {
                    metric.first_route_endpoint =
                        controller.route_snapshot().as_ref().and_then(|snapshot| {
                            serde_json::from_value(
                                snapshot["measurements"]["actual_endpoint"].clone(),
                            )
                            .ok()
                        });
                }
                assert!(
                    controller.strictly_clear_ground_step(current, point),
                    "actual engine emitted unproved step {current:?}->{point:?}"
                );
                assert!(
                    maze.step_clear(current.point, point),
                    "fixture collision/support violation {current:?}->{point:?}"
                );
                assert!(!history.observe(point), "revisited prior ground: {point:?}");
                metric.arc += current.point.distance(point);
                metric.moves += 1;
                metric.farthest_x = metric.farthest_x.max(point.x);
                metric.maximum_z = metric.maximum_z.max(point.z);
                let dx = point.x - current.point.x;
                let dy = point.y - current.point.y;
                if dx != 0. || dy != 0. {
                    if previous_delta
                        .is_some_and(|(x, y)| x * dx + y * dy < -0.65 * x.hypot(y) * dx.hypot(dy))
                    {
                        metric.reversals += 1;
                    }
                    previous_delta = Some((dx, dy));
                }
                let heading = (point.y - current.point.y).atan2(point.x - current.point.x);
                if current.point.distance(point) > 0.2 {
                    let turn = (heading - prior_heading + std::f32::consts::PI)
                        .rem_euclid(std::f32::consts::TAU)
                        - std::f32::consts::PI;
                    if turn > 0.5 {
                        metric.left += 1;
                    } else if turn < -0.5 {
                        metric.right += 1;
                    }
                    prior_heading = heading;
                }
                let position = WorldPosition {
                    point,
                    orientation: heading,
                    ..current
                };
                if let Some(fault) = fault
                    && engine
                        .pending_movement
                        .as_ref()
                        .and_then(|m| m.directed_corridor.as_ref())
                        .is_some_and(|t| t.pending.is_some())
                {
                    let old = engine
                        .pending_movement
                        .as_ref()
                        .unwrap()
                        .directed_corridor
                        .as_ref()
                        .unwrap()
                        .track
                        .observed_occurrence();
                    let observation = ProtocolObservation::PlayerPosition {
                        position,
                        moving: true,
                        flags: 1,
                        client_time: time,
                    };
                    let predicted = local_prediction_message(
                        &engine,
                        MovementProvenance::BotPrediction,
                        EntityId(1),
                        time,
                        observation.clone(),
                    );
                    match fault {
                        DirectedReceiptFault::OwnerChanged => {
                            assert!(
                                Box::pin(engine.handle(LaneMessage::Ownership {
                                    generation: engine.state.ownership.next(),
                                    movement: engine.state.movement_epoch.next(),
                                    bot_allowed: false,
                                    world_transfer_held: false,
                                }))
                                .await
                            );
                            assert!(engine.pending_movement.is_none());
                            assert!(
                                Box::pin(engine.handle(LaneMessage::DebugTransportResult {
                                    action: action.id(),
                                    accepted: true
                                }))
                                .await
                            );
                            assert!(Box::pin(engine.handle(predicted)).await);
                            assert!(engine.pending_movement.is_none());
                        }
                        _ => {
                            if matches!(fault, DirectedReceiptFault::AssetChanged) {
                                let asset = maze.root.join("mmaps/0003132.mmtile");
                                let mut bytes = fs::read(&asset).unwrap();
                                bytes.push(0);
                                fs::write(asset, bytes).unwrap();
                            }
                            assert!(
                                Box::pin(engine.handle(LaneMessage::DebugTransportResult {
                                    action: action.id(),
                                    accepted: !matches!(
                                        fault,
                                        DirectedReceiptFault::TransportRejected
                                    )
                                }))
                                .await
                            );
                            let input = if matches!(fault, DirectedReceiptFault::IndependentServer)
                            {
                                LaneMessage::Observation(observation)
                            } else {
                                predicted
                            };
                            assert!(Box::pin(engine.handle(input)).await);
                            if let Some(mut movement) = engine.pending_movement.take() {
                                let actual = engine.state.authoritative.position.player.unwrap();
                                engine.service_directed_corridor_receipt(
                                    &mut movement,
                                    actual,
                                    wow_navigation::LocomotionMode::Ground,
                                );
                                assert!(
                                    movement.directed_corridor.as_ref().is_none_or(
                                        |tracker| tracker.track.observed_occurrence() == old
                                    ),
                                    "fault must never grant an occurrence: {fault:?}"
                                );
                                engine.pending_movement = Some(movement);
                            }
                        }
                    }
                    metric.directed_fault_tested = true;
                    break;
                }
                assert!(
                    Box::pin(engine.handle(LaneMessage::DebugTransportResult {
                        action: action.id(),
                        accepted: true
                    }))
                    .await
                );
                assert!(
                    Box::pin(engine.handle(local_prediction_message(
                        &engine,
                        MovementProvenance::BotPrediction,
                        EntityId(1),
                        time,
                        ProtocolObservation::PlayerPosition {
                            position,
                            moving: true,
                            flags: 1,
                            client_time: time
                        }
                    )))
                    .await
                );
                assert_eq!(engine.state.authoritative.position.player, Some(position));
                if take_over && metric.moves >= 8 {
                    assert!(
                        Box::pin(engine.handle(LaneMessage::Ownership {
                            generation: engine.state.ownership.next(),
                            movement: engine.state.movement_epoch.next(),
                            bot_allowed: false,
                            world_transfer_held: false
                        }))
                        .await
                    );
                    assert!(engine.pending_movement.is_none());
                    for _ in 0..5 {
                        assert!(Box::pin(engine.tick_movement()).await);
                    }
                    while let Ok(msg) = output.try_recv() {
                        if let WorkerToProxy::Action(a) = msg {
                            assert!(!matches!(
                                a.command(),
                                GameplayCommand::MoveTo(_) | GameplayCommand::FaceDirection { .. }
                            ));
                        }
                    }
                    break;
                }
            }
            GameplayCommand::StopMovement => {
                if current.point.distance(maze.goal.point) > 0.6 {
                    metric.stops_before_exit += 1;
                    metric.first_stop.get_or_insert(current.point);
                    eprintln!(
                        "PREEXIT STOP at {current:?}, wait {:?}",
                        engine.last_wait_reason
                    );
                }
                settle_test_owned_stop(&mut engine, &action).await;
            }
            _ => panic!(
                "unexpected action in destination-only walk: {:?}",
                action.command()
            ),
        }
    }
    metric.arrived = engine
        .state
        .authoritative
        .position
        .player
        .unwrap()
        .point
        .distance(maze.goal.point)
        <= 0.6;
    engine.cancel_route_job();
    eprintln!(
        "synthetic maze {metric:?} terminal {:?} wait {:?} elapsed {:?}",
        engine.state.authoritative.position.player,
        engine.last_wait_reason,
        began.elapsed()
    );
    metric
}

#[tokio::test]
async fn synthetic_maze_connected_walk_turns_without_stop() {
    let maze = Maze::create(true, false);
    let m = Box::pin(drive(&maze, false, Duration::from_secs(30))).await;
    assert!(
        m.arrived && m.left >= 2 && m.right >= 2 && m.stops_before_exit == 0,
        "global corridor movement control: {m:?}"
    );
}

#[tokio::test]
async fn synthetic_maze_vmap_only_walk_turns_without_stop() {
    let maze = Maze::create(false, false);
    let c = maze.controller();
    let raw = c
        .plan_route_cancellable(maze.start, maze.goal.point, &|| false)
        .unwrap();
    assert!(
        raw.points()
            .windows(2)
            .any(|p| !maze.step_clear(p[0], p[1])),
        "VMAP-only walls must not already be avoided by global MMAP"
    );
    let m = Box::pin(drive(&maze, false, Duration::from_secs(60))).await;
    assert!(
        m.arrived && m.left >= 2 && m.right >= 2 && m.stops_before_exit == 0,
        "local wall steering acceptance: {m:?}"
    );
}

#[tokio::test]
#[ignore = "strict extended synthetic switchback and blind branch replay"]
async fn synthetic_maze_blind_branch_checked_switchback() {
    let maze = Maze::create_blind_switchback();
    let metrics = Box::pin(drive(&maze, false, Duration::from_secs(30))).await;
    assert!(
        metrics.arrived
            && metrics.left >= 2
            && metrics.stops_before_exit == 0
            && metrics.reversals == 0
            && metrics.farthest_x <= X + 4. * CELL + 0.001,
        "did not take the checked switchback before the blind branch: {metrics:?}"
    );
}

#[test]
fn synthetic_maze_rejects_unsupported_corner_chords_on_both_floors() {
    let maze = Maze::create_upper_return();
    for (start, unsafe_end, corner) in [
        (
            Vec3::new(21.927616, -56.000244, 0.),
            Vec3::new(22.511662, -55.650513, 0.152901),
            Vec3::new(22., -56., 0.),
        ),
        (
            Vec3::new(14.36062, -47.978962, 3.5),
            Vec3::new(13.793291, -48.262016, 3.5),
            Vec3::new(14., -48., 3.5),
        ),
    ] {
        assert!(!maze.step_clear(start, unsafe_end));
        assert!(maze.step_clear(start, corner) && maze.step_clear(corner, unsafe_end));
        let c = maze.controller();
        let from = place(start);
        let route = c
            .plan_route_cancellable(from, unsafe_end, &|| false)
            .unwrap();
        c.install_route(route, start);
        let next = c
            .next_step_with_3d_arrival(
                from,
                unsafe_end,
                0.,
                wow_navigation::LocomotionMode::Ground,
                true,
            )
            .unwrap()
            .unwrap()
            .next;
        assert_ne!(next, unsafe_end);
        assert!(
            maze.step_clear(start, next) && c.strictly_clear_ground_step(from, next),
            "{start:?} -> {next:?}"
        );
        assert!(next.distance(unsafe_end) < start.distance(unsafe_end));
    }
}

#[test]
fn synthetic_maze_upper_ramp_physical_support_matches_checked_steps() {
    let supported = Maze::create_upper_return();
    // Retain the original contradictory fixture: graded MMAP, flat Z=0
    // terrain and wall-only VMAP. Its mesh alone is not a physical ramp.
    let contradictory = Maze::create_upper_return_with_support(FixtureSupport::TerrainOnly);
    let rise_per_yard = supported.goal.point.z / (2. * CELL);
    for offset in [0., 0.25, 0.5] {
        let from = place(Vec3::new(
            center((3, 0)).x,
            Y + CELL + offset,
            rise_per_yard * offset,
        ));
        let to = Vec3::new(
            from.point.x,
            from.point.y + 0.5,
            from.point.z + rise_per_yard * 0.5,
        );
        for (maze, should_match) in [(&supported, true), (&contradictory, false)] {
            let c = maze.controller();
            let raw = c.plan_route_cancellable(from, to, &|| false).unwrap();
            assert!(raw.points().last().unwrap().distance(to) <= 0.01);
            c.install_route(raw, from.point);
            let step = c.next_step_with_3d_arrival(
                from,
                to,
                0.,
                wow_navigation::LocomotionMode::Ground,
                true,
            );
            if should_match {
                let next = step.unwrap().unwrap().next;
                assert!(
                    next.distance(to) <= 0.01,
                    "{from:?} -> {next:?}, wanted {to:?}"
                );
                assert!(c.strictly_clear_ground_step(from, next));
                assert!(maze.step_clear(from.point, next));
            } else if let Ok(Some(step)) = step {
                assert!(
                    step.next.distance(to) > 0.01 || !maze.step_clear(from.point, step.next),
                    "flat terrain and wall-only VMAP must not prove this physical ramp step"
                );
            }
        }
    }
}

#[tokio::test]
#[ignore = "strict extended connected two-floor stair-surface replay"]
async fn synthetic_maze_upper_goal_requires_away_ascent_and_return() {
    let maze = Maze::create_upper_return();
    assert_eq!(
        (maze.start.point.x, maze.start.point.y),
        (maze.goal.point.x, maze.goal.point.y)
    );
    let controller = maze.controller();
    let lower = controller.ground_surface_identity(maze.start).unwrap();
    let upper = controller.ground_surface_identity(maze.goal).unwrap();
    assert_ne!(
        lower, upper,
        "goal and origin must project to different floors"
    );
    let metrics = Box::pin(drive(&maze, false, Duration::from_secs(30))).await;
    assert!(
        metrics.arrived
            && metrics.left >= 2
            && metrics.stops_before_exit == 0
            && metrics.reversals == 0
            && metrics.farthest_x >= center((2, 0)).x
            && metrics.maximum_z >= maze.goal.point.z - 0.18,
        "did not take the supported ascent away from the upper goal: {metrics:?}"
    );
}

#[tokio::test]
async fn synthetic_maze_closed_and_manual_safety() {
    let closed = Maze::create(false, true);
    let m = Box::pin(drive(&closed, false, Duration::from_secs(18))).await;
    assert!(!m.arrived, "closed exit cannot be credited");
    let open = Maze::create(true, false);
    let m = Box::pin(drive(&open, true, Duration::from_secs(10))).await;
    assert!(m.moves == 8 && !m.arrived);
}

#[test]
fn phase2_short_wall_actual_candidate_evidence() {
    let maze = Maze::create_short_wall();
    let c = maze.controller();
    let request = wow_navigation::GroundStaticJoinRequest {
        context: wow_navigation::GroundPreviewContext {
            stamp: ValidityStamp::default(),
            character: 1,
        },
        current: maze.start,
        destination: maze.goal.point,
        maximum_step: 0.7,
        acceptable_range: 0.6,
        use_3d_arrival: true,
    };
    let raw = c
        .plan_route_cancellable(maze.start, maze.goal.point, &|| false)
        .unwrap();
    let first = c
        .checked_ground_horizon(&raw, request, &|| false, |f, t| maze.step_clear(f.point, t))
        .unwrap();
    let direct = wow_navigation::GroundCandidateObservation::from_checked(
        request,
        Some(&first),
        None,
        false,
    );
    println!("PHASE2 DIRECT {direct:?}");
    assert!(matches!(
        direct.continuation,
        wow_navigation::GroundObservedContinuation::KnownNegative(_)
    ));
    let (frame, assets) = c
        .sample_independent_local_vision(maze.start, maze.start.orientation)
        .unwrap();
    assert!(assets.as_ref().is_some_and(|a| a.current()));
    println!(
        "PHASE2 EVIDENCE directions={:?} fixed={:?} verified={:?} corridors={:?}",
        frame.directional_evidence(),
        frame.ranked_openings(),
        frame.ranked_verified_openings(),
        frame.ranked_connected_corridors()
    );
    let points = frame.planner_opening_candidates_toward(maze.goal.point);
    let ranked = c.rank_goal_openings(
        maze.start,
        maze.goal.point,
        0.6,
        Some(&raw),
        &points,
        &|| false,
    );
    println!("PHASE2 RANKED {ranked:?}");
    let selected =
        choose_goal_opening(&ranked, |_| true).expect("current production ranked opening");
    let scope = ground_candidate::CandidateScope {
        request,
        movement: 1,
        work: 1,
        installed_revision: Some(1),
    };
    let risk = ground_effect_route::GroundRouteRisk::default();
    let history = ground_history::Trail::default();
    let incumbent = ground_candidate::CandidateEvidence::observe(
        scope,
        ground_candidate::CandidateSource::Ordinary,
        Some(&first),
        false,
        &history,
        &risk,
    );
    let mut selected_result = None;
    let mut found = false;
    for opening in ranked {
        if opening.connection == wow_navigation::detour::GoalConnection::ProvenDisconnected {
            continue;
        }
        let Ok(plan) =
            c.plan_ground_route_via(maze.start, opening.point, maze.goal.point, &|| false)
        else {
            continue;
        };
        let Some(mut proof) = c.checked_ground_horizon(&plan, request, &|| false, |f, t| {
            maze.step_clear(f.point, t)
        }) else {
            continue;
        };
        let _ = c.prepare_ground_continuation(&mut proof, request, &|| false, |f, t| {
            maze.step_clear(f.point, t)
        });
        let observed = wow_navigation::GroundCandidateObservation::from_checked(
            request,
            Some(&proof),
            None,
            false,
        );
        let normal = frame.assess_route(
            Instant::now(),
            maze.start,
            maze.start.orientation,
            raw.points(),
        );
        let alternate = frame.assess_route(
            Instant::now(),
            maze.start,
            maze.start.orientation,
            plan.points(),
        );
        let legacy = normal
            .zip(alternate)
            .is_some_and(|(n, a)| a.preference_over(n));
        println!(
            "PHASE2 VIA {:?} {observed:?} legacy_preferred{legacy} normal{normal:?} alternate{alternate:?}",
            opening.point
        );
        if opening.point == selected {
            assert!(normal.is_some_and(|n| n.has_adverse_support()));
            let challenger = ground_candidate::CandidateEvidence::observe(
                scope,
                ground_candidate::CandidateSource::VisionVia,
                Some(&proof),
                false,
                &history,
                &risk,
            );
            let comparison = ground_candidate::compare(&incumbent, &challenger);
            selected_result = Some((observed.continuation, legacy, comparison));
        }
        found |= observed.continuation == wow_navigation::GroundObservedContinuation::Arrived;
    }
    assert!(found, "no existing ranked opening proved semantic arrival");
    let (continuation, legacy, comparison) =
        selected_result.expect("production selected opening had checked evidence");
    assert_eq!(
        continuation,
        wow_navigation::GroundObservedContinuation::Arrived,
        "production first choice must prove onward arrival"
    );
    assert!(
        comparison.challenger_preferred,
        "actual known-negative incumbent must yield to checked arrival: {comparison:?}"
    );
    assert!(
        !legacy,
        "unequal sample count should leave legacy preference false"
    );
}

#[tokio::test]
async fn phase2_short_wall_legacy_lane_fixture() {
    let maze = Maze::create_short_wall();
    let metric = Box::pin(drive(&maze, false, Duration::from_secs(15))).await;
    assert!(metric.arrived);
    assert_eq!(metric.stops_before_exit, 0);
    let endpoint = metric
        .first_route_endpoint
        .expect("actual first installed route endpoint");
    println!(
        "PHASE2 LEGACY LANE first endpoint{endpoint:?} goal{:?} stops{}",
        maze.goal, metric.stops_before_exit
    );
    assert!(
        endpoint.distance(maze.goal.point) <= 0.6,
        "actual legacy safe fallback changed"
    );
}

#[test]
fn phase2_shared_ahead_pair_uses_real_exact_current_assets_and_scope() {
    let maze = Maze::create(false, false);
    let c = maze.controller();
    let request = wow_navigation::GroundStaticJoinRequest {
        context: wow_navigation::GroundPreviewContext {
            stamp: ValidityStamp::default(),
            character: 1,
        },
        current: maze.start,
        destination: maze.goal.point,
        maximum_step: 0.7,
        acceptable_range: 0.6,
        use_3d_arrival: true,
    };
    let raw = c
        .plan_route_cancellable(maze.start, maze.goal.point, &|| false)
        .unwrap();
    let initial = c
        .checked_ground_horizon(&raw, request, &|| false, |f, t| maze.step_clear(f.point, t))
        .unwrap();
    let mut trail = ground_history::Trail::default();
    trail.observe(maze.start.point);
    let history = trail
        .projected_exact_suffix(
            initial.segment.points(),
            maze.start.point,
            initial.endpoint.point,
        )
        .unwrap();
    let request = wow_navigation::GroundStaticJoinRequest {
        current: initial.endpoint,
        ..request
    };
    let base = c
        .plan_ordinary_route_candidate(
            request.current,
            request.destination,
            wow_navigation::OrdinaryRouteCandidate::Direct,
            &|| false,
        )
        .unwrap();
    let (preview, witness) = c.preview_ground_bypass_candidate(&base, request, false, &|| false);
    assert!(
        preview
            .unwrap_err()
            .measurement
            .is_some_and(|m| m.checked_steps == 0 && m.checked_arc_yards == 0.)
    );
    let witness = witness.unwrap();
    let scope = ground_candidate::CandidateScope {
        request,
        movement: 1,
        work: 1,
        installed_revision: Some(1),
    };
    let risk = ground_effect_route::GroundRouteRisk::default();
    let begun = Instant::now();
    let deadline = begun + Duration::from_millis(799);
    let stop = || Instant::now() >= deadline;
    let proofs = std::cell::RefCell::new(Vec::new());
    let found = c
        .plan_ahead_static_bypass_admitted(
            &witness,
            &stop,
            |f, t| risk.allows_step(f, t),
            |plan| risk.allows_route(request.current, plan.points()),
            |plan| {
                let Some(mut first) =
                    c.checked_ground_horizon(plan, request, &stop, |f, t| risk.allows_step(f, t))
                else {
                    return false;
                };
                if !ground_candidate::CandidateEvidence::observe(
                    scope,
                    ground_candidate::CandidateSource::AheadStatic,
                    Some(&first),
                    false,
                    &history,
                    &risk,
                )
                .admits_ahead_prefix()
                {
                    return false;
                }
                let next = first.continuation_hint.clone().or_else(|| {
                    c.plan_route_cancellable(first.endpoint, request.destination, &stop)
                        .ok()
                });
                let Some(mut second) = next.as_ref().and_then(|r| {
                    c.checked_ground_horizon(
                        r,
                        wow_navigation::GroundStaticJoinRequest {
                            current: first.endpoint,
                            ..request
                        },
                        &stop,
                        |f, t| risk.allows_step(f, t),
                    )
                }) else {
                    return false;
                };
                first.continuation_hint = None;
                second.prepared = None;
                second.continuation_hint = None;
                first.prepared = Some(Box::new(second));
                if stop()
                    || ground_candidate::CandidateEvidence::current_exact_ahead_pair(
                        scope, &first, &history, &risk,
                    )
                    .is_none()
                {
                    return false;
                }
                proofs.borrow_mut().push((plan.clone(), first));
                true
            },
        )
        .unwrap()
        .expect("existing real ahead static bypass");
    let (_, proof) = proofs
        .into_inner()
        .into_iter()
        .find(|(plan, _)| *plan == found.plan)
        .unwrap();
    assert!(
        ground_candidate::CandidateEvidence::current_exact_ahead_pair(
            scope, &proof, &history, &risk
        )
        .is_some()
    );
    assert!(!stop());
    let mut wrong = scope;
    wrong.request.context.character += 1;
    assert!(
        ground_candidate::CandidateEvidence::current_exact_ahead_pair(
            wrong, &proof, &history, &risk
        )
        .is_none()
    );
    wrong = scope;
    wrong.request.destination.x += 1.;
    assert!(
        ground_candidate::CandidateEvidence::current_exact_ahead_pair(
            wrong, &proof, &history, &risk
        )
        .is_none()
    );
    let mut single = proof.clone();
    single.prepared = None;
    assert!(
        ground_candidate::CandidateEvidence::current_exact_ahead_pair(
            scope, &single, &history, &risk
        )
        .is_none()
    );
    let mut wrong_pair = proof.clone();
    wrong_pair.prepared.as_mut().unwrap().endpoint.point.z += 1.;
    assert!(
        ground_candidate::CandidateEvidence::current_exact_ahead_pair(
            scope,
            &wrong_pair,
            &history,
            &risk
        )
        .is_none()
    );
    let mut wrong_owner = scope;
    wrong_owner.request.context.stamp.ownership = OwnershipGeneration(1);
    assert!(
        ground_candidate::CandidateEvidence::current_exact_ahead_pair(
            wrong_owner,
            &proof,
            &history,
            &risk
        )
        .is_none()
    );
    let mut returning = ground_history::Trail::default();
    let revisit = proof.segment.points()[1];
    returning.observe(revisit);
    returning.observe(Vec3::new(revisit.x + 12., revisit.y, revisit.z));
    returning.observe(request.current.point);
    assert!(returning.returns_checked_horizon(proof.segment.points()));
    assert!(
        ground_candidate::CandidateEvidence::current_exact_ahead_pair(
            scope, &proof, &returning, &risk
        )
        .is_none()
    );

    // A current hostile ground effect intersects the real first strip. The
    // shared candidate evaluator must use the same actual route risk veto.
    let mut state = wow_state::AuthoritativeState::default();
    state.session.in_world = true;
    state.session.character_guid = Some(1);
    state.position.player = Some(request.current);
    state.transport.attached = Some(false);
    state.entities.0.insert(
        EntityId(1),
        wow_state::entities::EntityState {
            id: EntityId(1),
            kind: wow_state::entities::EntityKind::Player,
            health: Some((100, 100)),
            position: Some(request.current),
            ..Default::default()
        },
    );
    state.entities.0.insert(
        EntityId(2),
        wow_state::entities::EntityState {
            id: EntityId(2),
            kind: wow_state::entities::EntityKind::Unit,
            hostile: true,
            ..Default::default()
        },
    );
    state.entities.0.insert(
        EntityId(3),
        wow_state::entities::EntityState {
            id: EntityId(3),
            ground_effect: Some(Box::new(
                wow_state::ground_effects::GroundEffectObservation {
                    caster: EntityId(2),
                    spell_id: 5740,
                    position: proof.endpoint,
                    radius_yards: 2.,
                    damage: None,
                    ticks: None,
                    server_cast_time_ms: Some(1),
                    observed_at_ms: Millis::wall_clock_now().0,
                    expires_at_ms: None,
                },
            )),
            ..Default::default()
        },
    );
    let (mut engine, _) = test_engine(Mission::goal(MissionId(1), "candidate risk fixture"), state);
    let work = engine.set_work(QuestWorkKey::TravelToObjective {
        quest: 0,
        objective: 0,
        destination: maze.goal,
    });
    engine.queue_world_movement(
        maze.goal,
        0.6,
        None,
        PlanOrigin::SystemPolicy,
        work,
        MovementPurpose::SearchArea,
    );
    let dangerous = engine.ground_route_risk(
        engine.pending_movement.as_ref().unwrap(),
        wow_navigation::LocomotionMode::Ground,
    );
    assert!(!dangerous.allows_route(request.current, proof.segment.points()));
    assert!(
        ground_candidate::CandidateEvidence::current_exact_ahead_pair(
            scope, &proof, &history, &dangerous
        )
        .is_none()
    );

    // The fixture owns this temporary model. Change the source identity,
    // not a real game asset, after both true checked strips were produced.
    let file = maze.root.join("vmaps/fixture.m2.vmo");
    let mut bytes = fs::read(&file).unwrap();
    bytes.push(0);
    fs::write(file, bytes).unwrap();
    assert!(!proof.captured_assets_current());
    assert!(
        ground_candidate::CandidateEvidence::current_exact_ahead_pair(
            scope, &proof, &history, &risk
        )
        .is_none()
    );
}

#[test]
fn phase3_later_wall_actual_admitted_pair() {
    let maze = Maze::create_later_wall();
    let c = maze.controller();
    let request = wow_navigation::GroundStaticJoinRequest {
        context: wow_navigation::GroundPreviewContext {
            stamp: ValidityStamp::default(),
            character: 1,
        },
        current: maze.start,
        destination: maze.goal.point,
        maximum_step: 0.7,
        acceptable_range: 0.6,
        use_3d_arrival: true,
    };
    let raw = c
        .plan_route_cancellable(maze.start, maze.goal.point, &|| false)
        .unwrap();
    let preview = c.preview_ground_route_prefix(&raw, maze.start, 0.7, 0.6, true, &|| false);
    println!("LATER DIRECT PREVIEW {preview:?}");
    assert!(preview.is_ok());
    let checked = |raw: &wow_navigation::PlannedRoute| {
        let mut first = c.checked_ground_horizon(raw, request, &|| false, |_, _| true)?;
        let mut chain = Vec::new();
        let mut hint = first.continuation_hint.clone();
        let mut here = first.endpoint;
        for _ in 0..3 {
            let Some(raw) = hint.take() else {
                break;
            };
            let Some(next) = c.checked_ground_horizon(
                &raw,
                wow_navigation::GroundStaticJoinRequest {
                    current: here,
                    ..request
                },
                &|| false,
                |_, _| true,
            ) else {
                break;
            };
            here = next.endpoint;
            hint = next.continuation_hint.clone();
            chain.push(next);
        }
        let mut tail = None;
        for mut next in chain.into_iter().rev() {
            next.prepared = tail;
            tail = Some(Box::new(next));
        }
        first.prepared = tail;
        Some(first)
    };
    let first = checked(&raw).unwrap();
    let direct = wow_navigation::GroundCandidateObservation::from_checked(
        request,
        Some(&first),
        None,
        false,
    );
    assert!(matches!(
        direct.continuation,
        wow_navigation::GroundObservedContinuation::KnownNegative(_)
    ));
    assert!(direct.checked_strips >= 2);
    let initial_ordinary = c
        .checked_ground_horizon(&raw, request, &|| false, |_, _| true)
        .unwrap();
    let scope = ground_candidate::CandidateScope {
        request,
        movement: 1,
        work: 1,
        installed_revision: None,
    };
    let mut history = ground_history::Trail::default();
    history.observe(request.current.point);
    let risk = ground_effect_route::GroundRouteRisk::default();
    let mut retained_alternate = None;
    let mut retained_arrival = None;
    let (frame, assets) = c
        .sample_independent_local_vision(maze.start, maze.start.orientation)
        .unwrap();
    assert!(assets.as_ref().is_some_and(|a| a.current()));
    let normal = frame.assess_route(
        Instant::now(),
        maze.start,
        maze.start.orientation,
        raw.points(),
    );
    println!("LATER DIRECT {direct:?} actual_frame {normal:?}");
    let ranked = c.rank_goal_openings(
        maze.start,
        maze.goal.point,
        0.6,
        Some(&raw),
        &frame.ranked_openings(),
        &|| false,
    );
    println!("LATER RANKED {ranked:?}");
    for (i, opening) in ranked.into_iter().enumerate() {
        let Ok(plan) =
            c.plan_ground_route_via(maze.start, opening.point, maze.goal.point, &|| false)
        else {
            continue;
        };
        let preview = c.preview_ground_route_prefix(&plan, maze.start, 0.7, 0.6, true, &|| false);
        let proof = checked(&plan);
        let evidence = wow_navigation::GroundCandidateObservation::from_checked(
            request,
            proof.as_ref(),
            None,
            false,
        );
        let vision = frame.assess_route(
            Instant::now(),
            maze.start,
            maze.start.orientation,
            plan.points(),
        );
        let preferred = normal
            .zip(vision)
            .is_some_and(|(n, a)| a.preference_over(n));
        println!(
            "LATER VIA #{i} {:?} preview{preview:?} {evidence:?} legacy{preferred} frame{vision:?}",
            opening.point
        );
        if i == 0 {
            assert!(preview.is_ok());
            assert_eq!(
                evidence.continuation,
                wow_navigation::GroundObservedContinuation::Arrived
            );
            assert!(
                preferred,
                "actual legacy fixture parity, no empirical legacy defect"
            );
            let initial_alternate = c
                .checked_ground_horizon(&plan, request, &|| false, |_, _| true)
                .unwrap();
            let started = Instant::now();
            let verified = ground_candidate::verify_existing_arrival_preference(
                &c,
                scope,
                (&initial_ordinary, &initial_alternate),
                false,
                &history,
                &risk,
                &|| started.elapsed() >= Duration::from_millis(100),
            )
            .expect("actual exact current stronger arrival proof");
            assert!(
                verified.prefer_alternate,
                "forced legacy false tests policy, not actual legacy failure"
            );
            assert_eq!(
                wow_navigation::GroundCandidateObservation::from_checked(
                    request,
                    Some(&verified.proof),
                    None,
                    false
                )
                .continuation,
                wow_navigation::GroundObservedContinuation::Arrived
            );
            assert!(verified.proof.prepared.is_some());
            println!("PHASE3 REVALIDATED ACTUAL elapsed {:?}", started.elapsed());
            // Symmetric actual proof pair; forced legacy true does not select
            // a known blocked alternate over a verified ordinary arrival.
            let symmetric = ground_candidate::verify_existing_arrival_preference(
                &c,
                scope,
                (&initial_alternate, &initial_ordinary),
                true,
                &history,
                &risk,
                &|| false,
            )
            .unwrap();
            assert!(!symmetric.prefer_alternate);
            let mut wrong = scope;
            wrong.request.context.character += 1;
            assert!(
                ground_candidate::verify_existing_arrival_preference(
                    &c,
                    wrong,
                    (&initial_ordinary, &initial_alternate),
                    false,
                    &history,
                    &risk,
                    &|| false
                )
                .is_none()
            );
            assert!(
                ground_candidate::verify_existing_arrival_preference(
                    &c,
                    scope,
                    (&initial_ordinary, &initial_alternate),
                    false,
                    &history,
                    &risk,
                    &|| true
                )
                .is_none()
            );
            let mut returning = ground_history::Trail::default();
            let revisit = initial_alternate.segment.points()[1];
            returning.observe(revisit);
            returning.observe(Vec3::new(revisit.x + 12., revisit.y, revisit.z));
            returning.observe(request.current.point);
            assert!(
                ground_candidate::verify_existing_arrival_preference(
                    &c,
                    scope,
                    (&initial_ordinary, &initial_alternate),
                    false,
                    &returning,
                    &risk,
                    &|| false
                )
                .is_none()
            );
            retained_alternate = Some(initial_alternate);
            retained_arrival = Some(ground_candidate::StagedArrivalPreference {
                ordinary: raw.clone(),
                alternate: plan.clone(),
                alternate_via: opening.point,
                legacy_preferred: false,
                verified,
                elapsed_us: started.elapsed().as_micros(),
            });
        }
    }
    let initial_alternate = retained_alternate.expect("actual existing arriving opening");
    // Model an asset replacement after both sequential geometry revalidations,
    // before the final metadata fence that permits an atomic preference choice.
    let mut blocked_chain = first;
    let staged = retained_arrival.expect("verified arriving chain");
    let mut arriving_chain = staged.verified.proof.clone();
    let legacy = (None, raw.clone());
    // Staging cannot change the legacy selected plan. A different selected
    // family, cancellation or stale token leaves that original untouched.
    assert_eq!(
        staged.current_choice(&c, request, Some(&legacy), false),
        Some((Some(staged.alternate_via), &staged.alternate))
    );
    assert!(
        staged
            .current_choice(&c, request, Some(&legacy), true)
            .is_none()
    );
    let other = (Some(staged.alternate_via), staged.alternate.clone());
    assert!(
        staged
            .current_choice(&c, request, Some(&other), false)
            .is_none()
    );
    let arrival = wow_navigation::GroundObservedContinuation::Arrived;
    assert!(c.revalidate_candidate_continuation(
        request,
        &mut blocked_chain,
        direct.continuation,
        &|| false
    ));
    assert!(c.revalidate_candidate_continuation(request, &mut arriving_chain, arrival, &|| false));
    assert!(c.candidate_continuation_assets_current(request, &blocked_chain, direct.continuation));
    assert!(c.candidate_continuation_assets_current(request, &arriving_chain, arrival));
    let file = maze.root.join("vmaps/fixture.m2.vmo");
    let mut bytes = fs::read(&file).unwrap();
    bytes.push(0);
    fs::write(file, bytes).unwrap();
    assert!(!c.candidate_continuation_assets_current(request, &blocked_chain, direct.continuation));
    assert!(!c.candidate_continuation_assets_current(request, &arriving_chain, arrival));
    assert!(
        staged
            .current_choice(&c, request, Some(&legacy), false)
            .is_none()
    );
    assert_eq!(legacy, (None, raw));
    assert!(
        ground_candidate::verify_existing_arrival_preference(
            &c,
            scope,
            (&initial_ordinary, &initial_alternate),
            false,
            &history,
            &risk,
            &|| false
        )
        .is_none()
    );
}

#[tokio::test]
async fn phase3_later_wall_actual_lane() {
    let maze = Maze::create_later_wall();
    let metric = Box::pin(drive(&maze, false, Duration::from_secs(20))).await;
    println!("PHASE3 VERIFIED ACTUAL LANE {metric:?}");
    assert!(metric.arrived);
    assert_eq!(metric.stops_before_exit, 0);
    let first = metric
        .first_route_endpoint
        .expect("actual first installed checked endpoint");
    let legacy_exact = Vec3::new(21.166374, -53.821747, 0.);
    assert!(
        first.distance(legacy_exact) < 0.01,
        "verified arrival must preserve the existing exact selected candidate: {first:?}"
    );
    assert!(
        metric.arc < 18.,
        "verified arrival must not fall into the much longer unrelated local bypass: {metric:?}"
    );
}

// Test-only exact recorded static quest replay, unchanged acceptance.
#[tokio::test]
#[ignore = "requires deployed map/mmaps/vmaps and actual captured static source"]
async fn coldridge_actual_static_420() {
    Box::pin(drive_coldridge_actual_static(
        420,
        Vec3::new(-6216.4736, 119.71379, 431.66125),
        -1.26255,
        Vec3::new(-5644.37, -499.163, 396.752),
    ))
    .await;
}

#[tokio::test]
#[ignore = "requires deployed map/mmaps/vmaps and actual captured static source"]
async fn coldridge_actual_static_2160() {
    Box::pin(drive_coldridge_actual_static(
        2160,
        Vec3::new(-6213.465, 118.51604, 431.66122),
        -0.42314088,
        Vec3::new(-5590.81, -523.344, 399.735),
    ))
    .await;
}

async fn drive_coldridge_actual_static(quest: u32, point: Vec3, orientation: f32, goal: Vec3) {
    let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
    let controller = wow_navigation::MovementController::new_with_mmaps_and_vmaps(
        wow_navigation::TerrainSampler::new(root.join("maps")).unwrap(),
        root.join("mmaps"),
        root.join("vmaps"),
    )
    .unwrap()
    .with_maximum_step(0.7);
    let origin = WorldPosition {
        map: 0,
        point,
        orientation,
    };
    let destination = WorldPosition {
        point: goal,
        orientation: 0.,
        ..origin
    };
    let (mut engine, mut out) = combat_engine();
    engine.movement_controller = Some(controller.clone());
    engine = engine.with_travel_data_source(&root.join("dbc"));
    engine.runtime_tuning.movement.path_straightness = 0.7;
    let replay_logger = std::env::var_os("WOW_ENTRANCE_REPLAY_DIAGNOSTICS").map(|dir| {
        let path =
            std::path::PathBuf::from(dir).join(format!("coldridge-actual-static-{quest}.jsonl"));
        DiagnosticLogger::new(
            "coldridge-actual-static",
            [(DiagnosticStream::Navigation, LaneId(1), path)],
        )
    });
    if let Some(logger) = &replay_logger {
        engine = engine.with_diagnostics(logger.clone());
    }
    let state = &mut engine.state.authoritative;
    state.position.player = Some(origin);
    state.position.provenance = MovementProvenance::Server;
    state.position.client_time = 100;
    state.position.run_speed_yards_per_second = Some(7.);
    state.transport.attached = Some(false);
    state.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
    state.entities.0.retain(|id, _| *id == EntityId(1));
    state.entities.0.get_mut(&EntityId(1)).unwrap().position = Some(origin);
    state.quests.active.clear();
    state.quests.giver_status.clear();
    state.quests.journal_authoritative = true;
    state.quests.active.insert(
        quest,
        wow_state::quests::QuestProgress {
            complete: true,
            ..Default::default()
        },
    );
    engine.observe_vision_player_pose(origin, 100, true);
    let key = QuestWorkKey::TurnIn { quest };
    let work = engine.set_work(key.clone());
    engine.queue_world_movement(
        destination,
        3.75,
        Some(GameplayCommand::QueryQuestGivers),
        PlanOrigin::SystemPolicy,
        work,
        MovementPurpose::SearchArea,
    );
    let mut prior = vec![(point, 0.)];
    let mut walked = 0.;
    let mut steps = 0;
    let mut stops = 0;
    let mut arrived = false;
    let began = Instant::now();
    let mut cadence = tokio::time::interval(MOVEMENT_STEP_INTERVAL);
    cadence.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    while began.elapsed() < Duration::from_secs(300) && steps < 2500 {
        cadence.tick().await;
        let Some(m) = engine.pending_movement.as_ref() else {
            break;
        };
        assert_eq!(m.destination, destination);
        assert_eq!(m.requested_goal.point, goal);
        assert_eq!(m.runtime.destination, destination);
        assert_eq!(m.work.key, key);
        assert_eq!(m.acceptable_range, 3.75);
        assert_eq!(m.resume, Some(GameplayCommand::QueryQuestGivers));
        let previous = m.last_step;
        assert!(Box::pin(engine.tick_movement()).await);
        let Ok(WorkerToProxy::Action(action)) = out.try_recv() else {
            continue;
        };
        let actual = engine.state.authoritative.position.player.unwrap();
        match *action.command() {
            GameplayCommand::FaceDirection { .. } => {
                Box::pin(replay_ground_action(&mut engine, &action, true)).await;
            }
            GameplayCommand::StopMovement => {
                stops += 1;
                settle_test_owned_stop(&mut engine, &action).await;
            }
            GameplayCommand::MoveTo(next) => {
                assert!(controller.positively_checked_ground_step(actual, next));
                let clearance = controller.geometry_snapshot().unwrap()["static_clearance"].clone();
                if clearance == "separating" {
                    let movement = engine.pending_movement.as_ref().unwrap();
                    assert!(!movement.horizon_route);
                    let e = movement
                        .short_recovery
                        .as_ref()
                        .and_then(|v| v.separation.as_ref())
                        .expect("exact typed separation proof");
                    let context = wow_navigation::GroundPreviewContext {
                        stamp: engine.state.stamp(),
                        character: engine.state.authoritative.session.character_guid.unwrap(),
                    };
                    assert!(e.witness.matches(context, actual, goal));
                } else {
                    assert_eq!(clearance, "clear");
                }
                let m = engine.pending_movement.as_ref().unwrap();
                assert!(
                    engine
                        .ground_route_risk(m, wow_navigation::LocomotionMode::Ground)
                        .allows_step(actual, next)
                );
                let distance = actual.point.distance(next);
                let budget = movement_step_distance(
                    7.,
                    previous,
                    m.last_step.unwrap(),
                    wow_navigation::LocomotionMode::Ground,
                );
                assert!(distance > 0. && distance <= budget + 0.001);
                walked += distance;
                for &(old, arc) in &prior {
                    assert!(
                        walked - arc < 3. || old.distance(next) >= 0.85,
                        "loop step {steps} {next:?} old {old:?}"
                    );
                }
                if prior.len() >= 2 {
                    let a = prior[prior.len() - 2].0;
                    let b = actual.point;
                    let (dx, dy, ex, ey) = (b.x - a.x, b.y - a.y, next.x - b.x, next.y - b.y);
                    assert!(
                        dx * ex + dy * ey >= -0.65 * dx.hypot(dy) * ex.hypot(ey),
                        "reversal step{steps} {a:?}->{b:?}->{next:?}"
                    );
                }
                prior.push((next, walked));
                steps += 1;
                let current = Box::pin(replay_ground_action(&mut engine, &action, true)).await;
                assert_eq!(current.point, next);
                if steps % 100 == 0 {
                    eprintln!(
                        "ACTUAL STATIC {quest} step{steps} walked{walked} stops{stops} at{next:?} remaining{}",
                        next.distance(goal)
                    );
                }
                if next.distance(goal) <= 3.75 {
                    arrived = true;
                    break;
                }
            }
            ref other => panic!("unexpected static search action {other:?}"),
        }
    }
    engine.cancel_route_job();
    if let Some(logger) = &replay_logger {
        logger.flush();
    }
    let terminal = engine.state.authoritative.position.player.unwrap();
    eprintln!(
        "ACTUAL STATIC {quest} arrival{arrived} steps{steps} walked{walked} stops{stops} terminal{:?} remaining{} wait{:?} elapsed{:?}",
        terminal.point,
        terminal.point.distance(goal),
        engine.last_wait_reason,
        began.elapsed()
    );
    assert!(arrived && terminal.point.distance(goal) <= 3.75);
}

#[test]
fn directed_corridor_captures_actual_raw_generation_without_changing_points_or_permission() {
    use wow_navigation::detour::{DirectedCorridorSource, NavigationData};
    for known in [false, true] {
        let maze = Maze::create(known, false);
        let controller = maze.controller();
        let plain = NavigationData::new(maze.root.join("mmaps")).unwrap();
        let xyz = |p: Vec3| (p.x, p.y, p.z);
        let raw = controller
            .plan_route_cancellable(maze.start, maze.goal.point, &|| false)
            .unwrap();
        let points = plain
            .route(
                maze.start.map,
                xyz(maze.start.point),
                xyz(maze.goal.point),
                false,
            )
            .unwrap();
        assert_eq!(
            raw.points(),
            points
                .into_iter()
                .map(|p| Vec3::new(p[0], p[1], p[2]))
                .collect::<Vec<_>>()
        );
        let legs = raw
            .directed_corridor()
            .expect("actual route generator retained corridor");
        assert_eq!(legs.len(), 1);
        let forward = &legs[0];
        assert_eq!(
            forward.source,
            if known {
                DirectedCorridorSource::OrderedGraph
            } else {
                DirectedCorridorSource::DirectSamples
            }
        );
        assert!(forward.assets_current());
        assert!(!forward.edges.is_empty());
        assert_eq!(forward.requested_goal, maze.goal.point);
        assert_eq!(forward.start, forward.edges.first().unwrap().from);
        assert_eq!(forward.goal, forward.edges.last().unwrap().to);
        assert!(forward.edges.windows(2).all(|p| p[0].to == p[1].from));
        assert!(
            forward
                .edges
                .iter()
                .all(|e| e.from.identity.map_id == maze.start.map
                    && e.to.identity.map_id == maze.start.map
                    && e.boundary.is_some())
        );
        assert!(
            forward
                .graph_weighted_cost
                .is_some_and(|c| c.is_finite() && c > 0.)
        );
        let reverse_raw = controller
            .plan_route_cancellable(maze.goal, maze.start.point, &|| false)
            .unwrap();
        let reverse = &reverse_raw.directed_corridor().unwrap()[0];
        assert_eq!(forward.start, reverse.goal);
        assert_eq!(forward.goal, reverse.start);
        assert_eq!(forward.edges.len(), reverse.edges.len());
        for (a, b) in forward.edges.iter().zip(reverse.edges.iter().rev()) {
            assert_eq!(a.from, b.to);
            assert_eq!(a.to, b.from);
        }
        if !known {
            // Graph connection is not VMAP clearance. It cannot grant a raw
            // tail or an arrival; checked physical proof stops before the wall.
            let request = wow_navigation::GroundStaticJoinRequest {
                context: wow_navigation::GroundPreviewContext {
                    stamp: ValidityStamp::default(),
                    character: 1,
                },
                current: maze.start,
                destination: maze.goal.point,
                maximum_step: 0.7,
                acceptable_range: 0.6,
                use_3d_arrival: true,
            };
            let checked = controller
                .checked_ground_horizon(&raw, request, &|| false, |_, _| true)
                .unwrap();
            assert!(checked.endpoint.point.distance(maze.goal.point) > 0.6);
            assert!(checked.segment.requires_replan_at_end());
            assert!(checked.segment.directed_corridor().is_some());
            assert!(
                !checked
                    .segment
                    .points()
                    .iter()
                    .any(|&p| p.distance(maze.goal.point) <= 0.6)
            );
        }
        let asset = maze.root.join("mmaps/0003132.mmtile");
        let mut bytes = fs::read(&asset).unwrap();
        bytes.push(0);
        fs::write(asset, bytes).unwrap();
        assert!(!forward.assets_current());
        assert!(!reverse.assets_current());
    }
}

fn straight_directed_corridor_fixture() -> Maze {
    directed_corridor(false)
}

fn directed_corridor(closed_rear: bool) -> Maze {
    let root = Maze::fixture_root();
    let cells = (0..6).map(|x| (x, 0)).collect::<Vec<_>>();
    let mut walls = vec![
        ([X - 0.75, Y - 0.75], [X + 24.75, Y - 0.75]),
        ([X + 24.75, Y - 0.75], [X + 24.75, Y + 4.75]),
        ([X + 24.75, Y + 4.75], [X - 0.75, Y + 4.75]),
        ([X - 0.75, Y + 4.75], [X - 0.75, Y - 0.75]),
    ];
    if closed_rear {
        walls.push(([X + CELL, Y - 0.75], [X + CELL, Y + CELL + 0.75]));
    }
    Maze::write_fixture(
        root,
        cells,
        walls,
        center((i32::from(closed_rear), 0)),
        center((5, 0)),
    )
}
#[tokio::test]
async fn directed_corridor_receipts_advance_only_actual_owned_crossings_across_rollover() {
    let maze = straight_directed_corridor_fixture();
    let metric = Box::pin(drive(&maze, false, Duration::from_secs(12))).await;
    println!("DIRECTED ACTUAL RECEIPTS {metric:?}");
    assert!(metric.arrived);
    assert_eq!(metric.stops_before_exit, 0);
    assert!(
        metric.directed_max >= 2,
        "actual accepted portal receipts must advance ordered occurrences"
    );
    assert!(
        metric.directed_after_rollover > 2,
        "same original corridor must survive real checked seam replacement"
    );
}

#[tokio::test]
async fn directed_multileg_actual_receipts_keep_independent_graph_scope() {
    let maze = straight_directed_corridor_fixture();
    // A short exact contact inside the first named support, rather than
    // relying on a near-waypoint skipped by normal movement.
    let via = Vec3::new(
        maze.start.point.x + 0.7,
        maze.start.point.y,
        maze.start.point.z,
    );
    let raw = maze
        .controller()
        .plan_ground_route_via(maze.start, via, maze.goal.point, &|| false)
        .unwrap();
    eprintln!(
        "MULTILEG capture connected {:?} independent {}",
        raw.directed_corridor().map(|x| x.len()),
        raw.independent_directed_legs_summary()
    );
    let metric = Box::pin(drive_with_directed_fault(
        &maze,
        false,
        Duration::from_secs(12),
        None,
        Some(via),
    ))
    .await;
    eprintln!("MULTILEG actual {metric:?}");
    assert!(metric.arrived && metric.stops_before_exit == 0);
    assert!(metric.directed_max >= 2);
}
#[tokio::test]
async fn directed_multileg_skipped_join_never_claims_actual_receipt() {
    let maze = straight_directed_corridor_fixture();
    let via = Vec3::new(
        maze.start.point.x + 0.35,
        maze.start.point.y,
        maze.start.point.z,
    );
    let metric = Box::pin(drive_with_directed_fault(
        &maze,
        false,
        Duration::from_secs(12),
        None,
        Some(via),
    ))
    .await;
    assert!(metric.arrived && metric.stops_before_exit == 0);
    assert_eq!(
        metric.directed_max, 0,
        "normal checked .7 step skipped exact join; no graph occurrence credit"
    );
}

#[test]
#[ignore = "deployed assets; exact captured unequal via projection"]
fn directed_independent_via_capture_preserves_unverified_join() {
    let root = PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
    let controller = wow_navigation::MovementController::new_with_mmaps_and_vmaps(
        wow_navigation::TerrainSampler::new(root.join("maps")).unwrap(),
        root.join("mmaps"),
        root.join("vmaps"),
    )
    .unwrap();
    let origin = WorldPosition {
        map: 0,
        point: Vec3::new(
            f32::from_bits(0xc5c22bb8),
            f32::from_bits(0x42ed0836),
            f32::from_bits(0x43d7d4a3),
        ),
        orientation: f32::from_bits(0xbed8a5ec),
    };
    let via = Vec3::new(
        f32::from_bits(0xc5c20b54),
        f32::from_bits(0x42d37348),
        f32::from_bits(0x43d7d4a3),
    );
    let goal = Vec3::new(
        f32::from_bits(0xc5aeb67b),
        f32::from_bits(0xc402d604),
        f32::from_bits(0x43c7de14),
    );
    let raw = controller
        .plan_ground_route_via(origin, via, goal, &|| false)
        .unwrap();
    let independent = raw.independent_directed_legs_summary();
    eprintln!(
        "ACTUAL UNEQUAL VIA {} points {}",
        independent,
        raw.points().len()
    );
    assert!(raw.directed_corridor().is_none());
    assert_eq!(independent["join"], "unknown");
    assert_eq!(independent["legs"].as_array().unwrap().len(), 2);
    let request = wow_navigation::GroundStaticJoinRequest {
        context: wow_navigation::GroundPreviewContext {
            stamp: ValidityStamp::default(),
            character: 1,
        },
        current: origin,
        destination: goal,
        maximum_step: 0.7,
        acceptable_range: 3.75,
        use_3d_arrival: true,
    };
    let horizon = controller
        .checked_ground_horizon(&raw, request, &|| false, |_, _| true)
        .unwrap();
    assert!(horizon.segment.directed_corridor().is_none());
    assert_eq!(
        horizon.segment.independent_directed_legs_summary(),
        independent
    );
    let track = wow_navigation::DirectedCorridorTrack::from_horizon(&horizon).unwrap();
    assert!(track.observed_occurrence().is_none());
}
#[tokio::test]
async fn directed_corridor_receipts_reject_actual_faulted_crossing_actions() {
    for fault in [
        DirectedReceiptFault::AssetChanged,
        DirectedReceiptFault::OwnerChanged,
        DirectedReceiptFault::IndependentServer,
        DirectedReceiptFault::TransportRejected,
    ] {
        let maze = straight_directed_corridor_fixture();
        let metric = Box::pin(drive_with_directed_fault(
            &maze,
            false,
            Duration::from_secs(8),
            Some(fault),
            None,
        ))
        .await;
        assert!(
            metric.directed_fault_tested,
            "actual pending crossing action required {fault:?}"
        );
        assert_eq!(
            metric.directed_max, 0,
            "first faulted crossing must not count"
        );
        println!("DIRECTED RECEIPT FAULT {fault:?} {metric:?}");
    }
}

#[tokio::test]
async fn directed_multileg_join_receipt_rejects_actual_faults() {
    for fault in [
        DirectedReceiptFault::AssetChanged,
        DirectedReceiptFault::OwnerChanged,
        DirectedReceiptFault::IndependentServer,
        DirectedReceiptFault::TransportRejected,
    ] {
        let maze = straight_directed_corridor_fixture();
        let via = Vec3::new(
            maze.start.point.x + 0.7,
            maze.start.point.y,
            maze.start.point.z,
        );
        let metric = Box::pin(drive_with_directed_fault(
            &maze,
            false,
            Duration::from_secs(8),
            Some(fault),
            Some(via),
        ))
        .await;
        assert!(
            metric.directed_fault_tested,
            "pending exact join receipt required: {fault:?}"
        );
        assert_eq!(
            metric.directed_max, 0,
            "faulted join must not advance: {fault:?}"
        );
    }
}
#[test]
#[ignore = "requires deployed geometry; bounded projected earlier-seam diagnostic, no route adoption"]
fn directed_coldridge_earlier_seam_pair_diagnostic() {
    let root = PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
    for (quest, point, orientation, goal, expected_seam) in [
        (
            420,
            Vec3::new(-6216.4736, 119.71379, 431.66125),
            -1.26255,
            Vec3::new(-5644.37, -499.163, 396.752),
            Vec3::new(-6_210.143_6, 113.12128, 431.78616),
        ),
        (
            2160,
            Vec3::new(-6213.465, 118.51604, 431.66122),
            -0.42314088,
            Vec3::new(-5590.81, -523.344, 399.735),
            Vec3::new(-6210.208, 109.74006, 432.33435),
        ),
    ] {
        let controller = wow_navigation::MovementController::new_with_mmaps_and_vmaps(
            wow_navigation::TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap()
        .with_maximum_step(0.7);
        let origin = WorldPosition {
            map: 0,
            point,
            orientation,
        };
        let destination = WorldPosition {
            point: goal,
            orientation: 0.,
            ..origin
        };
        let (mut engine, _) = combat_engine();
        engine.movement_controller = Some(controller.clone());
        engine = engine.with_travel_data_source(&root.join("dbc"));
        let state = &mut engine.state.authoritative;
        state.position.player = Some(origin);
        state.position.provenance = MovementProvenance::Server;
        state.position.client_time = 100;
        state.position.run_speed_yards_per_second = Some(7.);
        state.transport.attached = Some(false);
        state.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
        state.entities.0.retain(|id, _| *id == EntityId(1));
        state.entities.0.get_mut(&EntityId(1)).unwrap().position = Some(origin);
        state.quests.active.clear();
        state.quests.journal_authoritative = true;
        state.quests.active.insert(
            quest,
            wow_state::quests::QuestProgress {
                complete: true,
                ..Default::default()
            },
        );
        let work = engine.set_work(QuestWorkKey::TurnIn { quest });
        engine.queue_world_movement(
            destination,
            3.75,
            Some(GameplayCommand::QueryQuestGivers),
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );
        let m = engine.pending_movement.as_ref().unwrap();
        let context = engine
            .ordinary_ground_prefix_context(m, wow_navigation::LocomotionMode::Ground)
            .unwrap();
        let risk = engine.ground_route_risk(m, wow_navigation::LocomotionMode::Ground);
        let trail = engine.ground_history.trail(m, context);
        trail.observe(origin.point);
        let trail = trail.clone();
        let init = Instant::now();
        let stop = || init.elapsed() >= FIXTURE_RECONSTRUCTION_GUARD;
        let request = wow_navigation::GroundStaticJoinRequest {
            context,
            current: origin,
            destination: goal,
            maximum_step: 0.7,
            acceptable_range: 3.75,
            use_3d_arrival: true,
        };
        let raw = controller
            .plan_route_cancellable(origin, goal, &stop)
            .unwrap();
        let base = raw.directed_corridor().unwrap();
        let first = if quest == 420 {
            controller.checked_ground_horizon(&raw, request, &stop, |a, b| risk.allows_step(a, b))
        } else {
            let (_, blocked) =
                controller.preview_ground_bypass_candidate(&raw, request, false, &stop);
            let Some(blocked) = blocked else {
                eprintln!("DIRECTED SEAM {quest} no static witness");
                continue;
            };
            controller
                .plan_local_bypass_admitted(
                    &blocked,
                    &stop,
                    |a, b| risk.allows_step(a, b),
                    |plan| {
                        !trail.returns(plan.points()) && risk.allows_route(origin, plan.points())
                    },
                    |plan| {
                        controller
                            .checked_ground_horizon(plan, request, &stop, |a, b| {
                                risk.allows_step(a, b)
                            })
                            .is_some()
                    },
                )
                .ok()
                .flatten()
                .and_then(|b| {
                    controller.checked_ground_horizon(&b.plan, request, &stop, |a, b| {
                        risk.allows_step(a, b)
                    })
                })
        };
        let Some(first) = first else {
            eprintln!("DIRECTED SEAM {quest} no first proof");
            continue;
        };
        let arc = first
            .segment
            .measurements(origin)
            .unwrap()
            .planned_polyline
            .three_d_yards;
        eprintln!(
            "DIRECTED SEAM {quest} first actual checked {:?} expected {:?} arc{} raw{} hint{}",
            first.endpoint.point,
            expected_seam,
            arc,
            raw.rejection_identity(),
            first.continuation_hint.is_some()
        );
        if first.endpoint.point.distance(expected_seam) > 0.02 {
            eprintln!("DIRECTED SEAM {quest} not same captured seam; no comparator evidence");
            continue;
        }
        let retained = first
            .segment
            .directed_corridor()
            .is_some_and(|observed| std::ptr::eq(observed, base));
        let raw_first =
            controller.checked_ground_horizon(&raw, request, &stop, |a, b| risk.allows_step(a, b));
        eprintln!(
            "DIRECTED SEAM {quest} original Arc retained {retained} raw first points equal {}",
            raw_first
                .as_ref()
                .is_some_and(|r| r.segment.points() == first.segment.points())
        );
        let Some(projected) = trail.projected_exact_suffix(
            first.segment.points(),
            origin.point,
            first.endpoint.point,
        ) else {
            eprintln!("DIRECTED SEAM {quest} bad projected suffix");
            continue;
        };
        let seam = first.endpoint;
        let request = wow_navigation::GroundStaticJoinRequest {
            current: seam,
            ..request
        };
        let timing = HorizonPlanTiming::for_checked_suffix(
            arc,
            Some(7.),
            first
                .continuation_hint
                .as_ref()
                .is_some_and(|h| h.requires_replan_at_end()),
            route_budget(first.full_hint_cost),
        );
        let started = Instant::now();
        let stop = || started.elapsed() >= timing.optional;
        let check_chain = |raw: &wow_navigation::PlannedRoute| {
            let mut here = seam;
            let mut hint = Some(raw.clone());
            let mut chain = Vec::new();
            for _ in 0..4 {
                if stop() {
                    break;
                }
                let Some(raw) = hint.take() else { break };
                let Some(proof) = controller.checked_ground_horizon(
                    &raw,
                    wow_navigation::GroundStaticJoinRequest {
                        current: here,
                        ..request
                    },
                    &stop,
                    |a, b| risk.allows_step(a, b),
                ) else {
                    break;
                };
                here = proof.endpoint;
                hint = proof.continuation_hint.clone();
                chain.push(proof);
            }
            let mut result = None;
            for mut proof in chain.into_iter().rev() {
                proof.prepared = result;
                result = Some(Box::new(proof));
            }
            result.map(|p| *p)
        };
        let scope = ground_candidate::CandidateScope {
            request,
            movement: 1,
            work: 1,
            installed_revision: Some(1),
        };
        let evidence = |proof: Option<&wow_navigation::CheckedGroundHorizon>| {
            ground_candidate::CandidateEvidence::observe(
                scope,
                ground_candidate::CandidateSource::Ordinary,
                proof,
                false,
                &projected,
                &risk,
            )
            .summary()
        };
        let old_raw = first
            .continuation_hint
            .clone()
            .or_else(|| controller.plan_route_cancellable(seam, goal, &stop).ok());
        let old = old_raw.as_ref().and_then(check_chain);
        eprintln!(
            "DIRECTED SEAM {quest} old retained evidence {} elapsed{:?} budget{:?}",
            evidence(old.as_ref()),
            started.elapsed(),
            timing.optional
        );
        let mut admitted = 0;
        let base_edges = base.iter().flat_map(|c| &c.edges).collect::<Vec<_>>();
        let _=controller.local_ground_alternate(request,&stop,|candidate|{
            let Some(proof)=check_chain(candidate)else{return false;};
            admitted+=1;
            let candidate_edges=candidate.directed_corridor().map(|legs|legs.iter().flat_map(|c|&c.edges).collect::<Vec<_>>()).unwrap_or_default();
            let common=base_edges.iter().rev().zip(candidate_edges.iter().rev())
                .take_while(|(a,b)|a.from==b.from&&a.to==b.to&&a.boundary==b.boundary).count();
            let mut ends=vec![];let mut p=Some(&proof);
            while let Some(h)=p{ends.push((h.endpoint.point,h.segment.checked_segment_surfaces().and_then(|s|s.last()).copied().flatten().map(|s|s.identity)));p=h.prepared.as_deref();}
            let common_contact=if common>0{Some(base_edges[base_edges.len()-common].from.identity)}else{None};
            eprintln!("DIRECTED SEAM {quest} alternative{admitted} common_exact_suffix{common} contact{common_contact:?} checked{ends:?} evidence{} elapsed{:?}",evidence(Some(&proof)),started.elapsed());
            false
        });
        eprintln!(
            "DIRECTED SEAM {quest} completed alternatives{admitted} elapsed{:?} optional{:?}",
            started.elapsed(),
            timing.optional
        );
    }
}

#[tokio::test]
#[ignore = "requires deployed assets and captured actual trace; projected later-seam diagnostic only"]
async fn directed_coldridge_late_seam_exact_retained_diagnostic() {
    let root = PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
    let controller = wow_navigation::MovementController::new_with_mmaps_and_vmaps(
        wow_navigation::TerrainSampler::new(root.join("maps")).unwrap(),
        root.join("mmaps"),
        root.join("vmaps"),
    )
    .unwrap()
    .with_maximum_step(0.7);
    let capture = std::env::var_os("WOW_DIRECTED_CAPTURE")
        .expect("existing captured actual modeled receipt trace");
    let records = fs::read_to_string(capture)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .collect::<Vec<_>>();
    let record = |seq: u64| records.iter().find(|r| r["sequence"] == seq).unwrap();
    let source: WorldPosition = serde_json::from_value(record(275)["from"].clone()).unwrap();
    let goal: Vec3 = serde_json::from_value(record(275)["destination"]["point"].clone())
        .unwrap_or(Vec3::new(-5590.81, -523.344, 399.735));
    let destination = WorldPosition {
        point: goal,
        orientation: 0.,
        ..source
    };
    let (mut engine, mut output) = combat_engine();
    engine.movement_controller = Some(controller.clone());
    engine = engine.with_travel_data_source(&root.join("dbc"));
    let state = &mut engine.state.authoritative;
    state.position.player = Some(source);
    state.position.provenance = MovementProvenance::Server;
    state.position.client_time = 100;
    state.position.run_speed_yards_per_second = Some(7.);
    state.transport.attached = Some(false);
    state.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
    state.entities.0.retain(|id, _| *id == EntityId(1));
    state.entities.0.get_mut(&EntityId(1)).unwrap().position = Some(source);
    state.quests.active.clear();
    state.quests.journal_authoritative = true;
    state.quests.active.insert(
        2160,
        wow_state::quests::QuestProgress {
            complete: true,
            ..Default::default()
        },
    );
    let work = engine.set_work(QuestWorkKey::TurnIn { quest: 2160 });
    engine.queue_world_movement(
        destination,
        3.75,
        Some(GameplayCommand::QueryQuestGivers),
        PlanOrigin::SystemPolicy,
        work,
        MovementPurpose::SearchArea,
    );
    let m = engine.pending_movement.as_ref().unwrap();
    let context = engine
        .ordinary_ground_prefix_context(m, wow_navigation::LocomotionMode::Ground)
        .unwrap();
    let risk = engine.ground_route_risk(m, wow_navigation::LocomotionMode::Ground);
    let request = wow_navigation::GroundStaticJoinRequest {
        context,
        current: source,
        destination: goal,
        maximum_step: 0.7,
        acceptable_range: 3.75,
        use_3d_arrival: true,
    };
    let captured = record(325);
    let expected_seam: WorldPosition = serde_json::from_value(captured["origin"].clone()).unwrap();
    let captured_vias = captured["directed_corridor"]
        .as_array()
        .unwrap()
        .iter()
        .map(|leg| serde_json::from_value::<Vec3>(leg["requested_goal"].clone()).unwrap())
        .collect::<Vec<_>>();
    let start = Instant::now();
    let reconstruction_stop = || start.elapsed() >= FIXTURE_RECONSTRUCTION_GUARD;
    // Recreate by iterating the same existing generator and match the exact
    // original captured waypoint identities. This is reconstruction, not an
    // eligible new candidate or timing credit.
    let original = controller.local_ground_alternate(request, &reconstruction_stop, |candidate| {
        candidate.directed_corridor().is_some_and(|legs| {
            legs.len() == captured_vias.len()
                && legs
                    .iter()
                    .zip(&captured_vias)
                    .all(|(a, b)| a.requested_goal == *b)
        })
    });
    let Some(original) = original else {
        eprintln!("LATE SEAM original exact generated via not recreated");
        return;
    };
    let mut here = source;
    let mut hint = Some(original.clone());
    let mut preceding = None;
    for i in 0..4 {
        let Some(raw) = hint.take() else { break };
        let Some(first) = controller.checked_ground_horizon(
            &raw,
            wow_navigation::GroundStaticJoinRequest {
                current: here,
                ..request
            },
            &reconstruction_stop,
            |a, b| risk.allows_step(a, b),
        ) else {
            break;
        };
        eprintln!(
            "LATE SEAM reconstruction iter{i} raw{} from{:?} end{:?}",
            raw.rejection_identity()["identity"],
            here.point,
            first.endpoint.point
        );
        here = first.endpoint;
        hint = first.continuation_hint.clone();
        if here.point == expected_seam.point {
            preceding = Some(first);
            break;
        }
    }
    let Some(incoming) = preceding else {
        eprintln!("LATE SEAM exact retained seam not reproduced; no comparator");
        return;
    };
    let Some(retained) = hint else {
        eprintln!("LATE SEAM no exact raw tail");
        return;
    };
    if retained.rejection_identity()["identity"] != captured["raw"]["identity"] {
        eprintln!(
            "LATE SEAM retained raw mismatch actual {} expected {}; no comparator",
            retained.rejection_identity()["identity"],
            captured["raw"]["identity"]
        );
        return;
    }
    let actual_origin: WorldPosition = serde_json::from_value(record(322)["from"].clone()).unwrap();
    assert_eq!(
        incoming.segment.points().first(),
        Some(&actual_origin.point)
    );
    let mut trail = ground_history::Trail::default();
    for r in &records {
        if r["sequence"].as_u64().unwrap_or(0) >= 322 {
            break;
        }
        if r["record_type"] == "movement_step_selected" {
            let p: Vec3 = serde_json::from_value(r["from"].clone()).unwrap();
            trail.observe(p);
            let p: Vec3 = serde_json::from_value(r["to"].clone()).unwrap();
            trail.observe(p);
        }
    }
    trail.observe(actual_origin.point);
    let Some(projected) = trail.projected_exact_suffix(
        incoming.segment.points(),
        actual_origin.point,
        expected_seam.point,
    ) else {
        eprintln!("LATE SEAM incoming projected history conflict");
        return;
    };
    let arc = incoming
        .segment
        .measurements(actual_origin)
        .unwrap()
        .planned_polyline
        .three_d_yards;
    let timing = HorizonPlanTiming::for_checked_suffix(
        arc,
        Some(7.),
        retained.requires_replan_at_end(),
        route_budget(incoming.full_hint_cost),
    );
    let started = Instant::now();
    let stop = || started.elapsed() >= timing.optional;
    let request = wow_navigation::GroundStaticJoinRequest {
        current: expected_seam,
        ..request
    };
    let failure = std::cell::RefCell::new(None::<(WorldPosition, Vec3)>);
    let chain = |raw: &wow_navigation::PlannedRoute| {
        let mut here = expected_seam;
        let mut hint = Some(raw.clone());
        let mut chain = Vec::new();
        for _ in 0..4 {
            if stop() {
                break;
            }
            let Some(raw) = hint.take() else { break };
            let mut diag = wow_navigation::GroundHorizonDiagnostic::default();
            let proof = controller.checked_ground_horizon_observed(
                &raw,
                wow_navigation::GroundStaticJoinRequest {
                    current: here,
                    ..request
                },
                &stop,
                |a, b| risk.allows_step(a, b),
                &mut diag,
            );
            let Some(proof) = proof else {
                eprintln!("LATE SEAM zero next diagnostic {diag:?}");
                if let Some(value) = diag
                    .step_geometry
                    .as_ref()
                    .and_then(|g| g["probes"].as_array())
                    .and_then(|p| p.last())
                    && let Ok([x, y, z]) = serde_json::from_value::<[f32; 3]>(value.clone())
                {
                    *failure.borrow_mut() = Some((here, Vec3::new(x, y, z)));
                }
                break;
            };
            here = proof.endpoint;
            hint = proof.continuation_hint.clone();
            chain.push(proof);
        }
        let mut result = None;
        for mut proof in chain.into_iter().rev() {
            proof.prepared = result;
            result = Some(Box::new(proof));
        }
        result.map(|p| *p)
    };
    let scope = ground_candidate::CandidateScope {
        request,
        movement: 1,
        work: 1,
        installed_revision: Some(1),
    };
    let old = chain(&retained);
    let old_evidence = ground_candidate::CandidateEvidence::observe(
        scope,
        ground_candidate::CandidateSource::Ordinary,
        old.as_ref(),
        false,
        &projected,
        &risk,
    )
    .summary();
    eprintln!(
        "LATE SEAM exact raw retained origin {:?} arc{arc} old evidence{old_evidence} elapsed{:?} optional{:?}",
        expected_seam.point,
        started.elapsed(),
        timing.optional
    );
    if let Some(old) = old.as_ref() {
        let check = ground_candidate::prove_directed_obstruction_rejoin(
            &controller,
            scope,
            ground_candidate::ObstructionSource::Retained(old),
            &projected,
            &risk,
            |_, _| Vec::new(),
            &stop,
        );
        let (candidate, summary) = check
            .as_ref()
            .expect("later crossing with an independent onward strip");
        let relation = &summary["relation"];
        assert_eq!(relation["strict_strip"], 2);
        assert_eq!(relation["independent_successor_strips"], 1);
        assert_eq!(relation["actor_receipt"], false);
        assert_eq!(relation["movement_authority"], false);
        let mut truncated = candidate.clone();
        let crossing = truncated
            .prepared
            .as_deref_mut()
            .unwrap()
            .prepared
            .as_deref_mut()
            .unwrap();
        crossing.prepared = None;
        assert!(
            controller
                .projected_suffix_rejoin(request, old, &truncated, &|| false)
                .is_none()
        );
        eprintln!(
            "LATE SEAM ACTUAL SHARED CANDIDATE PROOF {:?} elapsed {:?}",
            check.as_ref().map(|(_, summary)| summary),
            started.elapsed()
        );
    }
    let mut portal_contacts = Vec::new();
    if old_evidence["observation"]["continuation"]["known_negative"].is_null() {
        let Some((from, to)) = *failure.borrow() else {
            eprintln!("LATE SEAM no exact rejected chord");
            return;
        };
        let Some(leg) = retained.directed_corridor().and_then(|legs| legs.last()) else {
            return;
        };
        let Some(contacts) = controller
            .diagnostic_later_portal_contacts_after_loaded_hole(leg, from, to, 0.7, &stop)
        else {
            eprintln!("LATE SEAM exact current loaded hole could not be independently confirmed");
            return;
        };
        eprintln!(
            "LATE SEAM independently current loaded hole contacts {contacts:?} elapsed {:?}",
            started.elapsed()
        );
        portal_contacts = contacts;
    }
    for (index, contact) in portal_contacts {
        if stop() {
            break;
        }
        let Ok(candidate) =
            controller.plan_ground_route_via(expected_seam, contact.point, goal, &stop)
        else {
            continue;
        };
        let Some(proof) = chain(&candidate) else {
            continue;
        };
        let ev = ground_candidate::CandidateEvidence::observe(
            scope,
            ground_candidate::CandidateSource::VisionVia,
            Some(&proof),
            false,
            &projected,
            &risk,
        );
        let mut p = Some(&proof);
        let mut endpoints = Vec::new();
        let mut exact_contact = false;
        while let Some(h) = p {
            exact_contact |= h.segment.points().contains(&contact.point);
            endpoints.push(h.endpoint.point);
            p = h.prepared.as_deref();
        }
        let a = retained
            .directed_corridor()
            .unwrap()
            .iter()
            .flat_map(|l| &l.edges)
            .collect::<Vec<_>>();
        let b = candidate
            .directed_corridor()
            .map(|legs| legs.iter().flat_map(|l| &l.edges).collect::<Vec<_>>())
            .unwrap_or_default();
        let common = a
            .iter()
            .rev()
            .zip(b.iter().rev())
            .take_while(|(a, b)| a.from == b.from && a.to == b.to && a.boundary == b.boundary)
            .count();
        let rejoin = old.as_ref().and_then(|old| {
            controller.diagnostic_projected_suffix_rejoin(request, old, &proof, &stop)
        });
        eprintln!("LATE SEAM portal{index} PROJECTED SUFFIX PROOF {rejoin:?}");
        eprintln!(
            "LATE SEAM portal{index} exact_contact{exact_contact} common{common} checked{endpoints:?} evidence{} elapsed{:?}",
            ev.summary(),
            started.elapsed()
        );
    }
    let mut candidates = 0;
    let _ = controller.local_ground_alternate(request, &stop, |candidate| {
        if let Some(proof) = chain(candidate) {
            candidates += 1;
            let ev = ground_candidate::CandidateEvidence::observe(
                scope,
                ground_candidate::CandidateSource::VisionVia,
                Some(&proof),
                false,
                &projected,
                &risk,
            );
            let a = retained
                .directed_corridor()
                .map(|legs| legs.iter().flat_map(|l| &l.edges).collect::<Vec<_>>())
                .unwrap_or_default();
            let b = candidate
                .directed_corridor()
                .map(|legs| legs.iter().flat_map(|l| &l.edges).collect::<Vec<_>>())
                .unwrap_or_default();
            let common = a
                .iter()
                .rev()
                .zip(b.iter().rev())
                .take_while(|(a, b)| a.from == b.from && a.to == b.to && a.boundary == b.boundary)
                .count();
            eprintln!(
                "LATE SEAM candidate{candidates} common{common} evidence{} elapsed{:?}",
                ev.summary(),
                started.elapsed()
            );
        }
        false
    });
    eprintln!(
        "LATE SEAM bounded existing generator candidates{candidates} elapsed{:?}",
        started.elapsed()
    );
    // Actual paced lane from the captured prior accepted origin, same exact
    // reconstructed incoming checked route and original operation budget.
    // No observed giver injection, no stage waypoint or substituted goal.
    let Some(log_path) = std::env::var_os("WOW_DIRECTED_LANE_LOG").map(PathBuf::from) else {
        return;
    };
    let logger = DiagnosticLogger::new(
        "directed-focused-lane",
        [(DiagnosticStream::Navigation, LaneId(1), log_path.clone())],
    );
    engine = engine.with_diagnostics(logger.clone());
    let mut incoming = incoming;
    assert!(controller.rebase_checked_ground_horizon(&mut incoming, actual_origin));
    let state = &mut engine.state.authoritative;
    state.position.player = Some(actual_origin);
    state.position.provenance = MovementProvenance::Server;
    state.position.client_time = 100;
    state.position.run_speed_yards_per_second = Some(7.);
    state.entities.0.get_mut(&EntityId(1)).unwrap().position = Some(actual_origin);
    let mut movement = engine.pending_movement.take().unwrap();
    movement.last_operational_pose = Some(actual_origin);
    movement.last_progress_position = Some(actual_origin.point);
    movement.last_player_client_time = Some(100);
    movement.progress_provenance = MovementProvenance::Server;
    movement.progress_source = Some("player");
    movement.progress_revision = Some(engine.state.authoritative.revision);
    let original_budget = record(284)["operation_budget_ms"].as_u64().unwrap();
    let elapsed =
        record(322)["unix_ms"].as_u64().unwrap() - records[0]["unix_ms"].as_u64().unwrap();
    movement.retry.operation_budget = Duration::from_millis(original_budget);
    movement.retry.started_at = Instant::now() - Duration::from_millis(elapsed);
    assert!(
        movement.runtime.replace_route(
            wow_navigation::Route {
                points: incoming.segment.points().to_vec(),
                cost: incoming
                    .segment
                    .measurements(actual_origin)
                    .unwrap()
                    .planned_polyline
                    .three_d_yards
            },
            engine.state.movement_epoch
        )
    );
    controller.install_checked_horizon_route(incoming.segment, actual_origin.point);
    let revision = controller.installed_route_revision().unwrap();
    movement.installed_route_evidence = Some(InstalledRouteEvidence {
        revision,
        stamp: engine.state.stamp(),
        character: engine.state.authoritative.session.character_guid,
        mover: engine.state.authoritative.control.mover,
    });
    movement.horizon_route = true;
    movement.rolling_horizon = Some(RollingHorizonState {
        endpoint: expected_seam,
        revision,
        requires_successor: true,
        hint: Some(retained),
        attempted_hint: false,
        attempted_opening: false,
        prepared: None,
        incumbent: None,
        protect_retained_turn: false,
        retreat_origin: None,
        residual_dispatch: None,
        last_turn_residual_index: 0,
        contact_split_index: 0,
        contact_split: None,
        stage_handoff: None,
        stage_prepared: None,
    });
    *engine.ground_history.trail(&movement, context) = trail;
    engine.pending_movement = Some(movement);
    engine.observe_vision_player_pose(actual_origin, 100, true);
    let began = Instant::now();
    let mut moves = 0;
    let mut walked = 0.;
    let mut stops = 0;
    let onward = Vec3::new(-6105.963, 60.8587, 415.05542);
    let mut interval = tokio::time::interval(MOVEMENT_STEP_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    while began.elapsed() < Duration::from_secs(15) && moves < 100 {
        interval.tick().await;
        let Some(m) = engine.pending_movement.as_ref() else {
            break;
        };
        assert_eq!(m.destination, destination);
        assert_eq!(m.requested_goal.point, goal);
        assert!(Box::pin(engine.tick_movement()).await);
        let Ok(WorkerToProxy::Action(action)) = output.try_recv() else {
            continue;
        };
        let current = engine.state.authoritative.position.player.unwrap();
        match *action.command() {
            GameplayCommand::FaceDirection { .. } => {
                Box::pin(replay_ground_action(&mut engine, &action, true)).await;
            }
            GameplayCommand::StopMovement => {
                stops += 1;
                settle_test_owned_stop(&mut engine, &action).await;
                break;
            }
            GameplayCommand::MoveTo(point) => {
                assert!(controller.strictly_clear_ground_step(current, point));
                let movement = engine.pending_movement.as_ref().unwrap();
                assert!(
                    engine
                        .ground_route_risk(movement, wow_navigation::LocomotionMode::Ground)
                        .allows_step(current, point)
                );
                walked += current.point.distance(point);
                moves += 1;
                let actual = Box::pin(replay_ground_action(&mut engine, &action, true)).await;
                assert_eq!(actual.point, point);
                if actual.point.distance(onward) <= 0.6 {
                    break;
                }
            }
            ref other => panic!("unexpected focused action {other:?}"),
        }
    }
    engine.cancel_route_job();
    logger.flush();
    let events = fs::read_to_string(&log_path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .collect::<Vec<_>>();
    let prepared = events
        .iter()
        .find(|e| e["record_type"] == "movement_directed_suffix_rejoin_prepared");
    let installed = events
        .iter()
        .any(|e| e["record_type"] == "movement_horizon_rollover" && e["directed_rejoin"] == true);
    let terminal = engine.state.authoritative.position.player.unwrap();
    eprintln!(
        "FOCUSED DIRECTED ACTUAL LANE prepared{} installed{installed} moves{moves} walked{walked} stops{stops} terminal{:?} onward_gap{} wait{:?}",
        prepared.is_some(),
        terminal.point,
        terminal.point.distance(onward),
        engine.last_wait_reason
    );
    assert!(
        prepared.is_some() && installed && stops == 0 && terminal.point.distance(onward) <= 0.6,
        "focused actual suffix adoption failed"
    );
}

#[tokio::test]
#[ignore = "isolated exact current installed cursor stitch from captured modeled receipt log"]
async fn directed_actual_current_cursor_stitch_diagnostic() {
    let root = PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
    let controller = wow_navigation::MovementController::new_with_mmaps_and_vmaps(
        wow_navigation::TerrainSampler::new(root.join("maps")).unwrap(),
        root.join("mmaps"),
        root.join("vmaps"),
    )
    .unwrap()
    .with_maximum_step(0.7);
    let capture = std::env::var_os("WOW_DIRECTED_CURSOR_CAPTURE").unwrap();
    let records = fs::read_to_string(capture)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .collect::<Vec<_>>();
    let record = |seq: u64| records.iter().find(|r| r["sequence"] == seq).unwrap();
    let world = |seq: u64, field: &str| {
        serde_json::from_value::<WorldPosition>(record(seq)[field].clone()).unwrap()
    };
    let point =
        |seq: u64, field: &str| serde_json::from_value::<Vec3>(record(seq)[field].clone()).unwrap();
    let source = world(291, "origin");
    let goal = point(291, "goal");
    let (mut engine, mut output) = combat_engine();
    engine.movement_controller = Some(controller.clone());
    engine = engine.with_travel_data_source(&root.join("dbc"));
    let state = &mut engine.state.authoritative;
    state.position.player = Some(source);
    state.position.provenance = MovementProvenance::Server;
    state.position.client_time = 100;
    state.position.run_speed_yards_per_second = Some(7.);
    state.transport.attached = Some(false);
    state.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
    state.entities.0.retain(|id, _| *id == EntityId(1));
    state.entities.0.get_mut(&EntityId(1)).unwrap().position = Some(source);
    state.quests.active.clear();
    state.quests.journal_authoritative = true;
    state.quests.active.insert(
        2160,
        wow_state::quests::QuestProgress {
            complete: true,
            ..Default::default()
        },
    );
    let work = engine.set_work(QuestWorkKey::TurnIn { quest: 2160 });
    engine.queue_world_movement(
        WorldPosition {
            point: goal,
            orientation: 0.,
            ..source
        },
        3.75,
        Some(GameplayCommand::QueryQuestGivers),
        PlanOrigin::SystemPolicy,
        work,
        MovementPurpose::SearchArea,
    );
    let m = engine.pending_movement.as_ref().unwrap();
    let context = engine
        .ordinary_ground_prefix_context(m, wow_navigation::LocomotionMode::Ground)
        .unwrap();
    let risk = engine.ground_route_risk(m, wow_navigation::LocomotionMode::Ground);
    let request = wow_navigation::GroundStaticJoinRequest {
        context,
        current: source,
        destination: goal,
        maximum_step: 0.7,
        acceptable_range: 3.75,
        use_3d_arrival: true,
    };
    let started = Instant::now();
    let stop = || started.elapsed() >= FIXTURE_RECONSTRUCTION_GUARD;
    let original = controller
        .local_ground_alternate(request, &stop, |candidate| {
            candidate.rejection_identity()["identity"] == record(291)["raw"]["identity"]
        })
        .expect("exact logged raw route");
    let mut raw = original;
    let mut here = source;
    let mut incoming = None;
    for (i, seq) in [303, 318, 338].into_iter().enumerate() {
        let mut proof = controller
            .checked_ground_horizon(
                &raw,
                wow_navigation::GroundStaticJoinRequest {
                    current: here,
                    ..request
                },
                &stop,
                |a, b| risk.allows_step(a, b),
            )
            .expect("exact installed checked strip");
        assert_eq!(proof.endpoint.point, world(seq, "endpoint").point);
        let actual = world(seq, "from");
        assert!(controller.rebase_checked_ground_horizon(&mut proof, actual));
        eprintln!(
            "CURRENT STITCH reconstructed{i} {:?} -> {:?} raw={}",
            actual.point,
            proof.endpoint.point,
            raw.rejection_identity()["identity"]
        );
        here = proof.endpoint;
        raw = proof.continuation_hint.clone().unwrap();
        incoming = Some(proof);
    }
    assert_eq!(
        raw.rejection_identity()["identity"],
        record(341)["raw"]["identity"]
    );
    let incoming = incoming.unwrap();
    let origin = world(338, "from");
    controller.install_checked_horizon_route_with_proof(
        incoming.segment.clone(),
        origin.point,
        incoming.checked_install_proof(),
    );
    let revision = controller.installed_route_revision().unwrap();
    for seq in [339, 340] {
        let from = WorldPosition {
            point: point(seq, "from"),
            ..origin
        };
        let cap = record(seq)["maximum_step"].as_f64().unwrap() as f32;
        let p = controller.clone().with_maximum_step(cap);
        let selected = p
            .next_step_with_3d_arrival(
                from,
                goal,
                3.75,
                wow_navigation::LocomotionMode::Ground,
                true,
            )
            .unwrap()
            .unwrap();
        assert_eq!(selected.next, point(seq, "to"));
        assert!(p.strictly_clear_ground_step(from, selected.next));
    }
    let actual = WorldPosition {
        point: point(340, "to"),
        ..origin
    };
    let contact = point(343, "step_remaining_target");
    assert!(!incoming.segment.points().contains(&actual.point));
    assert_eq!(controller.installed_route_revision(), Some(revision));
    let mut trail = ground_history::Trail::default();
    for r in &records {
        if r["sequence"].as_u64().unwrap_or(0) > 340 {
            break;
        }
        if r["record_type"] == "movement_step_selected" {
            trail.observe(serde_json::from_value(r["from"].clone()).unwrap());
            trail.observe(serde_json::from_value(r["to"].clone()).unwrap());
        }
    }
    assert!(
        trail
            .projected_exact_suffix(
                incoming.segment.points(),
                actual.point,
                incoming.endpoint.point
            )
            .is_none()
    );
    let started = Instant::now();
    let capstop = || started.elapsed() >= Duration::from_millis(799);
    let before = controller.route_snapshot().unwrap();
    let snap = controller
        .capture_ground_cursor_stitch(
            actual,
            revision,
            wow_navigation::GroundStaticJoinRequest {
                current: incoming.endpoint,
                ..request
            },
        )
        .expect("exact current owned cursor snapshot");
    let arc = snap.remaining_after_contact();
    let stitch = controller
        .prove_ground_cursor_stitch(snap.clone(), &capstop, |a, b| risk.allows_step(a, b))
        .expect("strict same current exact installed cursor stitch");
    assert_eq!(controller.route_snapshot().unwrap(), before);
    assert_eq!(stitch.points()[0], actual.point);
    assert_eq!(stitch.points().last(), Some(&incoming.endpoint.point));
    let mut projected = trail.clone();
    for &p in stitch.points() {
        projected.observe(p);
    }
    let safe = Duration::from_secs_f32((arc / 7.).min(0.9)).saturating_sub(MOVEMENT_STEP_INTERVAL);
    eprintln!(
        "CURRENT STITCH strict {:?} target {:?} remaining_arc_after_contact={} safe={:?} elapsed={:?}",
        &stitch.points()[..stitch.points().iter().position(|p| *p == contact).unwrap() + 1],
        contact,
        arc,
        safe,
        started.elapsed()
    );
    let scope = ground_candidate::CandidateScope {
        request: wow_navigation::GroundStaticJoinRequest {
            current: incoming.endpoint,
            ..request
        },
        movement: 1,
        work: m.work.id.0,
        installed_revision: Some(revision),
    };
    let incumbent = controller
        .checked_ground_horizon(
            &raw,
            scope.request,
            &|| started.elapsed() >= safe,
            |a, b| risk.allows_step(a, b),
        )
        .unwrap();
    let result = ground_candidate::prove_directed_obstruction_rejoin(
        &controller,
        scope,
        ground_candidate::ObstructionSource::Retained(&incumbent),
        &projected,
        &risk,
        |_, _| Vec::new(),
        &|| started.elapsed() >= safe,
    );
    eprintln!(
        "CURRENT STITCH actual same-suffix result {:?} elapsed {:?} safe {:?}",
        result.as_ref().map(|(_, v)| v),
        started.elapsed(),
        safe
    );
    assert!(
        controller
            .capture_ground_cursor_stitch(
                actual,
                revision + 1,
                wow_navigation::GroundStaticJoinRequest {
                    current: incoming.endpoint,
                    ..request
                }
            )
            .is_none()
    );
    assert!(
        controller
            .prove_ground_cursor_stitch(snap.clone(), &|| true, |_, _| true)
            .is_none()
    );
    assert!(
        controller
            .prove_ground_cursor_stitch(snap, &|| false, |_, _| false)
            .is_none()
    );
    assert!(
        controller
            .capture_ground_cursor_stitch(
                WorldPosition {
                    point: Vec3::new(actual.point.x, actual.point.y, actual.point.z + 3.),
                    ..actual
                },
                revision,
                wow_navigation::GroundStaticJoinRequest {
                    current: incoming.endpoint,
                    ..request
                }
            )
            .is_none()
    );
    let mut speed_proof = result.as_ref().unwrap().0.clone();
    speed_proof.bind_directed_rejoin_stitch(&stitch, 7.);
    assert!(speed_proof.directed_rejoin_stitch_current(revision, Some(7.)));
    assert!(!speed_proof.directed_rejoin_stitch_current(revision, Some(7.01)));
    assert!(!speed_proof.directed_rejoin_stitch_current(revision, None));
    assert!(!speed_proof.directed_rejoin_stitch_current(revision + 1, Some(7.)));
    let mut wrong = context;
    wrong.stamp.ownership = OwnershipGeneration(context.stamp.ownership.get() + 1);
    assert!(
        controller
            .capture_ground_cursor_stitch(
                actual,
                revision,
                wow_navigation::GroundStaticJoinRequest {
                    context: wrong,
                    current: incoming.endpoint,
                    ..request
                }
            )
            .is_none()
    );
    assert!(
        controller
            .capture_ground_cursor_stitch(
                actual,
                revision,
                wow_navigation::GroundStaticJoinRequest {
                    current: incoming.endpoint,
                    acceptable_range: 4.,
                    ..request
                }
            )
            .is_none()
    );
    assert!(
        result.is_some(),
        "actual current support stitch does not establish stronger same suffix"
    );
    let Some(log_path) = std::env::var_os("WOW_DIRECTED_STITCH_LANE_LOG").map(PathBuf::from) else {
        return;
    };
    let logger = DiagnosticLogger::new(
        "directed-actual-stitch-lane",
        [(DiagnosticStream::Navigation, LaneId(1), log_path.clone())],
    );
    engine = engine.with_diagnostics(logger.clone());
    let state = &mut engine.state.authoritative;
    // Exact preceding modelled successful write/accepted prediction from the
    // captured lane. The following movement uses real lane dispatch/receipts.
    state.position.player = Some(actual);
    state.position.provenance = MovementProvenance::BotPrediction;
    state.position.client_time = 100;
    state.entities.0.get_mut(&EntityId(1)).unwrap().position = Some(actual);
    let mut movement = engine.pending_movement.take().unwrap();
    movement.last_operational_pose = Some(actual);
    movement.last_progress_position = Some(actual.point);
    movement.last_player_client_time = Some(100);
    movement.progress_provenance = MovementProvenance::BotPrediction;
    movement.progress_source = Some("player");
    movement.progress_revision = Some(engine.state.authoritative.revision);
    movement.retry.operation_budget =
        Duration::from_millis(record(12)["operation_budget_ms"].as_u64().unwrap());
    let elapsed =
        record(340)["unix_ms"].as_u64().unwrap() - records[0]["unix_ms"].as_u64().unwrap();
    movement.retry.started_at = Instant::now() - Duration::from_millis(elapsed);
    assert!(
        movement.runtime.replace_route(
            wow_navigation::Route {
                points: incoming.segment.points().to_vec(),
                cost: incoming
                    .segment
                    .measurements(origin)
                    .unwrap()
                    .planned_polyline
                    .three_d_yards
            },
            engine.state.movement_epoch
        )
    );
    movement.installed_route_evidence = Some(InstalledRouteEvidence {
        revision,
        stamp: engine.state.stamp(),
        character: engine.state.authoritative.session.character_guid,
        mover: engine.state.authoritative.control.mover,
    });
    movement.horizon_route = true;
    movement.rolling_horizon = Some(RollingHorizonState {
        endpoint: incoming.endpoint,
        revision,
        requires_successor: true,
        hint: Some(raw),
        attempted_hint: false,
        attempted_opening: false,
        prepared: None,
        incumbent: None,
        protect_retained_turn: false,
        retreat_origin: None,
        residual_dispatch: None,
        last_turn_residual_index: 0,
        contact_split_index: 0,
        contact_split: None,
        stage_handoff: None,
        stage_prepared: None,
    });
    *engine.ground_history.trail(&movement, context) = trail;
    engine.pending_movement = Some(movement);
    engine.observe_vision_player_pose(actual, 100, true);
    let change_speed = std::env::var_os("WOW_DIRECTED_STITCH_SPEED_CHANGE").is_some();
    let mut speed_changed = false;
    let began = Instant::now();
    let mut moves = 0;
    let mut walked = 0.;
    let mut stops = 0;
    let onward = result.unwrap().1["candidate"]["observation"]["endpoint"]["point"].clone();
    let onward: Vec3 = serde_json::from_value(onward).unwrap();
    let mut interval = tokio::time::interval(MOVEMENT_STEP_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    while began.elapsed() < Duration::from_secs(15) && moves < 100 {
        interval.tick().await;
        let Some(m) = engine.pending_movement.as_ref() else {
            break;
        };
        assert_eq!(m.requested_goal.point, goal);
        assert!(Box::pin(engine.tick_movement()).await);
        if change_speed
            && !speed_changed
            && engine
                .pending_movement
                .as_ref()
                .and_then(|m| m.rolling_horizon.as_ref())
                .and_then(|r| r.prepared.as_ref())
                .is_some_and(|p| p.has_directed_rejoin())
        {
            engine
                .state
                .authoritative
                .position
                .run_speed_yards_per_second = Some(7.01);
            speed_changed = true;
        }
        if change_speed && speed_changed && controller.installed_route_revision() != Some(revision)
        {
            break;
        }
        let Ok(WorkerToProxy::Action(action)) = output.try_recv() else {
            continue;
        };
        let current = engine.state.authoritative.position.player.unwrap();
        match *action.command() {
            GameplayCommand::FaceDirection { .. } => {
                Box::pin(replay_ground_action(&mut engine, &action, true)).await;
            }
            GameplayCommand::StopMovement => {
                stops += 1;
                settle_test_owned_stop(&mut engine, &action).await;
                break;
            }
            GameplayCommand::MoveTo(point) => {
                assert!(controller.strictly_clear_ground_step(current, point));
                let m = engine.pending_movement.as_ref().unwrap();
                assert!(
                    engine
                        .ground_route_risk(m, wow_navigation::LocomotionMode::Ground)
                        .allows_step(current, point)
                );
                walked += current.point.distance(point);
                moves += 1;
                let next = Box::pin(replay_ground_action(&mut engine, &action, true)).await;
                assert_eq!(next.point, point);
                if next.point.distance(onward) <= 0.6 {
                    break;
                }
            }
            ref other => panic!("unexpected actual stitch action {other:?}"),
        }
    }
    engine.cancel_route_job();
    logger.flush();
    let events = fs::read_to_string(log_path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .collect::<Vec<_>>();
    let stitched = events
        .iter()
        .any(|e| e["record_type"] == "movement_directed_comparison_scope" && e["stitched"] == true);
    let prepared = events
        .iter()
        .any(|e| e["record_type"] == "movement_directed_suffix_rejoin_prepared");
    let installed = events
        .iter()
        .any(|e| e["record_type"] == "movement_horizon_rollover" && e["directed_rejoin"] == true);
    let terminal = engine.state.authoritative.position.player.unwrap();
    eprintln!(
        "CURRENT STITCH ACTUAL LANE stitched{stitched} prepared{prepared} installed{installed} moves{moves} walked{walked} stops{stops} actual{:?} onward_gap{} wait{:?}",
        terminal.point,
        terminal.point.distance(onward),
        engine.last_wait_reason
    );
    if change_speed {
        assert!(
            stitched
                && prepared
                && speed_changed
                && !installed
                && stops == 0
                && controller.installed_route_revision() != Some(revision)
        );
        eprintln!(
            "CURRENT STITCH SPEED CHANGED: original safe incumbent installed, no directed selection or STOP"
        );
    } else {
        assert!(
            stitched
                && prepared
                && installed
                && stops == 0
                && terminal.point.distance(onward) <= 0.6
        );
    }
}

#[tokio::test]
#[ignore = "exact captured revision16 retained/reverse comparison, diagnostic only"]
async fn directed_rev16_reverse_incumbent_diagnostic() {
    let root = PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
    let controller = wow_navigation::MovementController::new_with_mmaps_and_vmaps(
        wow_navigation::TerrainSampler::new(root.join("maps")).unwrap(),
        root.join("mmaps"),
        root.join("vmaps"),
    )
    .unwrap()
    .with_maximum_step(0.7);
    let logs = fs::read_to_string(std::env::var_os("WOW_REV16_CAPTURE").unwrap()).unwrap();
    let records = logs
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .collect::<Vec<_>>();
    let record = |n: u64| records.iter().find(|r| r["sequence"] == n).unwrap();
    let world = |n: u64, key: &str| {
        serde_json::from_value::<WorldPosition>(record(n)[key].clone()).unwrap()
    };
    let source = world(366, "origin");
    let future = world(388, "origin");
    let goal: Vec3 = serde_json::from_value(record(388)["goal"].clone()).unwrap();
    let (mut engine, mut output) = combat_engine();
    engine.movement_controller = Some(controller.clone());
    engine = engine.with_travel_data_source(&root.join("dbc"));
    let state = &mut engine.state.authoritative;
    state.position.player = Some(source);
    state.position.provenance = MovementProvenance::Server;
    state.position.client_time = 100;
    state.position.run_speed_yards_per_second = Some(7.);
    state.transport.attached = Some(false);
    state.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
    state.entities.0.retain(|id, _| *id == EntityId(1));
    state.entities.0.get_mut(&EntityId(1)).unwrap().position = Some(source);
    state.quests.active.clear();
    state.quests.journal_authoritative = true;
    state.quests.active.insert(
        2160,
        wow_state::quests::QuestProgress {
            complete: true,
            ..Default::default()
        },
    );
    let work = engine.set_work(QuestWorkKey::TurnIn { quest: 2160 });
    engine.queue_world_movement(
        WorldPosition {
            point: goal,
            orientation: 0.,
            ..source
        },
        3.75,
        Some(GameplayCommand::QueryQuestGivers),
        PlanOrigin::SystemPolicy,
        work,
        MovementPurpose::SearchArea,
    );
    let m = engine.pending_movement.as_ref().unwrap();
    let context = engine
        .ordinary_ground_prefix_context(m, wow_navigation::LocomotionMode::Ground)
        .unwrap();
    let risk = engine.ground_route_risk(m, wow_navigation::LocomotionMode::Ground);
    let request = wow_navigation::GroundStaticJoinRequest {
        context,
        current: source,
        destination: goal,
        maximum_step: 0.7,
        acceptable_range: 3.75,
        use_3d_arrival: true,
    };
    let started = Instant::now();
    let stop = || started.elapsed() >= FIXTURE_RECONSTRUCTION_GUARD;
    let raw = controller
        .local_ground_alternate(request, &stop, |p| {
            p.rejection_identity()["identity"] == record(368)["raw"]["identity"]
        })
        .expect("exact old raw source");
    let first = controller
        .checked_ground_horizon(&raw, request, &stop, |a, b| risk.allows_step(a, b))
        .unwrap();
    let next_raw = first.continuation_hint.unwrap();
    let mut incoming = controller
        .checked_ground_horizon(
            &next_raw,
            wow_navigation::GroundStaticJoinRequest {
                current: first.endpoint,
                ..request
            },
            &stop,
            |a, b| risk.allows_step(a, b),
        )
        .unwrap();
    assert_eq!(incoming.endpoint.point, future.point);
    assert!(controller.rebase_checked_ground_horizon(&mut incoming, world(385, "from")));
    let retained = incoming.continuation_hint.clone().unwrap();
    assert_eq!(
        retained.rejection_identity()["identity"],
        record(388)["raw"]["identity"]
    );
    let req = wow_navigation::GroundStaticJoinRequest {
        current: future,
        ..request
    };
    let scope = ground_candidate::CandidateScope {
        request: req,
        movement: 1,
        work: m.work.id.0,
        installed_revision: Some(16),
    };
    let mut trail = ground_history::Trail::default();
    for r in &records {
        if r["sequence"].as_u64().unwrap_or(0) >= 410 {
            break;
        }
        if r["record_type"] == "movement_step_selected" {
            trail.observe(serde_json::from_value(r["from"].clone()).unwrap());
            trail.observe(serde_json::from_value(r["to"].clone()).unwrap());
        }
    }
    trail.observe(future.point);
    let started = Instant::now();
    let stop = || started.elapsed() >= Duration::from_millis(799);
    let mut old = controller
        .checked_ground_horizon(&retained, req, &stop, |a, b| risk.allows_step(a, b))
        .unwrap();
    assert_eq!(
        old.segment.rejection_identity()["identity"],
        record(388)["checked"]["identity"]
    );
    let old_ready =
        controller.prepare_ground_continuation(&mut old, req, &stop, |a, b| risk.allows_step(a, b));
    let old_ev = ground_candidate::CandidateEvidence::observe(
        scope,
        ground_candidate::CandidateSource::RollingRetained,
        Some(&old),
        false,
        &trail,
        &risk,
    );
    eprintln!(
        "REV16 OLD ready={old_ready} {} elapsed {:?}",
        old_ev.summary(),
        started.elapsed()
    );
    assert!(old_ev.admits_ordinary_incumbent());
    let chosen = controller.local_ground_alternate(req, &stop, |p| {
        p.rejection_identity()["identity"] == record(394)["raw"]["identity"]
    });
    let Some(chosen) = chosen else {
        eprintln!("REV16 exact recovery not found in actual headroom");
        return;
    };
    let mut next = controller
        .checked_ground_horizon(&chosen, req, &stop, |a, b| risk.allows_step(a, b))
        .unwrap();
    assert_eq!(
        next.segment.rejection_identity()["identity"],
        record(394)["checked"]["identity"]
    );
    let ready = controller
        .prepare_ground_continuation(&mut next, req, &stop, |a, b| risk.allows_step(a, b));
    let ev = ground_candidate::CandidateEvidence::observe(
        scope,
        ground_candidate::CandidateSource::RollingRecovery,
        Some(&next),
        false,
        &trail,
        &risk,
    );
    eprintln!(
        "REV16 REVERSE ready={ready} {} compare {:?} elapsed {:?}",
        ev.summary(),
        ground_candidate::compare(&old_ev, &ev),
        started.elapsed()
    );
    assert!(ready);
    assert!(!ground_candidate::compare(&old_ev, &ev).challenger_preferred);
    assert!(ground_candidate::keep_published_ordinary_over_reversal(
        &controller,
        scope,
        &old,
        &next,
        &trail,
        &risk
    ));
    let mut no_raw = old.clone();
    no_raw.continuation_hint = None;
    assert!(!ground_candidate::keep_published_ordinary_over_reversal(
        &controller,
        scope,
        &no_raw,
        &next,
        &trail,
        &risk
    ));
    let wrong_scope = ground_candidate::CandidateScope {
        request: wow_navigation::GroundStaticJoinRequest {
            acceptable_range: 9.0,
            ..scope.request
        },
        ..scope
    };
    assert!(!ground_candidate::keep_published_ordinary_over_reversal(
        &controller,
        wrong_scope,
        &old,
        &next,
        &trail,
        &risk
    ));
    let Some(log_path) = std::env::var_os("WOW_REV16_LANE_LOG").map(PathBuf::from) else {
        return;
    };
    let logger = DiagnosticLogger::new(
        "rev16-actual-retained",
        [(DiagnosticStream::Navigation, LaneId(1), log_path.clone())],
    );
    engine = engine.with_diagnostics(logger.clone());
    let actual = world(385, "from");
    controller.install_checked_horizon_route_with_proof(
        incoming.segment.clone(),
        actual.point,
        incoming.checked_install_proof(),
    );
    let revision = controller.installed_route_revision().unwrap();
    let state = &mut engine.state.authoritative;
    state.position.player = Some(actual);
    state.position.provenance = MovementProvenance::BotPrediction;
    state.position.client_time = 100;
    state.entities.0.get_mut(&EntityId(1)).unwrap().position = Some(actual);
    let mut movement = engine.pending_movement.take().unwrap();
    movement.last_operational_pose = Some(actual);
    movement.last_progress_position = Some(actual.point);
    movement.last_player_client_time = Some(100);
    movement.progress_provenance = MovementProvenance::BotPrediction;
    movement.progress_source = Some("player");
    movement.progress_revision = Some(engine.state.authoritative.revision);
    movement.retry.operation_budget =
        Duration::from_millis(record(370)["operation_budget_ms"].as_u64().unwrap());
    let elapsed =
        record(385)["unix_ms"].as_u64().unwrap() - records[0]["unix_ms"].as_u64().unwrap();
    movement.retry.started_at = Instant::now() - Duration::from_millis(elapsed);
    assert!(
        movement.runtime.replace_route(
            wow_navigation::Route {
                points: incoming.segment.points().to_vec(),
                cost: incoming
                    .segment
                    .measurements(actual)
                    .unwrap()
                    .planned_polyline
                    .three_d_yards,
            },
            engine.state.movement_epoch
        )
    );
    movement.installed_route_evidence = Some(InstalledRouteEvidence {
        revision,
        stamp: engine.state.stamp(),
        character: engine.state.authoritative.session.character_guid,
        mover: engine.state.authoritative.control.mover,
    });
    movement.horizon_route = true;
    movement.rolling_horizon = Some(RollingHorizonState {
        endpoint: incoming.endpoint,
        revision,
        requires_successor: true,
        hint: Some(retained),
        attempted_hint: false,
        attempted_opening: false,
        prepared: None,
        incumbent: None,
        protect_retained_turn: false,
        retreat_origin: None,
        residual_dispatch: None,
        last_turn_residual_index: 0,
        contact_split_index: 0,
        contact_split: None,
        stage_handoff: None,
        stage_prepared: None,
    });
    let mut past = ground_history::Trail::default();
    for r in &records {
        if r["sequence"].as_u64().unwrap_or(0) >= 385 {
            break;
        }
        if r["record_type"] == "movement_step_selected" {
            past.observe(serde_json::from_value(r["from"].clone()).unwrap());
            past.observe(serde_json::from_value(r["to"].clone()).unwrap());
        }
    }
    past.observe(actual.point);
    *engine.ground_history.trail(&movement, context) = past;
    engine.pending_movement = Some(movement);
    engine.observe_vision_player_pose(actual, 100, true);
    let mut interval = tokio::time::interval(MOVEMENT_STEP_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let began = Instant::now();
    let mut moves = 0;
    let mut stops = 0;
    let mut installed = false;
    while began.elapsed() < Duration::from_secs(8) {
        interval.tick().await;
        let Some(m) = engine.pending_movement.as_ref() else {
            break;
        };
        assert_eq!(m.requested_goal.point, goal);
        assert!(Box::pin(engine.tick_movement()).await);
        if let Some(r) = engine
            .pending_movement
            .as_ref()
            .and_then(|m| m.rolling_horizon.as_ref())
            && r.revision != revision
        {
            assert_eq!(
                r.endpoint.point, old.endpoint.point,
                "unexpected actual successor"
            );
            installed = true;
        }
        let Ok(WorkerToProxy::Action(action)) = output.try_recv() else {
            continue;
        };
        let current = engine.state.authoritative.position.player.unwrap();
        match *action.command() {
            GameplayCommand::FaceDirection { .. } => {
                Box::pin(replay_ground_action(&mut engine, &action, true)).await;
            }
            GameplayCommand::StopMovement => {
                stops += 1;
                settle_test_owned_stop(&mut engine, &action).await;
                break;
            }
            GameplayCommand::MoveTo(point) => {
                assert!(controller.strictly_clear_ground_step(current, point));
                assert!(risk.allows_step(current, point));
                moves += 1;
                let next = Box::pin(replay_ground_action(&mut engine, &action, true)).await;
                assert_eq!(next.point, point);
                if installed && next.point.distance(old.endpoint.point) <= 0.6 {
                    break;
                }
            }
            ref other => panic!("unexpected rev16 action {other:?}"),
        }
    }
    engine.cancel_route_job();
    logger.flush();
    let logs = fs::read_to_string(log_path).unwrap();
    eprintln!(
        "REV16 ACTUAL installed{installed} moves{moves} stops{stops} comparison_retained={} actual={:?}",
        logs.contains("retain_ordinary_over_incomparable_reversal"),
        engine.state.authoritative.position.player
    );
    assert!(installed && moves > 0 && stops == 0);
    assert!(logs.contains("retain_ordinary_over_incomparable_reversal"));
}

#[tokio::test]
#[ignore = "deployed Abbey actual static bypass and captured receipt order"]
async fn directed_pending_suffix_actual_worker_and_receipt_order() {
    let root = PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
    let controller = wow_navigation::MovementController::new_with_mmaps_and_vmaps(
        wow_navigation::TerrainSampler::new(root.join("maps")).unwrap(),
        root.join("mmaps"),
        root.join("vmaps"),
    )
    .unwrap()
    .with_maximum_step(0.7);
    let logs = fs::read_to_string(std::env::var_os("WOW_PENDING_CAPTURE").unwrap()).unwrap();
    let records = logs
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .collect::<Vec<_>>();
    let record = |n: u64| records.iter().find(|r| r["sequence"] == n).unwrap();
    let start: WorldPosition = serde_json::from_value(record(105)["from"].clone()).unwrap();
    let goal: WorldPosition = serde_json::from_value(record(105)["destination"].clone()).unwrap();
    let (mut engine, mut output) = combat_engine();
    engine.movement_controller = Some(controller.clone());
    engine = engine.with_travel_data_source(&root.join("dbc"));
    let state = &mut engine.state.authoritative;
    state.position.player = Some(start);
    state.position.provenance = MovementProvenance::Server;
    state.position.client_time = 100;
    state.position.run_speed_yards_per_second = Some(7.);
    state.transport.attached = Some(false);
    state.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
    state.entities.0.retain(|id, _| *id == EntityId(1));
    state.entities.0.get_mut(&EntityId(1)).unwrap().position = Some(start);
    state.quests.active.clear();
    state.quests.journal_authoritative = true;
    let work = engine.set_work(QuestWorkKey::TurnIn { quest: 3905 });
    engine.queue_world_movement(
        goal,
        0.6,
        None,
        PlanOrigin::SystemPolicy,
        work,
        MovementPurpose::SearchArea,
    );
    let mut movement = engine.pending_movement.take().unwrap();
    let context = engine
        .ordinary_ground_prefix_context(&movement, wow_navigation::LocomotionMode::Ground)
        .unwrap();
    let risk = engine.ground_route_risk(&movement, wow_navigation::LocomotionMode::Ground);
    let request = wow_navigation::GroundStaticJoinRequest {
        context,
        current: start,
        destination: goal.point,
        maximum_step: 0.7,
        acceptable_range: 0.6,
        use_3d_arrival: true,
    };
    let began = Instant::now();
    let stop = || began.elapsed() >= FIXTURE_RECONSTRUCTION_GUARD;
    let base = controller
        .plan_ordinary_route_candidate(
            start,
            goal.point,
            wow_navigation::OrdinaryRouteCandidate::Direct,
            &stop,
        )
        .unwrap();
    assert_eq!(
        base.rejection_identity()["identity"],
        record(106)["raw"]["identity"]
    );
    let (_, blocked) = controller.preview_ground_bypass_candidate(&base, request, false, &stop);
    let raw = controller
        .plan_local_bypass_admitted(
            &blocked.unwrap(),
            &stop,
            |a, b| risk.allows_step(a, b),
            |r| risk.allows_route(start, r.points()),
            |r| r.rejection_identity()["identity"] == record(115)["raw"]["identity"],
        )
        .unwrap()
        .expect("actual captured local rejoin")
        .plan;
    assert!(raw.directed_corridor().is_none());
    let mut first = controller
        .checked_ground_horizon(&raw, request, &stop, |a, b| risk.allows_step(a, b))
        .unwrap();
    assert!(
        controller
            .prepare_ground_continuation(&mut first, request, &stop, |a, b| risk.allows_step(a, b))
    );
    let tracker =
        wow_navigation::DirectedCorridorTrack::from_horizon(&first).expect("actual pending suffix");
    assert_eq!(tracker.summary()["awaiting_suffix"], true);
    let token = first.checked_install_proof();
    assert!(
        movement.runtime.replace_route(
            wow_navigation::Route {
                points: first.segment.points().to_vec(),
                cost: first
                    .segment
                    .measurements(start)
                    .unwrap()
                    .planned_polyline
                    .three_d_yards
            },
            engine.state.movement_epoch
        )
    );
    controller.install_checked_horizon_route_with_proof(first.segment, start.point, token);
    let revision = controller.installed_route_revision().unwrap();
    movement.bind_directed_corridor(Some(tracker), Some(revision));
    movement.installed_route_evidence = Some(InstalledRouteEvidence {
        revision,
        stamp: engine.state.stamp(),
        character: engine.state.authoritative.session.character_guid,
        mover: engine.state.authoritative.control.mover,
    });
    movement.horizon_route = true;
    movement.rolling_horizon = Some(RollingHorizonState {
        endpoint: first.endpoint,
        revision,
        requires_successor: true,
        hint: first.continuation_hint,
        attempted_hint: false,
        attempted_opening: false,
        prepared: first.prepared.map(|p| *p),
        incumbent: None,
        protect_retained_turn: false,
        retreat_origin: None,
        residual_dispatch: None,
        last_turn_residual_index: 0,
        contact_split_index: 0,
        contact_split: None,
        stage_handoff: None,
        stage_prepared: None,
    });
    engine.pending_movement = Some(movement);
    engine.observe_vision_player_pose(start, 100, true);
    let mut interval = tokio::time::interval(MOVEMENT_STEP_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let began = Instant::now();
    let mut moves = 0;
    let mut tested = false;
    while began.elapsed() < Duration::from_secs(15) {
        interval.tick().await;
        assert!(Box::pin(engine.tick_movement()).await);
        let Ok(WorkerToProxy::Action(action)) = output.try_recv() else {
            continue;
        };
        match *action.command() {
            GameplayCommand::FaceDirection { .. } => {
                Box::pin(replay_ground_action(&mut engine, &action, true)).await;
            }
            GameplayCommand::MoveTo(point) => {
                let actual = engine.state.authoritative.position.player.unwrap();
                assert!(controller.strictly_clear_ground_step(actual, point));
                let pending = engine
                    .pending_movement
                    .as_ref()
                    .and_then(|m| m.directed_corridor.as_ref())
                    .is_some_and(|t| {
                        t.pending.is_some() && t.track.summary()["awaiting_suffix"] == true
                    });
                if pending {
                    let m = engine.pending_movement.as_ref().unwrap();
                    let t = m.directed_corridor.as_ref().unwrap();
                    let roll = m.rolling_horizon.as_ref().unwrap();
                    let req = wow_navigation::GroundStaticJoinRequest {
                        current: roll.endpoint,
                        ..request
                    };
                    let retained = roll.hint.clone().expect("retained exact pending Arc");
                    let mut before = retained.clone();
                    assert!(!t.track.restore_received_suffix(&mut before, req));
                    assert!(before.same_admission_candidate(&retained));
                    let prepared = controller
                        .checked_ground_horizon(&before, req, &|| false, |a, b| {
                            risk.allows_step(a, b)
                        })
                        .unwrap();
                    assert!(prepared.segment.directed_corridor().is_none());
                    let prepared_track =
                        wow_navigation::DirectedCorridorTrack::from_horizon(&prepared).unwrap();
                    assert_eq!(prepared_track.summary()["awaiting_suffix"], true);
                    let accepted = Box::pin(replay_ground_action(&mut engine, &action, true)).await;
                    assert_eq!(accepted.point, point);
                    moves += 1;
                    let mut m = engine.pending_movement.take().unwrap();
                    engine.service_directed_corridor_receipt(
                        &mut m,
                        accepted,
                        wow_navigation::LocomotionMode::Ground,
                    );
                    let t = m.directed_corridor.as_ref().unwrap();
                    assert!(t.pending.is_none());
                    let occurrence = t
                        .track
                        .observed_occurrence()
                        .expect("exact crossing accepted");
                    let mut after = retained.clone();
                    assert!(t.track.restore_received_suffix(&mut after, req));
                    assert!(after.directed_corridor().is_some());
                    assert!(!after.same_admission_candidate(&retained));
                    assert_eq!(
                        prepared_track.summary()["awaiting_suffix"],
                        true,
                        "worker proof unchanged"
                    );
                    let mut rebound = t.track.clone();
                    assert!(rebound.rebind(&prepared_track));
                    assert_eq!(rebound.observed_occurrence(), Some(occurrence));
                    let mut later = retained.clone();
                    assert!(rebound.restore_received_suffix(&mut later, req));
                    assert!(later.same_admission_candidate(&after));
                    let mut wrong = retained.clone();
                    let mut stale = req;
                    stale.context.stamp.ownership =
                        OwnershipGeneration(stale.context.stamp.ownership.get() + 1);
                    assert!(!rebound.restore_received_suffix(&mut wrong, stale));
                    assert!(wrong.same_admission_candidate(&retained));
                    let mut duplicate = after.clone();
                    assert!(!rebound.restore_received_suffix(&mut duplicate, req));
                    engine.pending_movement = Some(m);
                    tested = true;
                    eprintln!(
                        "PENDING ORDER actual moves={moves} occurrence={occurrence} worker_before=true receipt_before=true unchanged_prepared=true"
                    );
                    break;
                }
                Box::pin(replay_ground_action(&mut engine, &action, true)).await;
                moves += 1;
            }
            ref other => panic!("unexpected pending order action {other:?}"),
        }
    }
    engine.cancel_route_job();
    assert!(tested);
}

#[test]
#[ignore = "deployed actual serial11 separation origin and prior trail"]
fn directed_serial11_separation_alternatives_diagnostic() {
    let root = PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
    let controller = wow_navigation::MovementController::new_with_mmaps_and_vmaps(
        wow_navigation::TerrainSampler::new(root.join("maps")).unwrap(),
        root.join("mmaps"),
        root.join("vmaps"),
    )
    .unwrap()
    .with_maximum_step(0.7);
    let records = fs::read_to_string(std::env::var_os("WOW_SEPARATION_CAPTURE").unwrap())
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .collect::<Vec<_>>();
    let record = |n| records.iter().find(|r| r["sequence"] == n).unwrap();
    let origin: WorldPosition = serde_json::from_value(record(771)["origin"].clone()).unwrap();
    let goal: WorldPosition = serde_json::from_value(record(771)["goal"].clone()).unwrap();
    let (mut engine, _) = combat_engine();
    engine.movement_controller = Some(controller.clone());
    engine = engine.with_travel_data_source(&root.join("dbc"));
    let state = &mut engine.state.authoritative;
    state.position.player = Some(origin);
    state.position.provenance = MovementProvenance::BotPrediction;
    state.position.client_time = 100;
    state.position.run_speed_yards_per_second = Some(7.);
    state.transport.attached = Some(false);
    state.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
    state.entities.0.retain(|id, _| *id == EntityId(1));
    state.entities.0.get_mut(&EntityId(1)).unwrap().position = Some(origin);
    let work = engine.set_work(QuestWorkKey::TurnIn { quest: 2160 });
    engine.queue_world_movement(
        goal,
        3.75,
        None,
        PlanOrigin::SystemPolicy,
        work,
        MovementPurpose::SearchArea,
    );
    let movement = engine.pending_movement.as_ref().unwrap();
    let context = engine
        .ordinary_ground_prefix_context(movement, wow_navigation::LocomotionMode::Ground)
        .unwrap();
    let risk = engine.ground_route_risk(movement, wow_navigation::LocomotionMode::Ground);
    let req = wow_navigation::GroundStaticJoinRequest {
        context,
        current: origin,
        destination: goal.point,
        maximum_step: 0.7,
        acceptable_range: 3.75,
        use_3d_arrival: true,
    };
    let mut trail = ground_history::Trail::default();
    for r in &records {
        if r["sequence"].as_u64().unwrap_or(0) >= 771 {
            break;
        }
        if r["record_type"] == "movement_step_selected" {
            trail.observe(serde_json::from_value(r["from"].clone()).unwrap());
            trail.observe(serde_json::from_value(r["to"].clone()).unwrap());
        }
    }
    trail.observe(origin.point);
    assert!(trail.reserve_separation(origin.point));
    let raw = controller
        .plan_ordinary_route_candidate(
            origin,
            goal.point,
            wow_navigation::OrdinaryRouteCandidate::Direct,
            &|| false,
        )
        .unwrap();
    assert_eq!(
        raw.rejection_identity()["identity"],
        record(740)["candidate"]["identity"]
    );
    let mut diagnostic = wow_navigation::GroundHorizonDiagnostic::default();
    assert!(
        controller
            .checked_ground_horizon_observed(
                &raw,
                req,
                &|| false,
                |a, b| risk.allows_step(a, b),
                &mut diagnostic
            )
            .is_none()
    );
    let witness = diagnostic
        .separation
        .expect("actual direct separating witness");
    let allowed = |p: &wow_navigation::PlannedRoute, n| {
        validate_route_candidate(p, origin, &risk, MovementPurpose::SearchArea, None).is_ok()
            && risk.allows_step(origin, n)
            && trail.allows_separation_step(origin.point, n)
    };
    let legacy = controller
        .plan_separation_recovery(witness, context, origin, goal.point, &|| false, allowed)
        .unwrap()
        .unwrap();
    assert_eq!(
        legacy.1.rejection_identity()["identity"],
        record(773)["raw"]["identity"]
    );
    let select = |only_retreat: bool| {
        let (short_goal, plan) = controller
            .plan_ranked_separation_recovery(
                witness,
                context,
                origin,
                goal.point,
                &|| false,
                |p, next| {
                    let departure = trail.recovery_departure(origin.point, next);
                    (allowed(p, next)
                        && (!only_retreat
                            || departure == wow_navigation::RecoveryDeparture::Retreat))
                        .then_some(departure)
                },
            )
            .unwrap()
            .unwrap();
        controller.install_route(plan.clone(), origin.point);
        let step = controller
            .next_step(
                origin,
                short_goal,
                0.05,
                wow_navigation::LocomotionMode::Ground,
            )
            .unwrap()
            .unwrap();
        assert!(allowed(&plan, step.next));
        assert!(controller.strictly_clear_ground_step(origin, step.next));
        assert_eq!(
            trail.reverses_recent_departure(&[origin.point, step.next]),
            only_retreat
        );
        plan
    };
    let preferred = select(false);
    assert_ne!(
        preferred.rejection_identity(),
        legacy.1.rejection_identity()
    );
    assert_eq!(
        select(true).rejection_identity(),
        legacy.1.rejection_identity()
    );
    let choices = std::cell::RefCell::new(Vec::new());
    let began = Instant::now();
    let _ = controller
        .plan_separation_recovery(witness, context, origin, goal.point, &|| false, |p, n| {
            if allowed(p, n) {
                choices.borrow_mut().push((p.clone(), n));
            }
            false
        })
        .unwrap();
    let enumeration = began.elapsed();
    let choices = choices.into_inner();
    eprintln!(
        "SERIAL11 separation existing allowed candidate count={} enum={enumeration:?}",
        choices.len()
    );
    let mut positive = 0;
    for (plan, next) in choices {
        let short_goal: Vec3 =
            serde_json::from_value(plan.rejection_identity()["goal"].clone()).unwrap();
        controller.install_route(plan.clone(), origin.point);
        let actual = controller
            .next_step(
                origin,
                short_goal,
                0.05,
                wow_navigation::LocomotionMode::Ground,
            )
            .unwrap()
            .unwrap();
        assert_eq!(actual.next, next);
        let strict = controller.strictly_clear_ground_step(origin, next);
        let reverse = trail.reverses_recent_departure(&[origin.point, next]);
        eprintln!(
            "SERIAL11 candidate {} next={next:?} strict={strict} reverse={reverse}",
            plan.rejection_identity()["identity"]
        );
        if !strict || reverse {
            continue;
        }
        let mut projected = trail.clone();
        projected.observe(next);
        let here = WorldPosition {
            point: next,
            ..origin
        };
        let req2 = wow_navigation::GroundStaticJoinRequest {
            current: here,
            ..req
        };
        let began = Instant::now();
        let stopped = || began.elapsed() >= Duration::from_millis(350).saturating_sub(enumeration);
        let allow_route = |p: &wow_navigation::PlannedRoute| {
            risk.allows_route(here, p.points())
                && !projected.returns_checked_horizon(p.points())
                && !projected.reverses_recent_departure(p.points())
        };
        let direct = controller
            .plan_ordinary_route_candidate(
                here,
                goal.point,
                wow_navigation::OrdinaryRouteCandidate::Direct,
                &stopped,
            )
            .ok()
            .filter(allow_route);
        let direct_proof = direct.as_ref().and_then(|p| {
            controller.checked_ground_horizon(p, req2, &stopped, |a, b| risk.allows_step(a, b))
        });
        let selected = direct_proof.or_else(|| {
            controller
                .plan_progress_connector_with_history(
                    req2,
                    &stopped,
                    |a, b| risk.allows_step(a, b),
                    allow_route,
                    |p| projected.reverses_recent_departure(p.points()),
                )
                .and_then(|p| {
                    controller
                        .checked_ground_horizon(&p, req2, &stopped, |a, b| risk.allows_step(a, b))
                })
        });
        if let Some(mut proof) = selected {
            let _ = controller.prepare_ground_continuation(&mut proof, req2, &stopped, |a, b| {
                risk.allows_step(a, b)
            });
            let scope = ground_candidate::CandidateScope {
                request: req2,
                movement: movement.runtime.id.0,
                work: movement.work.id.0,
                installed_revision: None,
            };
            let ev = ground_candidate::CandidateEvidence::observe(
                scope,
                ground_candidate::CandidateSource::ProgressConnector,
                Some(&proof),
                false,
                &projected,
                &risk,
            );
            eprintln!(
                "SERIAL11 onward elapsed={:?} {} useful={}",
                began.elapsed(),
                ev.summary(),
                ev.admits_directed_rejoin()
            );
            positive += usize::from(ev.admits_directed_rejoin() && !stopped());
        }
    }
    eprintln!(
        "SERIAL11 independent nonreverse strict pairs within measured existing headroom={positive}"
    );
}

#[test]
#[ignore = "deployed cave exact passing and failing captured origins"]
fn directed_cave_first_support_diagnostic() {
    let root = PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
    let controller = wow_navigation::MovementController::new_with_mmaps_and_vmaps(
        wow_navigation::TerrainSampler::new(root.join("maps")).unwrap(),
        root.join("mmaps"),
        root.join("vmaps"),
    )
    .unwrap()
    .with_maximum_step(0.7);
    for (key, seq) in [
        ("WOW_CAVE_PASS_CAPTURE", 508),
        ("WOW_CAVE_FAIL_CAPTURE", 535),
    ] {
        let logs = fs::read_to_string(std::env::var_os(key).unwrap()).unwrap();
        let records = logs
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
            .collect::<Vec<_>>();
        let record = |n| records.iter().find(|r| r["sequence"] == n).unwrap();
        let current: WorldPosition = serde_json::from_value(record(seq)["from"].clone()).unwrap();
        let dest: WorldPosition =
            serde_json::from_value(record(seq)["destination"].clone()).unwrap();
        let req = wow_navigation::GroundStaticJoinRequest {
            context: wow_navigation::GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 1,
            },
            current,
            destination: dest.point,
            maximum_step: 0.7,
            acceptable_range: 18.,
            use_3d_arrival: true,
        };
        let raw = controller
            .plan_ordinary_route_candidate(
                current,
                dest.point,
                wow_navigation::OrdinaryRouteCandidate::Direct,
                &|| false,
            )
            .unwrap();
        assert_eq!(
            raw.rejection_identity()["identity"],
            record(seq + 1)["raw"]["identity"]
        );
        let mut diagnostic = wow_navigation::GroundHorizonDiagnostic::default();
        let checked = controller.checked_ground_horizon_observed(
            &raw,
            req,
            &|| false,
            |_, _| true,
            &mut diagnostic,
        );
        eprintln!(
            "CAVE FIRST {key} origin={:?} first_raw={:?} checked={:?} diagnostic={}",
            current,
            raw.points().get(..3),
            checked.as_ref().map(|h| h.endpoint),
            serde_json::to_string(&diagnostic).unwrap()
        );
        controller.install_route(raw.clone(), current.point);
        let next = controller.next_step_with_3d_arrival(
            current,
            dest.point,
            18.,
            wow_navigation::LocomotionMode::Ground,
            true,
        );
        eprintln!(
            "CAVE FIRST ACTUAL DIRECT {key} {next:?} {:?}",
            controller.geometry_snapshot()
        );
        if seq == 535 {
            let (mut engine, _) = combat_engine();
            engine.movement_controller = Some(controller.clone());
            engine = engine.with_travel_data_source(&root.join("dbc"));
            let state = &mut engine.state.authoritative;
            state.position.player = Some(current);
            state.position.provenance = MovementProvenance::BotPrediction;
            state.position.client_time = 100;
            state.position.run_speed_yards_per_second = Some(7.);
            state.transport.attached = Some(false);
            state.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
            state.entities.0.retain(|id, _| *id == EntityId(1));
            state.entities.0.get_mut(&EntityId(1)).unwrap().position = Some(current);
            let work = engine.set_work(QuestWorkKey::CollectItem {
                quest: 218,
                item: 2004,
            });
            engine.queue_world_movement(
                dest,
                18.,
                None,
                PlanOrigin::SystemPolicy,
                work,
                MovementPurpose::SearchArea,
            );
            let m = engine.pending_movement.as_ref().unwrap();
            let context = engine
                .ordinary_ground_prefix_context(m, wow_navigation::LocomotionMode::Ground)
                .unwrap();
            let risk = engine.ground_route_risk(m, wow_navigation::LocomotionMode::Ground);
            let req = wow_navigation::GroundStaticJoinRequest { context, ..req };
            let mut trail = ground_history::Trail::default();
            for r in &records {
                if r["sequence"].as_u64().unwrap_or(0) >= 535 {
                    break;
                }
                if r["record_type"] == "movement_step_selected" {
                    trail.observe(serde_json::from_value(r["from"].clone()).unwrap());
                    trail.observe(serde_json::from_value(r["to"].clone()).unwrap());
                }
            }
            trail.observe(current.point);
            // Exact already-observed local candidate, with original raw tail
            // treated only as advisory. No production coordinate seed.
            let began = Instant::now();
            let stop = || began.elapsed() >= Duration::from_millis(900);
            let target_id = record(561)["raw"]["identity"].clone();
            let local = controller.local_ground_alternate(req, &stop, |p| {
                p.rejection_identity()["identity"] == target_id
            });
            if let Some(local) = local {
                let mut first = controller
                    .checked_ground_horizon(&local, req, &stop, |a, b| risk.allows_step(a, b))
                    .unwrap();
                let checked_id = first.segment.rejection_identity()["identity"].clone();
                assert_eq!(checked_id, record(561)["evidence"]["identity"]);
                let ready =
                    controller.prepare_ground_continuation(&mut first, req, &stop, |a, b| {
                        risk.allows_step(a, b)
                    });
                let scope = ground_candidate::CandidateScope {
                    request: req,
                    movement: m.runtime.id.0,
                    work: m.work.id.0,
                    installed_revision: None,
                };
                let ev = ground_candidate::CandidateEvidence::observe(
                    scope,
                    ground_candidate::CandidateSource::LocalAlternate,
                    Some(&first),
                    false,
                    &trail,
                    &risk,
                );
                eprintln!(
                    "CAVE ACTUAL ALTERNATE {} ready={ready} elapsed={:?}",
                    ev.summary(),
                    began.elapsed()
                );
                if ev.admits_ordinary_incumbent() && first.prepared.is_none() && !stop() {
                    let projected = trail
                        .projected_exact_suffix(
                            first.segment.points(),
                            current.point,
                            first.endpoint.point,
                        )
                        .unwrap();
                    let req2 = wow_navigation::GroundStaticJoinRequest {
                        current: first.endpoint,
                        ..req
                    };
                    let retained = first.continuation_hint.clone();
                    for candidate in [true, false] {
                        if stop() {
                            break;
                        }
                        let next_raw = if candidate {
                            retained.clone()
                        } else {
                            controller
                                .plan_ordinary_route_candidate(
                                    first.endpoint,
                                    dest.point,
                                    wow_navigation::OrdinaryRouteCandidate::Direct,
                                    &stop,
                                )
                                .ok()
                        };
                        let Some(next_raw) = next_raw else {
                            continue;
                        };
                        let mut detail = wow_navigation::GroundHorizonDiagnostic::default();
                        let second = controller.checked_ground_horizon_observed(
                            &next_raw,
                            req2,
                            &stop,
                            |a, b| risk.allows_step(a, b),
                            &mut detail,
                        );
                        eprintln!(
                            "CAVE ONWARD retained={candidate} result={} diagnostic={}",
                            second.is_some(),
                            serde_json::to_string(&detail).unwrap()
                        );
                        let Some(second) = second else {
                            continue;
                        };
                        let ev2 = ground_candidate::CandidateEvidence::observe(
                            ground_candidate::CandidateScope {
                                request: req2,
                                ..scope
                            },
                            ground_candidate::CandidateSource::Ordinary,
                            Some(&second),
                            false,
                            &projected,
                            &risk,
                        );
                        eprintln!(
                            "CAVE INDEPENDENT ONWARD {} elapsed={:?}",
                            ev2.summary(),
                            began.elapsed()
                        );
                        if ev2.admits_ordinary_incumbent() {
                            first.prepared = Some(Box::new(second));
                            break;
                        }
                    }
                }
                let combined = ground_candidate::CandidateEvidence::observe(
                    scope,
                    ground_candidate::CandidateSource::LocalAlternate,
                    Some(&first),
                    false,
                    &trail,
                    &risk,
                );
                eprintln!(
                    "CAVE ACTUAL PAIR useful={} within_budget={} total={:?} {}",
                    combined.admits_directed_rejoin(),
                    !stop(),
                    began.elapsed(),
                    combined.summary()
                );
            } else {
                eprintln!(
                    "CAVE exact observed local alternative unavailable within captured budget {:?}",
                    began.elapsed()
                );
            }
        }
    }
}

#[test]
#[ignore = "captured latest repeat separation diagnostic"]
fn directed_latest_repeat_separation_diagnostic() {
    let root = PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
    let controller = wow_navigation::MovementController::new_with_mmaps_and_vmaps(
        wow_navigation::TerrainSampler::new(root.join("maps")).unwrap(),
        root.join("mmaps"),
        root.join("vmaps"),
    )
    .unwrap()
    .with_maximum_step(0.7);
    let records = fs::read_to_string(std::env::var_os("WOW_SEPARATION_CAPTURE").unwrap())
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .collect::<Vec<_>>();
    let record = |n| records.iter().find(|r| r["sequence"] == n).unwrap();
    let episode = std::env::var("WOW_REPEAT_EPISODE").unwrap_or_else(|_| "336".into());
    let (admit, rejected, chosen) = match episode.as_str() {
        "332" => (591, 547, 593),
        "334" => (690, 651, 692),
        _ => (811, 768, 813),
    };
    let origin: WorldPosition = serde_json::from_value(record(admit)["origin"].clone()).unwrap();
    let goal: WorldPosition = serde_json::from_value(record(admit)["goal"].clone()).unwrap();
    let (mut engine, _) = combat_engine();
    engine.movement_controller = Some(controller.clone());
    engine = engine.with_travel_data_source(&root.join("dbc"));
    let state = &mut engine.state.authoritative;
    state.position.player = Some(origin);
    state.position.provenance = MovementProvenance::BotPrediction;
    state.position.client_time = 100;
    state.position.run_speed_yards_per_second = Some(7.);
    state.transport.attached = Some(false);
    state.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
    state.entities.0.retain(|id, _| *id == EntityId(1));
    state.entities.0.get_mut(&EntityId(1)).unwrap().position = Some(origin);
    let work = engine.set_work(QuestWorkKey::TurnIn { quest: 2160 });
    engine.queue_world_movement(
        goal,
        3.75,
        None,
        PlanOrigin::SystemPolicy,
        work,
        MovementPurpose::SearchArea,
    );
    let movement = engine.pending_movement.as_ref().unwrap();
    let context = engine
        .ordinary_ground_prefix_context(movement, wow_navigation::LocomotionMode::Ground)
        .unwrap();
    let risk = engine.ground_route_risk(movement, wow_navigation::LocomotionMode::Ground);
    let req = wow_navigation::GroundStaticJoinRequest {
        context,
        current: origin,
        destination: goal.point,
        maximum_step: 0.7,
        acceptable_range: 3.75,
        use_3d_arrival: true,
    };
    let mut trail = ground_history::Trail::default();
    for r in &records {
        if r["sequence"].as_u64().unwrap_or(0) >= admit {
            break;
        }
        if r["record_type"] == "separation_recovery_admitted" {
            let p: WorldPosition = serde_json::from_value(r["origin"].clone()).unwrap();
            let _ = trail.reserve_separation(p.point);
        }
        if r["record_type"] == "movement_step_selected" {
            trail.observe(serde_json::from_value(r["from"].clone()).unwrap());
            trail.observe(serde_json::from_value(r["to"].clone()).unwrap());
        }
    }
    trail.observe(origin.point);
    assert!(trail.reserve_separation(origin.point));
    let raw = controller
        .plan_ordinary_route_candidate(
            origin,
            goal.point,
            wow_navigation::OrdinaryRouteCandidate::Direct,
            &|| false,
        )
        .unwrap();
    assert_eq!(
        raw.rejection_identity()["identity"],
        record(rejected)["candidate"]["identity"]
    );
    let mut diagnostic = wow_navigation::GroundHorizonDiagnostic::default();
    assert!(
        controller
            .checked_ground_horizon_observed(
                &raw,
                req,
                &|| false,
                |a, b| risk.allows_step(a, b),
                &mut diagnostic
            )
            .is_none()
    );
    let witness = diagnostic
        .separation
        .expect("actual direct separating witness");
    let allowed = |p: &wow_navigation::PlannedRoute, n| {
        validate_route_candidate(p, origin, &risk, MovementPurpose::SearchArea, None).is_ok()
            && risk.allows_step(origin, n)
            && trail.allows_separation_step(origin.point, n)
    };
    let actual = controller
        .plan_ranked_separation_recovery(witness, context, origin, goal.point, &|| false, |p, n| {
            allowed(p, n).then(|| trail.recovery_departure(origin.point, n))
        })
        .unwrap();
    eprintln!(
        "LATEST actual rank {:?} captured {}",
        actual.as_ref().map(|(_, p)| p.rejection_identity()),
        record(chosen)["raw"]["identity"]
    );
    let choices = std::cell::RefCell::new(Vec::new());
    let began = Instant::now();
    let _ = controller
        .plan_ranked_separation_recovery(witness, context, origin, goal.point, &|| false, |p, n| {
            if allowed(p, n) {
                choices.borrow_mut().push((p.clone(), n, began.elapsed()));
            }
            allowed(p, n).then_some(wow_navigation::RecoveryDeparture::Retreat)
        })
        .unwrap();
    let enumeration = began.elapsed();
    let choices = choices.into_inner();
    eprintln!(
        "SERIAL11 separation existing allowed candidate count={} enum={enumeration:?}",
        choices.len()
    );
    let mut positive = 0;
    for (plan, next, candidate_elapsed) in choices {
        let short_goal: Vec3 =
            serde_json::from_value(plan.rejection_identity()["goal"].clone()).unwrap();
        controller.install_route(plan.clone(), origin.point);
        let actual = controller
            .next_step(
                origin,
                short_goal,
                0.05,
                wow_navigation::LocomotionMode::Ground,
            )
            .unwrap()
            .unwrap();
        assert_eq!(actual.next, next);
        let strict = controller.strictly_clear_ground_step(origin, next);
        let reverse = trail.reverses_recent_departure(&[origin.point, next]);
        eprintln!(
            "SERIAL11 candidate {} next={next:?} strict={strict} reverse={reverse}",
            plan.rejection_identity()["identity"]
        );
        if !strict {
            continue;
        }
        let mut projected = trail.clone();
        projected.observe(next);
        let here = WorldPosition {
            point: next,
            ..origin
        };
        let req2 = wow_navigation::GroundStaticJoinRequest {
            current: here,
            ..req
        };
        let began = Instant::now();
        let stopped =
            || began.elapsed() >= Duration::from_millis(350).saturating_sub(candidate_elapsed);
        let allow_route = |p: &wow_navigation::PlannedRoute| {
            risk.allows_route(here, p.points())
                && !projected.returns_checked_horizon(p.points())
                && !projected.reverses_recent_departure(p.points())
        };
        let direct = controller
            .plan_ordinary_route_candidate(
                here,
                goal.point,
                wow_navigation::OrdinaryRouteCandidate::Direct,
                &stopped,
            )
            .ok()
            .filter(allow_route);
        let direct_proof = direct.as_ref().and_then(|p| {
            controller.checked_ground_horizon(p, req2, &stopped, |a, b| risk.allows_step(a, b))
        });
        let selected = direct_proof.or_else(|| {
            controller
                .plan_progress_connector_with_history(
                    req2,
                    &stopped,
                    |a, b| risk.allows_step(a, b),
                    allow_route,
                    |p| projected.reverses_recent_departure(p.points()),
                )
                .and_then(|p| {
                    controller
                        .checked_ground_horizon(&p, req2, &stopped, |a, b| risk.allows_step(a, b))
                })
        });
        if let Some(mut proof) = selected {
            let _ = controller.prepare_ground_continuation(&mut proof, req2, &stopped, |a, b| {
                risk.allows_step(a, b)
            });
            let scope = ground_candidate::CandidateScope {
                request: req2,
                movement: movement.runtime.id.0,
                work: movement.work.id.0,
                installed_revision: None,
            };
            let ev = ground_candidate::CandidateEvidence::observe(
                scope,
                ground_candidate::CandidateSource::ProgressConnector,
                Some(&proof),
                false,
                &projected,
                &risk,
            );
            eprintln!(
                "SERIAL11 onward elapsed={:?} {} useful={}",
                began.elapsed(),
                ev.summary(),
                ev.admits_directed_rejoin()
            );
            positive += usize::from(ev.admits_directed_rejoin() && !stopped());
        }
    }
    eprintln!(
        "SERIAL11 independent nonreverse strict pairs within measured existing headroom={positive}"
    );
}

#[tokio::test]
#[ignore = "captured repeat separation episode requires deployed assets and trace"]
async fn directed_repeat_separation_episode_actual_receipts() {
    let root = PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
    let records = fs::read_to_string(std::env::var_os("WOW_SEPARATION_CAPTURE").unwrap())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect::<Vec<_>>();
    let origin: WorldPosition = serde_json::from_value(
        records.iter().find(|r| r["sequence"] == 690).unwrap()["origin"].clone(),
    )
    .unwrap();
    let destination: WorldPosition = serde_json::from_value(
        records.iter().find(|r| r["sequence"] == 690).unwrap()["goal"].clone(),
    )
    .unwrap();
    let controller = wow_navigation::MovementController::new_with_mmaps_and_vmaps(
        wow_navigation::TerrainSampler::new(root.join("maps")).unwrap(),
        root.join("mmaps"),
        root.join("vmaps"),
    )
    .unwrap()
    .with_maximum_step(0.7);
    let (mut engine, mut output) = combat_engine();
    engine.movement_controller = Some(controller.clone());
    engine = engine.with_travel_data_source(&root.join("dbc"));
    let state = &mut engine.state.authoritative;
    state.position.player = Some(origin);
    state.position.provenance = MovementProvenance::Server;
    state.position.client_time = 100;
    state.position.run_speed_yards_per_second = Some(7.);
    state.position.moving = false;
    state.position.flags = 0;
    state.transport.attached = Some(false);
    state.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
    state.entities.0.retain(|id, _| *id == EntityId(1));
    state.entities.0.get_mut(&EntityId(1)).unwrap().position = Some(origin);
    engine.observe_vision_player_pose(origin, 100, true);
    let work = engine.set_work(QuestWorkKey::TurnIn { quest: 2160 });
    engine.queue_world_movement(
        destination,
        3.75,
        None,
        PlanOrigin::SystemPolicy,
        work,
        MovementPurpose::SearchArea,
    );
    let movement = engine.pending_movement.as_ref().unwrap().clone();
    let context = engine
        .ordinary_ground_prefix_context(&movement, wow_navigation::LocomotionMode::Ground)
        .unwrap();
    let trail = engine.ground_history.trail(&movement, context);
    for r in &records {
        if r["sequence"].as_u64().unwrap_or(0) >= 690 {
            break;
        }
        if r["record_type"] == "separation_recovery_admitted" {
            let p: WorldPosition = serde_json::from_value(r["origin"].clone()).unwrap();
            let _ = trail.reserve_separation(p.point);
        }
        if r["record_type"] == "movement_step_selected" {
            trail.observe(serde_json::from_value(r["from"].clone()).unwrap());
            trail.observe(serde_json::from_value(r["to"].clone()).unwrap());
        }
    }
    trail.observe(origin.point);
    let request = wow_navigation::GroundStaticJoinRequest {
        context,
        current: origin,
        destination: destination.point,
        maximum_step: 0.7,
        acceptable_range: 3.75,
        use_3d_arrival: true,
    };
    let raw = controller
        .plan_ordinary_route_candidate(
            origin,
            destination.point,
            wow_navigation::OrdinaryRouteCandidate::Direct,
            &|| false,
        )
        .unwrap();
    let risk = engine.ground_route_risk(&movement, wow_navigation::LocomotionMode::Ground);
    let mut diagnostic = wow_navigation::GroundHorizonDiagnostic::default();
    assert!(
        controller
            .checked_ground_horizon_observed(
                &raw,
                request,
                &|| false,
                |a, b| risk.allows_step(a, b),
                &mut diagnostic
            )
            .is_none()
    );
    let blocker = diagnostic
        .separation_episode_blocker()
        .expect("actual captured blocker token");
    assert!(blocker.current(context, origin, destination.point, 3.75));
    assert!(!blocker.current(context, origin, Vec3::default(), 3.75));
    let pose = engine
        .capture_separation_origin(origin)
        .expect("current settled actual pose");
    let movement = engine.pending_movement.take().unwrap();
    assert!(
        Box::pin(engine.admit_typed_separation_recovery(
            movement,
            Box::new(SeparationCandidateEvidence {
                witness: diagnostic.separation.unwrap(),
                origin: pose,
                blocker: Some(blocker),
            }),
            origin,
            wow_navigation::LocomotionMode::Ground,
            0
        ))
        .await
    );
    let mut cadence = tokio::time::interval(MOVEMENT_STEP_INTERVAL);
    cadence.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let start = Instant::now();
    let mut first_action = None;
    let mut first_point = None;
    let mut ordinary_point = None;
    let mut ordinary = false;
    while start.elapsed() < Duration::from_secs(30) {
        cadence.tick().await;
        assert!(Box::pin(engine.tick_movement()).await);
        let Some(m) = engine.pending_movement.as_ref() else {
            break;
        };
        if let Some(e) = m.separation_episode.as_ref() {
            assert_eq!(e.origin, origin);
            assert_eq!(Some(e.action), first_action);
            assert_eq!(e.goal, destination);
            if ordinary {
                assert_eq!(Some(e.accepted.point), first_point);
                let actual = engine.state.authoritative.position.player.unwrap();
                assert_eq!(Some(actual.point), ordinary_point);
                assert_ne!(actual.point, e.accepted.point);
                let mut changed = m.clone();
                changed.destination.point.x += 1.;
                assert!(!e.current(&changed, context));
                let expected = e.accepted;
                let stamp = engine.state.stamp();
                assert!(e.current(
                    m,
                    wow_navigation::GroundPreviewContext {
                        stamp,
                        character: context.character
                    }
                ));
                assert!(!e.current(
                    m,
                    wow_navigation::GroundPreviewContext {
                        stamp: ValidityStamp {
                            ownership: stamp.ownership.next(),
                            ..stamp
                        },
                        character: context.character
                    }
                ));
                eprintln!(
                    "EPISODE retained original {:?} after ordinary receipt {:?}",
                    expected, engine.state.authoritative.position.player
                );
                let time = engine
                    .state
                    .authoritative
                    .position
                    .client_time
                    .wrapping_add(1);
                assert!(
                    Box::pin(engine.handle(LaneMessage::Observation(
                        ProtocolObservation::PlayerPosition {
                            position: actual,
                            moving: false,
                            flags: 0,
                            client_time: time
                        }
                    )))
                    .await
                );
                assert!(
                    engine
                        .pending_movement
                        .as_ref()
                        .is_none_or(|m| m.separation_episode.is_none())
                );
                return;
            }
        }
        let Ok(WorkerToProxy::Action(action)) = output.try_recv() else {
            continue;
        };
        if let GameplayCommand::MoveTo(next) = *action.command() {
            let actual = engine.state.authoritative.position.player.unwrap();
            assert!(controller.positively_checked_ground_step(actual, next));
            if first_action.is_none() {
                assert!(m.short_recovery.is_some());
                first_action = Some(action.id());
                first_point = Some(next);
                assert!(m.separation_episode.is_none());
            } else {
                assert!(m.short_recovery.is_none());
                assert!(controller.strictly_clear_ground_step(actual, next));
                ordinary = true;
                ordinary_point = Some(next);
            }
        }
        Box::pin(replay_ground_action(&mut engine, &action, true)).await;
    }
    panic!("did not observe both actual separating and ordinary receipts");
}

#[test]
#[ignore = "requires actual captured preceding rolling seam and deployed assets"]
fn directed_repeat_separation_earlier_seam_alternatives() {
    let root = PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
    let records = fs::read_to_string(std::env::var_os("WOW_SEPARATION_CAPTURE").unwrap())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect::<Vec<_>>();
    let record = |n| records.iter().find(|r| r["sequence"] == n).unwrap();
    let seam: WorldPosition = serde_json::from_value(record(509)["future_seam"].clone()).unwrap();
    let destination: WorldPosition =
        serde_json::from_value(record(525)["destination"].clone()).unwrap();
    let budget = Duration::from_millis(record(509)["optional_ms"].as_u64().unwrap());
    let old = record(507)["observed_continuation"]["continuation"]["known_negative"].clone();
    let old_end: WorldPosition = serde_json::from_value(old["from"].clone()).unwrap();
    let denied: Vec3 = serde_json::from_value(old["to"].clone()).unwrap();
    let c = wow_navigation::MovementController::new_with_mmaps_and_vmaps(
        wow_navigation::TerrainSampler::new(root.join("maps")).unwrap(),
        root.join("mmaps"),
        root.join("vmaps"),
    )
    .unwrap()
    .with_maximum_step(0.7);
    let (mut engine, _) = combat_engine();
    engine.movement_controller = Some(c.clone());
    let state = &mut engine.state.authoritative;
    state.position.player = Some(seam);
    state.position.provenance = MovementProvenance::Server;
    state.position.client_time = 100;
    state.position.run_speed_yards_per_second = Some(7.);
    state.transport.attached = Some(false);
    state.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
    state.entities.0.retain(|id, _| *id == EntityId(1));
    state.entities.0.get_mut(&EntityId(1)).unwrap().position = Some(seam);
    let work = engine.set_work(QuestWorkKey::TurnIn { quest: 2160 });
    engine.queue_world_movement(
        destination,
        3.75,
        None,
        PlanOrigin::SystemPolicy,
        work,
        MovementPurpose::SearchArea,
    );
    let m = engine.pending_movement.as_ref().unwrap();
    let context = engine
        .ordinary_ground_prefix_context(m, wow_navigation::LocomotionMode::Ground)
        .unwrap();
    let risk = engine.ground_route_risk(m, wow_navigation::LocomotionMode::Ground);
    let mut trail = ground_history::Trail::default();
    for r in &records {
        if r["sequence"].as_u64().unwrap_or(0) > 524 {
            break;
        }
        if r["record_type"] == "movement_step_selected" {
            trail.observe(serde_json::from_value(r["from"].clone()).unwrap());
            trail.observe(serde_json::from_value(r["to"].clone()).unwrap());
        }
    }
    trail.observe(seam.point);
    // A last-swept accessor cannot query arbitrary historical geometry.
    // Reconstruct a fresh checked incumbent and label an identity mismatch.
    let request = wow_navigation::GroundStaticJoinRequest {
        context,
        current: seam,
        destination: destination.point,
        maximum_step: 0.7,
        acceptable_range: 3.75,
        use_3d_arrival: true,
    };
    let reconstruction = Instant::now();
    let reconstruction_stop = || reconstruction.elapsed() >= FIXTURE_RECONSTRUCTION_GUARD;
    let old_proof = c
        .plan_route_cancellable(seam, destination.point, &reconstruction_stop)
        .ok()
        .and_then(|raw| {
            c.checked_ground_horizon(&raw, request, &reconstruction_stop, |a, b| {
                risk.allows_step(a, b)
            })
        });
    let observed = wow_navigation::GroundCandidateObservation::from_checked(
        request,
        old_proof.as_ref(),
        None,
        reconstruction_stop(),
    );
    let exact_old = observed.continuation
        == wow_navigation::GroundObservedContinuation::KnownNegative(
            wow_navigation::GroundKnownNegativeKey {
                kind: wow_navigation::GroundKnownNegativeKind::SeparationOnly,
                from: old_end,
                to: denied,
            },
        );
    eprintln!(
        "EARLIER SEAM old negative exact fresh {exact_old} {:?}",
        observed
    );
    let start = Instant::now();
    let stop = || start.elapsed() >= budget;
    let mut positives = 0;
    let mut attempts = 0;
    let _=c.local_ground_alternate(request,&stop,|raw|{
        attempts+=1;
        if trail.returns(raw.points())||!risk.allows_route(seam,raw.points()){return false;}
        let Some(mut first)=c.checked_ground_horizon(raw,request,&stop,|a,b|risk.allows_step(a,b))else{return false;};
        if trail.returns_checked_horizon(first.segment.points())||trail.reverses_recent_departure(first.segment.points()){return false;}
        let ready=c.prepare_ground_continuation(&mut first,request,&stop,|a,b|risk.allows_step(a,b));
        let evidence=ground_candidate::CandidateEvidence::observe(ground_candidate::CandidateScope{request,movement:m.runtime.id.0,work:m.work.id.0,installed_revision:Some(1)},ground_candidate::CandidateSource::LocalAlternate,Some(&first),false,&trail,&risk);
        let usable=evidence.admits_directed_rejoin()&&!stop();
        positives+=usize::from(usable);
        eprintln!("EARLIER SEAM attempt {attempts} raw{} endpoint{:?} ready{ready} evidence{} elapsed{:?} useful{usable}",raw.rejection_identity(),first.endpoint,evidence.summary(),start.elapsed());
        false
    });
    eprintln!(
        "EARLIER SEAM exact existing 799ms budget {budget:?}, attempts{attempts}, useful{positives}, elapsed{:?}",
        start.elapsed()
    );
}
#[tokio::test]
#[ignore = "requires captured ancestor lane and deployed offline geometry"]
async fn directed_separation_alternate_actual_predecessor() {
    Box::pin(drive_localized_body_avoidance_predecessor(false)).await;
}

#[tokio::test]
#[ignore = "requires captured actual stitched ancestor lane and deployed offline geometry"]
async fn directed_separation_alternate_actual_stitched_predecessor() {
    Box::pin(drive_localized_body_avoidance_predecessor(true)).await;
}

async fn drive_localized_body_avoidance_predecessor(stitched: bool) {
    let root = PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
    let records = fs::read_to_string(std::env::var_os("WOW_ALTERNATE_CAPTURE").unwrap())
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .collect::<Vec<_>>();
    let record = |n: u64| records.iter().find(|r| r["sequence"] == n).unwrap();
    let world = |n, key| serde_json::from_value::<WorldPosition>(record(n)[key].clone()).unwrap();
    // Both traces use actual modeled lane records. The stitched case starts
    // with its exact installed incoming strip, then issues fresh movements
    // and consumes correlated modeled receipts before the optional worker.
    let (raw_seq, incoming_seq, retained_seq, budget_seq, trail_cutoff) = if stitched {
        (423, 459, 462, 13, 459)
    } else {
        (428, 461, 464, 213, 446)
    };
    let source = world(raw_seq, "origin");
    let actual_origin = world(incoming_seq, "from");
    let future = world(incoming_seq, "endpoint");
    let destination = world(incoming_seq, "destination");
    let c = wow_navigation::MovementController::new_with_mmaps_and_vmaps(
        wow_navigation::TerrainSampler::new(root.join("maps")).unwrap(),
        root.join("mmaps"),
        root.join("vmaps"),
    )
    .unwrap()
    .with_maximum_step(0.7);
    let (mut engine, mut output) = combat_engine();
    engine.movement_controller = Some(c.clone());
    engine = engine.with_travel_data_source(&root.join("dbc"));
    let state = &mut engine.state.authoritative;
    state.position.player = Some(source);
    state.position.provenance = MovementProvenance::Server;
    state.position.client_time = 100;
    state.position.run_speed_yards_per_second = Some(7.);
    state.transport.attached = Some(false);
    state.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
    state.entities.0.retain(|id, _| *id == EntityId(1));
    state.entities.0.get_mut(&EntityId(1)).unwrap().position = Some(source);
    state.quests.active.clear();
    state.quests.journal_authoritative = true;
    state.quests.active.insert(
        2160,
        wow_state::quests::QuestProgress {
            complete: true,
            ..Default::default()
        },
    );
    let work = engine.set_work(QuestWorkKey::TurnIn { quest: 2160 });
    engine.queue_world_movement(
        destination,
        3.75,
        Some(GameplayCommand::QueryQuestGivers),
        PlanOrigin::SystemPolicy,
        work,
        MovementPurpose::SearchArea,
    );
    let m = engine.pending_movement.as_ref().unwrap();
    let context = engine
        .ordinary_ground_prefix_context(m, wow_navigation::LocomotionMode::Ground)
        .unwrap();
    let risk = engine.ground_route_risk(m, wow_navigation::LocomotionMode::Ground);
    let request = wow_navigation::GroundStaticJoinRequest {
        context,
        current: source,
        destination: destination.point,
        maximum_step: 0.7,
        acceptable_range: 3.75,
        use_3d_arrival: true,
    };
    let reconstruction = Instant::now();
    let stop = || reconstruction.elapsed() >= FIXTURE_RECONSTRUCTION_GUARD;
    let raw = c
        .local_ground_alternate(request, &stop, |raw| {
            raw.rejection_identity()["identity"] == record(raw_seq)["raw"]["identity"]
        })
        .expect("exact generated original raw");
    let first = c
        .checked_ground_horizon(&raw, request, &stop, |a, b| risk.allows_step(a, b))
        .expect("strict original first");
    assert_eq!(
        first.segment.rejection_identity()["identity"],
        record(raw_seq)["checked"]["identity"]
    );
    assert_eq!(first.endpoint.point, actual_origin.point);
    let mut incoming = c
        .checked_ground_horizon(
            first.continuation_hint.as_ref().unwrap(),
            wow_navigation::GroundStaticJoinRequest {
                current: first.endpoint,
                ..request
            },
            &stop,
            |a, b| risk.allows_step(a, b),
        )
        .expect("strict original second");
    assert_eq!(incoming.endpoint.point, future.point);
    assert!(c.rebase_checked_ground_horizon(&mut incoming, actual_origin));
    let retained = incoming.continuation_hint.clone().unwrap();
    assert_eq!(
        retained.rejection_identity()["identity"],
        record(retained_seq)["raw"]["identity"]
    );
    let mut trail = ground_history::Trail::default();
    for r in &records {
        if r["sequence"].as_u64().unwrap_or(0) >= trail_cutoff {
            break;
        }
        if r["record_type"] == "movement_step_selected" {
            trail.observe(serde_json::from_value(r["from"].clone()).unwrap());
            trail.observe(serde_json::from_value(r["to"].clone()).unwrap());
        }
    }
    trail.observe(actual_origin.point);
    let log = PathBuf::from(std::env::var_os("WOW_ALTERNATE_LANE_LOG").unwrap());
    let logger = DiagnosticLogger::new(
        "alternate-focused-lane",
        [(DiagnosticStream::Navigation, LaneId(1), log.clone())],
    );
    engine = engine.with_diagnostics(logger.clone());
    let state = &mut engine.state.authoritative;
    state.position.player = Some(actual_origin);
    state.position.provenance = MovementProvenance::Server;
    state.position.moving = false;
    state.position.flags = 0;
    state.entities.0.get_mut(&EntityId(1)).unwrap().position = Some(actual_origin);
    let mut movement = engine.pending_movement.take().unwrap();
    movement.last_operational_pose = Some(actual_origin);
    movement.last_progress_position = Some(actual_origin.point);
    movement.last_player_client_time = Some(100);
    movement.progress_provenance = MovementProvenance::Server;
    movement.progress_source = Some("player");
    movement.progress_revision = Some(engine.state.authoritative.revision);
    movement.retry.operation_budget =
        Duration::from_millis(record(budget_seq)["operation_budget_ms"].as_u64().unwrap());
    movement.retry.started_at = Instant::now()
        - Duration::from_millis(
            record(incoming_seq)["unix_ms"].as_u64().unwrap()
                - records[0]["unix_ms"].as_u64().unwrap(),
        );
    assert!(
        movement.runtime.replace_route(
            wow_navigation::Route {
                points: incoming.segment.points().to_vec(),
                cost: incoming
                    .segment
                    .measurements(actual_origin)
                    .unwrap()
                    .planned_polyline
                    .three_d_yards
            },
            engine.state.movement_epoch
        )
    );
    if stitched {
        c.install_checked_horizon_route_with_proof(
            incoming.segment.clone(),
            actual_origin.point,
            incoming.checked_install_proof(),
        );
    } else {
        c.install_checked_horizon_route(incoming.segment, actual_origin.point);
    }
    let revision = c.installed_route_revision().unwrap();
    movement.installed_route_evidence = Some(InstalledRouteEvidence {
        revision,
        stamp: engine.state.stamp(),
        character: engine.state.authoritative.session.character_guid,
        mover: engine.state.authoritative.control.mover,
    });
    movement.horizon_route = true;
    let graphs = retained.clone();
    let old_from: WorldPosition = serde_json::from_value(
        record(retained_seq)["observed_continuation"]["continuation"]["known_negative"]["from"]
            .clone(),
    )
    .unwrap();
    let owner = c.ground_surface_identity(old_from).unwrap();
    let occurrences = graphs
        .directed_corridor()
        .unwrap()
        .iter()
        .enumerate()
        .flat_map(|(g, c)| {
            c.edges
                .iter()
                .enumerate()
                .filter(|(_, e)| e.from.identity == owner)
                .map(move |(i, _)| (g, i))
        })
        .collect::<Vec<_>>();
    let [(expected_graph, expected_edge)] = occurrences.as_slice() else {
        panic!("unique current owner occurrence")
    };
    let graph = &graphs.directed_corridor().unwrap()[*expected_graph];
    let edge = &graph.edges[*expected_edge];
    let boundary = edge.boundary.unwrap();
    let mut rolling = Some(RollingHorizonState {
        endpoint: future,
        revision,
        requires_successor: true,
        hint: Some(retained),
        attempted_hint: false,
        attempted_opening: false,
        prepared: None,
        incumbent: None,
        protect_retained_turn: false,
        retreat_origin: None,
        residual_dispatch: None,
        last_turn_residual_index: 0,
        contact_split_index: 0,
        contact_split: None,
        stage_handoff: None,
        stage_prepared: None,
    });
    if !stitched {
        movement.rolling_horizon = rolling.take();
    }
    *engine.ground_history.trail(&movement, context) = trail;
    engine.pending_movement = Some(movement);
    engine.observe_vision_player_pose(actual_origin, 100, true);
    let began = Instant::now();
    let mut cadence = tokio::time::interval(MOVEMENT_STEP_INTERVAL);
    cadence.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut moves = 0;
    let mut stops = 0;
    let mut accepted_target = None;
    let mut reached_revision = None;
    let mut previous_support = None;
    let mut actual_crossed = false;
    // Replay normal owned commands from this exact installed route until the
    // first genuine mid-leg receipt, before releasing the rolling hint. The
    // second captured command can land on an exact waypoint; only actual
    // positive mid-leg cursor evidence is eligible.
    if stitched {
        while moves < 2 && began.elapsed() < Duration::from_secs(3) {
            cadence.tick().await;
            if moves == 0 {
                // Recorded previous dispatch cadence is an input to the normal
                // step budget, not a fabricated mover receipt or cursor.
                let cap = record(460)["maximum_step"].as_f64().unwrap() as f32;
                engine.pending_movement.as_mut().unwrap().last_step =
                    Some(Instant::now() - Duration::from_secs_f32(cap / 7.));
            }
            assert!(Box::pin(engine.tick_movement()).await);
            let Ok(WorkerToProxy::Action(action)) = output.try_recv() else {
                continue;
            };
            let actual = engine.state.authoritative.position.player.unwrap();
            match *action.command() {
                GameplayCommand::MoveTo(next) => {
                    assert!(c.strictly_clear_ground_step(actual, next));
                    assert!(
                        engine
                            .ground_route_risk(
                                engine.pending_movement.as_ref().unwrap(),
                                wow_navigation::LocomotionMode::Ground
                            )
                            .allows_step(actual, next)
                    );
                    let receipt = Box::pin(replay_ground_action(&mut engine, &action, true)).await;
                    assert_eq!(receipt.point, next);
                    moves += 1;
                    if c.capture_ground_cursor_stitch(
                        receipt,
                        revision,
                        wow_navigation::GroundStaticJoinRequest {
                            current: future,
                            ..request
                        },
                    )
                    .is_some()
                    {
                        break;
                    }
                }
                GameplayCommand::FaceDirection { .. } => {
                    Box::pin(replay_ground_action(&mut engine, &action, true)).await;
                }
                _ => panic!("unexpected pre-stitch action {:?}", action.command()),
            }
        }
        assert!((1..=2).contains(&moves));
        assert_eq!(
            engine.state.authoritative.position.provenance,
            MovementProvenance::BotPrediction
        );
        let actual = engine.state.authoritative.position.player.unwrap();
        assert!(
            c.capture_ground_cursor_stitch(
                actual,
                revision,
                wow_navigation::GroundStaticJoinRequest {
                    current: future,
                    ..request
                }
            )
            .is_some(),
            "actual owned receipt must provide a cursor stitch"
        );
        engine.pending_movement.as_mut().unwrap().rolling_horizon = rolling.take();
    }
    while began.elapsed() < Duration::from_secs(20) && moves < 100 {
        cadence.tick().await;
        let Some(m) = engine.pending_movement.as_ref() else {
            break;
        };
        if accepted_target.is_none()
            && let Some(rolling) = m.rolling_horizon.as_ref()
            && let Some(prepared) = rolling.prepared.as_ref()
            && let Some(summary) = prepared.localized_body_avoidance_summary()
        {
            // Explicitly test the actual generated proof, before normal seam
            // install, against scope and exact source floor changes.
            assert!(c.localized_body_avoidance_current(prepared, context, rolling.endpoint));
            let mut wrong = context;
            wrong.stamp.ownership = wrong.stamp.ownership.next();
            assert!(!c.localized_body_avoidance_current(prepared, wrong, rolling.endpoint));
            let mut wrong_pose = rolling.endpoint;
            wrong_pose.point.z += 3.;
            assert!(!c.localized_body_avoidance_current(prepared, context, wrong_pose));
            if stitched {
                assert!(prepared.directed_rejoin_stitch_current(revision, Some(7.)));
                assert!(!prepared.directed_rejoin_stitch_current(revision, Some(7.01)));
                assert!(!prepared.directed_rejoin_stitch_current(revision + 1, Some(7.)));
                assert!(!prepared.directed_rejoin_stitch_current(revision, None));
            }
            accepted_target =
                serde_json::from_value::<Vec3>(summary["candidate_endpoint"].clone()).ok();
        }
        assert_eq!(m.destination, destination);
        assert_eq!(m.acceptable_range, 3.75);
        assert!(Box::pin(engine.tick_movement()).await);
        let Ok(WorkerToProxy::Action(action)) = output.try_recv() else {
            continue;
        };
        let actual = engine.state.authoritative.position.player.unwrap();
        match *action.command() {
            GameplayCommand::MoveTo(next) => {
                assert!(c.strictly_clear_ground_step(actual, next));
                assert!(
                    engine
                        .ground_route_risk(
                            engine.pending_movement.as_ref().unwrap(),
                            wow_navigation::LocomotionMode::Ground
                        )
                        .allows_step(actual, next)
                );
                let next_support = c.observed_step_support_surface(WorldPosition {
                    point: next,
                    ..actual
                });
                let crossing =
                    previous_support.is_some_and(|s: wow_navigation::detour::RouteSurface| {
                        s.identity == edge.from.identity
                    }) && next_support.is_some_and(|s| s.identity == edge.to.identity)
                        && graph.assets_current()
                        && wow_navigation::crosses_exact_ground_portal(
                            &[
                                actual,
                                WorldPosition {
                                    point: next,
                                    ..actual
                                },
                            ],
                            boundary,
                        );
                let received = Box::pin(replay_ground_action(&mut engine, &action, true)).await;
                assert_eq!(received.point, next);
                if crossing {
                    actual_crossed = true;
                }
                previous_support = next_support;
                moves += 1;
                if let Some(target) = accepted_target {
                    if reached_revision.is_none()
                        && wow_navigation::checked_horizon_contact_matches(received.point, target)
                    {
                        reached_revision = engine
                            .pending_movement
                            .as_ref()
                            .and_then(|m| m.rolling_horizon.as_ref())
                            .map(|r| r.revision);
                    } else if let Some(prior) = reached_revision
                        && engine
                            .pending_movement
                            .as_ref()
                            .and_then(|m| m.rolling_horizon.as_ref())
                            .is_some_and(|r| r.revision != prior)
                    {
                        break;
                    }
                }
            }
            GameplayCommand::FaceDirection { .. } => {
                Box::pin(replay_ground_action(&mut engine, &action, true)).await;
            }
            GameplayCommand::StopMovement => {
                stops += 1;
                Box::pin(settle_test_owned_stop(&mut engine, &action)).await;
                break;
            }
            _ => panic!("unexpected action {:?}", action.command()),
        }
    }
    engine.cancel_route_job();
    logger.flush();
    let captured = fs::read_to_string(log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .collect::<Vec<_>>();
    let selected = captured
        .iter()
        .find(|r| r["record_type"] == "movement_localized_body_avoidance_prepared")
        .expect("normal worker generated localized body avoidance");
    assert!(
        accepted_target.is_some(),
        "actual prepared marker must be observed"
    );
    assert!(
        captured
            .iter()
            .any(|r| r["record_type"] == "movement_directed_comparison_scope"
                && r["stitched"] == stitched
                && r["movement_id"] == selected["movement_id"]
                && r["revision"] == selected["revision"]
                && r["future_seam"] == selected["future_seam"]
                && r["sequence"].as_u64().unwrap() < selected["sequence"].as_u64().unwrap())
    );
    assert_eq!(
        selected["proof"]["graph_leg"].as_u64(),
        Some(*expected_graph as u64)
    );
    assert_eq!(
        selected["proof"]["occurrence"].as_u64(),
        Some(*expected_edge as u64)
    );
    assert_eq!(selected["proof"]["later_directed_suffix_rejoin"], false);
    let target: Vec3 =
        serde_json::from_value(selected["proof"]["candidate_endpoint"].clone()).unwrap();
    let reached = captured.iter().any(|r| {
        r["record_type"] == "movement_horizon_rollover"
            && r["actual_rebase_admitted"] == true
            && serde_json::from_value::<WorldPosition>(r["from"].clone())
                .is_ok_and(|p| wow_navigation::checked_horizon_contact_matches(p.point, target))
    });
    eprintln!(
        "LOCALIZED_BODY actual moves{moves} stops{stops} target{target:?} current{:?} actual_crossed{actual_crossed} reached{reached}",
        engine.state.authoritative.position.player
    );
    assert!(reached);
    assert!(actual_crossed);
    assert_eq!(stops, 0);
    let feedback = captured
        .iter()
        .find(|r| r["record_type"] == "movement_separation_openings")
        .expect("proactive feedback before separation");
    assert_eq!(
        feedback["obstruction"],
        record(retained_seq)["observed_continuation"]["continuation"]["known_negative"]
    );
    assert!(feedback["remaining_us"].as_u64().unwrap() > 0);
    assert_eq!(feedback["origin_family"], "retained");
    assert!(feedback["proposals"].as_u64().unwrap() > 0);
    assert!(moves > 0);
    let captured = feedback;
    eprintln!(
        "SEP_ALTERNATE_FOCUSED actual moves{moves} stops{stops} current{:?} scope{captured:?}",
        engine.state.authoritative.position.player
    );
}

#[test]
#[ignore = "requires the archived preview6 2160 recovery trace and deployed offline geometry"]
fn directed_recovery_obstruction_generation() {
    let root = PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
    let controller = wow_navigation::MovementController::new_with_mmaps_and_vmaps(
        wow_navigation::TerrainSampler::new(root.join("maps")).unwrap(),
        root.join("mmaps"),
        root.join("vmaps"),
    )
    .unwrap()
    .with_maximum_step(0.7);
    let records = fs::read_to_string(std::env::var_os("WOW_RECOVERY_CAPTURE").unwrap())
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .collect::<Vec<_>>();
    let index = records
        .iter()
        .position(|r| {
            r["record_type"] == "movement_directed_candidate_observed"
                && r["source"] == "RollingRecovery"
                && r["observed_continuation"]["continuation"]["known_negative"]["kind"]
                    == "separation_only"
                && r["shared_evidence"]["meaningful_reverse"] == false
        })
        .unwrap();
    let capture = &records[index];
    let previous = |kind: &str| {
        records[..index]
            .iter()
            .rev()
            .find(|r| {
                r["record_type"] == kind
                    && r["movement_id"] == capture["movement_id"]
                    && r["work_id"] == capture["work_id"]
                    && if kind == "movement_directed_candidate_observed" {
                        r["source"] == "RollingRetained"
                            && r["revision"] == capture["revision"]
                            && r["origin"] == capture["origin"]
                    } else {
                        r["future_seam"] == capture["origin"]
                    }
            })
            .unwrap()
    };
    let timing = previous("movement_directed_comparison_scope");
    let retained = previous("movement_directed_candidate_observed");
    assert_ne!(
        capture["checked"]["identity"],
        retained["checked"]["identity"]
    );
    let request = wow_navigation::GroundStaticJoinRequest {
        current: serde_json::from_value(capture["origin"].clone()).unwrap(),
        context: wow_navigation::GroundPreviewContext {
            stamp: serde_json::from_value(capture["stamp"].clone()).unwrap(),
            character: capture["character"].as_u64().unwrap(),
        },
        destination: serde_json::from_value(capture["goal"].clone()).unwrap(),
        maximum_step: 0.7,
        acceptable_range: capture["range"].as_f64().unwrap() as f32,
        use_3d_arrival: capture["use_3d_arrival"].as_bool().unwrap(),
    };
    let scope = ground_candidate::CandidateScope {
        request,
        movement: capture["movement_id"].as_u64().unwrap(),
        work: capture["work_id"].as_u64().unwrap(),
        installed_revision: capture["revision"].as_u64(),
    };
    let risk = ground_effect_route::GroundRouteRisk::default();
    let mut history = ground_history::Trail::default();
    for r in records
        .iter()
        .take(index)
        .filter(|r| r["record_type"] == "movement_step_selected")
    {
        history.observe(serde_json::from_value(r["from"].clone()).unwrap());
        history.observe(serde_json::from_value(r["to"].clone()).unwrap());
    }
    history.observe(request.current.point);
    let start = Instant::now();
    let reconstruct = || start.elapsed() >= FIXTURE_RECONSTRUCTION_GUARD;
    let raw = controller
        .local_ground_alternate(request, &reconstruct, |p| {
            p.rejection_identity()["identity"] == capture["raw"]["identity"]
        })
        .expect("exact recovery route");
    let source = controller
        .checked_ground_horizon(&raw, request, &reconstruct, |a, b| risk.allows_step(a, b))
        .unwrap();
    assert_eq!(
        source.segment.rejection_identity()["identity"],
        capture["checked"]["identity"]
    );
    let budget = Duration::from_millis(timing["optional_ms"].as_u64().unwrap()).saturating_sub(
        Duration::from_millis(
            timing["elapsed_ms"].as_u64().unwrap() + capture["unix_ms"].as_u64().unwrap()
                - timing["unix_ms"].as_u64().unwrap(),
        ),
    );
    let start = Instant::now();
    let mut generated = false;
    let stop = || start.elapsed() >= budget;
    let result = ground_candidate::prove_directed_obstruction_rejoin(
        &controller,
        scope,
        ground_candidate::ObstructionSource::Recovery(&source),
        &history,
        &risk,
        |key, _| {
            assert_eq!(
                serde_json::to_value(key).unwrap(),
                capture["observed_continuation"]["continuation"]["known_negative"]
            );
            let (mut points, _) =
                controller.separation_openings(key, request.current, request.current, None, &stop);
            points.extend(wow_navigation::MovementController::separation_flanks(key));
            points.truncate(1);
            generated = !stop() && !points.is_empty();
            points
        },
        &stop,
    );
    assert!(generated);
    eprintln!(
        "recovery feedback budget {budget:?} elapsed {:?} verified {}",
        start.elapsed(),
        result.is_some()
    );
    assert!(
        ground_candidate::prove_directed_obstruction_rejoin(
            &controller,
            scope,
            ground_candidate::ObstructionSource::Recovery(&source),
            &history,
            &risk,
            |_, _| panic!("expired search"),
            &|| true
        )
        .is_none()
    );
}

#[tokio::test]
#[ignore = "requires captured actual q2160 retained lane and deployed geometry"]
async fn coldridge_q2160_later_normal_portal_actual_lane() {
    let root = PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
    let c = wow_navigation::MovementController::new_with_mmaps_and_vmaps(
        wow_navigation::TerrainSampler::new(root.join("maps")).unwrap(),
        root.join("mmaps"),
        root.join("vmaps"),
    )
    .unwrap()
    .with_maximum_step(0.7);
    let load = |name: &str| {
        fs::read_to_string(std::env::var_os(name).unwrap())
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
            .collect::<Vec<_>>()
    };
    let records = load("WOW_Q2160_CURRENT");
    let record = |n: u64| records.iter().find(|r| r["sequence"] == n).unwrap();
    let world =
        |n, key: &str| serde_json::from_value::<WorldPosition>(record(n)[key].clone()).unwrap();
    let seam = world(533, "origin");
    let initial = world(498, "origin");
    let destination = world(490, "destination");
    let (mut engine, mut output) = combat_engine();
    engine.movement_controller = Some(c.clone());
    engine = engine.with_travel_data_source(&root.join("dbc"));
    let state = &mut engine.state.authoritative;
    state.position.player = Some(initial);
    state.position.provenance = MovementProvenance::Server;
    state.position.client_time = 100;
    state.position.run_speed_yards_per_second = Some(7.);
    state.transport.attached = Some(false);
    state.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
    state.entities.0.retain(|id, _| *id == EntityId(1));
    state.entities.0.get_mut(&EntityId(1)).unwrap().position = Some(initial);
    state.quests.active.clear();
    state.quests.journal_authoritative = true;
    state.quests.active.insert(
        2160,
        wow_state::quests::QuestProgress {
            complete: true,
            ..Default::default()
        },
    );
    let work = engine.set_work(QuestWorkKey::TurnIn { quest: 2160 });
    engine.queue_world_movement(
        destination,
        3.75,
        Some(GameplayCommand::QueryQuestGivers),
        PlanOrigin::SystemPolicy,
        work,
        MovementPurpose::SearchArea,
    );
    let m = engine.pending_movement.as_ref().unwrap();
    let context = engine
        .ordinary_ground_prefix_context(m, wow_navigation::LocomotionMode::Ground)
        .unwrap();
    let risk = engine.ground_route_risk(m, wow_navigation::LocomotionMode::Ground);
    let request = wow_navigation::GroundStaticJoinRequest {
        context,
        current: initial,
        destination: destination.point,
        maximum_step: 0.7,
        acceptable_range: 3.75,
        use_3d_arrival: true,
    };
    let clock = Instant::now();
    let stop = || clock.elapsed() >= Duration::from_secs(12);
    let mut raw = c
        .local_ground_alternate(request, &stop, |p| {
            p.rejection_identity()["identity"] == record(498)["raw"]["identity"]
        })
        .expect("exact actual selected recovery raw");
    let mut here = initial;
    let mut incoming = None;
    for seq in [515, 530] {
        let mut h = c
            .checked_ground_horizon(
                &raw,
                wow_navigation::GroundStaticJoinRequest {
                    current: here,
                    ..request
                },
                &stop,
                |a, b| risk.allows_step(a, b),
            )
            .unwrap();
        let expected = world(seq, "endpoint");
        assert_eq!(h.endpoint.point, expected.point);
        let actual = world(seq, "from");
        assert!(c.rebase_checked_ground_horizon(&mut h, actual));
        here = h.endpoint;
        raw = h.continuation_hint.clone().unwrap();
        incoming = Some(h);
    }
    assert_eq!(
        raw.rejection_identity()["identity"],
        record(533)["raw"]["identity"]
    );
    let incoming = incoming.unwrap();
    let origin = world(530, "from");
    let seam_request = wow_navigation::GroundStaticJoinRequest {
        current: seam,
        ..request
    };
    // Verify exact current retained physical predicate under captured
    // incoming projection and reject stale ownership/floor/goal/cancel.
    // This diagnostic proof never grants actor movement; reinstall the
    // original incoming strip below and issue real modeled commands.
    c.install_checked_horizon_route_with_proof(
        incoming.segment.clone(),
        origin.point,
        incoming.checked_install_proof(),
    );
    let captured_revision = c.installed_route_revision().unwrap();
    let from = WorldPosition {
        point: serde_json::from_value(record(531)["from"].clone()).unwrap(),
        ..origin
    };
    let next: Vec3 = serde_json::from_value(record(531)["to"].clone()).unwrap();
    let cap = record(531)["maximum_step"].as_f64().unwrap() as f32;
    let probe = c.clone().with_maximum_step(cap);
    let selected = probe
        .next_step_with_3d_arrival(
            from,
            request.destination,
            3.75,
            wow_navigation::LocomotionMode::Ground,
            true,
        )
        .unwrap()
        .unwrap();
    assert_eq!(selected.next, next);
    assert!(probe.strictly_clear_ground_step(from, next));
    let actual = WorldPosition {
        point: next,
        orientation: (next.y - from.point.y).atan2(next.x - from.point.x),
        ..from
    };
    let snapshot = c
        .capture_ground_cursor_stitch(actual, captured_revision, seam_request)
        .expect("captured exact actual incoming cursor");
    let stitch = c
        .prove_ground_cursor_stitch(snapshot, &stop, |a, b| risk.allows_step(a, b))
        .unwrap();
    let mut projected = ground_history::Trail::default();
    for r in records.iter().filter(|r| {
        r["sequence"].as_u64().is_some_and(|n| n <= 531)
            && r["record_type"] == "movement_step_selected"
    }) {
        projected.observe(serde_json::from_value(r["from"].clone()).unwrap());
        projected.observe(serde_json::from_value(r["to"].clone()).unwrap());
    }
    assert!(!projected.returns_checked_horizon(stitch.points()));
    assert!(!projected.reverses_recent_departure(stitch.points()));
    for &p in stitch.points() {
        projected.observe(p);
    }
    let first = c
        .checked_ground_horizon(&raw, seam_request, &stop, |a, b| risk.allows_step(a, b))
        .unwrap();
    assert!(
        c.checked_ground_horizon(&raw, seam_request, &stop, |_, _| false)
            .is_none()
    );
    ground_candidate::assert_normal_separation_scope(
        &c,
        ground_candidate::CandidateScope {
            request: seam_request,
            movement: 1,
            work: m.work.id.0,
            installed_revision: Some(captured_revision),
        },
        &first,
        &projected,
        &risk,
        &stop,
    );
    let log = PathBuf::from(std::env::var_os("WOW_Q2160_NORMAL_LANE_LOG").unwrap());
    let logger = DiagnosticLogger::new(
        "q2160-normal-lane",
        [(DiagnosticStream::Navigation, LaneId(1), log.clone())],
    );
    engine = engine.with_diagnostics(logger.clone());
    let state = &mut engine.state.authoritative;
    state.position.player = Some(origin);
    state.position.provenance = MovementProvenance::Server;
    state.position.client_time = 100;
    state.position.moving = false;
    state.position.flags = 0;
    state.entities.0.get_mut(&EntityId(1)).unwrap().position = Some(origin);
    let mut movement = engine.pending_movement.take().unwrap();
    movement.last_operational_pose = Some(origin);
    movement.last_progress_position = Some(origin.point);
    movement.last_player_client_time = Some(100);
    movement.progress_provenance = MovementProvenance::Server;
    movement.progress_source = Some("player");
    movement.progress_revision = Some(engine.state.authoritative.revision);
    movement.retry.operation_budget =
        Duration::from_millis(record(13)["operation_budget_ms"].as_u64().unwrap());
    movement.retry.started_at = Instant::now()
        - Duration::from_millis(
            record(530)["unix_ms"].as_u64().unwrap() - records[0]["unix_ms"].as_u64().unwrap(),
        );
    assert!(
        movement.runtime.replace_route(
            wow_navigation::Route {
                points: incoming.segment.points().to_vec(),
                cost: incoming
                    .segment
                    .measurements(origin)
                    .unwrap()
                    .planned_polyline
                    .three_d_yards
            },
            engine.state.movement_epoch
        )
    );
    c.install_checked_horizon_route_with_proof(
        incoming.segment.clone(),
        origin.point,
        incoming.checked_install_proof(),
    );
    let revision = c.installed_route_revision().unwrap();
    movement.installed_route_evidence = Some(InstalledRouteEvidence {
        revision,
        stamp: engine.state.stamp(),
        character: engine.state.authoritative.session.character_guid,
        mover: engine.state.authoritative.control.mover,
    });
    movement.horizon_route = true;
    movement.rolling_horizon = None;
    let mut actual_trail = ground_history::Trail::default();
    for r in records.iter().filter(|r| {
        r["sequence"].as_u64().is_some_and(|n| n < 531)
            && r["record_type"] == "movement_step_selected"
    }) {
        actual_trail.observe(serde_json::from_value(r["from"].clone()).unwrap());
        actual_trail.observe(serde_json::from_value(r["to"].clone()).unwrap());
    }
    actual_trail.observe(origin.point);
    *engine.ground_history.trail(&movement, context) = actual_trail;
    engine.pending_movement = Some(movement);
    engine.observe_vision_player_pose(origin, 100, true);
    let start = Instant::now();
    let mut cadence = tokio::time::interval(MOVEMENT_STEP_INTERVAL);
    cadence.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut moves = 0;
    let mut stops = 0;
    let mut target = None;
    let mut crossed = false;
    let mut previous_support = None;
    let mut prepared_rev = None;
    let mut reached = false;
    // Fresh normal owned receipt near actual captured mid-leg before any
    // optional worker. Recorded prior dispatch cadence, never pose injection.
    while moves < 2 && start.elapsed() < Duration::from_secs(3) {
        cadence.tick().await;
        if moves == 0 {
            let cap = record(531)["maximum_step"].as_f64().unwrap() as f32;
            engine.pending_movement.as_mut().unwrap().last_step =
                Some(Instant::now() - Duration::from_secs_f32(cap / 7.));
        }
        assert!(Box::pin(engine.tick_movement()).await);
        let Ok(WorkerToProxy::Action(action)) = output.try_recv() else {
            continue;
        };
        let actual = engine.state.authoritative.position.player.unwrap();
        match *action.command() {
            GameplayCommand::MoveTo(next) => {
                assert!(c.strictly_clear_ground_step(actual, next));
                let receipt = Box::pin(replay_ground_action(&mut engine, &action, true)).await;
                assert_eq!(receipt.point, next);
                moves += 1;
                if c.capture_ground_cursor_stitch(receipt, revision, seam_request)
                    .is_some()
                    || incoming.segment.points().contains(&receipt.point)
                {
                    break;
                }
            }
            GameplayCommand::FaceDirection { .. } => {
                Box::pin(replay_ground_action(&mut engine, &action, true)).await;
            }
            _ => panic!("unexpected initial action"),
        }
    }
    let actual = engine.state.authoritative.position.player.unwrap();
    assert_eq!(
        engine.state.authoritative.position.provenance,
        MovementProvenance::BotPrediction
    );
    let actual_stitched = c
        .capture_ground_cursor_stitch(actual, revision, seam_request)
        .is_some();
    assert!(actual_stitched || incoming.segment.points().contains(&actual.point));
    eprintln!(
        "Q2160 ACTUAL initial {:?} real receipt stitched={actual_stitched}",
        actual.point
    );
    engine.pending_movement.as_mut().unwrap().rolling_horizon = Some(RollingHorizonState {
        endpoint: seam,
        revision,
        requires_successor: true,
        hint: Some(raw.clone()),
        attempted_hint: false,
        attempted_opening: false,
        prepared: None,
        incumbent: None,
        protect_retained_turn: false,
        retreat_origin: None,
        residual_dispatch: None,
        last_turn_residual_index: 0,
        contact_split_index: 0,
        contact_split: None,
        stage_handoff: None,
        stage_prepared: None,
    });
    let graph = raw.directed_corridor().unwrap();
    let matches = graph
        .iter()
        .flat_map(|g| {
            g.edges
                .iter()
                .filter(|e| e.from.identity.polygon == 3053 && e.to.identity.polygon == 3063)
                .map(move |e| (g, e))
        })
        .collect::<Vec<_>>();
    let [(g, edge)] = matches.as_slice() else {
        panic!("unique exact current later edge")
    };
    let boundary = edge.boundary.unwrap();
    while start.elapsed() < Duration::from_secs(25) && moves < 120 {
        cadence.tick().await;
        let Some(m) = engine.pending_movement.as_ref() else {
            break;
        };
        assert_eq!(m.destination, destination);
        assert_eq!(m.acceptable_range, 3.75);
        if target.is_none()
            && let Some(prepared) = m
                .rolling_horizon
                .as_ref()
                .and_then(|r| r.prepared.as_ref())
                .filter(|p| p.has_directed_rejoin())
        {
            let mut last = prepared;
            while let Some(p) = last.prepared.as_deref() {
                last = p;
            }
            target = Some(last.endpoint.point);
            prepared_rev = m.rolling_horizon.as_ref().map(|r| r.revision);
        }
        assert!(Box::pin(engine.tick_movement()).await);
        let Ok(WorkerToProxy::Action(action)) = output.try_recv() else {
            continue;
        };
        let actual = engine.state.authoritative.position.player.unwrap();
        match *action.command() {
            GameplayCommand::MoveTo(next) => {
                assert!(c.strictly_clear_ground_step(actual, next));
                assert!(
                    engine
                        .ground_route_risk(
                            engine.pending_movement.as_ref().unwrap(),
                            wow_navigation::LocomotionMode::Ground
                        )
                        .allows_step(actual, next)
                );
                let support = c.observed_step_support_surface(WorldPosition {
                    point: next,
                    ..actual
                });
                let crossed_now =
                    previous_support.is_some_and(|s: wow_navigation::detour::RouteSurface| {
                        s.identity == edge.from.identity
                    }) && support.is_some_and(|s| s.identity == edge.to.identity)
                        && g.assets_current()
                        && wow_navigation::crosses_exact_ground_portal(
                            &[
                                actual,
                                WorldPosition {
                                    point: next,
                                    ..actual
                                },
                            ],
                            boundary,
                        );
                let receipt = Box::pin(replay_ground_action(&mut engine, &action, true)).await;
                assert_eq!(receipt.point, next);
                crossed |= crossed_now;
                previous_support = support;
                moves += 1;
                if target.is_some_and(|t| {
                    wow_navigation::checked_horizon_contact_matches(receipt.point, t)
                }) {
                    reached = true;
                }
                if reached && target.is_some_and(|t| receipt.point.distance(t) > 0.1) {
                    break;
                }
            }
            GameplayCommand::FaceDirection { .. } => {
                Box::pin(replay_ground_action(&mut engine, &action, true)).await;
            }
            GameplayCommand::StopMovement => {
                stops += 1;
                Box::pin(settle_test_owned_stop(&mut engine, &action)).await;
                break;
            }
            _ => panic!("unexpected command"),
        }
    }
    engine.cancel_route_job();
    logger.flush();
    let captured = fs::read_to_string(log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .collect::<Vec<_>>();
    let selected = captured
        .iter()
        .find(|r| {
            r["record_type"] == "movement_directed_suffix_rejoin_prepared"
                && r["revision"] == revision
        })
        .expect("actual current worker generated directed alternative");
    assert!(
        captured
            .iter()
            .any(|r| r["record_type"] == "movement_directed_comparison_scope"
                && r["stitched"] == actual_stitched
                && r["revision"] == revision
                && r["future_seam"] == selected["future_seam"])
    );
    assert!(
        !selected["proof"]["portal_normal_contact"].is_null(),
        "actual new contact generated by worker"
    );
    assert_eq!(
        selected["proof"]["relation"]["edge"]["from"]["identity"]["polygon"],
        3053
    );
    assert_eq!(
        selected["proof"]["relation"]["edge"]["to"]["identity"]["polygon"],
        3063
    );
    assert_eq!(selected["proof"]["relation"]["actor_receipt"], false);
    assert_eq!(
        target,
        Some(
            serde_json::from_value(
                selected["proof"]["candidate"]["observation"]["endpoint"]["point"].clone()
            )
            .unwrap()
        )
    );
    for r in captured
        .iter()
        .filter(|r| r["record_type"] == "movement_step_selected")
    {
        let from: Vec3 = serde_json::from_value(r["from"].clone()).unwrap();
        let to: Vec3 = serde_json::from_value(r["to"].clone()).unwrap();
        let cap = r["maximum_step"].as_f64().unwrap() as f32;
        assert!(
            from.distance(to) <= cap,
            "actual step exceeds actual recorded cap"
        );
    }
    assert_eq!(prepared_rev, Some(revision));
    assert!(target.is_some());
    eprintln!(
        "Q2160 ACTUAL PREASSERT moves={moves} stops={stops} reached={reached} crossed={crossed} target={target:?} actual={:?}",
        engine.state.authoritative.position.player
    );
    assert!(reached && crossed && stops == 0);
    eprintln!(
        "Q2160 LATER PORTAL actual moves={moves} stops={stops} stitched={actual_stitched} target={target:?} current={:?} selected_elapsed_us={}",
        engine.state.authoritative.position.player, selected["elapsed_us"]
    );
}

// Separate synthetic AoE trap. Geometry and movement receipts use actual
// navigation/lane code; the bounded damage model below is test-only and is
// never installed in the production risk gate.
mod aoe_trapdoor {
    use super::*;
    use wow_policy::risk::ground_effects::{
        GroundEffectRisk, GroundEffects, observed_hostile_ground_effects_from_state,
    };
    use wow_state::{
        entities::{EntityKind, EntityState},
        ground_effects::GroundEffectObservation,
    };

    const EFFECT: EntityId = EntityId(3);
    const CASTER: EntityId = EntityId(2);
    fn corridor(closed: bool, alternative: bool) -> Maze {
        let mut cells: Vec<_> = (0..12).map(|x| (x, 0)).collect();
        if alternative {
            cells.extend((0..12).flat_map(|x| (1..=3).map(move |y| (x, y))));
        }
        let mut walls = Vec::new();
        for &(cx, cy) in &cells {
            let x = X + cx as f32 * CELL;
            let y = Y + cy as f32 * CELL;
            for (dx, dy, a, b) in [
                (0, -1, [x - 0.75, y - 0.75], [x + CELL + 0.75, y - 0.75]),
                (
                    1,
                    0,
                    [x + CELL + 0.75, y - 0.75],
                    [x + CELL + 0.75, y + CELL + 0.75],
                ),
                (
                    0,
                    1,
                    [x - 0.75, y + CELL + 0.75],
                    [x + CELL + 0.75, y + CELL + 0.75],
                ),
                (-1, 0, [x - 0.75, y - 0.75], [x - 0.75, y + CELL + 0.75]),
            ] {
                if !cells.contains(&(cx + dx, cy + dy)) {
                    walls.push((a, b));
                }
            }
        }
        if closed {
            walls.push((
                [X + 8., Y - 0.75],
                [X + 8., Y + if alternative { 16. } else { CELL } + 0.75],
            ));
        }
        Maze::write_fixture(
            Maze::fixture_root(),
            cells,
            walls,
            center((0, 0)),
            center((11, 0)),
        )
    }
    fn effect() -> EntityState {
        EntityState {
            id: EFFECT,
            position: Some(place(Vec3::new(X + 22., Y + 2., 0.))),
            ground_effect: Some(Box::new(GroundEffectObservation {
                caster: CASTER,
                spell_id: 5740,
                position: place(Vec3::new(X + 22., Y + 2., 0.)),
                radius_yards: 4.,
                damage: None,
                ticks: None,
                server_cast_time_ms: Some(1),
                observed_at_ms: Millis::wall_clock_now().0,
                expires_at_ms: None,
            })),
            ..Default::default()
        }
    }
    fn initial_state(start: WorldPosition) -> wow_state::AuthoritativeState {
        let mut s = wow_state::AuthoritativeState::default();
        s.session.in_world = true;
        s.session.character_guid = Some(1);
        s.session.world_entry_revision = Some(StateRevision(0));
        s.position.player = Some(start);
        s.position.client_time = 100;
        s.position.run_speed_yards_per_second = Some(7.);
        s.position.provenance = MovementProvenance::Server;
        s.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
        s.transport.attached = Some(false);
        s.entities.0.insert(
            EntityId(1),
            EntityState {
                id: EntityId(1),
                kind: EntityKind::Player,
                position: Some(start),
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        s.entities.0.insert(
            CASTER,
            EntityState {
                id: CASTER,
                kind: EntityKind::Unit,
                hostile: true,
                ..Default::default()
            },
        );
        s
    }
    fn observed(s: &wow_state::AuthoritativeState) -> GroundEffects {
        observed_hostile_ground_effects_from_state(s, Millis::wall_clock_now().0)
    }

    // Independent full physical proof from exact accepted entry. Each next
    // horizon starts at prior proof endpoint, not a credited player position.
    fn strict_chain(maze: &Maze, start: WorldPosition, via: Option<Vec3>) -> Option<Vec<Vec3>> {
        let c = maze.controller();
        let mut raw = if let Some(via) = via {
            c.plan_ground_route_via(start, via, maze.goal.point, &|| false)
                .ok()?
        } else {
            c.plan_route_cancellable(start, maze.goal.point, &|| false)
                .ok()?
        };
        let mut from = start;
        let mut result = Vec::new();
        for _ in 0..10 {
            let req = wow_navigation::GroundStaticJoinRequest {
                context: wow_navigation::GroundPreviewContext {
                    stamp: ValidityStamp::default(),
                    character: 1,
                },
                current: from,
                destination: maze.goal.point,
                maximum_step: 0.7,
                acceptable_range: 0.6,
                use_3d_arrival: true,
            };
            let proof =
                c.checked_ground_horizon(&raw, req, &|| false, |f, t| maze.step_clear(f.point, t))?;
            let mut last = from.point;
            for &p in proof.segment.points() {
                if p == last {
                    continue;
                }
                if last.distance(p) > 0.701 || !maze.step_clear(last, p) {
                    return None;
                }
                result.push(p);
                last = p;
            }
            if from == proof.endpoint {
                return None;
            }
            from = proof.endpoint;
            if from.point.distance(maze.goal.point) <= 0.6 {
                return Some(result);
            }
            raw = proof.continuation_hint?;
        }
        None
    }

    // Actual unmodified engine enters the corridor. After a correlated
    // accepted ground receipt, atomically change the synthetic collision
    // model to close the rear door, then publish the hostile observation.
    async fn baseline(known_hazard: bool) -> (WorldPosition, bool, usize) {
        let open = corridor(false, false);
        let closed = corridor(true, false);
        let controller = open.controller();
        let (mut engine, mut output) = test_engine(
            Mission::goal(MissionId(1), "walk through synthetic AoE trap"),
            initial_state(open.start),
        );
        engine.movement_controller = Some(controller.clone());
        engine.observe_vision_player_pose(open.start, 100, true);
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 0,
            objective: 0,
            destination: open.goal,
        });
        engine.queue_world_movement(
            open.goal,
            0.6,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );
        let mut trapped = None;
        let mut moves = 0;
        let began = Instant::now();
        let mut stopped = 0;
        while began.elapsed() < Duration::from_secs(18)
            && moves < 150
            && engine.pending_movement.is_some()
        {
            assert!(Box::pin(engine.tick_movement()).await);
            let Ok(WorkerToProxy::Action(action)) = output.try_recv() else {
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            };
            let current = engine.state.authoritative.position.player.unwrap();
            let time = engine
                .state
                .authoritative
                .position
                .client_time
                .wrapping_add(100);
            match *action.command() {
                GameplayCommand::MoveTo(point) => {
                    assert!(controller.strictly_clear_ground_step(current, point));
                    assert!(if trapped.is_some() {
                        closed.step_clear(current.point, point)
                    } else {
                        open.step_clear(current.point, point)
                    });
                    if trapped.is_some() && known_hazard {
                        assert_ne!(
                            observed(&engine.state.authoritative).route_risk(current, &[point]),
                            GroundEffectRisk::Intersects,
                            "unmodified production must not authorize outside entry"
                        );
                    }
                    let position = WorldPosition {
                        point,
                        orientation: (point.y - current.point.y).atan2(point.x - current.point.x),
                        ..current
                    };
                    assert!(
                        Box::pin(engine.handle(LaneMessage::DebugTransportResult {
                            action: action.id(),
                            accepted: true
                        }))
                        .await
                    );
                    assert!(
                        Box::pin(engine.handle(local_prediction_message(
                            &engine,
                            MovementProvenance::BotPrediction,
                            EntityId(1),
                            time,
                            ProtocolObservation::PlayerPosition {
                                position,
                                moving: true,
                                flags: 1,
                                client_time: time
                            }
                        )))
                        .await
                    );
                    assert_eq!(engine.state.authoritative.position.player, Some(position));
                    moves += 1;
                    if trapped.is_none() && point.x >= X + 10. {
                        let model = open.root.join("vmaps/fixture.m2.vmo");
                        let temp = model.with_extension("replacement");
                        fs::copy(closed.root.join("vmaps/fixture.m2.vmo"), &temp).unwrap();
                        fs::rename(temp, model).unwrap();
                        trapped = Some(position);
                        assert!(
                            !closed.step_clear(
                                Vec3::new(X + 8.7, Y + 2., 0.),
                                Vec3::new(X + 7.7, Y + 2., 0.)
                            ),
                            "rear door closed"
                        );
                        if known_hazard {
                            assert!(
                                Box::pin(engine.handle(LaneMessage::Observation(
                                    ProtocolObservation::EntityUpsert { entity: effect() }
                                )))
                                .await
                            );
                            assert_eq!(
                                observed(&engine.state.authoritative).position_risk(position),
                                GroundEffectRisk::ClearOfObserved
                            );
                        }
                    }
                }
                GameplayCommand::FaceDirection { orientation } => {
                    assert!(
                        Box::pin(engine.handle(local_prediction_message(
                            &engine,
                            MovementProvenance::BotPrediction,
                            EntityId(1),
                            time,
                            ProtocolObservation::FacingWritten {
                                action: action.id(),
                                mover: EntityId(1),
                                position: WorldPosition {
                                    orientation,
                                    ..current
                                }
                            }
                        )))
                        .await
                    );
                }
                GameplayCommand::StopMovement => {
                    if trapped.is_some() && current.point.distance(open.goal.point) > 0.6 {
                        stopped += 1;
                    }
                    settle_test_owned_stop(&mut engine, &action).await;
                }
                _ => panic!("unexpected action in fixture"),
            }
        }
        engine.cancel_route_job();
        let arrived = engine
            .state
            .authoritative
            .position
            .player
            .unwrap()
            .point
            .distance(open.goal.point)
            <= 0.6;
        (
            trapped.expect("actual accepted entry before closure"),
            arrived,
            stopped,
        )
    }

    #[derive(Clone, Copy)]
    struct DamageModel {
        upper_per_tick: u32,
        interval_ms: u64,
        step_with_receipt_ms: u64,
        reserve: u32,
    }
    #[derive(Clone, Copy)]
    struct ModelReceipt {
        index: usize,
        position: Vec3,
        owner: u64,
        source: EntityId,
        elapsed_ms: u64,
        accepted: bool,
    }
    // Test-only conservative damage budget: charge every intersecting step
    // including its full receipt-time bound; first tick may happen immediately.
    // No heal, resist, immunity, expiry, or other favorable assumptions.
    fn model_crossing(
        start: WorldPosition,
        path: &[Vec3],
        effects: &GroundEffects,
        model: Option<DamageModel>,
        mut health: u32,
        receipts: &[ModelReceipt],
    ) -> Option<u32> {
        let model = model?;
        if model.interval_ms == 0
            || model.step_with_receipt_ms == 0
            || model.upper_per_tick == 0
            || health <= model.reserve
        {
            return None;
        }
        // The fixture is one exact observed source, fresh for this modeled
        // operation, and both departure and terminal are clear.
        if effects.areas.len() != 1
            || effects.areas[0].id != EFFECT
            || effects.position_risk(start) != GroundEffectRisk::ClearOfObserved
            || effects.position_risk(WorldPosition {
                point: *path.last()?,
                ..start
            }) != GroundEffectRisk::ClearOfObserved
            || receipts.len() != path.len()
        {
            return None;
        }
        let mut from = start;
        let mut exposed = 0_u64;
        let mut was_inside = false;
        let mut exited = false;
        for &point in path {
            match effects.route_risk(from, &[point]) {
                GroundEffectRisk::Unknown => return None,
                GroundEffectRisk::Intersects => {
                    if exited {
                        return None;
                    }
                    was_inside = true;
                    exposed = exposed.checked_add(model.step_with_receipt_ms)?;
                }
                GroundEffectRisk::ClearOfObserved => {
                    if was_inside {
                        exited = true;
                    }
                }
            }
            from.point = point;
        }
        if !was_inside {
            return None;
        }
        let ticks = 1_u64.checked_add(exposed.div_ceil(model.interval_ms))?;
        let budget = u32::try_from(ticks.checked_mul(u64::from(model.upper_per_tick))?).ok()?;
        if health.checked_sub(budget)? < model.reserve {
            return None;
        }
        // Model receipt fencing independently of the real engine; a failed,
        // wrong-owner, out-of-order or corrected receipt retires the model.
        from = start;
        let mut charged = 0_u64;
        let mut spent_ms = 0_u64;
        for (index, (&point, receipt)) in path.iter().zip(receipts).enumerate() {
            if !receipt.accepted
                || receipt.index != index
                || receipt.owner != 1
                || receipt.source != EFFECT
                || receipt.elapsed_ms > model.step_with_receipt_ms
                || receipt.position != point
            {
                return None;
            }
            if effects.route_risk(from, &[point]) == GroundEffectRisk::Intersects {
                spent_ms += model.step_with_receipt_ms;
                let due = 1 + spent_ms.div_ceil(model.interval_ms);
                let added =
                    u32::try_from((due - charged) * u64::from(model.upper_per_tick)).ok()?;
                health = health.checked_sub(added)?;
                charged = due;
                if health < model.reserve {
                    return None;
                }
            }
            from.point = point;
        }
        Some(health)
    }

    #[tokio::test]
    async fn synthetic_aoe_trapdoor_known_lethal_unknown_and_safe_alternative() {
        let (start, arrived, stops) = Box::pin(baseline(true)).await;
        assert!(
            !arrived && stops >= 1,
            "current production known outside entry remains denied"
        );
        let (_, clear_arrived, _) = Box::pin(baseline(false)).await;
        assert!(
            clear_arrived,
            "same physically walkable door trap without hazard"
        );
        let closed = corridor(true, false);
        let mut state = initial_state(start);
        state.entities.0.insert(EFFECT, effect());
        let risks = observed(&state);
        let path = strict_chain(&closed, start, None).expect("actual strict flat exit geometry");
        assert_eq!(risks.route_risk(start, &path), GroundEffectRisk::Intersects);
        assert!(!risks.allows_ground_route(start, &path, false));
        assert!(!risks.allows_ground_route(start, &path, true));
        // The only corridor row is four yards wide and the observed radius
        // four yards covers its full transverse section at the center plane.
        assert!(closed.cells.iter().all(|&(_, y)| y == 0));
        let receipts: Vec<_> = path
            .iter()
            .enumerate()
            .map(|(index, &position)| ModelReceipt {
                index,
                position,
                owner: 1,
                source: EFFECT,
                elapsed_ms: 200,
                accepted: true,
            })
            .collect();
        let survivable = DamageModel {
            upper_per_tick: 5,
            interval_ms: 500,
            step_with_receipt_ms: 200,
            reserve: 20,
        };
        let remaining = model_crossing(start, &path, &risks, Some(survivable), 100, &receipts)
            .expect("bounded synthetic model only, not production authority");
        assert!((20..100).contains(&remaining));
        assert!(model_crossing(start, &path, &risks, None, 100, &receipts).is_none());
        assert!(
            model_crossing(
                start,
                &path,
                &risks,
                Some(DamageModel {
                    upper_per_tick: 80,
                    ..survivable
                }),
                100,
                &receipts
            )
            .is_none()
        );
        assert!(model_crossing(start, &path, &risks, Some(survivable), 20, &receipts).is_none());
        let mut bad = receipts.clone();
        bad[0].accepted = false;
        assert!(model_crossing(start, &path, &risks, Some(survivable), 100, &bad).is_none());
        bad[0].accepted = true;
        bad[0].owner = 2;
        assert!(model_crossing(start, &path, &risks, Some(survivable), 100, &bad).is_none());
        let alternate = corridor(true, true);
        let safe = strict_chain(&alternate, start, Some(Vec3::new(X + 22., Y + 13., 0.)))
            .expect("actual clear alternate");
        assert_eq!(
            risks.route_risk(start, &safe),
            GroundEffectRisk::ClearOfObserved
        );
        // Safe physical alternative always takes precedence even when the
        // fixture damage budget would also permit the hazardous candidate.
        let select = |safe_candidate: Option<&[Vec3]>| {
            if safe_candidate.is_some_and(|points| {
                risks.route_risk(start, points) == GroundEffectRisk::ClearOfObserved
            }) {
                Some("safe")
            } else if model_crossing(start, &path, &risks, Some(survivable), 100, &receipts)
                .is_some()
            {
                Some("modeled crossing")
            } else {
                None
            }
        };
        assert!(risks.allows_ground_route(start, &safe, false));
        assert_eq!(select(Some(&safe)), Some("safe"));
        assert_eq!(select(None), Some("modeled crossing"));
        bad[0].owner = 1;
        bad[0].elapsed_ms = 201;
        assert!(model_crossing(start, &path, &risks, Some(survivable), 100, &bad).is_none());
        bad[0].elapsed_ms = 200;
        bad[0].source = EntityId(99);
        assert!(model_crossing(start, &path, &risks, Some(survivable), 100, &bad).is_none());
        eprintln!(
            "synthetic only: strict crossing {} steps, modeled health remaining {}, safe alternative {} steps",
            path.len(),
            remaining,
            safe.len()
        );
    }
}

#[test]
fn synthetic_maze_damage_trap_checked_exits() {
    use wow_policy::risk::ground_effects::observed_hostile_ground_effects_from_state;
    use wow_state::entities::EntityState;
    use wow_state::ground_effects::{GroundEffectObservation, PeriodicDamage};
    let mut maze = straight_directed_corridor_fixture();
    let c = maze.controller();
    let start = place(center((2, 0)));
    let exit = |maze: &Maze, destination| {
        let raw = c
            .plan_route_cancellable(start, destination, &|| false)
            .unwrap();
        let request = wow_navigation::GroundStaticJoinRequest {
            context: wow_navigation::GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 1,
            },
            current: start,
            destination,
            maximum_step: 0.7,
            acceptable_range: 0.6,
            use_3d_arrival: true,
        };
        let proof =
            c.checked_ground_horizon(&raw, request, &|| false, |a, b| maze.step_clear(a.point, b))?;
        (proof.endpoint.point.distance(destination) <= 0.6).then(|| proof.segment.points().to_vec())
    };
    let front = exit(&maze, center((4, 0))).unwrap();
    let rear = exit(&maze, center((0, 0))).unwrap();
    let mut state = wow_state::AuthoritativeState::default();
    state.session.in_world = true;
    state.session.character_guid = Some(1);
    state.position.player = Some(start);
    state.position.run_speed_yards_per_second = Some(5.);
    let me = EntityId(1);
    let caster = EntityId(2);
    let source = EntityId(3);
    state.entities.0.insert(
        me,
        EntityState {
            id: me,
            health: Some((100, 100)),
            ..Default::default()
        },
    );
    state.entities.0.insert(
        caster,
        EntityState {
            id: caster,
            hostile: true,
            ..Default::default()
        },
    );
    state.entities.0.insert(
        source,
        EntityState {
            id: source,
            ground_effect: Some(Box::new(GroundEffectObservation {
                caster,
                spell_id: 5740,
                position: place(center((3, 0))),
                radius_yards: 1.,
                damage: None,
                ticks: None,
                server_cast_time_ms: Some(1),
                observed_at_ms: 1000,
                expires_at_ms: Some(9000),
            })),
            ..Default::default()
        },
    );
    let risk =
        |s: &wow_state::AuthoritativeState| observed_hostile_ground_effects_from_state(s, 1001);
    // Close the rear door in the independent step verifier. The graph
    // still offers both exits. Discard every incomplete physical proof.
    maze.walls
        .push(([X + 2. * CELL, Y - 0.75], [X + 2. * CELL, Y + CELL + 0.75]));
    let remaining = [center((0, 0)), center((4, 0))]
        .into_iter()
        .filter_map(|goal| exit(&maze, goal))
        .collect::<Vec<_>>();
    assert_eq!(remaining.as_slice(), std::slice::from_ref(&front));
    let only = [remaining[0].as_slice()];
    assert!(risk(&state).safest_checked_exit(start, only).is_none());
    state
        .entities
        .0
        .get_mut(&source)
        .unwrap()
        .ground_effect
        .as_mut()
        .unwrap()
        .damage = Some(PeriodicDamage {
        max_per_tick: 15,
        min_interval_ms: 1000,
    });
    assert_eq!(
        risk(&state).safest_checked_exit(start, [front.as_slice(), rear.as_slice()]),
        Some(rear.as_slice())
    );
    assert_eq!(
        risk(&state).safest_checked_exit(start, only),
        Some(front.as_slice())
    );
    let mut overlapping = state.entities.0[&source].clone();
    overlapping.id = EntityId(4);
    state.entities.0.insert(overlapping.id, overlapping);
    assert!(risk(&state).safest_checked_exit(start, only).is_none());
    state.entities.0.remove(&EntityId(4));
    state.entities.0.get_mut(&me).unwrap().health = Some((30, 100));
    assert!(risk(&state).safest_checked_exit(start, only).is_none());
    state.entities.0.remove(&source);
    assert_eq!(
        risk(&state).safest_checked_exit(start, only),
        Some(front.as_slice())
    );
}

#[tokio::test]
async fn executed_damage_trap() {
    let maze = directed_corridor(true);
    for case in [
        Trap::Cross,
        Trap::InsideLoss,
        Trap::Manual,
        Trap::HealthLoss,
        Trap::ShieldLoss,
        Trap::Vanish,
    ] {
        let m = Box::pin(drive_case(
            &maze,
            case == Trap::Manual,
            Duration::from_secs(6),
            None,
            None,
            Some(case),
        ))
        .await;
        match case {
            Trap::Manual => assert!(
                !m.arrived && m.moves == 8 && m.stops_before_exit == 0,
                "{case:?} {m:?}"
            ),
            Trap::InsideLoss => assert!(
                !m.arrived && Some(m.moves) == m.entered_at && m.stops_before_exit == 1,
                "{case:?} {m:?}"
            ),
            Trap::Cross | Trap::Vanish => {
                assert!(
                    m.arrived && m.entered_at.is_some() && m.stops_before_exit == 0,
                    "{case:?} {m:?}"
                )
            }
            _ => assert!(
                !m.arrived && m.moves == 3 && m.stops_before_exit == 1,
                "{case:?} {m:?}"
            ),
        }
    }
}

async fn diagnostic_assert_actual_split_negatives(
    engine: &mut LaneEngine,
    out: &mut mpsc::Receiver<WorkerToProxy>,
    controller: &wow_navigation::MovementController,
    action: &SendableAction,
    actual: WorldPosition,
    next: Vec3,
    cap: f32,
) {
    let destination = engine.pending_movement.as_ref().unwrap().destination;
    let goal = destination.point;
    let (split, receipt) = engine
        .pending_movement
        .as_ref()
        .unwrap()
        .rolling_horizon
        .as_ref()
        .unwrap()
        .contact_split
        .as_ref()
        .unwrap()
        .as_ref()
        .clone();
    let m = engine.pending_movement.as_ref().unwrap();
    let context = engine
        .ordinary_ground_prefix_context(m, wow_navigation::LocomotionMode::Ground)
        .unwrap();
    let req = wow_navigation::GroundStaticJoinRequest {
        context,
        current: actual,
        destination: m.route_target(),
        maximum_step: cap,
        acceptable_range: m.route_target_range(),
        use_3d_arrival: true,
    };
    assert!(controller.checked_contact_scope_current(&split, req));
    let p = m
        .rolling_horizon
        .as_ref()
        .unwrap()
        .prepared
        .as_ref()
        .unwrap();
    assert!(controller.split_successor_current(&split, req, Some(p)));
    assert!(!controller.split_successor_current(&split, req, None));

    let seam = WorldPosition {
        point: split.contact,
        ..actual
    };
    let replacement = controller
        .checked_ground_horizon(
            &p.segment,
            wow_navigation::GroundStaticJoinRequest {
                current: seam,
                maximum_step: 0.7,
                ..req
            },
            &|| false,
            |_, _| true,
        )
        .unwrap();
    assert!(!controller.split_successor_current(&split, req, Some(&replacement)));
    let mut wrong = split.clone();
    wrong.revision += 1;
    assert!(!controller.checked_contact_scope_current(&wrong, req));
    assert!(!controller.checked_contact_scope_current(
        &split,
        wow_navigation::GroundStaticJoinRequest {
            acceptable_range: req.acceptable_range + 1.,
            ..req
        }
    ));
    assert!(!controller.checked_contact_scope_current(
        &split,
        wow_navigation::GroundStaticJoinRequest {
            destination: Vec3::new(goal.x + 1., goal.y, goal.z),
            ..req
        }
    ));
    let mut wrong = req;
    wrong.context.stamp.ownership = wrong.context.stamp.ownership.next();
    assert!(!controller.checked_contact_scope_current(&split, wrong));
    let scope = (engine.state.stamp(), engine.authoritative_player_id());
    let predicted = WorldPosition {
        point: next,
        ..actual
    };
    assert_eq!(
        receipt.progress(actual, None, scope),
        CheckedEndpointResidualProgress::Pending
    );
    assert_eq!(
        receipt.progress(predicted, None, scope),
        CheckedEndpointResidualProgress::Replan
    );
    let mut wrong_scope = scope;
    wrong_scope.0.permission = wrong_scope.0.permission.next();
    assert_eq!(
        receipt.progress(actual, None, wrong_scope),
        CheckedEndpointResidualProgress::Replan
    );
    let mut rejected = receipt;
    rejected.sent.transport_result(action.id(), false);
    assert_eq!(
        rejected.progress(actual, None, scope),
        CheckedEndpointResidualProgress::Replan
    );
    let risk = engine.ground_route_risk(m, wow_navigation::LocomotionMode::Ground);
    let movement = engine.pending_movement.take().unwrap();
    assert!(
        Box::pin(engine.advance_movement_step(
            movement,
            MovementStepContext {
                player: actual,
                mover: None,
                locomotion: wow_navigation::LocomotionMode::Ground,
                ground_risk: risk,
                step_started_at: Instant::now(),
                distance: actual.point.distance(destination.point),
                use_3d_arrival: true
            }
        ))
        .await
    );
    assert!(
        out.try_recv().is_err(),
        "pending split dispatched another action"
    );
    assert!(
        engine
            .pending_movement
            .as_ref()
            .unwrap()
            .rolling_horizon
            .as_ref()
            .unwrap()
            .contact_split
            .is_some()
    );
    eprintln!(
        "CAP SPLIT NEGATIVES current exact markers: wrong scope/revision/goal/range/successor and rejected or stale receipt; actual Pending holds without dispatch"
    );
    match std::env::var("WOW_Q2160_SPLIT_NEGATIVES").unwrap().as_str() {
        "manual" => {
            assert!(
                Box::pin(engine.handle(LaneMessage::Ownership {
                    generation: engine.state.ownership.next(),
                    movement: engine.state.movement_epoch.next(),
                    bot_allowed: false,
                    world_transfer_held: false
                }))
                .await
            );
            assert!(engine.pending_movement.is_none());
            return;
        }
        "reject" => {
            assert!(
                Box::pin(engine.handle(LaneMessage::DebugTransportResult {
                    action: action.id(),
                    accepted: false
                }))
                .await
            );
            assert!(
                engine
                    .pending_movement
                    .as_ref()
                    .and_then(|m| m.rolling_horizon.as_ref())
                    .and_then(|r| r.contact_split.as_ref())
                    .is_none_or(|r| r.1.sent.transport == Some(false))
            );
            assert!(Box::pin(engine.tick_movement()).await);
            while let Ok(WorkerToProxy::Action(a)) = out.try_recv() {
                assert!(!matches!(a.command(), GameplayCommand::MoveTo(_)));
            }
            return;
        }
        "correction" => (),
        _ => panic!("unknown negative case"),
    }
    let current = Box::pin(replay_ground_action(engine, action, true)).await;
    assert_eq!(current.point, next);
    let revision = engine.state.stamp().state.next();
    let time = engine.state.authoritative.position.client_time;
    engine.state.authoritative.position.provenance = MovementProvenance::Server;
    engine.observe_movement_position(
        "player",
        MovementProvenance::Server,
        current,
        Some(time.wrapping_add(1)),
        0,
        revision,
    );
    assert!(
        engine
            .pending_movement
            .as_ref()
            .unwrap()
            .rolling_horizon
            .as_ref()
            .and_then(|r| r.contact_split.as_ref())
            .is_none_or(|r| r.1.sent.server_conflict)
    );
    engine.state.authoritative.position.provenance = MovementProvenance::BotPrediction;
    engine.observe_movement_position(
        "player",
        MovementProvenance::BotPrediction,
        current,
        Some(time.wrapping_add(2)),
        0,
        revision.next(),
    );
    assert!(
        engine
            .pending_movement
            .as_ref()
            .unwrap()
            .rolling_horizon
            .as_ref()
            .and_then(|r| r.contact_split.as_ref())
            .is_none_or(|r| r.1.sent.server_conflict)
    );
    let movement = engine.pending_movement.take().unwrap();
    let risk = engine.ground_route_risk(&movement, wow_navigation::LocomotionMode::Ground);
    assert!(
        Box::pin(engine.advance_movement_step(
            movement,
            MovementStepContext {
                player: current,
                mover: None,
                locomotion: wow_navigation::LocomotionMode::Ground,
                ground_risk: risk,
                step_started_at: Instant::now(),
                distance: current.point.distance(destination.point),
                use_3d_arrival: true
            }
        ))
        .await
    );
    if let Ok(WorkerToProxy::Action(action)) = out.try_recv() {
        assert!(!matches!(action.command(), GameplayCommand::MoveTo(_)));
    }
    eprintln!(
        "CAP SPLIT NEGATIVES actual accepted Server correction then prediction cannot revive owned short receipt/contact dispatch"
    );
    engine.cancel_route_job();
}

#[tokio::test]
#[ignore = "requires captured approach and offline maps"]
async fn diagnostic_q2160_final_approach_actual_lane() {
    let records = fs::read_to_string(std::env::var_os("WOW_Q2160_CURRENT").unwrap())
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .collect::<Vec<_>>();
    let record = |n: u64| records.iter().find(|r| r["sequence"] == n).unwrap();
    let accepted: WorldPosition = serde_json::from_value(record(2547)["from"].clone()).unwrap();
    let point = accepted.point;
    let orientation = accepted.orientation;
    let goal: Vec3 = serde_json::from_value(record(2549)["destination"]["point"].clone()).unwrap();
    let quest = 2160;
    let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
    let controller = wow_navigation::MovementController::new_with_mmaps_and_vmaps(
        wow_navigation::TerrainSampler::new(root.join("maps")).unwrap(),
        root.join("mmaps"),
        root.join("vmaps"),
    )
    .unwrap()
    .with_maximum_step(0.7);
    let origin = WorldPosition {
        map: 0,
        point,
        orientation,
    };
    let destination = WorldPosition {
        point: goal,
        orientation: 0.,
        ..origin
    };
    let (mut engine, mut out) = combat_engine();
    engine.movement_controller = Some(controller.clone());
    engine = engine.with_travel_data_source(&root.join("dbc"));
    engine.runtime_tuning.movement.path_straightness = 0.7;
    let replay_logger = std::env::var_os("WOW_ENTRANCE_REPLAY_DIAGNOSTICS").map(|dir| {
        let path =
            std::path::PathBuf::from(dir).join(format!("coldridge-actual-static-{quest}.jsonl"));
        DiagnosticLogger::new(
            "coldridge-actual-static",
            [(DiagnosticStream::Navigation, LaneId(1), path)],
        )
    });
    if let Some(logger) = &replay_logger {
        engine = engine.with_diagnostics(logger.clone());
    }
    let state = &mut engine.state.authoritative;
    state.position.player = Some(origin);
    state.position.provenance = MovementProvenance::Server;
    state.position.client_time = 100;
    state.position.run_speed_yards_per_second = Some(7.);
    state.transport.attached = Some(false);
    state.group.lifecycle = wow_state::group::GroupLifecycle::Solo;
    state.entities.0.retain(|id, _| *id == EntityId(1));
    state.entities.0.get_mut(&EntityId(1)).unwrap().position = Some(origin);
    state.quests.active.clear();
    state.quests.giver_status.clear();
    state.quests.journal_authoritative = true;
    state.quests.active.insert(
        quest,
        wow_state::quests::QuestProgress {
            complete: true,
            ..Default::default()
        },
    );
    engine.observe_vision_player_pose(origin, 100, true);
    let key = QuestWorkKey::TurnIn { quest };
    let work = engine.set_work(key.clone());
    engine.queue_world_movement(
        destination,
        3.75,
        Some(GameplayCommand::QueryQuestGivers),
        PlanOrigin::SystemPolicy,
        work,
        MovementPurpose::SearchArea,
    );
    let original_budget =
        Duration::from_millis(record(13)["operation_budget_ms"].as_u64().unwrap());
    let elapsed = Duration::from_millis(
        record(2547)["unix_ms"].as_u64().unwrap() - record(1)["unix_ms"].as_u64().unwrap(),
    );
    let m = engine.pending_movement.as_mut().unwrap();
    m.retry.initial_route_budget_admitted = true;
    m.retry.operation_budget = original_budget;
    m.retry.started_at = Instant::now() - elapsed;
    let context = engine
        .ordinary_ground_prefix_context(
            engine.pending_movement.as_ref().unwrap(),
            wow_navigation::LocomotionMode::Ground,
        )
        .unwrap();
    let mut prior = vec![];
    let mut arc = 0.;
    let mut previous: Option<Vec3> = None;
    let m = engine.pending_movement.as_ref().unwrap();
    let trail = engine.ground_history.trail(m, context);
    for r in records.iter().filter(|r| {
        r["sequence"].as_u64().is_some_and(|n| n <= 2545)
            && r["record_type"] == "movement_step_selected"
    }) {
        let a: Vec3 = serde_json::from_value(r["from"].clone()).unwrap();
        let b: Vec3 = serde_json::from_value(r["to"].clone()).unwrap();
        trail.observe(a);
        trail.observe(b);
        if let Some(last) = previous {
            arc += last.distance(a);
        }
        arc += a.distance(b);
        prior.push((b, arc));
        previous = Some(b);
    }
    let original_arc = arc;
    eprintln!(
        "actual anchored captured pose={accepted:?}, original operation budget={original_budget:?} elapsed={elapsed:?}, observed point-only Trail; original full receipt/failed-edge ledger not reconstructed"
    );

    let replay_cap = std::env::var_os("WOW_Q2160_SPLIT_CAPTURE").map(|path| {
        let records = fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
            .collect::<Vec<_>>();
        let r = records.iter().find(|r| r["sequence"] == 116).unwrap();
        (
            serde_json::from_value::<Vec3>(r["from"].clone()).unwrap(),
            r["maximum_step"].as_f64().unwrap() as f32,
        )
    });
    let terminal_cap = std::env::var_os("WOW_Q2160_TERMINAL_CAPTURE").map(|path| {
        let records = fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
            .collect::<Vec<_>>();
        let r = records.iter().find(|r| r["sequence"] == 126).unwrap();
        (
            serde_json::from_value::<Vec3>(r["from"].clone()).unwrap(),
            r["maximum_step"].as_f64().unwrap() as f32,
        )
    });
    let mut controlled_split_dispatch = false;
    let mut controlled_contact_dispatch = false;
    let mut terminal_sent = false;
    let mut terminal_contact = false;
    let mut walked = original_arc;
    let mut steps = 0;
    let mut stops = 0;
    let mut arrived = false;
    let began = Instant::now();
    let mut cadence = tokio::time::interval(MOVEMENT_STEP_INTERVAL);
    cadence.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    while began.elapsed() < Duration::from_secs(80) && steps < 500 {
        cadence.tick().await;
        let Some(m) = engine.pending_movement.as_ref() else {
            break;
        };
        assert_eq!(m.destination, destination);
        assert_eq!(m.requested_goal.point, goal);
        assert_eq!(m.runtime.destination, destination);
        assert_eq!(m.work.key, key);
        assert_eq!(m.acceptable_range, 3.75);
        assert_eq!(m.resume, Some(GameplayCommand::QueryQuestGivers));
        assert_eq!(m.retry.operation_budget, original_budget);
        let mut previous = m.last_step;
        let actual = engine.state.authoritative.position.player.unwrap();
        let pending_split = m
            .rolling_horizon
            .as_ref()
            .and_then(|r| r.contact_split.as_ref())
            .is_some_and(|s| s.1.sent.requested == s.0.short.next);
        let controlled = if pending_split {
            Some((actual.point, if terminal_sent { 0.704 } else { 0.701 }))
        } else {
            terminal_cap
                .filter(|(prior, _)| actual.point == *prior)
                .or_else(|| {
                    replay_cap
                        .filter(|(prior, _)| !controlled_split_dispatch && actual.point == *prior)
                })
        };
        if let Some((_, cap)) = controlled {
            assert!(
                m.horizon_route
                    && m.floor_transition.is_none()
                    && m.last_operational_pose == Some(actual)
            );
            assert!(engine.route_job.is_none() && !m.retry.route_retry_pending());
            assert!(
                !m.retry.exhausted(),
                "usable confirmed route has no exhausted evidence history"
            );
            assert_eq!(
                m.last_player_client_time,
                Some(engine.state.authoritative.position.client_time)
            );
            assert_eq!(m.progress_provenance, MovementProvenance::BotPrediction);
            assert!(
                m.installed_route_evidence
                    .is_some_and(|e| e.matches(&engine.state))
            );
            let mover = engine.state.authoritative.control.mover;
            assert!(mover.is_none());
            let locomotion = wow_navigation::LocomotionMode::from_server_flags(
                false,
                engine.active_movement_flags(),
            );
            assert_eq!(locomotion, wow_navigation::LocomotionMode::Ground);
            let risk = engine.ground_route_risk(m, locomotion);
            let step_started_at = Instant::now();
            let at = step_started_at - Duration::from_secs_f32(cap / 7.);
            assert!(movement_step_due(Some(at), step_started_at));
            let mut movement = engine.pending_movement.take().unwrap();
            movement.last_step = Some(at);
            previous = Some(at);
            assert!(
                Box::pin(engine.advance_movement_step(
                    movement,
                    MovementStepContext {
                        player: actual,
                        mover,
                        locomotion,
                        ground_risk: risk,
                        step_started_at,
                        distance: actual.point.distance(destination.point),
                        use_3d_arrival: true,
                    }
                ))
                .await
            );
            if pending_split {
                controlled_contact_dispatch = true;
            } else {
                controlled_split_dispatch = true;
            }
        } else {
            assert!(Box::pin(engine.tick_movement()).await);
        }
        let Ok(WorkerToProxy::Action(action)) = out.try_recv() else {
            continue;
        };
        let actual = engine.state.authoritative.position.player.unwrap();
        match *action.command() {
            GameplayCommand::FaceDirection { .. } => {
                Box::pin(replay_ground_action(&mut engine, &action, true)).await;
            }
            GameplayCommand::StopMovement => {
                stops += 1;
                settle_test_owned_stop(&mut engine, &action).await;
            }
            GameplayCommand::MoveTo(next) => {
                if controlled.is_some() && !pending_split {
                    let marker = engine
                        .pending_movement
                        .as_ref()
                        .and_then(|m| m.rolling_horizon.as_ref())
                        .and_then(|r| r.contact_split.as_ref())
                        .expect("actual exact capped trap split chosen");
                    assert_eq!(next, marker.0.short.next);
                    assert_eq!(marker.1.sent.action, action.id());
                    terminal_sent = terminal_cap.is_some_and(|(p, _)| p == actual.point);
                }
                if let Some((_, contact_budget)) = controlled
                    && pending_split
                {
                    let s = engine
                        .pending_movement
                        .as_ref()
                        .unwrap()
                        .rolling_horizon
                        .as_ref()
                        .unwrap()
                        .contact_split
                        .as_ref()
                        .unwrap();
                    assert_eq!(s.0.contact, next);
                    assert_eq!(s.1.sent.action, action.id());
                    terminal_contact |= terminal_sent;
                    if terminal_sent && std::env::var_os("WOW_Q2160_SPLIT_NEGATIVES").is_some() {
                        Box::pin(diagnostic_assert_actual_split_negatives(
                            &mut engine,
                            &mut out,
                            &controller,
                            &action,
                            actual,
                            next,
                            contact_budget,
                        ))
                        .await;
                        if let Some(logger) = &replay_logger {
                            logger.flush();
                        }
                        return;
                    }
                }

                assert!(controller.positively_checked_ground_step(actual, next));
                let clearance = controller.geometry_snapshot().unwrap()["static_clearance"].clone();
                if clearance == "separating" {
                    let movement = engine.pending_movement.as_ref().unwrap();
                    assert!(!movement.horizon_route);
                    let e = movement
                        .short_recovery
                        .as_ref()
                        .and_then(|v| v.separation.as_ref())
                        .expect("exact typed separation proof");
                    let context = wow_navigation::GroundPreviewContext {
                        stamp: engine.state.stamp(),
                        character: engine.state.authoritative.session.character_guid.unwrap(),
                    };
                    assert!(e.witness.matches(context, actual, goal));
                } else {
                    assert_eq!(clearance, "clear");
                }
                let m = engine.pending_movement.as_ref().unwrap();
                assert!(
                    engine
                        .ground_route_risk(m, wow_navigation::LocomotionMode::Ground)
                        .allows_step(actual, next)
                );
                let distance = actual.point.distance(next);
                let budget = movement_step_distance(
                    7.,
                    previous,
                    m.last_step.unwrap(),
                    wow_navigation::LocomotionMode::Ground,
                );
                assert!(distance > 0. && distance <= budget + 0.001);
                walked += distance;
                for &(old, arc) in &prior {
                    assert!(
                        walked - arc < 3. || old.distance(next) >= 0.85,
                        "loop step {steps} {next:?} old {old:?}"
                    );
                }
                if prior.len() >= 2 {
                    let a = prior[prior.len() - 2].0;
                    let b = actual.point;
                    let (dx, dy, ex, ey) = (b.x - a.x, b.y - a.y, next.x - b.x, next.y - b.y);
                    assert!(
                        dx * ex + dy * ey >= -0.65 * dx.hypot(dy) * ex.hypot(ey),
                        "reversal step{steps} {a:?}->{b:?}->{next:?}"
                    );
                }
                prior.push((next, walked));
                steps += 1;
                let current = Box::pin(replay_ground_action(&mut engine, &action, true)).await;
                assert_eq!(current.point, next);
                if steps % 10 == 0 {
                    eprintln!(
                        "ACTUAL STATIC {quest} step{steps} walked{walked} stops{stops} at{next:?} remaining{}",
                        next.distance(goal)
                    );
                }
                if next.distance(goal) <= 3.75 {
                    arrived = true;
                    break;
                }
            }
            ref other => panic!("unexpected static search action {other:?}"),
        }
    }
    eprintln!(
        "focused actual local walked={} steps={steps} stops={stops}",
        walked - original_arc
    );
    engine.cancel_route_job();
    if let Some(logger) = &replay_logger {
        logger.flush();
    }
    let terminal = engine.state.authoritative.position.player.unwrap();
    eprintln!(
        "ACTUAL STATIC {quest} arrival{arrived} steps{steps} walked{walked} stops{stops} terminal{:?} remaining{} wait{:?} elapsed{:?}",
        terminal.point,
        terminal.point.distance(goal),
        engine.last_wait_reason,
        began.elapsed()
    );
    if terminal_cap.is_some() {
        assert!(terminal_contact);
        assert!(std::env::var_os("WOW_Q2160_SPLIT_NEGATIVES").is_none());
    }
    if replay_cap.is_some() {
        assert!(controlled_split_dispatch && controlled_contact_dispatch);
    }
    assert!(arrived && terminal.point.distance(goal) <= 3.75);
}
