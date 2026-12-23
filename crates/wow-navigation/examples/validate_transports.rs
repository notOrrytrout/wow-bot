//! Offline report: reuse the same ground validation as the worker, then
//! compare the accepted authored legs with the independent topology manifest.
use serde::Deserialize;
use std::{collections::BTreeSet, error::Error, fs, path::PathBuf};
use wow_navigation::{
    MovementController, TerrainSampler,
    transports::{TransportRouteCatalog, ValidatedTransportRoutes},
};

#[derive(Deserialize)]
struct TopologyManifest {
    schema_version: u32,
    transports: Vec<TopologyTransport>,
}

#[derive(Deserialize)]
struct TopologyTransport {
    entry: u32,
    name: String,
    legs: Vec<TopologyLeg>,
}

#[derive(Deserialize)]
struct TopologyLeg {
    from_stop: u32,
    to_stop: u32,
    from_map: u32,
    to_map: u32,
}

fn report_coverage(
    topology: &TopologyManifest,
    catalog: &TransportRouteCatalog,
    routes: &ValidatedTransportRoutes,
) -> bool {
    let mut validated = 0;
    let mut total = 0;
    let mut topology_keys = BTreeSet::new();
    let mut consistent = true;
    for transport in &topology.transports {
        for leg in &transport.legs {
            total += 1;
            let prefix = format!(
                "{} {}: {} -> {}",
                transport.entry, transport.name, leg.from_stop, leg.to_stop
            );
            if !topology_keys.insert((transport.entry, leg.from_stop, leg.to_stop)) {
                eprintln!("Invalid topology: duplicate {prefix}");
                consistent = false;
                continue;
            }
            if let Some(authored) = routes.leg(transport.entry, leg.from_stop, leg.to_stop) {
                if authored.boarding.map == leg.from_map && authored.exit.map == leg.to_map {
                    validated += 1;
                } else {
                    eprintln!("Map discrepancy: {prefix}");
                    consistent = false;
                }
            } else {
                println!("Missing validated ground points: {prefix}");
            }
        }
    }

    println!(
        "Topology coverage: {validated}/{total} legs across {} entries",
        topology.transports.len()
    );
    for transport in &catalog.transports {
        for leg in &transport.legs {
            if !topology_keys.contains(&(transport.entry, leg.from_stop, leg.to_stop)) {
                // Static elevators may not appear in moving transport topology.
                // A validated authored entry is not invalid merely because it
                // is outside that manifest.
                println!(
                    "Authored outside topology: {} {}: {} -> {}",
                    transport.entry, transport.name, leg.from_stop, leg.to_stop
                );
            }
        }
    }
    consistent
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let [catalog, maps, mmaps, topology] = args.as_slice() else {
        return Err(
            "usage: validate_transports <authored.json> <maps-dir> <mmaps-dir> <topology.json>"
                .into(),
        );
    };
    let catalog = TransportRouteCatalog::load(catalog)?;
    let terrain = TerrainSampler::new(maps).map_err(|error| format!("maps: {error:?}"))?;
    let controller = MovementController::new_with_mmaps(terrain, mmaps)
        .map_err(|error| format!("mmaps: {error:?}"))?;
    let (routes, rejected) = catalog.validate_navigation(&controller);
    let authored_count: usize = catalog.transports.iter().map(|t| t.legs.len()).sum();
    println!(
        "Authored ground-validated legs: {}/{authored_count}",
        routes.len()
    );
    for reason in &rejected {
        eprintln!("Rejected: {reason}");
    }
    let topology: TopologyManifest = serde_json::from_slice(&fs::read(topology)?)?;
    if topology.schema_version != 1 {
        return Err(format!(
            "unsupported topology schema version {}",
            topology.schema_version
        )
        .into());
    }
    let consistent = report_coverage(&topology, &catalog, &routes);

    // Missing coverage is informational; rejected authored legs or incorrect
    // map correspondences fail the check so the report can be used in CI.
    if !rejected.is_empty() || !consistent {
        return Err("transport catalog validation found inconsistencies".into());
    }
    Ok(())
}
