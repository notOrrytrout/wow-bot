//! Authored, ground-checked transport route data.

use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, path::Path};
use wow_domain::{WorldPosition, distance::Yards};

const FLOOR_TOLERANCE: f32 = 3.;
const LOCAL_BOARDING_HORIZON: f32 = 25.;
const LOCAL_EXIT_HORIZON: f32 = 100.;
const MIN_RIDE_SAVINGS: f32 = 25.;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransportRouteCatalog {
    pub schema_version: u32,
    #[serde(default)]
    pub transports: Vec<AuthoredTransport>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthoredTransport {
    pub entry: u32,
    pub name: String,
    pub legs: Vec<AuthoredTransportLeg>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthoredTransportLeg {
    pub from_stop: u32,
    pub to_stop: u32,
    pub boarding: WorldPosition,
    pub exit: WorldPosition,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ValidatedTransportRoutes {
    legs: BTreeMap<(u32, u32, u32), AuthoredTransportLeg>,
}

impl TransportRouteCatalog {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref();
        let body = fs::read_to_string(path).map_err(|error| {
            format!(
                "failed to read transport routes {}: {error}",
                path.display()
            )
        })?;
        let catalog: Self = serde_json::from_str(&body).map_err(|error| {
            format!(
                "failed to parse transport routes {}: {error}",
                path.display()
            )
        })?;
        catalog.validate_shape()?;
        Ok(catalog)
    }

    pub fn validate_shape(&self) -> Result<(), String> {
        if self.schema_version != 1 {
            return Err(format!(
                "unsupported transport route schema version {}",
                self.schema_version
            ));
        }
        let mut entries = std::collections::BTreeSet::new();
        for transport in &self.transports {
            if transport.entry == 0 || !entries.insert(transport.entry) {
                return Err(format!(
                    "transport entry {} is zero or duplicated",
                    transport.entry
                ));
            }
            if transport.name.trim().is_empty() {
                return Err(format!("transport {} has an empty name", transport.entry));
            }
            let mut pairs = std::collections::BTreeSet::new();
            for leg in &transport.legs {
                if leg.from_stop == leg.to_stop || !pairs.insert((leg.from_stop, leg.to_stop)) {
                    return Err(format!(
                        "transport {} has a same-stop or duplicate leg {} -> {}",
                        transport.entry, leg.from_stop, leg.to_stop
                    ));
                }
                for (label, point) in [("boarding", leg.boarding), ("exit", leg.exit)] {
                    if !point.point.is_finite() || !point.orientation.is_finite() {
                        return Err(format!(
                            "transport {} leg {} -> {} has non-finite {label} coordinates",
                            transport.entry, leg.from_stop, leg.to_stop
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// Keep only legs whose two authored points pass the movement controller's
    /// MMAP projection and ground-surface checks. Invalid legs fail closed.
    pub fn validate_navigation(
        &self,
        movement: &crate::MovementController,
    ) -> (ValidatedTransportRoutes, Vec<String>) {
        let mut routes = ValidatedTransportRoutes::default();
        let mut rejected = Vec::new();
        if let Err(error) = self.validate_shape() {
            return (routes, vec![error]);
        }
        for transport in &self.transports {
            for leg in &transport.legs {
                let prefix = format!(
                    "transport {} leg {} -> {}",
                    transport.entry, leg.from_stop, leg.to_stop
                );
                let result = movement
                    .validate_grounded_waypoint(leg.boarding)
                    .map_err(|error| format!("{prefix} boarding point failed: {error:?}"))
                    .and_then(|()| {
                        movement
                            .validate_grounded_waypoint(leg.exit)
                            .map_err(|error| format!("{prefix} exit point failed: {error:?}"))
                    });
                match result {
                    Ok(()) => {
                        routes
                            .legs
                            .insert((transport.entry, leg.from_stop, leg.to_stop), leg.clone());
                    }
                    Err(reason) => rejected.push(reason),
                }
            }
        }
        (routes, rejected)
    }
}

type TransportRoute = Vec<(u32, AuthoredTransportLeg)>;

impl ValidatedTransportRoutes {
    /// Return the shortest authored map-to-map leg sequence. Map changes are
    /// edges only when a validated authored leg connects their grounded stops.
    pub fn route_for_maps(&self, from_map: u32, to_map: u32) -> Option<TransportRoute> {
        use std::collections::{BTreeMap, VecDeque};
        if from_map == to_map {
            return Some(Vec::new());
        }
        let mut queue = VecDeque::from([from_map]);
        let mut previous: BTreeMap<u32, (u32, u32, AuthoredTransportLeg)> = BTreeMap::new();
        let mut seen = std::collections::BTreeSet::from([from_map]);
        while let Some(map) = queue.pop_front() {
            for ((entry, _, _), leg) in &self.legs {
                if leg.boarding.map != map || !seen.insert(leg.exit.map) {
                    continue;
                }
                previous.insert(leg.exit.map, (map, *entry, leg.clone()));
                if leg.exit.map == to_map {
                    let mut path = Vec::new();
                    let mut cursor = to_map;
                    while cursor != from_map {
                        let (prior, transport, route_leg) = previous.get(&cursor)?.clone();
                        path.push((transport, route_leg));
                        cursor = prior;
                    }
                    path.reverse();
                    return Some(path);
                }
                queue.push_back(leg.exit.map);
            }
        }
        None
    }

    /// Choose a validated map-to-map route using walking-distance lower bounds.
    /// Keep the existing shortest-hop reachability bound so replanning after
    /// arrival on each intermediate map always decreases remaining hops.
    pub fn route_for_positions(
        &self,
        start: WorldPosition,
        destination: WorldPosition,
    ) -> Option<TransportRoute> {
        self.position_route(start, destination, usize::MAX)
            .map(|(legs, _)| legs)
    }

    /// Estimate a short maintenance detour through at most two validated
    /// transport legs. The walking cost is a straight-line lower bound;
    /// the movement controller still validates actual ground paths.
    pub fn short_detour_cost(
        &self,
        start: WorldPosition,
        destination: WorldPosition,
        walking_budget: f32,
    ) -> Option<(usize, f32)> {
        if !walking_budget.is_finite() || walking_budget < 0. {
            return None;
        }
        let (legs, walking) = self.position_route(start, destination, 2)?;
        (walking <= walking_budget).then_some((legs.len(), walking))
    }

    fn position_route(
        &self,
        start: WorldPosition,
        destination: WorldPosition,
        max_legs: usize,
    ) -> Option<(TransportRoute, f32)> {
        let distance = |from: WorldPosition, to: WorldPosition| {
            if from.map != to.map {
                return None;
            }
            Yards::between(from.point, to.point).map(|d| d.0)
        };
        if start.map == destination.map {
            return Some((Vec::new(), distance(start, destination)?));
        }
        let shortest = self.route_for_maps(start.map, destination.map)?.len();
        if shortest > max_legs {
            return None;
        }
        // At each hop retain only the cheapest prefix ending at a particular
        // authored exit. Future walking cost depends on that exit, not the
        // preceding departure. This bounds state by the number of authored
        // legs rather than enumerating combinations or guessing transfers.
        let edges: Vec<_> = self
            .legs
            .iter()
            .filter(|(_, leg)| leg.boarding.map != leg.exit.map)
            .collect();
        let mut previous = vec![(start, Vec::<usize>::new(), 0.0)];
        let mut best: Option<(Vec<usize>, f32)> = None;
        for _ in 0..shortest {
            let mut next = Vec::new();
            for (index, (_, leg)) in edges.iter().enumerate() {
                let Some((_, path, walking)) = previous
                    .iter()
                    .filter_map(|(exit, path, prior)| {
                        let walking = prior + distance(*exit, leg.boarding)?;
                        walking.is_finite().then_some((exit, path, walking))
                    })
                    .min_by(|a, b| a.2.total_cmp(&b.2))
                else {
                    continue;
                };
                let mut path = path.clone();
                path.push(index);
                if let Some(finish) = distance(leg.exit, destination) {
                    let total = walking + finish;
                    if total.is_finite() && best.as_ref().is_none_or(|(_, known)| total < *known) {
                        best = Some((path, total));
                    }
                } else {
                    next.push((leg.exit, path, walking));
                }
            }
            if next.is_empty() {
                break;
            }
            previous = next;
        }
        let (indices, walking) = best?;
        Some((
            indices
                .into_iter()
                .map(|index| {
                    let ((entry, _, _), leg) = edges[index];
                    (*entry, leg.clone())
                })
                .collect(),
            walking,
        ))
    }

    pub fn legs_for_maps(
        &self,
        from_map: u32,
        to_map: u32,
    ) -> impl Iterator<Item = (u32, &AuthoredTransportLeg)> {
        self.legs.iter().filter_map(move |((entry, _, _), leg)| {
            (leg.boarding.map == from_map && leg.exit.map == to_map).then_some((*entry, leg))
        })
    }

    /// Select a local, authored same-map leg before boarding. A vertical
    /// transfer must link the player's floor to the goal floor; a horizontal
    /// trip must have a substantial walking-distance benefit. Both must start
    /// near a grounded boarding point. Do not guess between ambiguous legs.
    pub fn same_map_leg(
        &self,
        start: WorldPosition,
        destination: WorldPosition,
    ) -> Option<(u32, &AuthoredTransportLeg)> {
        if start.map != destination.map {
            return None;
        }
        let direct = ground_distance(start, destination)?;
        let mut candidates =
            self.legs_for_maps(start.map, destination.map)
                .filter_map(|(entry, leg)| {
                    let approach = ground_distance(start, leg.boarding)?;
                    let finish = ground_distance(leg.exit, destination)?;
                    let walking = approach + finish;
                    let local = same_floor(start, leg.boarding)
                        && same_floor(destination, leg.exit)
                        && approach <= LOCAL_BOARDING_HORIZON
                        && finish <= LOCAL_EXIT_HORIZON;
                    let useful = if is_vertical_transfer(leg) {
                        !same_floor(start, destination)
                    } else {
                        direct - walking >= MIN_RIDE_SAVINGS && walking <= direct * 0.75
                    };
                    (local && useful).then_some((entry, leg))
                });
        let selected = candidates.next()?;
        candidates.next().is_none().then_some(selected)
    }

    /// Identify the unique destination on the observed passenger's transport.
    /// A cross-map arrival can have a final goal far beyond the dock, while
    /// a same-map arrival must match a local destination floor or dock.
    /// Multiple legs converging on the exact same exit are equivalent.
    pub fn passenger_exit(
        &self,
        transport_entry: u32,
        destination: WorldPosition,
    ) -> Option<&AuthoredTransportLeg> {
        if !destination.point.is_finite() {
            return None;
        }
        let mut candidates = self.legs.iter().filter_map(|((entry, _, _), leg)| {
            (*entry == transport_entry && exit_matches_goal(leg, destination)).then_some(leg)
        });
        unique_exit(&mut candidates)
    }

    /// Same-map-only passenger lookup, retained for callers that already
    /// know the journey is local.
    pub fn same_map_exit(
        &self,
        transport_entry: u32,
        destination: WorldPosition,
    ) -> Option<&AuthoredTransportLeg> {
        let mut candidates = self
            .legs_for_maps(destination.map, destination.map)
            .filter_map(|(entry, leg)| {
                (entry == transport_entry && exit_matches_goal(leg, destination)).then_some(leg)
            });
        unique_exit(&mut candidates)
    }

    pub fn leg_for_maps(
        &self,
        transport_entry: u32,
        from_map: u32,
        to_map: u32,
    ) -> Option<&AuthoredTransportLeg> {
        self.legs.iter().find_map(|((entry, _, _), leg)| {
            (*entry == transport_entry && leg.boarding.map == from_map && leg.exit.map == to_map)
                .then_some(leg)
        })
    }

    pub fn leg(
        &self,
        transport_entry: u32,
        from_stop: u32,
        to_stop: u32,
    ) -> Option<&AuthoredTransportLeg> {
        self.legs.get(&(transport_entry, from_stop, to_stop))
    }

    pub fn is_empty(&self) -> bool {
        self.legs.is_empty()
    }

    pub fn len(&self) -> usize {
        self.legs.len()
    }
}

fn ground_distance(a: WorldPosition, b: WorldPosition) -> Option<f32> {
    (a.map == b.map)
        .then(|| Yards::between(a.point, b.point))
        .flatten()
        .map(|distance| distance.0)
}

fn same_floor(a: WorldPosition, b: WorldPosition) -> bool {
    a.map == b.map
        && a.point.is_finite()
        && b.point.is_finite()
        && (a.point.z - b.point.z).abs() <= FLOOR_TOLERANCE
}

fn is_vertical_transfer(leg: &AuthoredTransportLeg) -> bool {
    let horizontal =
        (leg.boarding.point.x - leg.exit.point.x).hypot(leg.boarding.point.y - leg.exit.point.y);
    leg.boarding.map == leg.exit.map
        && horizontal <= LOCAL_BOARDING_HORIZON
        && !same_floor(leg.boarding, leg.exit)
}

fn exit_matches_goal(leg: &AuthoredTransportLeg, destination: WorldPosition) -> bool {
    leg.exit.map == destination.map
        && destination.point.is_finite()
        && (leg.boarding.map != leg.exit.map
            || (same_floor(leg.exit, destination)
                && ground_distance(leg.exit, destination)
                    .is_some_and(|distance| distance <= LOCAL_EXIT_HORIZON)))
}

fn unique_exit<'a>(
    candidates: &mut impl Iterator<Item = &'a AuthoredTransportLeg>,
) -> Option<&'a AuthoredTransportLeg> {
    let selected = candidates.next()?;
    candidates
        .all(|other| other.exit == selected.exit)
        .then_some(selected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::Vec3;

    fn position(map: u32, x: f32) -> WorldPosition {
        WorldPosition {
            map,
            point: Vec3::new(x, 0., 0.),
            orientation: 0.,
        }
    }

    fn add_leg(
        routes: &mut ValidatedTransportRoutes,
        entry: u32,
        from: WorldPosition,
        to: WorldPosition,
    ) {
        routes.legs.insert(
            (entry, from.map, to.map),
            AuthoredTransportLeg {
                from_stop: from.map,
                to_stop: to.map,
                boarding: from,
                exit: to,
            },
        );
    }

    #[test]
    fn same_map_passenger_requires_a_unique_nearby_authored_exit_on_the_destination_floor() {
        let p = |x, z| WorldPosition {
            point: Vec3::new(x, 0., z),
            ..position(1, x)
        };
        let mut routes = ValidatedTransportRoutes::default();
        for (entry, from, to, boarding, exit) in [
            (7, 1, 2, p(0., 0.), p(0., 25.)),
            (7, 2, 1, p(0., 25.), p(0., 0.)),
        ] {
            routes.legs.insert(
                (entry, from, to),
                AuthoredTransportLeg {
                    from_stop: from,
                    to_stop: to,
                    boarding,
                    exit,
                },
            );
        }
        let leg = routes.same_map_exit(7, p(12., 25.)).unwrap();
        assert_eq!(leg.to_stop, 2);
        assert!(routes.same_map_exit(7, p(12., 18.)).is_none());
        assert_eq!(routes.same_map_exit(7, p(60., 25.)).unwrap().to_stop, 2);
        assert!(routes.same_map_exit(7, p(101., 25.)).is_none());
        let (entry, leg) = routes.same_map_leg(p(0., 0.), p(60., 25.)).unwrap();
        assert_eq!((entry, leg.to_stop), (7, 2));
        assert!(routes.same_map_exit(99, p(12., 25.)).is_none());
        routes.legs.insert(
            (7, 3, 4),
            AuthoredTransportLeg {
                from_stop: 3,
                to_stop: 4,
                boarding: p(9., 1.),
                exit: p(9., 25.),
            },
        );
        assert!(routes.same_map_exit(7, p(12., 25.)).is_none());
        assert!(routes.same_map_leg(p(0., 0.), p(60., 25.)).is_none());
    }

    #[test]
    fn same_map_boat_requires_a_local_approach_and_material_savings() {
        let mut routes = ValidatedTransportRoutes::default();
        add_leg(&mut routes, 7, position(1, 0.), position(1, 600.));
        let (entry, leg) = routes
            .same_map_leg(position(1, -5.), position(1, 650.))
            .unwrap();
        assert_eq!(entry, 7);
        assert_eq!(leg.exit, position(1, 600.));
        assert_eq!(routes.passenger_exit(7, position(1, 650.)), Some(leg));
        assert!(
            routes
                .same_map_leg(position(1, -26.), position(1, 650.))
                .is_none()
        );
        assert!(
            routes
                .same_map_leg(position(1, -5.), position(1, 701.))
                .is_none()
        );
        assert!(
            routes
                .same_map_leg(position(1, 0.), position(1, 3.))
                .is_none()
        );
        assert!(
            routes
                .same_map_leg(position(1, 0.), position(2, 600.))
                .is_none()
        );
    }

    #[test]
    fn cross_map_passenger_can_find_unique_dock_with_distant_final_goal() {
        let mut routes = ValidatedTransportRoutes::default();
        add_leg(&mut routes, 7, position(1, 0.), position(2, 600.));
        let leg = routes.passenger_exit(7, position(2, 5_000.)).unwrap();
        assert_eq!(leg.exit, position(2, 600.));
        assert!(routes.passenger_exit(8, position(2, 5_000.)).is_none());
        assert!(routes.same_map_exit(7, position(2, 5_000.)).is_none());
        add_leg(&mut routes, 7, position(3, 0.), position(2, 700.));
        assert!(routes.passenger_exit(7, position(2, 5_000.)).is_none());
    }

    #[test]
    fn validated_routes_find_bounded_cross_map_trainer_paths() {
        let mut routes = ValidatedTransportRoutes::default();
        add_leg(&mut routes, 10, position(1, 5.), position(2, 10.));
        add_leg(&mut routes, 20, position(2, 14.), position(3, 100.));
        add_leg(&mut routes, 30, position(3, 102.), position(4, 200.));
        let start = position(1, 0.);
        let trainer = position(3, 104.);
        let route = routes.route_for_maps(1, 3).expect("two-leg route");
        assert_eq!(
            route.iter().map(|(entry, _)| *entry).collect::<Vec<_>>(),
            [10, 20]
        );
        assert_eq!(
            routes.short_detour_cost(start, trainer, 30.),
            Some((2, 13.))
        );
        assert_eq!(routes.short_detour_cost(start, trainer, 12.), None);
        assert_eq!(
            routes.short_detour_cost(start, position(4, 201.), 30.),
            None
        );
        assert_eq!(routes.short_detour_cost(trainer, start, 30.), None);
    }
    #[test]
    fn alternate_departures_and_transfers_are_ranked_by_walking_cost() {
        let mut routes = ValidatedTransportRoutes::default();
        add_leg(&mut routes, 1, position(1, 500.), position(2, 500.));
        add_leg(&mut routes, 2, position(1, 4.), position(2, 10.));
        add_leg(&mut routes, 3, position(2, 600.), position(3, 200.));
        add_leg(&mut routes, 4, position(2, 12.), position(3, 100.));
        let start = position(1, 0.);
        let goal = position(3, 103.);
        assert_eq!(routes.short_detour_cost(start, goal, 9.), Some((2, 9.)));
        assert_eq!(routes.short_detour_cost(start, goal, 8.), None);
        let route = routes.route_for_positions(start, goal).unwrap();
        assert_eq!(
            route.iter().map(|(entry, _)| *entry).collect::<Vec<_>>(),
            [2, 4]
        );
        assert_eq!(routes.short_detour_cost(goal, start, 999.), None);
        // A direct cross-map edge preserves monotonic hop reduction when
        // replanning after a transfer, even if a multi-leg lower bound is smaller.
        add_leg(&mut routes, 5, position(1, 600.), position(3, 100.));
        assert_eq!(routes.short_detour_cost(start, goal, 9.), None);
        assert_eq!(routes.route_for_positions(start, goal).unwrap()[0].0, 5);
    }
}
