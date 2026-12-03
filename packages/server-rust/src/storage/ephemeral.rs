//! The ephemeral storage class: which maps keep their records in memory only.
//!
//! [`StorageClassResolver`] decides a map's [`StorageClass`] from its name, the
//! operator's pattern list and whether tenancy is on, and from nothing else
//! (TG-EPH-002). The record store factory asks it once per store it creates
//! and once per whole-map merged read, and builds an ephemeral map's stores over a null data store (TG-EPH-001).
//!
//! A map that already has durable state cannot become ephemeral: the checks
//! that refuse such a start, and the lines they print, are here too
//! ([`StorageClassRefusal`]), so each line is formatted in one place.

use sha2::{Digest, Sha256};

use crate::service::middleware::authorization::is_reserved_map_name;
use crate::service::policy::{glob_matches, validate_pattern};
use crate::storage::map_data_store::{
    check_map_name, check_tenant, MapDataStore, MapNameViolation,
};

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
    pub fn parse(list: &str, tenancy: bool) -> Result<Self, String> {
        let mut patterns = Vec::new();
        for item in list.split(',').map(str::trim) {
            let refuse = |why: &str| format!("ephemeral map pattern `{item}` {why}");
            if item.is_empty() {
                return Err(refuse("is empty"));
            }
            if item.contains(['{', '}']) {
                return Err(refuse(
                    "has a brace: a map's class has no principal to fill a placeholder",
                ));
            }
            // An inner newline would make two different lists hash alike.
            if item.contains(char::is_control) {
                return Err(refuse("has a control character"));
            }
            validate_pattern(item, '.', "pattern", None)
                .map_err(|refusal| refuse(&format!("is refused: {}", refusal.message)))?;
            patterns.push(item.to_string());
        }
        patterns.sort();
        patterns.dedup();
        Ok(Self { patterns, tenancy })
    }

    /// The first pattern, in sorted order, that makes `map_name` ephemeral;
    /// `None` when the map is durable.
    #[must_use]
    pub fn matching_pattern(&self, map_name: &str) -> Option<&str> {
        // A name the durable store refuses stays durable, so it is refused
        // there and never accepted by a store that would keep it in memory.
        if check_map_name(map_name).is_err_and(MapNameViolation::refused_by_store)
            || is_reserved_map_name(map_name)
        {
            return None;
        }
        let name = if self.tenancy {
            tenant_local_name(map_name)?
        } else {
            map_name
        };
        self.patterns
            .iter()
            .map(String::as_str)
            .find(|pattern| glob_matches(pattern, name))
    }

    /// The class of `map_name`.
    #[must_use]
    pub fn class_of(&self, map_name: &str) -> StorageClass {
        match self.matching_pattern(map_name) {
            Some(_) => StorageClass::Ephemeral,
            None => StorageClass::Durable,
        }
    }

    /// Whether no pattern is listed, so that every map is durable.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    /// Refuses when a map `store` lists resolves ephemeral. With an empty list
    /// the store is not called.
    ///
    /// # Errors
    ///
    /// [`StorageClassRefusal::RegistryMap`] for the smallest such name, and
    /// [`StorageClassRefusal::RegistryUnreadable`] when the store cannot list
    /// its maps: an unread registry says nothing about which maps are durable.
    pub async fn refuse_durable_maps(
        &self,
        store: &dyn MapDataStore,
    ) -> Result<(), StorageClassRefusal> {
        if self.is_empty() {
            return Ok(());
        }
        let maps =
            store
                .list_maps()
                .await
                .map_err(|error| StorageClassRefusal::RegistryUnreadable {
                    error: format!("{error:#}"),
                })?;
        match self.smallest_match(maps.iter().map(String::as_str)) {
            Some((name, pattern)) => Err(StorageClassRefusal::RegistryMap { name, pattern }),
            None => Ok(()),
        }
    }

    /// Refuses when a map that has a vector index resolves ephemeral.
    ///
    /// # Errors
    ///
    /// [`StorageClassRefusal::VectorMap`] for the smallest such name.
    pub fn refuse_vector_maps<'a>(
        &self,
        names: impl Iterator<Item = &'a str>,
    ) -> Result<(), StorageClassRefusal> {
        match self.smallest_match(names) {
            Some((name, pattern)) => Err(StorageClassRefusal::VectorMap { name, pattern }),
            None => Ok(()),
        }
    }

    /// The smallest of `names`, by bytes, that resolves ephemeral, with its
    /// pattern: a refused start names the same map whatever the given order.
    fn smallest_match<'a>(&self, names: impl Iterator<Item = &'a str>) -> Option<(String, String)> {
        names
            .filter_map(|name| Some((name, self.matching_pattern(name)?)))
            .min()
            .map(|(name, pattern)| (name.to_string(), pattern.to_string()))
    }

    /// The digest of the pattern list, equal for two lists that hold the same
    /// patterns in any order; `None` when there is no pattern. It does not
    /// cover whether tenancy is on.
    #[must_use]
    pub fn hash(&self) -> Option<String> {
        if self.patterns.is_empty() {
            return None;
        }
        let digest = Sha256::digest(format!("tg-storage-class-v1\n{}", self.patterns.join("\n")));
        Some(hex::encode(&digest[..16]))
    }
}

