//! Read-only retained wait evidence. It does not infer current runtime state,
//! authorize work, select an alternative, or estimate idle duration.
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Eq, PartialEq, Serialize)]
pub struct WaitEvidence {
    pub observed_records: Option<usize>,
    pub specific_category_records: Option<usize>,
    pub unspecified_category_records: Option<usize>,
}

pub fn is_wait_record(row: &Value) -> bool {
    row["stream"] == "transitions" && row["record_type"] == "scheduler_waiting"
}

/// Count only supplied records. Unknown/absent evidence is not zero idleness.
/// Categories are evidence labels, not proof of a legitimate wait or current state.
pub fn summarize_wait_evidence(rows: &[Value]) -> WaitEvidence {
    let (mut total, mut specific) = (0_usize, 0_usize);
    for row in rows.iter().filter(|row| is_wait_record(row)) {
        total += 1;
        if row["category"].as_str().is_some_and(|s| {
            let category = s.trim();
            !category.is_empty() && !category.eq_ignore_ascii_case("other")
        }) {
            specific += 1;
        }
    }
    if total == 0 {
        WaitEvidence {
            observed_records: None,
            specific_category_records: None,
            unspecified_category_records: None,
        }
    } else {
        WaitEvidence {
            observed_records: Some(total),
            specific_category_records: Some(specific),
            unspecified_category_records: Some(total - specific),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn no_retained_wait_records_means_unknown_not_zero() {
        let rows = [
            json!({"stream":"transitions","record_type":"unrelated"}),
            json!({"stream":"other","record_type":"scheduler_waiting"}),
        ];
        assert_eq!(
            serde_json::to_value(summarize_wait_evidence(&rows)).unwrap(),
            json!({"observed_records":null,"specific_category_records":null,"unspecified_category_records":null})
        );
    }
    #[test]
    fn counts_missing_blank_and_generic_category_without_inferring_state() {
        let rows = [
            json!({"stream":"transitions","record_type":"scheduler_waiting","category":"fixture"}),
            json!({"stream":"transitions","record_type":"scheduler_waiting"}),
            json!({"stream":"transitions","record_type":"scheduler_waiting","category":" "}),
            json!({"stream":"transitions","record_type":"scheduler_waiting","category":"other"}),
            json!({"stream":"other","record_type":"scheduler_waiting","category":"fixture"}),
        ];
        assert_eq!(
            serde_json::to_value(summarize_wait_evidence(&rows)).unwrap(),
            json!({"observed_records":4,"specific_category_records":1,"unspecified_category_records":3})
        );
    }
    #[test]
    fn observed_wait_can_have_zero_unspecified_categories() {
        let rows = [
            json!({"stream":"transitions","record_type":"scheduler_waiting","category":"fixture"}),
        ];
        assert_eq!(
            summarize_wait_evidence(&rows).unspecified_category_records,
            Some(0)
        );
    }
}
