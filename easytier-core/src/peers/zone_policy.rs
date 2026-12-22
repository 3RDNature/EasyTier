//! Zone-aware OSPF route projection.
//!
//! Keeps all zone-constrained graph filtering and 2-stage layered Dijkstra
//! isolated from `peer_ospf_route.rs` so upstream merges stay minimal.

use std::collections::{BTreeSet, HashMap};

use petgraph::{
    Directed, Graph,
    algo::dijkstra,
    graph::NodeIndex,
    visit::{EdgeRef, IntoNodeReferences},
};

use crate::{
    config::{PeerId, ZonePolicy, ZoneRouteRule, zone::verify_authoritative_zone_policy},
    peers::route::{
        RouteCostCalculatorInterface,
        graph_algo::dijkstra_with_first_hop,
        peer_ospf_route::{
            AVOID_RELAY_COST, DISABLED_RELAY_COST, NextHopMap, OspfNextHopInfo, OspfRouteSnapshot,
            OspfRouteSnapshotLookup, Version,
        },
    },
};

/// Resolves the effective `ZonePolicy` for this node from the OSPF topology snapshot.
///
/// - Scans all active peers (`version != 0`) for a verified `authoritative_zone_policy`.
/// - Selects the highest `version` (tie-breaking by lowest `peer_id` for cluster-wide determinism).
/// - Falls back to `local_policy` when no verified authoritative policy is present in OSPF.
pub(crate) fn resolve_effective_zone_policy(
    snapshot: &OspfRouteSnapshot,
    local_policy: &ZonePolicy,
    local_network_secret: Option<&str>,
) -> ZonePolicy {
    let mut best: Option<(u64, PeerId, ZonePolicy)> = None;
    for entry in &snapshot.peer_infos {
        if entry.info.version == 0 {
            continue;
        }
        let Some(auth_pb) = entry.info.authoritative_zone_policy.as_ref() else {
            continue;
        };
        let is_credential_peer = entry
            .info
            .feature_flag
            .as_ref()
            .is_some_and(|flags| flags.is_credential_peer);
        let Some((version, policy)) =
            verify_authoritative_zone_policy(auth_pb, is_credential_peer, local_network_secret)
        else {
            continue;
        };
        let replace = match &best {
            None => true,
            Some((best_ver, best_pid, _)) => {
                version > *best_ver || (version == *best_ver && entry.peer_id < *best_pid)
            }
        };
        if replace {
            best = Some((version, entry.peer_id, policy));
        }
    }

    best.map(|(_, _, policy)| policy)
        .unwrap_or_else(|| local_policy.clone())
}

type LayeredNode = (PeerId, bool); // (peer_id, passed_designated_relay)
type LayeredGraph = Graph<LayeredNode, u64, Directed>;

fn peer_zone<'a>(lookup: &'a OspfRouteSnapshotLookup<'a>, peer_id: PeerId) -> Option<&'a str> {
    lookup
        .peer_info(peer_id)
        .and_then(|info| info.zone.as_deref())
        .map(str::trim)
        .filter(|zone| !zone.is_empty())
}

fn peer_hostname<'a>(lookup: &'a OspfRouteSnapshotLookup<'a>, peer_id: PeerId) -> &'a str {
    lookup
        .peer_info(peer_id)
        .and_then(|info| info.hostname.as_deref())
        .unwrap_or_default()
}

