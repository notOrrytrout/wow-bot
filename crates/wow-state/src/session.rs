use serde::{Deserialize, Serialize};
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SessionState {
    pub authenticated: bool,
    pub in_world: bool,
    pub character_guid: Option<u64>,
    /// Explicit leave/reauthentication requires a fresh world-entry boundary.
    #[serde(default)]
    pub awaiting_world_entry: bool,
    #[serde(default)]
    pub world_entry_revision: Option<wow_domain::StateRevision>,
    pub realm: Option<String>,
    /// The last server-confirmed homebind, not a predicted bind location.
    #[serde(default)]
    pub homebind: Option<wow_domain::WorldPosition>,
    #[serde(default)]
    pub new_mail: bool,
}