/// The part of `map_name` after its tenant, which is what a pattern matches
/// under tenancy. `None`, so durable, when the name has no valid tenant, has
/// nothing after it, or names a reserved map after it.
fn tenant_local_name(map_name: &str) -> Option<&str> {
    let (tenant, rest) = map_name.split_once('.')?;
    if check_tenant(tenant).is_err() || rest.is_empty() || is_reserved_map_name(rest) {
        return None;
    }
    Some(rest)
}

/// Why a start is refused: a map with durable state, or with a vector index,
/// resolves ephemeral (TG-EPH-002).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageClassRefusal {
    /// The store's registry holds the map.
    RegistryMap {
        /// The map's whole name.
        name: String,
        /// The first pattern that matches it.
        pattern: String,
    },
    /// The store could not list its maps.
    RegistryUnreadable {
        /// The store's error, with its causes.
        error: String,
    },
    /// The WAL holds a frame of the map that is not in the store yet.
    WalFrame {
        /// The map's whole name.
        map: String,
        /// The first pattern that matches it.
        pattern: String,
    },
    /// The map has a vector index, configured or persisted.
    VectorMap {
        /// The map's whole name.
        name: String,
        /// The first pattern that matches it.
        pattern: String,
    },
}

impl std::fmt::Display for StorageClassRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "storage class: refusing to start: ")?;
        match self {
            Self::RegistryMap { name, pattern } => write!(
                f,
                "the durable map {name} matches the ephemeral pattern {pattern}"
            ),
            Self::RegistryUnreadable { error } => {
                write!(f, "the durable maps could not be listed: {error}")
            }
            Self::WalFrame { map, pattern } => write!(
                f,
                "the WAL holds a frame of map {map}, which matches the ephemeral pattern {pattern}"
            ),
            Self::VectorMap { name, pattern } => write!(
                f,
                "the vector map {name} matches the ephemeral pattern {pattern}"
            ),
        }
    }
}

impl std::error::Error for StorageClassRefusal {}

impl StorageClassRefusal {
    /// Logs the refusal once, at `ERROR`, and returns its stderr line.
    #[must_use]
    pub fn report(&self) -> String {
        tracing::error!("{self}");
        format!("Error: {self}")
    }
}

/// What a record store factory needs to know about the ephemeral class.
#[derive(Debug, Clone, Default)]
pub struct EphemeralConfig {
    /// Which maps are ephemeral.
    pub classes: StorageClassResolver,
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use async_trait::async_trait;

    use super::*;
    use crate::storage::map_data_store::{LeafSink, ScanBatch, ScanCursor};
    use crate::storage::record::RecordValue;

    fn resolver(list: &str, tenancy: bool) -> StorageClassResolver {
        StorageClassResolver::parse(list, tenancy).expect("a valid list")
    }

    fn is_ephemeral(list: &str, tenancy: bool, name: &str) -> bool {
        resolver(list, tenancy).class_of(name) == StorageClass::Ephemeral
    }

