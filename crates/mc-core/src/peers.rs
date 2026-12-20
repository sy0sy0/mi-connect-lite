//! Discovery and cache policy. Hosts provide scan results and a clock.

use std::collections::{HashMap, HashSet};

use mc_ble::BleHint;
use serde::{Deserialize, Serialize};

/// Maximum number of remembered endpoints when no limit is specified.
pub const CACHE_LIMIT: usize = 8;
/// Retain a peer across missed scans for 30 minutes.
pub const LIVE_TTL_SECS: f64 = 1800.0;

/// How an endpoint was obtained, ordered by trust.
///
/// A manually entered address that answered a `Hello` probe, or a peer that
/// accepted a connection, has proved its address works. mDNS only advertises
/// where a device believes it listens, so a later mDNS refresh or a stale scan
/// must not silently replace a proven endpoint with an unverified one while
/// the connection is alive. Release connection-only protection when it ends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerSource {
    /// Ordinary LAN discovery (mDNS, BLE hint or batch probe).
    #[default]
    Discovery,
    /// A manually entered `IP:port` confirmed by a `Hello` probe.
    Manual,
    /// The peer accepted a connection at this address.
    Connected,
}

impl PeerSource {
    /// Whether this is ordinary, unverified discovery.
    #[must_use]
    pub fn is_discovered(&self) -> bool {
        matches!(self, Self::Discovery)
    }

    /// Marks a peer as confirmed by a manual `Hello` probe.
    pub fn mark_manual(peer: &mut DiscoveredPeer) {
        peer.source = Self::Manual;
    }

    /// Marks a peer as the target of a successful connection; stronger than a
    /// manual probe, which only proves a `Hello` reply.
    pub fn mark_connected(peer: &mut DiscoveredPeer) {
        peer.source = Self::Connected;
    }
}

/// A nearby Lyra device discovered via `_lyra-mdns._udp`, BLE `FC66`, or direct probe.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DiscoveredPeer {
    /// Peer short device ID.
    pub did: String,
    /// Human-readable device model or advertised name.
    pub name: String,
    /// Peer IPv4 address.
    pub ip: String,
    /// Peer UDP/KCP link port from the mDNS `AppData` advert.
    pub port: u16,
    /// Four-hex-character account hash advertised by the peer.
    pub uid_hash_hex: String,
    /// Whether `uid_hash_hex` matches the local Xiaomi account hash.
    pub same_account: bool,
    /// How this endpoint was obtained. Older caches omit the field and default
    /// to [`PeerSource::Discovery`]; discovery peers are serialized without it
    /// so old readers keep working.
    #[serde(default, skip_serializing_if = "PeerSource::is_discovered")]
    pub source: PeerSource,
}

impl DiscoveredPeer {
    fn key(&self) -> String {
        self.did.to_ascii_uppercase()
    }

    fn address(&self) -> String {
        format!("{}:{}", self.ip, self.port)
    }

    fn is_usable(&self) -> bool {
        !self.did.trim().is_empty() && !self.ip.trim().is_empty() && self.port != 0
    }
}

/// Merges observations, keeping one usable entry per DID.
///
/// A verified (manual or connected) endpoint outranks ordinary discovery and
/// is kept even when a fresher conflicting observation arrives. Two entries of
/// equal rank keep the earlier one, so `fresh` observations replace `existing`
/// while preserving each list's ordering.
#[must_use]
pub fn remembered(
    existing: Vec<DiscoveredPeer>,
    fresh: Vec<DiscoveredPeer>,
    limit: Option<usize>,
) -> Vec<DiscoveredPeer> {
    let mut merged: Vec<DiscoveredPeer> = Vec::new();
    // `fresh` is visited first: at equal rank it replaces `existing`. A
    // stronger source replaces any weaker one whether it arrives before or
    // after, so discovery can never displace manual/connected no matter the
    // call order. Only one stronger entry can exist because it replaces the
    // first, and an entry of the same rank as a stronger one is ignored.
    for peer in fresh
        .into_iter()
        .chain(existing)
        .filter(DiscoveredPeer::is_usable)
    {
        let key = peer.key();
        match merged.iter_mut().find(|kept| kept.key() == key) {
            Some(kept) if peer.source > kept.source => *kept = peer,
            Some(_) => {}
            None => merged.push(peer),
        }
    }
    merged.truncate(limit.unwrap_or(CACHE_LIMIT));
    merged
}

/// Put same-account peers first and break ties deterministically.
pub fn sort_peers(peers: &mut [DiscoveredPeer]) {
    peers.sort_by(|left, right| {
        right
            .same_account
            .cmp(&left.same_account)
            .then_with(|| left.name.cmp(&right.name))
            .then_with(|| left.did.cmp(&right.did))
    });
}

