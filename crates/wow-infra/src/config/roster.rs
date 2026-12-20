use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use wow_domain::{AccountId, LaneId};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RosterEntry {
    pub lane: LaneId,
    pub account: AccountId,
    pub account_name: String,
    pub character: String,
    pub enabled: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Roster {
    pub entries: Vec<RosterEntry>,
}

impl Roster {
    pub fn select<'a>(&'a self, lane_names: &[LaneId]) -> Result<Vec<&'a RosterEntry>, String> {
        let wanted: BTreeSet<_> = lane_names.iter().copied().collect();
        let mut seen = BTreeSet::new();
        let mut selected = Vec::new();
        for entry in &self.entries {
            if entry.enabled && wanted.contains(&entry.lane) {
                if !seen.insert(entry.lane) {
                    return Err(format!(
                        "selected lane {} has duplicate enabled entries",
                        entry.lane
                    ));
                }
                selected.push(entry);
            }
        }
        if seen != wanted {
            return Err("one or more selected lanes are missing or disabled".into());
        }
        Ok(selected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_enabled_lane_cannot_hide_a_missing_lane() {
        let entry = RosterEntry {
            lane: LaneId(1),
            account: AccountId(1),
            account_name: "example".into(),
            character: "Example".into(),
            enabled: true,
        };
        let roster = Roster {
            entries: vec![entry.clone(), entry],
        };
        assert!(roster.select(&[LaneId(1), LaneId(2)]).is_err());
        assert!(roster.select(&[LaneId(1)]).is_err());
    }
}
