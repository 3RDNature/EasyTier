//! Zone identity and cross-zone relay routing policy configuration.

use std::collections::HashSet;

use easytier_proto::common::{
    AuthoritativeZonePolicy as AuthoritativeZonePolicyPb, ZoneRouteRule as ZoneRouteRulePb,
};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

const AUTHORITATIVE_ZONE_POLICY_DOMAIN: &[u8] = b"easytier-zoned-policy-v1";

fn default_true() -> bool {
    true
}

/// Validates and normalizes a zone identifier (trimmed lowercase ASCII `[a-z0-9_-]`, 1..=32 chars).
pub fn normalize_zone(raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    anyhow::ensure!(
        !trimmed.is_empty() && trimmed.len() <= 32,
        "zone must be 1 to 32 characters, got {:?}",
        raw
    );
    let mut chars = trimmed.chars();
    let first = chars.next().expect("checked non-empty");
    anyhow::ensure!(
        first.is_ascii_alphanumeric(),
        "zone {:?} must start with an ASCII letter or digit",
        raw
    );
    anyhow::ensure!(
        chars.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
        "zone {:?} may only contain ASCII letters, digits, '-' and '_'",
        raw
    );
    Ok(trimmed)
}

/// Normalizes an optional zone string; `None` or blank strings become `Ok(None)`.
pub fn normalize_optional_zone(raw: Option<&str>) -> anyhow::Result<Option<String>> {
    match raw {
        None => Ok(None),
        Some(value) if value.trim().is_empty() => Ok(None),
        Some(value) => normalize_zone(value).map(Some),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZoneRouteRule {
    pub from: String,
    pub to: String,
    pub relays: Vec<String>,
    #[serde(default = "default_true")]
    pub bidirectional: bool,
    #[serde(default = "default_true")]
    pub strict: bool,
}

impl ZoneRouteRule {
    pub fn validate_and_normalize(&self) -> anyhow::Result<Self> {
        let from = normalize_zone(&self.from)?;
        let to = normalize_zone(&self.to)?;
        anyhow::ensure!(
            from != to,
            "zone_route 'from' and 'to' must be different zones (both are {:?})",
            from
        );

        let mut seen = HashSet::new();
        let mut relays = Vec::with_capacity(self.relays.len());
        for relay in &self.relays {
            let trimmed = relay.trim();
            anyhow::ensure!(
                !trimmed.is_empty(),
                "zone_route {from}->{to} contains an empty relay hostname"
            );
            let key = trimmed.to_ascii_lowercase();
            if seen.insert(key) {
                relays.push(trimmed.to_owned());
            }
        }
        anyhow::ensure!(
            !relays.is_empty(),
            "zone_route {from}->{to} must specify at least one relay hostname"
        );

        Ok(Self {
            from,
            to,
            relays,
            bidirectional: self.bidirectional,
            strict: self.strict,
        })
    }

    /// Parses a CLI spec:
    /// - `cn<->hk=opt-hk-1,opt-hk-2` (bidirectional, strict)
    /// - `cn->hk=opt-hk-1` (unidirectional, strict)
    /// - optional trailing `:strict` or `:fallback`
    pub fn parse_cli_spec(spec: &str) -> anyhow::Result<Self> {
        let trimmed = spec.trim();
        let (lhs, rhs) = trimmed.split_once('=').ok_or_else(|| {
            anyhow::anyhow!(
                "invalid --zone-route {:?}: expected '<from><-><to>=<relay1>[,<relay2>][:strict|:fallback]' or '<from>-><to>=...'",
                spec
            )
        })?;

        let (from, to, bidirectional) = if let Some((f, t)) = lhs.split_once("<->") {
            (f, t, true)
        } else if let Some((f, t)) = lhs.split_once("->") {
            (f, t, false)
        } else {
            anyhow::bail!(
                "invalid --zone-route {:?}: expected '<->' or '->' between zones",
                spec
            );
        };

        let (relays_part, strict) = if let Some(rest) = rhs.strip_suffix(":fallback") {
            (rest, false)
        } else if let Some(rest) = rhs.strip_suffix(":strict") {
            (rest, true)
        } else {
            (rhs, true)
        };

        let relays = relays_part
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();

        Self {
            from: from.to_owned(),
            to: to.to_owned(),
            relays,
            bidirectional,
            strict,
        }
        .validate_and_normalize()
    }

    pub fn matches_direction(&self, src_zone: &str, dst_zone: &str) -> bool {
        (self.from.eq_ignore_ascii_case(src_zone) && self.to.eq_ignore_ascii_case(dst_zone))
            || (self.bidirectional
                && self.to.eq_ignore_ascii_case(src_zone)
                && self.from.eq_ignore_ascii_case(dst_zone))
    }

    /// Returns the 0-based priority index of `hostname` if it is a designated relay for this rule.
    pub fn relay_rank(&self, hostname: &str) -> Option<usize> {
        let trimmed = hostname.trim();
        if trimmed.is_empty() {
            return None;
        }
        self.relays
            .iter()
            .position(|relay| relay.eq_ignore_ascii_case(trimmed))
    }

    pub fn has_relay(&self, hostname: &str) -> bool {
        self.relay_rank(hostname).is_some()
    }
}

impl From<ZoneRouteRulePb> for ZoneRouteRule {
    fn from(pb: ZoneRouteRulePb) -> Self {
        Self {
            from: pb.from,
            to: pb.to,
            relays: pb.relays,
            bidirectional: pb.bidirectional.unwrap_or(true),
            strict: pb.strict.unwrap_or(true),
        }
    }
}

impl From<ZoneRouteRule> for ZoneRouteRulePb {
    fn from(rule: ZoneRouteRule) -> Self {
        Self {
            from: rule.from,
            to: rule.to,
            relays: rule.relays,
            bidirectional: Some(rule.bidirectional),
            strict: Some(rule.strict),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZonePolicy {
    pub rules: Vec<ZoneRouteRule>,
}

impl ZonePolicy {
    pub fn from_rules(rules: Vec<ZoneRouteRule>) -> anyhow::Result<Self> {
        let mut normalized = Vec::with_capacity(rules.len());
        let mut directed_pairs = HashSet::new();

        for rule in rules {
            let rule = rule.validate_and_normalize()?;
            let forward = (rule.from.clone(), rule.to.clone());
            anyhow::ensure!(
                directed_pairs.insert(forward.clone()),
                "duplicate zone_route rule for {} -> {}",
                forward.0,
                forward.1
            );
            if rule.bidirectional {
                let reverse = (rule.to.clone(), rule.from.clone());
                anyhow::ensure!(
                    directed_pairs.insert(reverse.clone()),
                    "duplicate zone_route rule for {} -> {} (via bidirectional rule)",
                    reverse.0,
                    reverse.1
                );
            }
            normalized.push(rule);
        }

        Ok(Self { rules: normalized })
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    pub fn matching_rule(
        &self,
        src_zone: Option<&str>,
        dst_zone: Option<&str>,
    ) -> Option<&ZoneRouteRule> {
        let (Some(src), Some(dst)) = (src_zone, dst_zone) else {
            return None;
        };
        if src.trim().is_empty() || dst.trim().is_empty() || src.eq_ignore_ascii_case(dst) {
            return None;
        }
        self.rules
            .iter()
            .find(|rule| rule.matches_direction(src, dst))
    }

    /// Returns whether a direct (P2P / DirectConnect / HolePunch) underlay link
    /// is permitted between local and remote peers under this zone policy.
    ///
    /// - Default is `true` (intra-zone, untagged, or zone pairs without a rule, e.g. `hk <-> jp`).
    /// - If either direction between `local_zone` and `remote_zone` has a rule, direct links are
    ///   allowed **only** when either endpoint is an authorized relay of that rule.
    pub fn allows_direct_link(
        &self,
        local_zone: Option<&str>,
        local_hostname: &str,
        remote_zone: Option<&str>,
        remote_hostname: &str,
    ) -> bool {
        if let Some(rule) = self.matching_rule(local_zone, remote_zone) {
            if !rule.has_relay(local_hostname) && !rule.has_relay(remote_hostname) {
                return false;
            }
        }
        if let Some(rule) = self.matching_rule(remote_zone, local_zone) {
            if !rule.has_relay(local_hostname) && !rule.has_relay(remote_hostname) {
                return false;
            }
        }
        true
    }
}

fn compute_policy_hmac(version: u64, rules: &[ZoneRouteRule], network_secret: &str) -> Vec<u8> {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(network_secret.as_bytes()).expect("HMAC accepts any key");
    mac.update(AUTHORITATIVE_ZONE_POLICY_DOMAIN);
    mac.update(&version.to_le_bytes());
    mac.update(&(rules.len() as u32).to_le_bytes());
    for rule in rules {
        for field in [rule.from.as_bytes(), rule.to.as_bytes()] {
            mac.update(&(field.len() as u32).to_le_bytes());
            mac.update(field);
        }
        mac.update(&(rule.relays.len() as u32).to_le_bytes());
        for relay in &rule.relays {
            let bytes = relay.as_bytes();
            mac.update(&(bytes.len() as u32).to_le_bytes());
            mac.update(bytes);
        }
        mac.update(&[u8::from(rule.bidirectional), u8::from(rule.strict)]);
    }
    mac.finalize().into_bytes().to_vec()
}

/// Builds a signed `AuthoritativeZonePolicy` protobuf message using `network_secret`.
pub fn sign_authoritative_zone_policy(
    version: u64,
    policy: &ZonePolicy,
    network_secret: &str,
) -> AuthoritativeZonePolicyPb {
    let version = version.max(1);
    let policy_hmac = compute_policy_hmac(version, &policy.rules, network_secret);
    AuthoritativeZonePolicyPb {
        version,
        rules: policy.rules.iter().cloned().map(Into::into).collect(),
        policy_hmac,
    }
}

/// Verifies an OSPF-advertised `AuthoritativeZonePolicy`.
///
/// - Rejects credential peers (only admin peers may publish authoritative zone policies).
/// - When `local_network_secret` is available, verifies the HMAC-SHA256 in constant time.
/// - Validates and normalizes every rule through `ZonePolicy::from_rules`.
pub fn verify_authoritative_zone_policy(
    pb: &AuthoritativeZonePolicyPb,
    is_credential_peer: bool,
    local_network_secret: Option<&str>,
) -> Option<(u64, ZonePolicy)> {
    if is_credential_peer || pb.version == 0 || pb.policy_hmac.is_empty() {
        return None;
    }
    let rules: Vec<ZoneRouteRule> = pb.rules.iter().cloned().map(Into::into).collect();
    let policy = ZonePolicy::from_rules(rules).ok()?;
    if let Some(secret) = local_network_secret {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key");
        mac.update(AUTHORITATIVE_ZONE_POLICY_DOMAIN);
        mac.update(&pb.version.to_le_bytes());
        mac.update(&(policy.rules.len() as u32).to_le_bytes());
        for rule in &policy.rules {
            for field in [rule.from.as_bytes(), rule.to.as_bytes()] {
                mac.update(&(field.len() as u32).to_le_bytes());
                mac.update(field);
            }
            mac.update(&(rule.relays.len() as u32).to_le_bytes());
            for relay in &rule.relays {
                let bytes = relay.as_bytes();
                mac.update(&(bytes.len() as u32).to_le_bytes());
                mac.update(bytes);
            }
            mac.update(&[u8::from(rule.bidirectional), u8::from(rule.strict)]);
        }
        mac.verify_slice(&pb.policy_hmac).ok()?;
    }
    Some((pb.version, policy))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cli_specs_and_defaults() {
        let r1 = ZoneRouteRule::parse_cli_spec("CN<->HK=opt-hk-1, opt-hk-2").unwrap();
        assert_eq!(r1.from, "cn");
        assert_eq!(r1.to, "hk");
        assert_eq!(r1.relays, vec!["opt-hk-1", "opt-hk-2"]);
        assert!(r1.bidirectional);
        assert!(r1.strict);

        let r2 = ZoneRouteRule::parse_cli_spec("cn->jp=opt-jp:fallback").unwrap();
        assert_eq!(r2.from, "cn");
        assert_eq!(r2.to, "jp");
        assert_eq!(r2.relays, vec!["opt-jp"]);
        assert!(!r2.bidirectional);
        assert!(!r2.strict);
    }

    #[test]
    fn rejects_invalid_and_duplicate_rules() {
        assert!(normalize_zone("").is_err());
        assert!(normalize_zone("cn/hk").is_err());
        assert!(ZoneRouteRule::parse_cli_spec("cn<->cn=r1").is_err());
        assert!(ZoneRouteRule::parse_cli_spec("cn<->hk=").is_err());

        let r1 = ZoneRouteRule::parse_cli_spec("cn<->hk=opt-hk-1").unwrap();
        let r2 = ZoneRouteRule::parse_cli_spec("hk->cn=opt-hk-2").unwrap();
        assert!(ZonePolicy::from_rules(vec![r1, r2]).is_err());
    }

    #[test]
    fn direct_link_policy_blocks_restricted_pairs_but_allows_relays_and_defaults() {
        let policy = ZonePolicy::from_rules(vec![
            ZoneRouteRule::parse_cli_spec("cn<->hk=opt-hk-1,opt-hk-2").unwrap(),
            ZoneRouteRule::parse_cli_spec("cn<->jp=opt-jp-1").unwrap(),
        ])
        .unwrap();

        // Restricted zone pair between regular peers -> blocked
        assert!(!policy.allows_direct_link(Some("cn"), "cn-a", Some("hk"), "hk-a"));
        assert!(!policy.allows_direct_link(Some("hk"), "hk-a", Some("cn"), "cn-a"));
        assert!(!policy.allows_direct_link(Some("cn"), "cn-a", Some("jp"), "jp-a"));

        // Direct link to designated relay -> allowed
        assert!(policy.allows_direct_link(Some("cn"), "cn-a", Some("hk"), "opt-hk-1"));
        assert!(policy.allows_direct_link(Some("cn"), "opt-hk-1", Some("hk"), "hk-a"));
        assert!(policy.allows_direct_link(Some("cn"), "cn-a", None, "opt-hk-1"));

        // Unconstrained cross-zone pair (hk <-> jp) -> allowed by default
        assert!(policy.allows_direct_link(Some("hk"), "hk-a", Some("jp"), "jp-a"));

        // Same zone -> allowed
        assert!(policy.allows_direct_link(Some("cn"), "cn-a", Some("cn"), "cn-b"));

        // Untagged peer -> allowed
        assert!(policy.allows_direct_link(Some("cn"), "cn-a", None, "bootstrap"));
    }

    #[test]
    fn toml_and_api_round_trip_zone_and_zone_routes() {
        use crate::config::toml::{ConfigLoader as _, TomlConfigLoader};

        let toml_input = r#"
hostname = "cn-node-1"
zone = "CN"

[[zone_route]]
from = "cn"
to = "hk"
relays = ["opt-hk-1", "opt-hk-2"]
bidirectional = true
strict = true

[[zone_route]]
from = "cn"
to = "jp"
relays = ["opt-jp-1"]
strict = false
"#;
        let cfg = TomlConfigLoader::new_from_str(toml_input).unwrap();
        assert_eq!(cfg.get_zone().as_deref(), Some("CN"));
        assert_eq!(cfg.get_zone_routes().len(), 2);
        assert_eq!(cfg.get_zone_routes()[0].relays, vec!["opt-hk-1", "opt-hk-2"]);
        assert!(!cfg.get_zone_routes()[1].strict);

        let dumped = cfg.dump();
        let reloaded = TomlConfigLoader::new_from_str(&dumped).unwrap();
        assert_eq!(reloaded.get_zone(), cfg.get_zone());
        assert_eq!(reloaded.get_zone_routes(), cfg.get_zone_routes());
    }
}