/// Current peers and observation times in seconds, using the caller's clock.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerSnapshot {
    /// Visible peers, with one address per device.
    pub peers: Vec<DiscoveredPeer>,
    /// Last observation for each visible DID.
    pub last_seen: HashMap<String, f64>,
}

impl PeerSnapshot {
    /// Keep recent observations, then merge new observations.
    ///
    /// Within one source rank a fresh address replaces the previous one. A
    /// verified endpoint keeps its own observation time, so an ignored weaker
    /// observation cannot extend its liveness and an expired discovery result
    /// cannot take it away.
    pub fn refresh(&mut self, discovered: Vec<DiscoveredPeer>, now: f64, ttl: Option<f64>) {
        let ttl = ttl.unwrap_or(LIVE_TTL_SECS);
        let mut active: HashMap<String, (DiscoveredPeer, f64)> = HashMap::new();
        for peer in self.peers.drain(..) {
            if let Some(&seen) = self
                .last_seen
                .get(&peer.did)
                .filter(|&&time| now - time <= ttl)
            {
                active.insert(peer.key(), (peer, seen));
            }
        }
        self.last_seen.clear();
        for peer in discovered {
            let key = peer.key();
            let kept = match active.remove(&key) {
                Some((old, old_seen)) if old.source > peer.source => (old, old_seen),
                // A connected endpoint outranks a manual probe even if a user
                // retries an older manual address; manual > discovery otherwise
                // is already handled by `old.source > peer.source` above.
                _ => (peer, now),
            };
            active.insert(key, kept);
        }
        for (peer, seen) in active.into_values() {
            self.last_seen.insert(peer.did.clone(), seen);
            self.peers.push(peer);
        }
        sort_peers(&mut self.peers);
    }
}

/// What the shared verified-peer overlay needs from a peer observation.
///
/// Implemented for [`DiscoveredPeer`] and for the GPUI shell's lighter
/// `Discovered` view model, so both platforms share the same merge rules.
pub trait PeerObservation: Clone {
    /// Short device ID used to match entries.
    fn peer_did(&self) -> &str;
    /// How the endpoint was obtained.
    fn peer_source(&self) -> PeerSource;
    /// Changes the endpoint's observation source after a link transition.
    fn set_peer_source(&mut self, source: PeerSource);
}

impl PeerObservation for DiscoveredPeer {
    fn peer_did(&self) -> &str {
        &self.did
    }

    fn peer_source(&self) -> PeerSource {
        self.source
    }

    fn set_peer_source(&mut self, source: PeerSource) {
        self.source = source;
    }
}

/// Releases connection-only endpoint protection after a link is lost.
///
/// A successful connection proves an address only for that connection. Once
/// disconnected, a new discovery for the same DID must be able to replace it
/// after DHCP, roaming or a phone service restart. `None` releases every
/// connected endpoint when the service or host resumes without a live link.
/// Manual probes keep their separate precedence; unrelated DIDs are untouched.
pub fn release_connected_endpoints<T: PeerObservation>(peers: &mut [T], did: Option<&str>) {
    for peer in peers {
        if peer.peer_source() == PeerSource::Connected
            && did.is_none_or(|did| peer.peer_did().eq_ignore_ascii_case(did))
        {
            peer.set_peer_source(PeerSource::Discovery);
        }
    }
}

/// Folds a background discovery round into an already visible browser list.
///
/// Unlike [`remembered`], this keeps every discovered DID and only prevents a
/// weaker observation from displacing a stronger verified endpoint:
///
/// * An empty round keeps the previous list (discovery may be temporarily down).
/// * A stronger verified endpoint already present is kept; a conflicting weaker
///   observation for the same DID is dropped.
/// * Verified endpoints for DIDs missing from the round are appended.
/// * Unverified peers stay from the incoming round, not carried over from the
///   previous list (they age out as their observation TTL requires).
///
/// Ordering within the result is left to [`sort_peers`].
#[must_use]
pub fn overlay_verified_peers<T: PeerObservation>(discovered: Vec<T>, existing: &[T]) -> Vec<T> {
    let verified: Vec<&T> = existing
        .iter()
        .filter(|peer| !peer.peer_source().is_discovered())
        .collect();
    if discovered.is_empty() {
        return existing.to_vec();
    }
    let mut result: Vec<T> = discovered
        .into_iter()
        .filter(|peer| {
            !verified.iter().any(|trusted| {
                trusted.peer_did().eq_ignore_ascii_case(peer.peer_did())
                    && trusted.peer_source() > peer.peer_source()
            })
        })
        .collect();
    for trusted in verified {
        if result
            .iter()
            .all(|peer| !peer.peer_did().eq_ignore_ascii_case(trusted.peer_did()))
        {
            result.push(trusted.clone());
        }
    }
    result
}

