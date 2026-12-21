use serde::{Deserialize, Serialize};
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SessionState {
    pub authenticated: bool,
    pub in_world: bool,
    pub character_guid: Option<u64>,
    #[serde(default)]
    pub world_entry_revision: Option<wow_domain::StateRevision>,
    pub realm: Option<String>,
}