    #[test]
    fn tg_eph_002_resolver_tenant_local_and_reserved() {
        // Tenancy off: the whole name is matched, under the policy glob.
        for (list, name, ephemeral) in [
            ("presence", "presence", true),
            ("presence", "presences", false),
            ("presence", "acme.presence", false),
            ("presence.*", "presence.room1", true),
            ("presence.*", "presence", false),
            ("presence.**", "presence", true),
            ("presence.**", "presence.a.b", true),
            ("cursors,presence", "presence", true),
            ("*", "a/b", true),
            ("*", "t.", true),
            // A reserved name is durable in any ASCII case.
            ("*", "_topgun_x", false),
            ("*", "_TOPGUN_x", false),
            ("**", "__topgun_x", false),
            ("**", "_internal", true),
        ] {
            assert_eq!(
                is_ephemeral(list, false, name),
                ephemeral,
                "tenancy off: {name:?} under {list:?}"
            );
        }
        // Tenancy on: the name after the first `.` is matched.
        for (list, name, ephemeral) in [
            ("presence", "acme.presence", true),
            ("a.b", "acme.a.b", true),
            ("b", "acme.a.b", false),
            ("acme.presence", "acme.presence", false),
            ("acme.presence", "x.acme.presence", true),
            // No tenant, an invalid one, a reserved one.
            ("presence", "presence", false),
            ("presence", ".presence", false),
            ("presence", "a b.presence", false),
            ("**", "_topgun_x.presence", false),
            // Nothing, or a reserved name, after the tenant.
            ("*", "t.", false),
            ("*", "t._topgun_x", false),
            ("**", "t.__TOPGUN_x", false),
        ] {
            assert_eq!(
                is_ephemeral(list, true, name),
                ephemeral,
                "tenancy on: {name:?} under {list:?}"
            );
        }
        // The first match in sorted order, not in listed order.
        let listed = resolver("b.*,*", false);
        assert_eq!(listed.matching_pattern("b.x"), Some("*"));
        assert_eq!(listed.matching_pattern("_topgun_x"), None);
        // No pattern: every map is durable.
        assert_eq!(
            StorageClassResolver::default().class_of("presence"),
            StorageClass::Durable
        );
    }

    #[test]
    fn tg_eph_002_names_the_store_refuses_are_durable() {
        for name in ["", "x__backup", "a\0b"] {
            assert!(check_map_name(name).is_err_and(MapNameViolation::refused_by_store));
            assert!(!is_ephemeral("**", false, name), "{name:?}");
        }
        // A name that is only too long is not refused by the store.
        let long = "x".repeat(600);
        assert_eq!(check_map_name(&long), Err(MapNameViolation::TooLong));
        assert!(is_ephemeral("**", false, &long));
    }

    #[test]
    fn tg_eph_002_parse_refusals() {
        for (list, item) in [
            ("", ""),
            ("  ", ""),
            ("a,", ""),
            (",a", ""),
            ("a, ,b", ""),
            ("a,{auth.id}", "{auth.id}"),
            ("x{y", "x{y"),
            ("a\nb", "a\nb"),
            ("a\u{7f}b", "a\u{7f}b"),
            ("pre*", "pre*"),
            ("ok.**,a.b**", "a.b**"),
        ] {
            let refused = StorageClassResolver::parse(list, false);
            let Err(message) = refused else {
                panic!("{list:?} is accepted");
            };
            assert!(
                message.contains(&format!("`{item}`")),
                "{list:?}: {message}"
            );
        }
        // Trimmed, so a trailing newline is dropped; a pattern that can never
        // match is accepted.
        assert!(is_ephemeral(" presence\n", false, "presence"));
        assert!(!is_ephemeral("_topgun_x,x__backup", false, "_topgun_x"));
    }

    #[test]
    fn tg_eph_002_hash_is_order_independent() {
        for list in [
            "presence,cursors.*",
            "cursors.*, presence",
            "presence,cursors.*,presence",
        ] {
            assert_eq!(
                resolver(list, false).hash().as_deref(),
                Some("2a39072a957d7029243cdb4c6a663363"),
                "{list:?}"
            );
        }
        assert_eq!(StorageClassResolver::default().hash(), None);
    }

    /// Lists the given maps in the given order, or fails, and counts the calls;
    /// nothing else of it may be called.
    #[derive(Default)]
    struct Listing {
        names: Vec<&'static str>,
        fails: bool,
        calls: AtomicU64,
    }

    impl Listing {
        fn of(names: &[&'static str]) -> Self {
            Self {
                names: names.to_vec(),
                ..Self::default()
            }
        }
    }

