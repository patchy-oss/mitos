//! Agent identity shared by the transport and its session registry.

use std::fmt;

slotmap::new_key_type! {
    /// Generational identifier for an ACP agent allocated by its session owner.
    pub struct AgentId;
}

impl fmt::Display for AgentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.0)
    }
}
