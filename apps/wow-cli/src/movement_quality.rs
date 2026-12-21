//! Derived from selected steps. These are plans, not server observations.
use serde_json::{Value, json};

fn delta(row: &Value, k: &str) -> Option<f64> {
    Some(row["to"][k].as_f64()? - row["from"][k].as_f64()?)
}
fn horizontal_distance(row: &Value) -> Option<f64> {
    Some(delta(row, "x")?.hypot(delta(row, "y")?))
}

fn heading(row: &Value) -> Option<f64> {
    let (x, y) = (delta(row, "x")?, delta(row, "y")?);
    (x != 0. || y != 0.).then(|| y.atan2(x).to_degrees())
}

pub(crate) fn report(rows: &[Value], op: &str) -> Value {
    if rows.is_empty() {
        return Value::Null;
    }
    let mut stops = 0;
    let mut previous: Option<&Value> = None;
    let mut details = Vec::new();
    let (mut selected, mut installs, mut arrivals, mut stalls, mut changes) = (0, 0, 0, 0, 0);
    let mut peak_z: Option<f64> = None;
    let mut peak_turn: Option<f64> = None;
    let mut longest_gap: Option<u64> = None;
    for row in rows {
        let kind = row["record_type"].as_str().unwrap_or_default();
        let id = &row["movement_id"];
        let base = || json!({"type":kind,"movement_id":id,"unix_ms":row["unix_ms"],"sequence":row["sequence"]});
        if op == "interruptions" {
            let mut item = base();
            item["reason"] = json!(row["reason"].as_str());
            details.push(item);
            continue;
        }
        match kind {
            "movement_turn_selected" if op == "turns" => {
                let mut item = base();
                item["requested_orientation_rad"] = row["orientation"].clone();
                details.push(item);
            }
            "movement_route_installed" => {
                installs += 1;
                if op == "transitions" {
                    let mut item = base();
                    item["point_count"] = json!(row["point_count"].as_u64());
                    item["planning_ms"] = json!(row["planning_ms"].as_u64());
                    details.push(item);
                }
            }
            "movement_stop_requested" => stops += 1,
            "movement_arrived" => arrivals += 1,
            "movement_progress_stalled" => stalls += 1,
            "movement_step_selected" | "movement_step_rejected" => {
                let dz = delta(row, "z");
                if op == "terrain" {
                    let mut item = base();
                    item["start_z"] = row["from"]["z"].clone();
                    item["route_z"] = row["route_z"].clone();
                    item["contact_z"] = row["contact_z"].clone();
                    item["requested_z"] = row["to"]["z"].clone();
                    item["delta_z_yards"] = json!(dz);
                    item["assessment"] = json!(row["geometry"]["assessment"].as_str());
                    item["reason"] = json!(row["reason"].as_str());
                    details.push(item);
                }
                if kind == "movement_step_rejected" {
                    continue;
                }
                selected += 1;
                if let Some(z) = dz {
                    peak_z = Some(peak_z.unwrap_or_default().max(z.abs()));
                }
                if let Some(prev) = previous.replace(row).filter(|p| {
                    p["run_id"].is_string()
                        && p["run_id"] == row["run_id"]
                        && p["lane"] == row["lane"]
                        && id.is_u64()
                        && p["movement_id"].is_u64()
                }) {
                    let gap = row["unix_ms"]
                        .as_u64()
                        .zip(prev["unix_ms"].as_u64())
                        .and_then(|(a, b)| a.checked_sub(b));
                    let changed = prev["movement_id"] != *id;
                    if changed {
                        changes += 1;
                        if let Some(ms) = gap {
                            longest_gap = Some(longest_gap.unwrap_or_default().max(ms));
                        }
                    }
                    let turn = heading(row)
                        .zip(heading(prev))
                        .map(|(a, b)| (a - b + 180.).rem_euclid(360.) - 180.);
                    if let Some(t) = turn {
                        peak_turn = Some(peak_turn.unwrap_or_default().max(t.abs()));
                    }
                    if op == "turns" || (op == "transitions" && changed) {
                        let mut item = base();
                        item["previous_movement_id"] = prev["movement_id"].clone();
                        item["purpose"] = row["purpose"].clone();
                        item["previous_horizontal_yards"] = json!(horizontal_distance(prev));
                        item["horizontal_yards"] = json!(horizontal_distance(row));
                        item["selection_gap_ms"] = json!(gap);
                        item["planned_heading_change_deg"] = json!(turn);
                        details.push(item);
                    }
                }
            }
            _ => {}
        }
    }
    if op != "quality" {
        return Value::Array(details);
    }
    json!({"recorded_stop_requests":stops,"selected_steps":selected,"route_installations":installs,"recorded_arrivals":arrivals,
        "recorded_stalls":stalls,"movement_id_changes":changes,"max_between_movement_selection_gap_ms":longest_gap,
        "max_abs_planned_heading_change_deg":peak_turn,"max_abs_planned_delta_z_yards":peak_z,
        "timing":crate::performance::read(rows,"movement")})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn full_step_reversal_is_distinct_from_a_pivot_and_a_stop_request() {
        let step = |x: f64| json!({"record_type":"movement_step_selected","movement_id":4,"run_id":"fixture","lane":4,"from":{"x":0,"y":0,"z":1},"to":{"x":x,"y":0,"z":1.1},"route_z":1.3,"contact_z":1.2});
        let rows = [
            json!({"record_type":"movement_turn_selected","orientation":0.4}),
            step(0.7),
            step(-0.7),
            json!({"record_type":"movement_stop_requested","reason":"timeout"}),
        ];
        let turns = report(&rows, "turns");
        assert_eq!(turns[0]["requested_orientation_rad"], 0.4);
        assert_eq!(turns[1]["planned_heading_change_deg"], -180.0);
        assert_eq!(turns[1]["horizontal_yards"], 0.7);
        assert_eq!(turns[1]["previous_horizontal_yards"], 0.7);
        let terrain = report(&rows, "terrain");
        assert_eq!(terrain[0]["route_z"], 1.3);
        assert_eq!(terrain[0]["contact_z"], 1.2);
        assert_eq!(terrain[0]["requested_z"], 1.1);
        let summary = report(&rows, "quality");
        assert_eq!(summary["recorded_stop_requests"], 1);
        assert_eq!(summary["recorded_arrivals"], 0);
    }

    #[test]
    fn selected_steps_are_scoped_and_do_not_prove_arrival() {
        let step = |run: &str, id: u64, t: u64, y: f64| json!({"record_type":"movement_step_selected","run_id":run,"lane":4,"movement_id":id,"unix_ms":t,"from":{"x":0,"y":0},"to":{"x":-1,"y":y}});
        let rows = [
            step("a", 1, 10, 0.),
            step("b", 1, 20, 0.01),
            step("b", 2, 420, -0.01),
        ];
        let result = report(&rows, "quality");
        assert_eq!(result["recorded_arrivals"], 0);
        assert_eq!(result["max_between_movement_selection_gap_ms"], 400);
        assert!(result["max_abs_planned_delta_z_yards"].is_null());
        assert!(
            result["max_abs_planned_heading_change_deg"]
                .as_f64()
                .unwrap()
                < 2.
        );
        assert_eq!(report(&rows, "turns").as_array().unwrap().len(), 1);
        assert!(report(&[], "quality").is_null());
    }
}