    #[async_trait]
    impl MapDataStore for Listing {
        async fn list_maps(&self) -> anyhow::Result<Vec<String>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fails {
                return Err(anyhow::anyhow!("inner").context("outer"));
            }
            Ok(self.names.iter().map(ToString::to_string).collect())
        }
        async fn add(&self, _: &str, _: &str, _: &RecordValue, _: i64) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn add_backup(
            &self,
            _: &str,
            _: &str,
            _: &RecordValue,
            _: i64,
        ) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn remove(&self, _: &str, _: &str, _: i64) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn remove_backup(&self, _: &str, _: &str, _: i64) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn load(&self, _: &str, _: &str) -> anyhow::Result<Option<RecordValue>> {
            unreachable!()
        }
        async fn load_all(
            &self,
            _: &str,
            _: &[String],
        ) -> anyhow::Result<Vec<(String, RecordValue)>> {
            unreachable!()
        }
        async fn enumerate_leaves(
            &self,
            _: &str,
            _: bool,
            _: &mut dyn LeafSink,
        ) -> anyhow::Result<()> {
            unreachable!()
        }
        async fn scan_values(&self, _: &str, _: bool, _: u64) -> anyhow::Result<ScanBatch> {
            unreachable!()
        }
        async fn scan_values_batched(
            &self,
            _: &str,
            _: bool,
            _: ScanCursor,
            _: u64,
        ) -> anyhow::Result<ScanBatch> {
            unreachable!()
        }
        async fn remove_all(&self, _: &str, _: &[String]) -> anyhow::Result<()> {
            unreachable!()
        }
        fn is_loadable(&self, _: &str) -> bool {
            unreachable!()
        }
        fn pending_operation_count(&self) -> u64 {
            unreachable!()
        }
        async fn soft_flush(&self) -> anyhow::Result<u64> {
            unreachable!()
        }
        async fn hard_flush(&self) -> anyhow::Result<()> {
            unreachable!()
        }
    }

    #[test]
    fn tg_eph_002_refusal_lines() {
        let name = || "acme.presence".to_string();
        let pattern = || "presence".to_string();
        for (refusal, line) in [
            (
                StorageClassRefusal::RegistryMap {
                    name: name(),
                    pattern: pattern(),
                },
                "storage class: refusing to start: the durable map acme.presence matches the \
                 ephemeral pattern presence",
            ),
            (
                StorageClassRefusal::RegistryUnreadable {
                    error: "outer: inner".to_string(),
                },
                "storage class: refusing to start: the durable maps could not be listed: \
                 outer: inner",
            ),
            (
                StorageClassRefusal::WalFrame {
                    map: name(),
                    pattern: pattern(),
                },
                "storage class: refusing to start: the WAL holds a frame of map acme.presence, \
                 which matches the ephemeral pattern presence",
            ),
            (
                StorageClassRefusal::VectorMap {
                    name: name(),
                    pattern: pattern(),
                },
                "storage class: refusing to start: the vector map acme.presence matches the \
                 ephemeral pattern presence",
            ),
        ] {
            assert_eq!(refusal.to_string(), line);
            assert_eq!(refusal.report(), format!("Error: {line}"));
        }

        // The smallest match is named, whatever the order it is given in.
        let listed = resolver("b.*,a.*", false);
        assert_eq!(
            listed.refuse_vector_maps(["b.x", "a.y", "a.x", "Z"].into_iter()),
            Err(StorageClassRefusal::VectorMap {
                name: "a.x".to_string(),
                pattern: "a.*".to_string(),
            })
        );
        assert_eq!(listed.refuse_vector_maps(["Z"].into_iter()), Ok(()));
    }

    #[tokio::test]
    async fn tg_eph_002_refuses_registry_map() {
        let listed = resolver("b.*,a.*", false);
        let store = Listing::of(&["b.x", "a.x", "a.y", "users"]);
        assert_eq!(
            listed.refuse_durable_maps(&store).await,
            Err(StorageClassRefusal::RegistryMap {
                name: "a.x".to_string(),
                pattern: "a.*".to_string(),
            })
        );
        let store = Listing::of(&["users", "c.x"]);
        assert_eq!(listed.refuse_durable_maps(&store).await, Ok(()));
    }

    #[tokio::test]
    async fn tg_eph_002_an_unreadable_registry_refuses() {
        let store = Listing {
            fails: true,
            ..Listing::default()
        };
        assert_eq!(
            resolver("presence", false)
                .refuse_durable_maps(&store)
                .await,
            Err(StorageClassRefusal::RegistryUnreadable {
                error: "outer: inner".to_string(),
            })
        );
    }

    #[tokio::test]
    async fn tg_eph_002_an_empty_list_reads_nothing() {
        let store = Listing {
            fails: true,
            ..Listing::default()
        };
        let empty = StorageClassResolver::default();
        assert!(empty.is_empty());
        assert_eq!(empty.refuse_durable_maps(&store).await, Ok(()));
        assert_eq!(store.calls.load(Ordering::SeqCst), 0);
        assert!(!resolver("presence", false).is_empty());
    }
}