/// Recomputes `least_hop_map` and `least_cost_map` entries for destination peers
/// whose `(local_zone, dst_zone)` matches a `ZoneRouteRule` in `policy`.
///
/// For any unconstrained peer (same zone, untagged, zone pair without a rule,
/// or a peer that is itself a designated relay for the rule), the standard OSPF
/// entries already computed in `least_hop_map` / `least_cost_map` are left untouched.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_zone_routes<T: RouteCostCalculatorInterface>(
    my_peer_id: PeerId,
    policy: &ZonePolicy,
    snapshot: &OspfRouteSnapshot,
    lookup: &OspfRouteSnapshotLookup<'_>,
    cost_calc: &T,
    version: Version,
    least_hop_map: &NextHopMap,
    least_cost_map: &NextHopMap,
) {
    if policy.is_empty() {
        return;
    }
    let Some(local_zone) = peer_zone(lookup, my_peer_id) else {
        return;
    };

    // Group constrained destination peers by their normalized destination zone.
    let mut constrained_dst_zones = BTreeSet::new();
    for entry in &snapshot.peer_infos {
        if entry.info.version == 0 || entry.peer_id == my_peer_id {
            continue;
        }
        let Some(dst_zone) = peer_zone(lookup, entry.peer_id) else {
            continue;
        };
        if policy
            .matching_rule(Some(local_zone), Some(dst_zone))
            .is_some()
        {
            constrained_dst_zones.insert(dst_zone.to_ascii_lowercase());
        }
    }

    for dst_zone in constrained_dst_zones {
        let Some(rule) = policy.matching_rule(Some(local_zone), Some(&dst_zone)) else {
            continue;
        };
        apply_rule_for_dst_zone(
            my_peer_id,
            local_zone,
            &dst_zone,
            rule,
            snapshot,
            lookup,
            cost_calc,
            version,
            least_hop_map,
            least_cost_map,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_rule_for_dst_zone<T: RouteCostCalculatorInterface>(
    my_peer_id: PeerId,
    local_zone: &str,
    dst_zone: &str,
    rule: &ZoneRouteRule,
    snapshot: &OspfRouteSnapshot,
    lookup: &OspfRouteSnapshotLookup<'_>,
    cost_calc: &T,
    version: Version,
    least_hop_map: &NextHopMap,
    least_cost_map: &NextHopMap,
) {
    // Map each authorized relay peer_id -> its priority rank in `rule.relays`.
    let mut relay_ranks: HashMap<PeerId, usize> = HashMap::new();
    let mut target_peers: Vec<PeerId> = Vec::new();
    let mut active_peers: Vec<PeerId> = Vec::new();
    let mut has_overlay = false;

    for entry in &snapshot.peer_infos {
        if entry.info.version == 0 {
            continue;
        }
        let pid = entry.peer_id;
        active_peers.push(pid);
        if lookup.feature_flags(pid).overlay_owner_peer_id.is_some() {
            has_overlay = true;
        }
        let hostname = peer_hostname(lookup, pid);
        if let Some(rank) = rule.relay_rank(hostname) {
            relay_ranks.insert(pid, rank);
        }
    }

    for &pid in &active_peers {
        if pid == my_peer_id || relay_ranks.contains_key(&pid) {
            continue;
        }
        if peer_zone(lookup, pid).is_some_and(|z| z.eq_ignore_ascii_case(dst_zone)) {
            target_peers.push(pid);
        }
    }

    if target_peers.is_empty() {
        return;
    }

    let mut graph = LayeredGraph::with_capacity(active_peers.len() * 2, 0);
    let mut node_indices: HashMap<LayeredNode, NodeIndex> =
        HashMap::with_capacity(active_peers.len() * 2);

    for &pid in &active_peers {
        node_indices.insert((pid, false), graph.add_node((pid, false)));
        node_indices.insert((pid, true), graph.add_node((pid, true)));
    }

    let start_passed = relay_ranks.contains_key(&my_peer_id);
    let Some(&start_idx) = node_indices.get(&(my_peer_id, start_passed)) else {
        return;
    };

    let fallback_cost = (rule.relays.len() as u64 + 16) * AVOID_RELAY_COST;

    for &src_peer_id in &active_peers {
        if src_peer_id != my_peer_id && snapshot.suppressed_peer_ids.contains(&src_peer_id) {
            continue;
        }
        let Some(connections) = lookup.conn_map_entry(src_peer_id) else {
            continue;
        };

        let flags = lookup.feature_flags(src_peer_id);
        let restricted_owner = flags.overlay_owner_peer_id.filter(|owner| {
            *owner != my_peer_id && lookup.feature_flags(*owner).disable_relay_data
        });
        let base_avoid = if flags.avoid_relay_data {
            AVOID_RELAY_COST
        } else {
            0
        };

        let src_stage0 = node_indices[&(src_peer_id, false)];
        let src_stage1 = node_indices[&(src_peer_id, true)];

        for &dst_peer_id in &connections.connected_peers {
            let Some(&dst_stage0) = node_indices.get(&(dst_peer_id, false)) else {
                continue;
            };
            let dst_stage1 = node_indices[&(dst_peer_id, true)];

            let raw_cost = cost_calc.calculate_cost(src_peer_id, dst_peer_id) as u64;
            let disabled = flags.disable_relay_data
                || restricted_owner.is_some_and(|owner| owner != dst_peer_id);
            let relay_penalty = if disabled && has_overlay {
                DISABLED_RELAY_COST
            } else if disabled {
                DISABLED_RELAY_COST
            } else {
                base_avoid
            };
            let edge_weight = raw_cost.saturating_add(relay_penalty);

            let dst_is_relay = relay_ranks.get(&dst_peer_id).copied();
            let dst_in_src_zone =
                peer_zone(lookup, dst_peer_id).is_some_and(|z| z.eq_ignore_ascii_case(local_zone));
            let dst_in_dst_zone =
                peer_zone(lookup, dst_peer_id).is_some_and(|z| z.eq_ignore_ascii_case(dst_zone));

            // Stage 0 (before reaching a designated relay):
            if let Some(rank) = dst_is_relay {
                let rank_penalty = (rank as u64).saturating_mul(AVOID_RELAY_COST);
                graph.add_edge(src_stage0, dst_stage1, edge_weight.saturating_add(rank_penalty));
            } else if dst_in_src_zone {
                graph.add_edge(src_stage0, dst_stage0, edge_weight);
            } else if !rule.strict {
                graph.add_edge(
                    src_stage0,
                    dst_stage1,
                    edge_weight.saturating_add(fallback_cost),
                );
            }

            // Stage 1 (after reaching a designated relay):
            if dst_is_relay.is_some() || dst_in_dst_zone {
                graph.add_edge(src_stage1, dst_stage1, edge_weight);
            } else if !rule.strict {
                graph.add_edge(
                    src_stage1,
                    dst_stage1,
                    edge_weight.saturating_add(fallback_cost),
                );
            }
        }
    }

    let least_hop_results = compute_least_hop_layered(&graph, start_idx, version);
    let least_cost_results = compute_least_cost_layered(&graph, start_idx, version);

    for dst_peer_id in target_peers {
        let target_node = node_indices[&(dst_peer_id, true)];
        if let Some(info) = least_hop_results.get(&target_node) {
            least_hop_map.insert(dst_peer_id, *info);
        } else {
            least_hop_map.remove(&dst_peer_id);
        }

        if let Some(info) = least_cost_results.get(&target_node) {
            least_cost_map.insert(dst_peer_id, *info);
        } else {
            least_cost_map.remove(&dst_peer_id);
        }
    }
}

fn compute_least_hop_layered(
    graph: &LayeredGraph,
    start_node: NodeIndex,
    version: Version,
) -> HashMap<NodeIndex, OspfNextHopInfo> {
    let normalize_edge_cost =
        |e: petgraph::graph::EdgeReference<u64>| *e.weight() / AVOID_RELAY_COST * AVOID_RELAY_COST + 1;
    let path_len_map = dijkstra(graph, start_node, None, normalize_edge_cost);

    let mut subgraph: LayeredGraph = LayeredGraph::with_capacity(graph.node_count(), 0);
    let mut index_map: HashMap<NodeIndex, NodeIndex> = HashMap::with_capacity(graph.node_count());
    let mut reverse_map: HashMap<NodeIndex, NodeIndex> = HashMap::with_capacity(graph.node_count());
    for (node_idx, weight) in graph.node_references() {
        let new_idx = subgraph.add_node(*weight);
        index_map.insert(node_idx, new_idx);
        reverse_map.insert(new_idx, node_idx);
    }

    for edge in graph.edge_references() {
        let (src, tgt) = graph.edge_endpoints(edge.id()).unwrap();
        let (Some(src_len), Some(tgt_len)) = (path_len_map.get(&src), path_len_map.get(&tgt)) else {
            continue;
        };
        if *src_len + normalize_edge_cost(edge) == *tgt_len {
            subgraph.add_edge(index_map[&src], index_map[&tgt], *edge.weight());
        }
    }

    let sub_start = index_map[&start_node];
    let sub_results = compute_least_cost_layered(&subgraph, sub_start, version);
    sub_results
        .into_iter()
        .map(|(sub_idx, info)| (reverse_map[&sub_idx], info))
        .collect()
}

fn compute_least_cost_layered(
    graph: &LayeredGraph,
    start_node: NodeIndex,
    version: Version,
) -> HashMap<NodeIndex, OspfNextHopInfo> {
    let (costs, next_hops) = dijkstra_with_first_hop(graph, start_node, |e| *e.weight());
    let mut results = HashMap::with_capacity(next_hops.len());
    for (dst, (next_hop, path_len)) in next_hops {
        let Some(&cost) = costs.get(&dst) else {
            continue;
        };
        let next_hop_peer_id = graph[next_hop].0;
        results.insert(
            dst,
            OspfNextHopInfo {
                next_hop_peer_id,
                path_latency: (cost % AVOID_RELAY_COST) as i32,
                path_len,
                version,
            },
        );
    }
    results
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, HashMap};

    use crate::{
        config::{PeerId, ZonePolicy, ZoneRouteRule},
        peers::route::{
            NextHopPolicy, RouteCostCalculatorInterface,
            peer_ospf_route::{
                OspfPeerConnInfo, OspfPeerInfo, OspfRouteSnapshot, OspfRouteTable,
            },
        },
        proto::peer_rpc::RoutePeerInfo,
    };

    struct MapCostCalc(HashMap<(PeerId, PeerId), i32>);

    impl RouteCostCalculatorInterface for MapCostCalc {
        fn calculate_cost(&self, src: PeerId, dst: PeerId) -> i32 {
            self.0
                .get(&(src, dst))
                .or_else(|| self.0.get(&(dst, src)))
                .copied()
                .unwrap_or(10)
        }
    }

    fn peer(id: PeerId, hostname: &str, zone: Option<&str>) -> OspfPeerInfo {
        OspfPeerInfo {
            peer_id: id,
            info: RoutePeerInfo {
                peer_id: id,
                hostname: Some(hostname.to_owned()),
                zone: zone.map(ToOwned::to_owned),
                version: 1,
                ..Default::default()
            },
        }
    }

    fn build_snapshot(
        peers: Vec<OspfPeerInfo>,
        undirected_edges: &[(PeerId, PeerId)],
    ) -> OspfRouteSnapshot {
        let mut adj: HashMap<PeerId, BTreeSet<PeerId>> = HashMap::new();
        for p in &peers {
            adj.entry(p.peer_id).or_default();
        }
        for &(a, b) in undirected_edges {
            adj.entry(a).or_default().insert(b);
            adj.entry(b).or_default().insert(a);
        }
        let conn_map = adj
            .into_iter()
            .map(|(peer_id, connected_peers)| OspfPeerConnInfo {
                peer_id,
                connected_peers,
            })
            .collect();
        OspfRouteSnapshot {
            peer_infos: peers,
            conn_map,
            suppressed_peer_ids: BTreeSet::new(),
            version: 1,
        }
    }

    fn route_table_for(
        my_id: PeerId,
        snapshot: &OspfRouteSnapshot,
        costs: &MapCostCalc,
        policy: &ZonePolicy,
    ) -> OspfRouteTable {
        let table = OspfRouteTable::new();
        table.build_from_snapshot_with_zone_policy(my_id, snapshot, costs, policy);
        table
    }

    #[test]
    fn cn_hk_and_cn_jp_use_distinct_optimized_relays_while_hk_jp_stays_direct() {
        const CN: PeerId = 1;
        const HK: PeerId = 2;
        const JP: PeerId = 3;
        const OPT_HK: PeerId = 10;
        const OPT_JP: PeerId = 11;
        const PUBLIC_RELAY: PeerId = 20;

        let peers = vec![
            peer(CN, "cn-1", Some("cn")),
            peer(HK, "hk-1", Some("hk")),
            peer(JP, "jp-1", Some("jp")),
            peer(OPT_HK, "opt-hk", None),
            peer(OPT_JP, "opt-jp", None),
            peer(PUBLIC_RELAY, "public-relay", None),
        ];
        // Even if direct cross-zone links and a public relay exist in the graph,
        // zone policy must keep CN<->HK on OPT_HK, CN<->JP on OPT_JP, and HK<->JP direct.
        let edges = [
            (CN, HK),
            (CN, JP),
            (HK, JP),
            (CN, OPT_HK),
            (OPT_HK, HK),
            (CN, OPT_JP),
            (OPT_JP, JP),
            (CN, PUBLIC_RELAY),
            (HK, PUBLIC_RELAY),
            (JP, PUBLIC_RELAY),
        ];
        let snapshot = build_snapshot(peers, &edges);
        let costs = MapCostCalc(HashMap::from([
            ((CN, HK), 200),
            ((CN, JP), 250),
            ((HK, JP), 45),
            ((CN, OPT_HK), 20),
            ((OPT_HK, HK), 10),
            ((CN, OPT_JP), 35),
            ((OPT_JP, JP), 15),
            ((CN, PUBLIC_RELAY), 15),
            ((PUBLIC_RELAY, HK), 15),
            ((PUBLIC_RELAY, JP), 15),
        ]));
        let policy = ZonePolicy::from_rules(vec![
            ZoneRouteRule::parse_cli_spec("cn<->hk=opt-hk").unwrap(),
            ZoneRouteRule::parse_cli_spec("cn<->jp=opt-jp").unwrap(),
        ])
        .unwrap();

        let cn_table = route_table_for(CN, &snapshot, &costs, &policy);
        assert_eq!(cn_table.get_next_hop(HK).unwrap().next_hop_peer_id, OPT_HK);
        assert_eq!(cn_table.get_next_hop(HK).unwrap().path_latency, 30);
        assert_eq!(
            cn_table
                .get_next_hop_with_policy(HK, NextHopPolicy::LeastCost)
                .unwrap()
                .next_hop_peer_id,
            OPT_HK
        );
        assert_eq!(cn_table.get_next_hop(JP).unwrap().next_hop_peer_id, OPT_JP);
        assert_eq!(cn_table.get_next_hop(JP).unwrap().path_latency, 50);

        // Symmetric return path from HK -> CN via OPT_HK, while HK -> JP stays direct!
        let hk_table = route_table_for(HK, &snapshot, &costs, &policy);
        assert_eq!(hk_table.get_next_hop(CN).unwrap().next_hop_peer_id, OPT_HK);
        assert_eq!(hk_table.get_next_hop(JP).unwrap().next_hop_peer_id, JP);
        assert_eq!(hk_table.get_next_hop(JP).unwrap().path_len, 1);

        // Symmetric return path from JP -> CN via OPT_JP, while JP -> HK stays direct!
        let jp_table = route_table_for(JP, &snapshot, &costs, &policy);
        assert_eq!(jp_table.get_next_hop(CN).unwrap().next_hop_peer_id, OPT_JP);
        assert_eq!(jp_table.get_next_hop(HK).unwrap().next_hop_peer_id, HK);
    }

    #[test]
    fn primary_backup_relay_priority_failover_and_strict_fail_closed() {
        const CN: PeerId = 1;
        const HK: PeerId = 2;
        const OPT_HK_1: PeerId = 10;
        const OPT_HK_2: PeerId = 11;
        const PUBLIC_RELAY: PeerId = 20;

        let peers = vec![
            peer(CN, "cn-1", Some("cn")),
            peer(HK, "hk-1", Some("hk")),
            peer(OPT_HK_1, "opt-hk-1", None),
            peer(OPT_HK_2, "opt-hk-2", None),
            peer(PUBLIC_RELAY, "public-relay", None),
        ];
        let costs = MapCostCalc(HashMap::from([
            ((CN, OPT_HK_1), 30),
            ((OPT_HK_1, HK), 20), // total 50ms
            ((CN, OPT_HK_2), 15),
            ((OPT_HK_2, HK), 15), // total 30ms (faster, but backup!)
            ((CN, PUBLIC_RELAY), 10),
            ((PUBLIC_RELAY, HK), 10),
            ((CN, HK), 5),
        ]));
        let policy = ZonePolicy::from_rules(vec![
            ZoneRouteRule::parse_cli_spec("cn<->hk=opt-hk-1,opt-hk-2:strict").unwrap(),
        ])
        .unwrap();

        // 1. Both primary and backup online -> primary wins despite higher latency.
        let snap_both = build_snapshot(
            peers.clone(),
            &[
                (CN, OPT_HK_1),
                (OPT_HK_1, HK),
                (CN, OPT_HK_2),
                (OPT_HK_2, HK),
                (CN, PUBLIC_RELAY),
                (PUBLIC_RELAY, HK),
                (CN, HK),
            ],
        );
        let t_both = route_table_for(CN, &snap_both, &costs, &policy);
        assert_eq!(t_both.get_next_hop(HK).unwrap().next_hop_peer_id, OPT_HK_1);
        assert_eq!(t_both.get_next_hop(HK).unwrap().path_latency, 50);
        assert_eq!(
            t_both
                .get_next_hop_with_policy(HK, NextHopPolicy::LeastCost)
                .unwrap()
                .next_hop_peer_id,
            OPT_HK_1
        );

        // 2. Primary offline -> automatically fails over to backup opt-hk-2.
        let snap_backup = build_snapshot(
            peers.clone(),
            &[
                (CN, OPT_HK_2),
                (OPT_HK_2, HK),
                (CN, PUBLIC_RELAY),
                (PUBLIC_RELAY, HK),
                (CN, HK),
            ],
        );
        let t_backup = route_table_for(CN, &snap_backup, &costs, &policy);
        assert_eq!(
            t_backup.get_next_hop(HK).unwrap().next_hop_peer_id,
            OPT_HK_2
        );
        assert_eq!(t_backup.get_next_hop(HK).unwrap().path_latency, 30);

        // 3. Both primary & backup offline -> strict fail-closed (no leak via public relay or direct).
        let snap_down = build_snapshot(
            peers,
            &[(CN, PUBLIC_RELAY), (PUBLIC_RELAY, HK), (CN, HK)],
        );
        let t_down = route_table_for(CN, &snap_down, &costs, &policy);
        assert!(t_down.get_next_hop(HK).is_none());
        assert!(
            t_down
                .get_next_hop_with_policy(HK, NextHopPolicy::LeastCost)
                .is_none()
        );
    }

    #[test]
    fn non_strict_fallback_uses_relay_first_and_falls_back_when_down() {
        const CN: PeerId = 1;
        const HK: PeerId = 2;
        const OPT_HK: PeerId = 10;

        let peers = vec![
            peer(CN, "cn-1", Some("cn")),
            peer(HK, "hk-1", Some("hk")),
            peer(OPT_HK, "opt-hk", None),
        ];
        let costs = MapCostCalc(HashMap::from([
            ((CN, OPT_HK), 30),
            ((OPT_HK, HK), 20),
            ((CN, HK), 10),
        ]));
        let policy = ZonePolicy::from_rules(vec![
            ZoneRouteRule::parse_cli_spec("cn<->hk=opt-hk:fallback").unwrap(),
        ])
        .unwrap();

        let snap_up = build_snapshot(peers.clone(), &[(CN, OPT_HK), (OPT_HK, HK), (CN, HK)]);
        let t_up = route_table_for(CN, &snap_up, &costs, &policy);
        assert_eq!(t_up.get_next_hop(HK).unwrap().next_hop_peer_id, OPT_HK);

        let snap_down = build_snapshot(peers, &[(CN, HK)]);
        let t_down = route_table_for(CN, &snap_down, &costs, &policy);
        assert_eq!(t_down.get_next_hop(HK).unwrap().next_hop_peer_id, HK);
    }

    #[test]
    fn multi_hop_intra_zone_path_and_in_zone_relay_are_loop_free() {
        const CN_LEAF: PeerId = 1;
        const CN_HUB: PeerId = 2;
        const OPT_HK_IN_CN: PeerId = 3; // relay itself tagged with zone="cn"
        const HK_HUB: PeerId = 4;
        const HK_LEAF: PeerId = 5;

        let peers = vec![
            peer(CN_LEAF, "cn-leaf", Some("cn")),
            peer(CN_HUB, "cn-hub", Some("cn")),
            peer(OPT_HK_IN_CN, "opt-hk", Some("cn")),
            peer(HK_HUB, "hk-hub", Some("hk")),
            peer(HK_LEAF, "hk-leaf", Some("hk")),
        ];
        let edges = [
            (CN_LEAF, CN_HUB),
            (CN_HUB, OPT_HK_IN_CN),
            (OPT_HK_IN_CN, HK_HUB),
            (HK_HUB, HK_LEAF),
            // Direct shortcut that must NOT be used by CN_LEAF or CN_HUB
            (CN_LEAF, HK_LEAF),
        ];
        let snapshot = build_snapshot(peers, &edges);
        let costs = MapCostCalc(HashMap::new());
        let policy = ZonePolicy::from_rules(vec![
            ZoneRouteRule::parse_cli_spec("cn<->hk=opt-hk").unwrap(),
        ])
        .unwrap();

        // Walk hop-by-hop from CN_LEAF -> HK_LEAF
        let expected_forward = [
            (CN_LEAF, CN_HUB),
            (CN_HUB, OPT_HK_IN_CN),
            (OPT_HK_IN_CN, HK_HUB),
            (HK_HUB, HK_LEAF),
        ];
        for (curr, expected_next) in expected_forward {
            let table = route_table_for(curr, &snapshot, &costs, &policy);
            assert_eq!(
                table.get_next_hop(HK_LEAF).unwrap().next_hop_peer_id,
                expected_next,
                "forward hop mismatch at peer {curr}"
            );
        }

        // Walk hop-by-hop reverse from HK_LEAF -> CN_LEAF
        let expected_reverse = [
            (HK_LEAF, HK_HUB),
            (HK_HUB, OPT_HK_IN_CN),
            (OPT_HK_IN_CN, CN_HUB),
            (CN_HUB, CN_LEAF),
        ];
        for (curr, expected_next) in expected_reverse {
            let table = route_table_for(curr, &snapshot, &costs, &policy);
            assert_eq!(
                table.get_next_hop(CN_LEAF).unwrap().next_hop_peer_id,
                expected_next,
                "reverse hop mismatch at peer {curr}"
            );
        }
    }

    #[test]
    fn cn_to_jp_cannot_leak_through_hk_relay_when_jp_relay_is_down() {
        const CN: PeerId = 1;
        const HK: PeerId = 2;
        const JP: PeerId = 3;
        const OPT_HK: PeerId = 10;
        const OPT_JP: PeerId = 11;

        let peers = vec![
            peer(CN, "cn-1", Some("cn")),
            peer(HK, "hk-1", Some("hk")),
            peer(JP, "jp-1", Some("jp")),
            peer(OPT_HK, "opt-hk", None),
            peer(OPT_JP, "opt-jp", None),
        ];
        // OPT_JP is disconnected, while CN -> OPT_HK -> HK -> JP is physically connected!
        let edges = [(CN, OPT_HK), (OPT_HK, HK), (HK, JP)];
        let snapshot = build_snapshot(peers, &edges);
        let costs = MapCostCalc(HashMap::new());
        let policy = ZonePolicy::from_rules(vec![
            ZoneRouteRule::parse_cli_spec("cn<->hk=opt-hk").unwrap(),
            ZoneRouteRule::parse_cli_spec("cn<->jp=opt-jp").unwrap(),
        ])
        .unwrap();

        let cn_table = route_table_for(CN, &snapshot, &costs, &policy);
        // CN -> HK works via OPT_HK
        assert_eq!(cn_table.get_next_hop(HK).unwrap().next_hop_peer_id, OPT_HK);
        // CN -> JP MUST NOT leak via OPT_HK -> HK -> JP!
        assert!(cn_table.get_next_hop(JP).is_none());
    }

    #[test]
    fn authoritative_ospf_policy_applies_to_clients_with_no_local_rules() {
        use crate::config::zone::sign_authoritative_zone_policy;

        const CN: PeerId = 1;
        const HK: PeerId = 2;
        const OPT_HK: PeerId = 10;
        const AUTHORITY: PeerId = 99;
        const SECRET: &str = "shared-network-secret";

        let published_policy = ZonePolicy::from_rules(vec![
            ZoneRouteRule::parse_cli_spec("cn<->hk=opt-hk").unwrap(),
        ])
        .unwrap();
        let signed = sign_authoritative_zone_policy(1, &published_policy, SECRET);

        let mut authority_peer = peer(AUTHORITY, "authority-node", None);
        authority_peer.info.authoritative_zone_policy = Some(signed);

        let peers = vec![
            peer(CN, "cn-1", Some("cn")),
            peer(HK, "hk-1", Some("hk")),
            peer(OPT_HK, "opt-hk", None),
            authority_peer,
        ];
        let edges = [(CN, HK), (CN, OPT_HK), (OPT_HK, HK), (CN, AUTHORITY)];
        let snapshot = build_snapshot(peers, &edges);
        let costs = MapCostCalc(HashMap::new());

        // Client has NO local zone_routes — only its own zone="cn" and network_secret!
        let table = OspfRouteTable::new();
        table.build_from_snapshot_with_zone_context(
            CN,
            &snapshot,
            &costs,
            &ZonePolicy::default(),
            Some(SECRET),
        );

        assert_eq!(table.get_next_hop(HK).unwrap().next_hop_peer_id, OPT_HK);
        // Effective policy cached on OspfRouteTable also blocks direct P2P cn <-> hk!
        let effective = table.effective_zone_policy();
        assert!(!effective.allows_direct_link(Some("cn"), "cn-1", Some("hk"), "hk-1"));
        assert!(effective.allows_direct_link(Some("cn"), "cn-1", None, "opt-hk"));
    }

    #[test]
    fn authoritative_policy_rejects_bad_hmac_and_credential_peers_and_picks_highest_version() {
        use crate::config::zone::sign_authoritative_zone_policy;
        use crate::proto::common::PeerFeatureFlag;

        const CN: PeerId = 1;
        const HK: PeerId = 2;
        const OPT_OLD: PeerId = 10;
        const OPT_NEW: PeerId = 11;
        const OPT_EVIL: PeerId = 12;
        const AUTH_V1: PeerId = 50;
        const AUTH_V2: PeerId = 51;
        const FAKE_CRED: PeerId = 52;
        const FAKE_HMAC: PeerId = 53;
        const SECRET: &str = "shared-network-secret";

        let p_v1 = ZonePolicy::from_rules(vec![
            ZoneRouteRule::parse_cli_spec("cn<->hk=opt-old").unwrap(),
        ])
        .unwrap();
        let p_v2 = ZonePolicy::from_rules(vec![
            ZoneRouteRule::parse_cli_spec("cn<->hk=opt-new").unwrap(),
        ])
        .unwrap();
        let p_evil = ZonePolicy::from_rules(vec![
            ZoneRouteRule::parse_cli_spec("cn<->hk=opt-evil").unwrap(),
        ])
        .unwrap();

        let mut auth1 = peer(AUTH_V1, "auth-1", None);
        auth1.info.authoritative_zone_policy =
            Some(sign_authoritative_zone_policy(1, &p_v1, SECRET));

        let mut auth2 = peer(AUTH_V2, "auth-2", None);
        auth2.info.authoritative_zone_policy =
            Some(sign_authoritative_zone_policy(2, &p_v2, SECRET));

        // Credential peer claiming version 999 -> MUST be rejected
        let mut fake_cred = peer(FAKE_CRED, "cred-peer", None);
        fake_cred.info.feature_flag = Some(PeerFeatureFlag {
            is_credential_peer: true,
            ..Default::default()
        });
        fake_cred.info.authoritative_zone_policy =
            Some(sign_authoritative_zone_policy(999, &p_evil, SECRET));

        // Wrong secret HMAC claiming version 999 -> MUST be rejected
        let mut fake_hmac = peer(FAKE_HMAC, "bad-hmac", None);
        fake_hmac.info.authoritative_zone_policy =
            Some(sign_authoritative_zone_policy(999, &p_evil, "wrong-secret"));

        let peers = vec![
            peer(CN, "cn-1", Some("cn")),
            peer(HK, "hk-1", Some("hk")),
            peer(OPT_OLD, "opt-old", None),
            peer(OPT_NEW, "opt-new", None),
            peer(OPT_EVIL, "opt-evil", None),
            auth1,
            auth2,
            fake_cred,
            fake_hmac,
        ];
        let edges = [
            (CN, OPT_OLD),
            (OPT_OLD, HK),
            (CN, OPT_NEW),
            (OPT_NEW, HK),
            (CN, OPT_EVIL),
            (OPT_EVIL, HK),
            (CN, AUTH_V1),
            (CN, AUTH_V2),
            (CN, FAKE_CRED),
            (CN, FAKE_HMAC),
        ];
        let snapshot = build_snapshot(peers, &edges);
        let costs = MapCostCalc(HashMap::new());

        let table = OspfRouteTable::new();
        table.build_from_snapshot_with_zone_context(
            CN,
            &snapshot,
            &costs,
            &ZonePolicy::default(),
            Some(SECRET),
        );

        // Version 2 valid authority wins; v1 is superseded and forged v999 entries are rejected!
        assert_eq!(table.get_next_hop(HK).unwrap().next_hop_peer_id, OPT_NEW);
    }
}
