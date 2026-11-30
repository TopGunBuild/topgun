//! The ephemeral storage class: which maps keep their records in memory only.
//!
//! [`StorageClassResolver`] decides a map's [`StorageClass`] from its name, the
//! operator's pattern list and whether tenancy is on, and from nothing else
//! (TG-EPH-002). The record store factory asks it once per store it creates
//! and once per whole-map merged read, and builds an ephemeral map's stores over a null data store (TG-EPH-001).

use sha2::{Digest, Sha256};

use crate::service::middleware::authorization::is_reserved_map_name;
use crate::service::policy::{glob_matches, validate_pattern};
use crate::storage::map_data_store::{check_map_name, check_tenant, MapNameViolation};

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

/// What a record store factory needs to know about the ephemeral class.
#[derive(Debug, Clone, Default)]
pub struct EphemeralConfig {
    /// Which maps are ephemeral.
    pub classes: StorageClassResolver,
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
