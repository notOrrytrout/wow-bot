use super::*;
use wow_navigation::{LocomotionMode, MovementController, TerrainSampler};
pub fn run(m: &ArgMatches, op: &str) -> Result<()> {
    let input = read_json(Path::new(need(m, "input")?))?;
    if matches!(op, "compare" | "verify") {
        let candidate = read_json(Path::new(need(m, "candidate")?))?;
        if op == "verify" && input != candidate {
            bail!("assertion_failed")
        }
        return emit(
            m,
            &json!({"equal":input==candidate,"baseline":input,"candidate":candidate}),
        );
    }
    let root = PathBuf::from(need(m, "data-root")?);
    let start = serde_json::from_value::<wow_domain::WorldPosition>(input["from"].clone())?;
    let end = serde_json::from_value::<wow_domain::WorldPosition>(input["destination"].clone())?;
    anyhow::ensure!(
        start.map == end.map && input["locomotion"] == "Ground",
        "requires same-map ground rejection"
    );
    let terrain = TerrainSampler::new(root.join("maps")).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let ctl = MovementController::new_with_mmaps(terrain, root.join("mmaps"))
        .map_err(|e| anyhow::anyhow!("{e:?}"))?
        .with_maximum_step(serde_json::from_value(input["maximum_step"].clone())?);
    let step = ctl.next_step_with_3d_arrival(
        start,
        end.point,
        serde_json::from_value(input["acceptable_range"].clone())?,
        LocomotionMode::Ground,
        serde_json::from_value(input["use_3d_arrival"].clone())?,
    );
    emit(
        m,
        &json!({"mode":"fresh_ground_plan","error":step.as_ref().err().map(|e|format!("{e:?}")),"next":step.ok().flatten().map(|s|s.next),"route":ctl.route_snapshot(),"geometry":ctl.geometry_snapshot()}),
    )
}

#[derive(serde::Serialize)]
struct Segment<'a> {
    run_id: &'a str,
    movement_id: u64,
    points: Vec<wow_domain::Vec3>,
}

fn selected_segments(rows: &[Value]) -> (usize, Vec<Segment<'_>>) {
    fn position(v: &Value) -> Option<wow_domain::Vec3> {
        serde_json::from_value::<wow_domain::Vec3>(v.clone())
            .ok()
            .filter(|point| point.is_finite())
    }

    let mut segments: Vec<Segment<'_>> = Vec::new();
    let mut selected_steps = 0;
    for row in rows {
        if row["record_type"] != "movement_step_selected" {
            continue;
        }
        let (Some(run_id), Some(movement_id), Some(to)) = (
            row["run_id"].as_str(),
            row["movement_id"].as_u64(),
            position(&row["to"]),
        ) else {
            continue;
        };
        if let Some(last) = segments.last_mut()
            && last.run_id == run_id
            && last.movement_id == movement_id
        {
            last.points.push(to);
        } else {
            let mut points = Vec::new();
            if let Some(from) = position(&row["from"]) {
                points.push(from);
            }
            points.push(to);
            segments.push(Segment {
                run_id,
                movement_id,
                points,
            });
        }
        selected_steps += 1;
    }
    (selected_steps, segments)
}

pub fn export(m: &ArgMatches, rows: &[Value]) -> Result<()> {
    let (selected_steps, segments) = selected_segments(rows);
    anyhow::ensure!(selected_steps > 0, "insufficient selected steps");
    let bytes = match val(m, "format").unwrap_or("json") {
        "svg" => svg(&segments).into_bytes(),
        "geojson" => serde_json::to_vec(&geojson(&segments))?,
        "json" => serde_json::to_vec(
            &json!({"format_version":1,"space":"game_yards","segments":segments}),
        )?,
        _ => bail!("invalid format"),
    };
    save(Path::new(need(m, "output")?), &bytes)?;
    emit(
        m,
        &json!({"selected_steps":selected_steps,"segments":segments.len()}),
    )
}

fn geojson(segments: &[Segment<'_>]) -> Value {
    let features = segments
        .iter()
        .map(|segment| {
            let coords = segment
                .points
                .iter()
                .map(|point| [point.x, point.y, point.z])
                .collect::<Vec<_>>();
            let geometry = if coords.len() == 1 {
                json!({"type":"Point","coordinates":coords[0]})
            } else {
                json!({"type":"LineString","coordinates":coords})
            };
            json!({"type":"Feature","geometry":geometry,"properties":{
                "run_id":segment.run_id,"movement_id":segment.movement_id,
            }})
        })
        .collect::<Vec<_>>();
    json!({"type":"FeatureCollection","space":"game_yards","features":features})
}

fn svg(segments: &[Segment<'_>]) -> String {
    // Two finite f32 positions can be farther apart than f32::MAX.
    let all = || segments.iter().flat_map(|segment| &segment.points);
    let min = all().map(|p| f64::from(p.x)).fold(f64::INFINITY, f64::min);
    let max = all()
        .map(|p| f64::from(p.y))
        .fold(f64::NEG_INFINITY, f64::max);
    let width = all().map(|p| f64::from(p.x) - min).fold(0., f64::max) + 2.;
    let height = all().map(|p| max - f64::from(p.y)).fold(0., f64::max) + 2.;
    let coord = |point: &wow_domain::Vec3| {
        (
            1. + (f64::from(point.x) - min),
            1. + (max - f64::from(point.y)),
        )
    };
    let mut shapes = String::new();
    use std::fmt::Write;
    for segment in segments {
        if let [point] = segment.points.as_slice() {
            let (x, y) = coord(point);
            let _ = write!(
                shapes,
                r#"<circle cx="{x}" cy="{y}" r="0.17" fill="teal"/>"#
            );
            continue;
        }
        let path = segment
            .points
            .iter()
            .map(|p| {
                let (x, y) = coord(p);
                format!("{x},{y}")
            })
            .collect::<Vec<_>>()
            .join(" ");
        let _ = write!(
            shapes,
            r#"<polyline fill="none" stroke="teal" stroke-width="0.16" points="{path}"/>"#
        );
    }
    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width} {height}"><title>Selected steps in game coordinates</title>{shapes}</svg>"#
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn svg_view_box_stays_finite_for_large_finite_coordinates() {
        let points = [
            wow_domain::Vec3::new(f32::MIN, f32::MAX, 0.0),
            wow_domain::Vec3::new(f32::MAX, f32::MIN, 0.0),
        ];
        let result = super::svg(&[super::Segment {
            run_id: "test",
            movement_id: 1,
            points: points.to_vec(),
        }]);
        assert!(result.contains(r#"points="1,1 "#));
        assert!(!result.contains("inf"));
    }
}
