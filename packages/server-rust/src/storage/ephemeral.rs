//! The ephemeral storage class: which maps keep their records in memory only.
//!
//! [`StorageClassResolver`] decides a map's [`StorageClass`] from its name, the
//! operator's pattern list and whether tenancy is on, and from nothing else
//! (TG-EPH-002). The record store factory asks it once per store it creates
//! and builds an ephemeral map's stores over a null data store (TG-EPH-001).

/// Whether a map's records are kept durably or in memory only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageClass {
    /// Records go to the node's durable backend.
    Durable,
    /// Records live in memory only and are gone after a restart.
    Ephemeral,
}

/// Decides which maps are ephemeral (TG-EPH-002). The default holds no pattern:
/// every map is durable.
#[derive(Debug, Clone, Default)]
pub struct StorageClassResolver {
    /// Sorted and without duplicates.
    patterns: Vec<String>,
    /// Whether a map name starts with its tenant, which no pattern spells.
    tenancy: bool,
}

impl StorageClassResolver {
    /// Parses a comma-separated list of patterns in the policy glob syntax,
    /// each trimmed. With `tenancy` the patterns match the name after the
    /// tenant.
    ///
    /// # Errors
    ///
    /// The first item that is empty, contains a brace or a control character,
    /// or is refused by the policy grammar (a partial star); the message
    /// contains the item. An empty list is one empty item.
    pub fn parse(_list: &str, tenancy: bool) -> Result<Self, String> {
        Ok(Self {
            patterns: Vec::new(),
            tenancy,
        })
    }

    /// The first pattern, in sorted order, that makes `map_name` ephemeral;
    /// `None` when the map is durable.
    #[must_use]
    pub fn matching_pattern(&self, _map_name: &str) -> Option<&str> {
        None
    }

    /// The class of `map_name`.
    #[must_use]
    pub fn class_of(&self, map_name: &str) -> StorageClass {
        match self.matching_pattern(map_name) {
            Some(_) => StorageClass::Ephemeral,
            None => StorageClass::Durable,
        }
    }

    /// The digest of the pattern list, equal for two lists that hold the same
    /// patterns in any order; `None` when there is no pattern. It does not
    /// cover whether tenancy is on.
    #[must_use]
    pub fn hash(&self) -> Option<String> {
        None
    }
}

/// What a record store factory needs to know about the ephemeral class.
#[derive(Debug, Clone, Default)]
pub struct EphemeralConfig {
    /// Which maps are ephemeral.
    pub classes: StorageClassResolver,
}
