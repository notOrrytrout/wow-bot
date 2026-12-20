//! Authored, ground-checked transport route data.

use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, path::Path};
use wow_domain::WorldPosition;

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

impl ValidatedTransportRoutes {
    /// Return the shortest authored map-to-map leg sequence. Map changes are
    /// edges only when a validated authored leg connects their grounded stops.
    pub fn route_for_maps(
        &self,
        from_map: u32,
        to_map: u32,
    ) -> Option<Vec<(u32, AuthoredTransportLeg)>> {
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

    /// Estimate a short maintenance detour through at most two validated
    /// transport legs. The walking cost is a straight-line lower bound;
    /// the movement controller still validates actual ground paths.
    pub fn short_detour_cost(
        &self,
        start: WorldPosition,
        destination: WorldPosition,
        walking_budget: f32,
    ) -> Option<(usize, f32)> {
        let legs = self.route_for_maps(start.map, destination.map)?;
        if legs.len() > 2 || !walking_budget.is_finite() || walking_budget < 0. {
            return None;
        }
        let mut previous = start;
        let mut walking = 0.;
        for (_, leg) in &legs {
            walking += wow_domain::distance::Yards::between(previous.point, leg.boarding.point)?.0;
            previous = leg.exit;
        }
        walking += wow_domain::distance::Yards::between(previous.point, destination.point)?.0;
        (walking <= walking_budget).then_some((legs.len(), walking))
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

    /// Identify a unique authored destination floor for a passenger already
    /// attached to this transport. Never infer a platform or boarding action.
    pub fn same_map_exit(
        &self,
        transport_entry: u32,
        destination: WorldPosition,
    ) -> Option<&AuthoredTransportLeg> {
        const FLOOR_TOLERANCE: f32 = 3.;
        const EXIT_HORIZON: f32 = 25.;
        let mut candidates = self
            .legs_for_maps(destination.map, destination.map)
            .filter_map(|(entry, leg)| {
                (entry == transport_entry
                    && (leg.boarding.point.z - leg.exit.point.z).abs() > FLOOR_TOLERANCE
                    && (destination.point.z - leg.exit.point.z).abs() <= FLOOR_TOLERANCE
                    && wow_domain::distance::Yards::between(destination.point, leg.exit.point)
                        .is_some_and(|distance| distance.0 <= EXIT_HORIZON))
                .then_some(leg)
            });
        let selected = candidates.next()?;
        candidates
            .all(|other| other.exit == selected.exit)
            .then_some(selected)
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
            (8, 1, 2, p(5., 0.), p(5., 25.)),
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
        assert!(routes.same_map_exit(7, p(28., 25.)).is_none());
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
}
