use std::time::Duration;

use tokio::time::{sleep, timeout};

use super::{
    conn::peer_conn::PeerConnId,
    peer_manager::{PeerManagerCore, PortablePeerManagerConfig},
};
use crate::{
    config::{NetworkIdentity, PeerId, ZonePolicy, ZoneRouteRule, peers::PeerRuntimeSnapshot},
    host::packet::{HostPacketReceiver, host_packet_channel},
    packet::{PacketType, ZCPacket},
    tunnel::ring::create_ring_tunnel_pair,
};

struct Node {
    core: Box<PeerManagerCore>,
    packets: HostPacketReceiver,
}

impl Node {
    async fn start(name: &str, zone: Option<&str>, rules: &[&str], authority: bool) -> Self {
        let mut runtime = PeerRuntimeSnapshot::default().runtime;
        runtime.network_identity = NetworkIdentity::new("zone-test".into(), "shared secret".into());
        runtime.core.node.network_name = runtime.network_identity.network_name.clone();
        runtime.core.node.hostname = Some(name.into());
        let mut config = PortablePeerManagerConfig::new(runtime);
        config.snapshot.flags.p2p_only = false;
        config.snapshot.zone = zone.map(str::to_owned);
        config.snapshot.zone_policy_authority = authority;
        config.snapshot.zone_policy = ZonePolicy::from_rules(
            rules
                .iter()
                .map(|spec| ZoneRouteRule::parse_cli_spec(spec).unwrap())
                .collect(),
        )
        .unwrap();
        let (sender, packets) = host_packet_channel();
        let core = Box::new(PeerManagerCore::new_portable_for_test(config, sender).unwrap());
        core.run().await.unwrap();
        Self { core, packets }
    }

    fn id(&self) -> PeerId {
        self.core.my_peer_id()
    }

    async fn connect(&self, other: &Self) -> PeerConnId {
        let (client, server) = create_ring_tunnel_pair();
        let (outgoing, incoming) = tokio::join!(
            Box::pin(self.core.add_client_tunnel(client)),
            Box::pin(other.core.add_tunnel_as_server(server))
        );
        incoming.unwrap();
        outgoing.unwrap().1
    }

    async fn wait_route(&self, dst: &Self, expected: Option<PeerId>) {
        timeout(Duration::from_secs(15), async {
            loop {
                let routes = self.core.list_route_snapshots().await;
                let hop = routes
                    .iter()
                    .find(|r| r.peer_id == dst.id())
                    .map(|r| r.next_hop_peer_id);
                if hop == expected {
                    return;
                }
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "{} -> {} never converged to {expected:?}",
                self.id(),
                dst.id()
            )
        });
        assert!(self.core.has_directly_connected_conn(dst.id()));
    }

    const DATA: &'static [u8] = &[
        0x45, 0, 0, 20, 0, 0, 0, 0, 64, 253, 0, 0, 10, 0, 0, 1, 10, 0, 0, 2,
    ];

    fn packet(&self, dst: &Self) -> ZCPacket {
        let mut packet = ZCPacket::new_with_payload(Self::DATA);
        packet.fill_peer_manager_hdr(self.id(), dst.id(), PacketType::Data as u8);
        packet
    }

    async fn deliver(&self, dst: &mut Self, hops: u8, latency_first: bool) {
        let mut packet = self.packet(dst);
        packet
            .mut_peer_manager_header()
            .unwrap()
            .set_latency_first(latency_first);
        self.core
            .send_msg_for_proxy(packet, dst.id())
            .await
            .unwrap();
        let received = timeout(Duration::from_secs(5), dst.packets.recv())
            .await
            .unwrap()
            .unwrap()
            .into_core_packet();
        assert_eq!(received.payload(), Self::DATA);
        let header = received.peer_manager_header().unwrap();
        assert_eq!(header.from_peer_id.get(), self.id());
        assert_eq!(header.to_peer_id.get(), dst.id());
        assert_eq!(header.forward_counter, hops);
    }
}

#[tokio::test]
async fn zone_relay_overrides_live_direct_link_and_respects_loss_policy() {
    // Different local policies exercise both loss modes on the same physical link.
    let mut cn = Node::start("mainland", Some("cn"), &["cn<->hk=opt-hk:strict"], false).await;
    let mut hk = Node::start("hongkong", Some("hk"), &["cn<->hk=opt-hk:fallback"], false).await;
    let mut jp = Node::start("japan", Some("jp"), &[], false).await;
    let relay = Node::start("opt-hk", None, &[], false).await;
    cn.connect(&hk).await;
    hk.connect(&jp).await;
    let cn_link = cn.connect(&relay).await;
    let hk_link = hk.connect(&relay).await;

    cn.wait_route(&hk, Some(relay.id())).await;
    assert!(!cn.core.allows_direct_peer(hk.id()));
    hk.wait_route(&cn, Some(relay.id())).await;
    hk.wait_route(&jp, Some(jp.id())).await;
    cn.deliver(&mut hk, 2, true).await;
    hk.deliver(&mut cn, 2, false).await;
    hk.deliver(&mut jp, 1, false).await;

    cn.core.close_peer_conn(relay.id(), &cn_link).await.unwrap();
    hk.core.close_peer_conn(relay.id(), &hk_link).await.unwrap();
    cn.wait_route(&hk, None).await;
    hk.wait_route(&cn, Some(cn.id())).await;
    assert!(hk.core.allows_direct_peer(cn.id()));
    assert!(cn.core.get_route().get_peer_info(hk.id()).await.is_some());
    assert!(
        cn.core
            .send_msg_for_proxy(cn.packet(&hk), hk.id())
            .await
            .is_err()
    );
    hk.deliver(&mut cn, 1, false).await;

    for node in [&cn, &hk, &jp, &relay] {
        node.core.clear_resources().await;
    }
}

#[tokio::test]
async fn zone_only_clients_learn_relay_from_ospf() {
    let cn = Node::start("mainland", Some("cn"), &[], false).await;
    let mut hk = Node::start("hongkong", Some("hk"), &[], false).await;
    let relay = Node::start("opt-hk", None, &["cn<->hk=opt-hk"], true).await;
    cn.connect(&hk).await;
    cn.wait_route(&hk, Some(hk.id())).await;
    cn.connect(&relay).await;
    hk.connect(&relay).await;
    cn.wait_route(&hk, Some(relay.id())).await;
    hk.wait_route(&cn, Some(relay.id())).await;
    cn.deliver(&mut hk, 2, false).await;
    for node in [&cn, &hk, &relay] {
        node.core.clear_resources().await;
    }
}
