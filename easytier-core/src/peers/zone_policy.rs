//! A data-plane override, independent of OSPF reachability and control traffic.
use std::{cmp::Reverse, collections::HashMap, sync::Arc};

use arc_swap::ArcSwap;

use super::route::{RouteCostCalculatorInterface, peer_ospf_route::OspfRouteSnapshot};
use crate::{
    config::{
        NetworkIdentity, NetworkSecretDigest, PeerId, ZonePolicy,
        runtime::CoreRuntimeConfigStore,
        zone::{sign_authoritative_zone_policy, verify_authoritative_zone_policy},
    },
    proto::{common::AuthoritativeZonePolicy, core_peer::peer::Route},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ZoneDecision {
    #[default]
    Default,
    Via(PeerId),
    Block,
}

struct Authority {
    rank: (u64, Reverse<PeerId>),
    network: NetworkSecretDigest,
    policy: ZonePolicy,
}

impl Authority {
    fn resolve(
        previous: &Option<Arc<Self>>,
        topology: &OspfRouteSnapshot,
        identity: &NetworkIdentity,
    ) -> Option<Arc<Self>> {
        let key = identity.network_secret.as_deref()?;
        let network = identity.secret_digest()?;
        let mut best = previous.clone().filter(|a| a.network == network);
        for entry in &topology.peer_infos {
            let info = &entry.info;
            let Some(pb) = &info.authoritative_zone_policy else {
                continue;
            };
            let rank = (pb.version, Reverse(entry.peer_id));
            if info.version == 0
                || topology.suppressed_peer_ids.contains(&entry.peer_id)
                || best.as_ref().is_some_and(|a| rank <= a.rank)
            {
                continue;
            }
            let credential = info.feature_flag.is_some_and(|f| f.is_credential_peer);
            if let Some((_, policy)) = verify_authoritative_zone_policy(pb, credential, Some(key)) {
                best = Some(Arc::new(Self {
                    rank,
                    network,
                    policy,
                }));
            }
        }
        best
    }
}

#[derive(Default)]
struct Projection {
    version: u32,
    authority: Option<Arc<Authority>>,
    overrides: HashMap<PeerId, (ZoneDecision, i32)>,
}

pub(crate) struct ZoneRouting {
    config: CoreRuntimeConfigStore,
    current: ArcSwap<Projection>,
}

impl ZoneRouting {
    pub(super) fn new(config: CoreRuntimeConfigStore) -> Self {
        Self {
            config,
            current: ArcSwap::default(),
        }
    }

    pub(super) fn advertisement(&self) -> (Option<String>, Option<AuthoritativeZonePolicy>) {
        self.config.with_snapshot(|cfg| {
            let peer = &cfg.peer;
            let signed = peer
                .runtime
                .network_identity
                .network_secret
                .as_deref()
                .filter(|_| peer.zone_policy_authority)
                .map(|key| {
                    sign_authoritative_zone_policy(peer.zone_policy_version, &peer.zone_policy, key)
                });
            (peer.zone.clone(), signed)
        })
    }

    pub(super) fn update(
        &self,
        me: PeerId,
        topology: &OspfRouteSnapshot,
        costs: &dyn RouteCostCalculatorInterface,
    ) {
        let cfg = self.config.snapshot();
        let local = &cfg.peer;
        let Some(zone) = local.zone.as_deref() else {
            let current = self.current.load();
            if current.authority.is_some() || !current.overrides.is_empty() {
                self.current.store(Arc::default());
            }
            return;
        };
        // Keep the last verified revision across disconnects. Only a newer signed
        // revision (possibly empty) replaces it. Never reuse it across identities.
        let identity = &local.runtime.network_identity;
        self.current.rcu(|old| {
            if topology.version < old.version {
                return old.clone();
            }
            let authority = Authority::resolve(&old.authority, topology, identity);
            let policy = authority.as_ref().map_or(&local.zone_policy, |a| &a.policy);
            let mut overrides = HashMap::new();
            if !policy.is_empty() {
                let hostname = local
                    .runtime
                    .core
                    .node
                    .hostname
                    .as_deref()
                    .unwrap_or_default();
                let links: HashMap<_, _> = topology
                    .conn_map
                    .iter()
                    .map(|row| (row.peer_id, &row.connected_peers))
                    .collect();
                let mut relays = Vec::new();
                if let Some(direct) = links.get(&me) {
                    for entry in &topology.peer_infos {
                        let id = entry.peer_id;
                        let info = &entry.info;
                        if info.version == 0
                            || !direct.contains(&id)
                            || topology.suppressed_peer_ids.contains(&id)
                            || info.feature_flag.is_some_and(|f| {
                                f.disable_relay_data || f.overlay_owner_peer_id.is_some()
                            })
                        {
                            continue;
                        }
                        let (Some(name), Some(peers)) = (info.hostname.as_deref(), links.get(&id))
                        else {
                            continue;
                        };
                        if policy.rules.iter().any(|rule| rule.has_relay(name)) {
                            relays.push((id, name, *peers));
                        }
                    }
                }
                for entry in &topology.peer_infos {
                    let dst = entry.peer_id;
                    let info = &entry.info;
                    if dst == me || info.version == 0 {
                        continue;
                    }
                    let Some(rule) = policy.matching_rule(Some(zone), info.zone.as_deref()) else {
                        continue;
                    };
                    if rule.has_relay(hostname)
                        || rule.has_relay(info.hostname.as_deref().unwrap_or_default())
                    {
                        continue;
                    }
                    // Only two direct legs are supported. No recursive gateway lookup.
                    let via = relays
                        .iter()
                        .filter(|(_, _, peers)| peers.contains(&dst))
                        .filter_map(|&(id, name, _)| rule.relay_rank(name).map(|rank| (rank, id)))
                        .min();
                    if let Some((_, id)) = via {
                        let latency = costs
                            .calculate_cost(me, id)
                            .saturating_add(costs.calculate_cost(id, dst));
                        overrides.insert(dst, (ZoneDecision::Via(id), latency));
                    } else if rule.strict {
                        overrides.insert(dst, (ZoneDecision::Block, 0));
                    }
                }
            }
            Arc::new(Projection {
                version: topology.version,
                authority,
                overrides,
            })
        });
    }

    pub(super) fn decision(&self, dst: PeerId) -> ZoneDecision {
        self.current
            .load()
            .overrides
            .get(&dst)
            .map(|v| v.0)
            .unwrap_or_default()
    }

    pub(super) fn project_routes(&self, routes: &mut Vec<Route>) {
        let snapshot = self.current.load();
        if snapshot.overrides.is_empty() {
            return;
        }
        routes.retain_mut(|route| match snapshot.overrides.get(&route.peer_id) {
            Some((ZoneDecision::Block, _)) => false,
            Some(&(ZoneDecision::Via(id), latency)) => {
                route.next_hop_peer_id = id;
                route.next_hop_peer_id_latency_first = Some(id);
                route.cost = 2;
                route.cost_latency_first = Some(2);
                route.path_latency = latency;
                route.path_latency_latency_first = Some(latency);
                true
            }
            _ => true,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{ZoneRouteRule, peers::PeerRuntimeSnapshot, runtime::CoreRuntimeConfig},
        peers::route::{
            DefaultRouteCostCalculator,
            peer_ospf_route::{OspfPeerConnInfo, OspfPeerInfo},
        },
        proto::peer_rpc::RoutePeerInfo,
    };

    fn policy(specs: &[&str]) -> ZonePolicy {
        ZonePolicy::from_rules(
            specs
                .iter()
                .map(|s| ZoneRouteRule::parse_cli_spec(s).unwrap())
                .collect(),
        )
        .unwrap()
    }

    fn router(zone: &str, rules: &[&str], secret: bool) -> ZoneRouting {
        let mut peer = PeerRuntimeSnapshot::default();
        peer.runtime.network_identity = if secret {
            NetworkIdentity::new("mesh".into(), "key".into())
        } else {
            NetworkIdentity::new_credential("mesh".into())
        };
        peer.zone = Some(zone.into());
        peer.zone_policy = policy(rules);
        ZoneRouting::new(CoreRuntimeConfigStore::new(
            CoreRuntimeConfig::default(),
            Arc::new(peer),
        ))
    }

    fn topology() -> OspfRouteSnapshot {
        let nodes = [
            ("cn", "cn"),
            ("hk", "hk"),
            ("jp", "jp"),
            ("backup", ""),
            ("primary", ""),
            ("tokyo", ""),
            ("other", "cn"),
        ];
        OspfRouteSnapshot {
            peer_infos: nodes
                .iter()
                .enumerate()
                .map(|(i, (name, zone))| OspfPeerInfo {
                    peer_id: i as PeerId,
                    info: RoutePeerInfo {
                        version: 1,
                        hostname: Some(name.to_string()),
                        zone: (!zone.is_empty()).then(|| zone.to_string()),
                        ..Default::default()
                    },
                })
                .collect(),
            conn_map: (0..7)
                .map(|peer_id| OspfPeerConnInfo {
                    peer_id,
                    connected_peers: (0..7).filter(|&id| id != peer_id).collect(),
                })
                .collect(),
            suppressed_peer_ids: Default::default(),
            version: 1,
        }
    }

    #[test]
    fn distinct_relays_and_only_two_direct_legs() {
        use ZoneDecision::*;
        let rules = ["cn<->hk=Primary,backup", "cn->jp=tokyo:fallback"];
        let cn = router("cn", &rules, true);
        let mut graph = topology();
        let update = |g: &OspfRouteSnapshot| cn.update(0, g, &DefaultRouteCostCalculator);
        update(&graph);
        assert_eq!(cn.decision(1), Via(4));
        assert_eq!(cn.decision(2), Via(5));
        for id in [3, 4, 5, 6] {
            assert_eq!(cn.decision(id), Default);
        }
        let hk = router("hk", &rules, true);
        hk.update(1, &graph, &DefaultRouteCostCalculator);
        assert_eq!(hk.decision(0), Via(4));
        assert_eq!(hk.decision(2), Default);
        let jp = router("jp", &rules, true);
        jp.update(2, &graph, &DefaultRouteCostCalculator);
        assert_eq!(jp.decision(0), Default);
        graph.peer_infos[4]
            .info
            .feature_flag
            .get_or_insert_default()
            .disable_relay_data = true;
        graph.conn_map[0].connected_peers.remove(&5);
        update(&graph);
        assert_eq!(cn.decision(1), Via(3));
        assert_eq!(cn.decision(2), Default);
        graph.conn_map[3].connected_peers.remove(&1);
        update(&graph);
        assert_eq!(cn.decision(1), Block);
        graph.conn_map[3].connected_peers.insert(1);
        graph.suppressed_peer_ids.insert(3);
        update(&graph);
        assert_eq!(cn.decision(1), Block);
        graph.peer_infos[1].info.hostname = Some("primary".into());
        update(&graph);
        assert_eq!(cn.decision(1), Default);
    }

    #[test]
    fn verified_authority_survives_disconnect_and_signed_empty_clears_static_policy() {
        use ZoneDecision::*;
        let local = ["cn<->hk=backup"];
        let cn = router("cn", &local, true);
        let temporary = router("cn", &local, false);
        let mut graph = topology();
        let signed = |v, name: &str, key| {
            sign_authoritative_zone_policy(v, &policy(&[&format!("cn<->hk={name}")]), key)
        };
        graph.peer_infos[1].info.authoritative_zone_policy = Some(signed(99, "tokyo", "wrong"));
        graph.peer_infos[2].info.authoritative_zone_policy = Some(signed(98, "tokyo", "key"));
        graph.peer_infos[2]
            .info
            .feature_flag
            .get_or_insert_default()
            .is_credential_peer = true;
        graph.peer_infos[3].info.authoritative_zone_policy = Some(signed(2, "primary", "key"));
        graph.peer_infos[4].info.authoritative_zone_policy = Some(signed(1, "backup", "key"));
        temporary.update(0, &graph, &DefaultRouteCostCalculator);
        assert_eq!(temporary.decision(1), Via(3));
        let update = |g: &OspfRouteSnapshot| cn.update(0, g, &DefaultRouteCostCalculator);
        update(&graph);
        assert_eq!(cn.decision(1), Via(4));
        graph.peer_infos[3].info.authoritative_zone_policy = None;
        update(&graph);
        assert_eq!(cn.decision(1), Via(4));
        graph.peer_infos[4].info.authoritative_zone_policy = Some(sign_authoritative_zone_policy(
            3,
            &ZonePolicy::default(),
            "key",
        ));
        update(&graph);
        assert_eq!(cn.decision(1), Default);
        graph.peer_infos[4].info.authoritative_zone_policy = None;
        update(&graph);
        assert_eq!(cn.decision(1), Default);
    }
}