/// Direct probes to run in addition to mDNS discovery.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbePlan {
    /// Unique socket addresses in priority order.
    pub targets: Vec<String>,
    /// A usable alternative discovery source exists even if mDNS failed.
    pub has_fallback: bool,
}

/// Orders probe targets: a verified cache entry for a DID seen in mDNS first,
/// then BLE hints, then cached addresses for devices absent from mDNS. Hints
/// influence ordering only; same-account authentication remains mandatory.
#[must_use]
pub fn plan_probes(
    mdns: &[DiscoveredPeer],
    mut hints: Vec<BleHint>,
    cached: &[DiscoveredPeer],
    local_did: Option<&str>,
    local_hash: Option<&str>,
) -> ProbePlan {
    let is_local = |did: &str| local_did.is_some_and(|local| local.eq_ignore_ascii_case(did));
    hints.retain(|hint| !is_local(&hint.did));
    hints.sort_by_cached_key(|hint| {
        (
            !local_hash.is_some_and(|hash| hash.eq_ignore_ascii_case(&hint.uid_hash_hex)),
            hint.did.clone(),
        )
    });
    let mut seen: HashSet<_> = mdns.iter().map(DiscoveredPeer::address).collect();
    let known: HashSet<_> = mdns.iter().map(DiscoveredPeer::key).collect();
    let verified: Vec<_> = cached
        .iter()
        .filter(|p| !is_local(&p.did) && !p.source.is_discovered() && known.contains(&p.key()))
        .map(DiscoveredPeer::address)
        .filter(|addr| seen.insert(addr.clone()))
        .collect();
    let targets = verified
        .into_iter()
        .chain(
            hints
                .iter()
                .map(|h| format!("{}:{}", h.ip, h.port))
                .chain(
                    cached
                        .iter()
                        .filter(|p| !is_local(&p.did) && !known.contains(&p.key()))
                        .map(DiscoveredPeer::address),
                )
                .filter(|addr| seen.insert(addr.clone())),
        )
        .collect();
    ProbePlan {
        targets,
        has_fallback: !hints.is_empty() || cached.iter().any(|p| !is_local(&p.did)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(did: &str, port: u16) -> DiscoveredPeer {
        DiscoveredPeer {
            did: did.into(),
            name: did.into(),
            ip: "192.0.2.1".into(),
            port,
            uid_hash_hex: "0000".into(),
            same_account: false,
            source: PeerSource::Discovery,
        }
    }

    fn manual(did: &str, port: u16) -> DiscoveredPeer {
        let mut peer = peer(did, port);
        peer.source = PeerSource::Manual;
        peer
    }

    #[test]
    fn a_manual_endpoint_survives_a_later_discovery_refresh() {
        let xiaomi = manual("9160C327", 37_977);
        let mut snapshot = PeerSnapshot::default();
        snapshot.refresh(vec![xiaomi.clone()], 0.0, None);
        // mDNS re-advertises a shifted or stale port for the same DID.
        snapshot.refresh(vec![peer("9160C327", 384)], 1.0, None);
        assert_eq!(snapshot.peers, [xiaomi]);
        assert_eq!(
            snapshot.last_seen,
            HashMap::from([("9160C327".into(), 0.0)]),
            "an ignored weaker observation must not refresh liveness"
        );
        // An observation that is only discovery still expires as before.
        let before_expiry = LIVE_TTL_SECS;
        let mut snapshot = PeerSnapshot::default();
        snapshot.refresh(vec![peer("9160C327", 384)], 0.0, None);
        snapshot.refresh(vec![], before_expiry, None);
        assert_eq!(snapshot.peers.len(), 1);
        snapshot.refresh(vec![], before_expiry + 1.0, None);
        assert_eq!(snapshot.peers, Vec::new());
    }

    #[test]
    fn merged_cache_prefers_a_manual_endpoint_over_fresh_discovery() {
        let manual_peer = manual("9160C327", 37_977);
        assert_eq!(
            remembered(vec![manual_peer.clone()], vec![peer("9160c327", 384)], None).as_slice(),
            std::slice::from_ref(&manual_peer),
            "mDNS must not overwrite a confirmed manual endpoint"
        );
        // The reverse direction also keeps the verified endpoint.
        assert_eq!(
            remembered(vec![peer("9160c327", 384)], vec![manual_peer.clone()], None).as_slice(),
            std::slice::from_ref(&manual_peer)
        );
        // A connection result outranks a manual probe.
        let mut connected = peer("9160c327", 384);
        PeerSource::mark_connected(&mut connected);
        assert_eq!(
            remembered(vec![manual_peer], vec![connected.clone()], None),
            [connected]
        );
    }

    #[test]
    fn a_connected_endpoint_outranks_a_later_manual_probe() {
        let mut connected = peer("9160C327", 37_977);
        connected.source = PeerSource::Connected;
        let mut snapshot = PeerSnapshot::default();
        snapshot.refresh(vec![connected.clone()], 0.0, None);
        snapshot.refresh(vec![manual("9160C327", 38_888)], 1.0, None);
        assert_eq!(snapshot.peers, [connected.clone()]);
        // The same precedence holds when the lists are merged for the cache.
        assert_eq!(
            remembered(
                vec![connected.clone()],
                vec![manual("9160C327", 38_888)],
                None
            ),
            [connected]
        );
    }

    #[test]
    fn overlay_keeps_verified_endpoints_and_drops_conflicting_discovery() {
        let mut manual_peer = manual("9160C327", 37_977);
        manual_peer.name = "手机".into();
        let connected = DiscoveredPeer {
            source: PeerSource::Connected,
            ..manual("11223344", 38_888)
        };
        let mut other = peer("55667788", 4000);
        other.same_account = false;

        // Discovery re-advertises the verified DIDs with shifted ports plus
        // one ordinary new device. Verified entries must win both DIDs.
        let round = overlay_verified_peers(
            vec![
                peer("9160c327", 384),
                peer("11223344", 384),
                peer("55667788", 4000),
            ],
            &[manual_peer.clone(), connected.clone()],
        );
        assert_eq!(round.len(), 3);
        assert!(round.contains(&manual_peer));
        assert!(round.contains(&connected));
        assert!(round.contains(&other));

        // A verified peer that missed the round is carried forward.
        let round = overlay_verified_peers(vec![other.clone()], &[manual_peer.clone()]);
        assert_eq!(round, vec![other.clone(), manual_peer.clone()]);

        // An empty round preserves the current list unchanged.
        assert_eq!(
            overlay_verified_peers(vec![], &[manual_peer.clone(), other.clone()]),
            vec![manual_peer, other]
        );
        // A higher-trust connection observation on the same DID replaces the
        // stale manual probe rather than being dropped.
        let round = overlay_verified_peers(vec![connected.clone()], &[manual("11223344", 1)]);
        assert_eq!(round, vec![connected]);
    }

    #[test]
    fn disconnected_phone_accepts_a_new_ip_without_restarting_the_client() {
        let mut old = peer("11223344", 49_821);
        old.source = PeerSource::Connected;
        let mut updated = old.clone();
        updated.ip = "192.0.2.180".into();
        updated.source = PeerSource::Discovery;

        let mut visible = overlay_verified_peers(vec![updated.clone()], std::slice::from_ref(&old));
        assert_eq!(visible, [old], "a live connection retains its address");
        release_connected_endpoints(&mut visible, Some("11223344"));
        // A missed scan must not restore the old Connected classification.
        visible = overlay_verified_peers(vec![], &visible);
        for _ in 0..3 {
            visible = overlay_verified_peers(vec![updated.clone()], &visible);
            assert_eq!(visible, [updated.clone()]);
        }
    }

    #[test]
    fn disconnected_phone_accepts_a_new_port_and_preserves_other_connections() {
        let mut connected = peer("abcdef12", 49_821);
        connected.source = PeerSource::Connected;
        let other = DiscoveredPeer {
            source: PeerSource::Connected,
            ..peer("55667788", 40_000)
        };
        let mut visible = vec![connected, other.clone(), manual("99999999", 38_888)];
        release_connected_endpoints(&mut visible, Some("ABCDEF12"));
        let updated = peer("abcdef12", 50_000);
        let round = overlay_verified_peers(vec![updated.clone()], &visible);
        assert!(round.contains(&updated));
        assert!(round.contains(&other));
        assert!(round.contains(&manual("99999999", 38_888)));
    }

    #[test]
    fn service_reset_releases_all_connections_but_keeps_manual_probes() {
        let mut visible = vec![
            DiscoveredPeer {
                source: PeerSource::Connected,
                ..peer("11111111", 49_821)
            },
            DiscoveredPeer {
                source: PeerSource::Connected,
                ..peer("22222222", 49_822)
            },
            manual("33333333", 38_888),
        ];
        release_connected_endpoints(&mut visible, None);
        assert!(
            visible[..2]
                .iter()
                .all(|p| p.source == PeerSource::Discovery)
        );
        assert_eq!(visible[2].source, PeerSource::Manual);
    }

    #[test]
    fn legacy_json_without_source_decodes_as_discovery() {
        let json = r#"[{"did":"11223344","name":"X","ip":"192.0.2.5","port":1234,
            "uid_hash_hex":"0000","same_account":false}]"#;
        let peers: Vec<DiscoveredPeer> = serde_json::from_str(json).expect("legacy peer");
        assert_eq!(peers[0].source, PeerSource::Discovery);
        // Discovery keeps the field out of new JSON, so old readers still work.
        let encoded = serde_json::to_string(&peers[0]).expect("encode");
        assert!(!encoded.contains("source"));
        let mut manual_peer = peer("11223344", 1234);
        manual_peer.source = PeerSource::Manual;
        let encoded = serde_json::to_string(&manual_peer).expect("encode");
        assert!(encoded.contains("\"source\":\"manual\""));
    }

    #[test]
    fn probe_plan_includes_a_verified_endpoint_for_a_mdns_did() {
        let mdns = peer("9160C327", 384);
        let manual_peer = manual("9160C327", 37_977);
        let plan = plan_probes(&[mdns], vec![], &[manual_peer], None, None);
        assert_eq!(plan.targets, ["192.0.2.1:37977"]);
        // Without a manual entry a discovery-only run attempts nothing extra;
        // the fixed mDNS parser is what prevents the broken 384 endpoint in
        // the first place, and the selected mDNS peer itself is still shown.
        let plan = plan_probes(&[peer("9160C327", 384)], vec![], &[], None, None);
        assert_eq!(plan.targets, Vec::<String>::new());
    }

    #[test]
    fn manual_cache_entry_wins_after_two_discovery_rounds() {
        let manual_peer = manual("9160C327", 37_977);
        let cached = remembered(vec![manual_peer.clone()], vec![peer("9160C327", 384)], None);
        let plan = plan_probes(&[peer("9160C327", 384)], vec![], &cached, None, None);
        assert_eq!(plan.targets, ["192.0.2.1:37977"]);
        assert_eq!(cached, [manual_peer]);
    }

    #[test]
    fn cache_uses_first_valid_did_case_insensitively() {
        let peers = vec![
            peer(" ", 4),
            peer("a", 0),
            peer("A", 42),
            peer("a", 1),
            peer("B", 9),
        ];
        assert_eq!(remembered(peers.clone(), vec![], Some(0)), Vec::new());
        assert_eq!(
            remembered(vec![peer("a", 1)], vec![peer("A", 2)], None),
            [peer("A", 2)]
        );
        assert_eq!(remembered(peers, vec![], Some(1)), [peer("A", 42)]);
    }

    #[test]
    fn keeps_ttl_boundary_and_replaces_changed_addresses() {
        let mut snapshot = PeerSnapshot::default();
        snapshot.refresh(vec![peer("abc", 1), peer("B", 2)], 0.0, None);
        let mut updated = peer("ABC", 3);
        updated.same_account = true;
        snapshot.refresh(vec![updated.clone()], LIVE_TTL_SECS, None);
        assert_eq!(snapshot.peers, [updated.clone(), peer("B", 2)]);
        snapshot.refresh(vec![], LIVE_TTL_SECS + 1.0, None);
        assert_eq!(snapshot.peers, [updated]);
        assert_eq!(
            snapshot.last_seen,
            HashMap::from([("ABC".into(), LIVE_TTL_SECS)])
        );
    }

    #[test]
    fn probes_prioritize_account_and_skip_self_duplicates_and_known_devices() {
        let hint = |did: &str, port, hash: &str| BleHint {
            did: did.into(),
            uid_hash_hex: hash.into(),
            ip: "192.0.2.1".parse().unwrap(),
            port,
            device_type: 1,
        };
        let plan = plan_probes(
            &[peer("D", 4)],
            vec![
                hint("a", 1, "0000"),
                hint("b", 2, "AF00"),
                hint("c", 3, "0000"),
                hint("d", 4, "0000"),
            ],
            &[peer("d", 5), peer("B", 2), peer("E", 6)],
            Some("C"),
            Some("af00"),
        );
        assert_eq!(plan.targets, ["192.0.2.1:2", "192.0.2.1:1", "192.0.2.1:6"]);
        assert!(plan.has_fallback);
    }
}
