//! In-process control of the native Lyra receiver.
//!
//! The shell drives mc_daemon::receive_probe directly on a worker thread, so
//! there is no child process, no console window and no IPC hop.

use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mc_core::peers::{DiscoveredPeer, PeerSnapshot, PeerSource, plan_probes, sort_peers};
use mc_daemon::NativeEvent;
use mc_daemon::native_send;
use mc_daemon::receive_probe::{self, OfferMode, ReceiveOptions, ServiceCommand};
use mc_proto::did::DidShort;

/// Default advertised device id.
const DEVICE_ID: &str = "0F1E2D3C";

/// Something the receiver thread reports to the UI.
#[derive(Debug, Clone)]
pub enum ServiceEvent {
    /// The receiver bound its sockets and started advertising.
    Started {
        /// Bound UDP port.
        port: u16,
        /// Device id being advertised.
        did: String,
        /// Account hash being advertised, empty when signed out.
        account_hash: String,
    },
    /// The receiver loop returned.
    Stopped,
    /// The receiver loop returned an error before exiting.
    WorkerError(String),
    /// A file was published to the inbox.
    FileReceived {
        /// Published full file path on disk.
        path: PathBuf,
        /// Published file name.
        name: String,
        /// Size in bytes.
        bytes: u64,
    },
    /// A peer opened the primary link.
    PeerConnected {
        /// Peer short device id.
        did: String,
        /// Whether the peer shares the signed-in Xiaomi account.
        same_account: bool,
    },
    /// A peer's primary link closed.
    PeerDisconnected {
        /// Peer short device id.
        did: String,
    },
    /// Same-account `00150323` MessageCenter mesh synchronization completed.
    MeshSynced {
        /// Peer short device id.
        did: String,
    },
    /// Clipboard negotiation or its service channel failed.
    ClipboardFailed {
        /// Human-readable error description.
        error: String,
    },
    /// A fresh round of mDNS + BLE + unicast cache discovery finished.
    PeersDiscovered {
        /// Nearby devices, same-account peers first.
        peers: Vec<Discovered>,
    },
    /// Result of probing a user-supplied `IP:port` address directly.
    ManualPeerProbed {
        /// Discovered peer on success.
        peer: Option<Discovered>,
        /// Error message on failure.
        error: Option<String>,
    },
    /// A send to a phone finished.
    SendFinished {
        /// Files delivered.
        files: usize,
        /// Total bytes delivered.
        bytes: u64,
        /// Peer it went to, for the history row.
        peer: String,
    },
    /// A send to a phone failed.
    SendFailed(String),
    /// A synced phone forwarded a lock-screen notification (`notifi_trans`).
    PhoneNotification {
        /// Peer short device id.
        peer_did: String,
        /// Phone socket address (`ip:port`) when known.
        peer_addr: String,
        /// Source Android package name (e.g. `com.tencent.mm`).
        package_name: String,
        /// Human-readable app label (e.g. `微信`).
        app_name: String,
        /// Phone model name when known.
        device_name: String,
        /// Notification title.
        title: String,
        /// Notification body.
        content: String,
        /// Verification code extracted from the text, when present.
        verify_code: Option<String>,
    },
    /// Remote phone requested `MiTrustService` biometric bind or unlock signing.
    TrustAuthRequest {
        /// Correlation ID for `ServiceCommand::SubmitTrustResponse`.
        request_id: u64,
        /// `"bind"` or `"auth"`.
        operation: String,
        /// Requesting phone short device ID.
        peer_did: String,
        /// Empty for `"bind"`; lowercase hex prefix to sign for `"auth"`.
        payload_hex: String,
    },
    /// The notification subscription state changed.
    NotificationSync {
        /// Lifecycle state: `disabled`, `waiting_mesh`, `subscribing`,
        /// `awaiting_phone_permission`, `switch_off`, `active` or `error`.
        state: String,
        /// Number of subscribed phone apps while active.
        subscribed_count: usize,
        /// Optional detail / error message.
        message: String,
    },
    /// A remote clipboard update was applied to the local pasteboard.
    ClipboardReceived {
        /// Source device short id.
        source_did: String,
        /// Truncated preview of the received text, for the sync log.
        preview: String,
        /// Total Unicode scalar count of the received text.
        char_count: usize,
    },
    /// A local clipboard update was pushed to a connected peer.
    ClipboardSent {
        /// Local pasteboard sequence counter.
        sequence: u64,
        /// Transport channel name (`"mesh"` or `"channel"`).
        channel: String,
        /// Truncated preview of the text that was sent, for the sync log.
        preview: String,
    },
    /// Free-form log line.
    Log(String),
}

/// A nearby device as discovery reports it.
#[derive(Debug, Clone)]
pub struct Discovered {
    /// Short device id.
    pub did: String,
    /// Advertised model or name (e.g. `Xiaomi 16`).
    pub name: String,
    /// Peer IPv4 address.
    pub ip: String,
    /// UDP/KCP link port.
    pub port: u16,
    /// Whether the peer shares the signed-in Xiaomi account.
    pub same_account: bool,
    /// How this endpoint was obtained; `Manual`/`Connected` outrank discovery
    /// when results are merged.
    pub source: mc_core::peers::PeerSource,
}

impl mc_core::peers::PeerObservation for Discovered {
    fn peer_did(&self) -> &str {
        &self.did
    }

    fn peer_source(&self) -> mc_core::peers::PeerSource {
        self.source
    }

    fn set_peer_source(&mut self, source: mc_core::peers::PeerSource) {
        self.source = source;
    }
}

/// Owns the receiver worker thread and the event queue it feeds.
pub struct Service {
    stop: Option<Arc<AtomicBool>>,
    join: Option<JoinHandle<()>>,
    events: Arc<Mutex<Vec<QueuedEvent>>>,
    /// Identifies the current receiver worker. Events queued by a worker that
    /// has since been stopped/replaced are discarded by [`Service::drain`].
    generation: u64,
    /// The device id and account hash the receiver last advertised with.
    identity: (Option<DidShort>, String),
    /// Display name to report to the phone on a send.
    name: String,
    /// Whether Xiaomi account certificates are enabled.
    use_account: bool,
    /// Shared peer snapshot across discovery rounds (handles 30-min TTL & DID dedup).
    peer_snapshot: Arc<Mutex<PeerSnapshot>>,
    /// Monotonic epoch for `PeerSnapshot` timestamps.
    started_at: Instant,
    /// Set while a discovery round or a send is running, so the UI can
    /// refuse to stack a second one on top.
    busy: Arc<AtomicBool>,
    /// Control channel into the running receiver (runtime toggles that must
    /// not restart the service, such as notification sync).
    commands: Option<Sender<ServiceCommand>>,
    /// UDP port reported by the worker's `ServerStarted` event. Sending one
    /// loopback datagram to it wakes `recv_from` so queued commands run
    /// immediately instead of waiting up to the 500 ms idle poll.
    listen_port: Arc<AtomicU16>,
}

/// Cloneable handle for UI-owned workers (such as a mirror session) to report
/// completed transfers into the normal service event queue without owning the
/// receiver worker or its generation.
#[derive(Clone)]
pub struct ServiceEventReporter {
    events: Arc<Mutex<Vec<QueuedEvent>>>,
}

impl ServiceEventReporter {
    /// Queues a completed file exactly like the receiver's `FileReceived`
    /// event so history, the main banner and the Windows toast stay shared.
    pub fn report_received_file(&self, path: PathBuf, name: String, bytes: u64) {
        queue_event(
            &self.events,
            None,
            ServiceEvent::FileReceived { path, name, bytes },
        );
    }
}

/// A receiver/background event together with the worker generation that
/// produced it. `None` marks events from long-lived worker threads (discovery,
/// manual probing and sending) that are not tied to one receiver generation.
struct QueuedEvent {
    generation: Option<u64>,
    event: ServiceEvent,
}

/// Pushes one event into the shared queue without failing if the UI is gone.
fn queue_event(events: &Mutex<Vec<QueuedEvent>>, generation: Option<u64>, event: ServiceEvent) {
    if let Ok(mut queue) = events.lock() {
        queue.push(QueuedEvent { generation, event });
    }
}

/// Whether `ip` belongs to this host and therefore cannot be a remote peer.
///
/// Discovery on a multi-homed or VPN host can hear our own advertisement (or
/// an old cached device id of this same computer). Probing it makes the
/// receiver see a phantom peer appear and disappear, continuously resetting
/// the real phone's mesh and notification-subscription state.
fn peer_is_local(ip: &str, local_ips: &[IpAddr]) -> bool {
    ip.parse::<IpAddr>()
        .is_ok_and(|address| address.is_loopback() || local_ips.contains(&address))
}

impl Service {
    /// Builds a stopped service handle.
    #[must_use]
    pub fn new() -> Self {
        Self {
            stop: None,
            join: None,
            events: Arc::new(Mutex::new(Vec::new())),
            generation: 0,
            identity: (None, String::new()),
            name: String::new(),
            use_account: true,
            peer_snapshot: Arc::new(Mutex::new(PeerSnapshot::default())),
            started_at: Instant::now(),
            busy: Arc::new(AtomicBool::new(false)),
            commands: None,
            listen_port: Arc::new(AtomicU16::new(0)),
        }
    }

    /// Whether the receiver is currently running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        // Ask the worker thread itself instead of caching a boolean that can
        // stay `true` after an error/panic exits the receiver loop. The UI
        // otherwise keeps showing "online" and the Start button can no longer
        // start a fresh worker.
        self.join.as_ref().is_some_and(|join| !join.is_finished())
    }

    /// Reaps a worker that exited on its own so a later `start` can replace it.
    fn reap_finished_worker(&mut self) {
        if let Some(join) = self.join.take_if(|join| join.is_finished()) {
            let _ = join.join();
            self.stop = None;
            self.commands = None;
            self.listen_port.store(0, Ordering::Release);
        }
    }

    /// Identity for an outbound session to a phone (mirroring): the enrolled
    /// short DID and certificate bundle when signed in, otherwise the fixed
    /// stranger id the receiver also falls back to.
    #[must_use]
    pub fn mirror_identity(
        &self,
    ) -> (
        DidShort,
        Option<mc_identity::cloud_cert::IdentityCertBundle>,
    ) {
        let bundle = mc_identity::cloud_cert::IdentityCertBundle::load(
            &mc_identity::cloud_cert::IdentityCertBundle::default_path(),
        )
        .ok();
        let identity = bundle
            .as_ref()
            .and_then(|b| DidShort::parse(&b.did_short).ok())
            .or_else(|| DidShort::parse(DEVICE_ID).ok())
            .expect("DEVICE_ID is a valid literal");
        (identity, bundle)
    }

    /// Starts the receiver on a worker thread.
    ///
    /// Returns `Ok(true)` when a new worker was spawned, `Ok(false)` when one
    /// is already running, or an error when the identity or thread setup fails.
    pub fn start(
        &mut self,
        name: &str,
        inbox: PathBuf,
        clipboard: bool,
        port: u16,
        notification_sync: bool,
        use_account: bool,
    ) -> Result<bool, String> {
        self.reap_finished_worker();
        if self.is_running() {
            return Ok(false);
        }
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.generation = 1;
        }
        let generation = self.generation;
        self.use_account = use_account;
        // Same-account advertising needs the Xiaomi-signed bundle; fall back
        // to the fixed stranger-device id when it is absent or disabled.
        let bundle = if use_account {
            mc_identity::cloud_cert::IdentityCertBundle::load(
                &mc_identity::cloud_cert::IdentityCertBundle::default_path(),
            )
            .ok()
        } else {
            None
        };
        let identity = match &bundle {
            Some(b) => DidShort::parse(&b.did_short).map_err(|error| error.to_string())?,
            None => DidShort::parse(DEVICE_ID).map_err(|error| error.to_string())?,
        };
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let events = Arc::clone(&self.events);
        let advertised = name.to_owned();
        self.identity = (Some(identity), String::new());
        self.name = name.to_owned();
        self.listen_port.store(0, Ordering::Release);
        let listen_port = Arc::clone(&self.listen_port);

        let inbox_dir = inbox;
        let (command_tx, command_rx) = std::sync::mpsc::channel();
        let join = thread::Builder::new()
            .name("mcl-native-serve".to_owned())
            .spawn(move || {
                // Runs on normal return and during unwinding, so an unexpected
                // panic still tells the UI that the receiver stopped.
                struct StoppedOnExit {
                    events: Arc<Mutex<Vec<QueuedEvent>>>,
                    generation: u64,
                }

                impl Drop for StoppedOnExit {
                    fn drop(&mut self) {
                        queue_event(&self.events, Some(self.generation), ServiceEvent::Stopped);
                    }
                }

                let _stopped = StoppedOnExit {
                    events: Arc::clone(&events),
                    generation,
                };
                let options = ReceiveOptions {
                    template: None,
                    identity,
                    name: &advertised,
                    phone: None,
                    port,
                    duration: None,
                    offer_mode: OfferMode::ReceiveFiles,
                    inbox_dir,
                    auto_accept: true,
                    clipboard,
                    external_clipboard: false,
                    notification_sync,
                    identity_bundle: bundle,
                };
                let sink = Arc::clone(&events);
                let on_event = move |event: NativeEvent| {
                    if let NativeEvent::ServerStarted { port, .. } = &event {
                        listen_port.store(*port, Ordering::Release);
                    }
                    queue_event(&sink, Some(generation), map_event(event));
                };
                let outcome = receive_probe::run_with_stop_and_commands(
                    &options,
                    &worker_stop,
                    Some(&command_rx),
                    Some(&on_event),
                );
                if let Err(error) = outcome {
                    queue_event(
                        &events,
                        Some(generation),
                        ServiceEvent::WorkerError(format!("服务异常：{error}")),
                    );
                }
            })
            .map_err(|error| format!("无法启动服务线程：{error}"))?;

        self.stop = Some(stop);
        self.join = Some(join);
        self.commands = Some(command_tx);
        Ok(true)
    }

    /// Signals the receiver to stop and waits for the worker to leave.
    ///
    /// Waiting (bounded) matters: an immediate restart would race the old
    /// thread for the mDNS socket and briefly double-advertise.
    pub fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop.store(true, Ordering::SeqCst);
        }
        if let Some(join) = self.join.take() {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !join.is_finished() && std::time::Instant::now() < deadline {
                thread::sleep(std::time::Duration::from_millis(25));
            }
            if join.is_finished() {
                let _ = join.join();
            }
            // A stuck worker is left detached; process exit reclaims it.
        }
        self.commands = None;
        self.listen_port.store(0, Ordering::Release);
        // Invalidate both queued and late-arriving events from the stopped
        // worker. Without this an old `Stopped` can land after a restart and
        // make a healthy new receiver look stopped forever.
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.generation = 1;
        }
    }

    /// Toggles lock-screen notification sync on the running receiver without
    /// restarting it, the way the macOS app does. Returns `false` when the
    /// receiver is not running or its command channel is gone.
    pub fn set_notification_sync(&self, enabled: bool) -> bool {
        self.send_command(ServiceCommand::SetNotificationSync { enabled })
    }

    /// Asks the running receiver to re-read `notification-apps.json`
    /// (unsubscribing removed packages, subscribing new ones).
    pub fn reload_notification_config(&self) -> bool {
        self.send_command(ServiceCommand::ReloadNotificationConfig)
    }

    /// Returns a lightweight handle that outlives a receiver restart and
    /// shares the same event queue for UI-owned mirror sessions.
    #[must_use]
    pub fn event_reporter(&self) -> ServiceEventReporter {
        ServiceEventReporter {
            events: Arc::clone(&self.events),
        }
    }

    /// Asks the running receiver to open the same-account `00150323` mesh to
    /// `peer`; this is the transport used by both clipboard and notification sync.
    pub fn connect_mesh(&self, peer: std::net::SocketAddr) -> bool {
        self.send_command(ServiceCommand::ConnectMesh(peer))
    }

    /// Asks the running receiver to close any proactive `00150323` mesh connection.
    pub fn disconnect_mesh(&self) -> bool {
        self.send_command(ServiceCommand::DisconnectMesh)
    }

    /// Updates local biometric unlock capability inside the running receiver.
    pub fn update_trust_capability(
        &self,
        rsa_pub_pkcs1_hex: Option<String>,
        available: bool,
    ) -> bool {
        self.send_command(ServiceCommand::UpdateTrustCapability {
            rsa_pub_pkcs1_hex,
            touch_id_available: available,
        })
    }

    /// Delivers the host's response to a `TrustAuthRequest` event.
    pub fn submit_trust_response(
        &self,
        request_id: u64,
        ok: bool,
        data_hex: String,
        error_code: i32,
    ) -> bool {
        self.send_command(ServiceCommand::SubmitTrustResponse {
            request_id,
            ok,
            data_hex,
            error_code,
        })
    }

    /// Posts one command to the receiver loop.
    fn send_command(&self, command: ServiceCommand) -> bool {
        let sent = self
            .commands
            .as_ref()
            .is_some_and(|tx| tx.send(command).is_ok());
        if sent {
            self.nudge_service_socket();
        }
        sent
    }

    /// Wakes the receiver's blocking `recv_from` with one loopback datagram.
    /// The receiver ignores the one-byte payload after draining its command
    /// queue, so the sender's order is preserved.
    fn nudge_service_socket(&self) {
        let port = self.listen_port.load(Ordering::Acquire);
        if port == 0 {
            return;
        }
        let target = SocketAddr::from(([127, 0, 0, 1], port));
        if let Ok(socket) = UdpSocket::bind(("127.0.0.1", 0)) {
            let _ = socket.send_to(&[0_u8], target);
        }
    }

    /// Asks the receiver which account hash it is advertising with.
    ///
    /// `receive_probe` prints it but does not surface it through events, so
    /// the shell reads it back from the bundle the same way `start` does.
    fn account_hash(&self) -> String {
        if !self.use_account {
            return "0000".to_owned();
        }
        mc_identity::cloud_cert::IdentityCertBundle::load(
            &mc_identity::cloud_cert::IdentityCertBundle::default_path(),
        )
        .map(|bundle| bundle.uid_hash_hex)
        .unwrap_or_else(|_| "0000".to_owned())
    }

    /// Runs one round of mDNS + BLE passive scan + cached-peer unicast probe
    /// and reports the merged result through the event queue (`PeersDiscovered`).
    ///
    /// Discovery needs the device id, so it is a no-op while the receiver is
    /// stopped. Refuses to start when another round is already running.
    pub fn discover(&mut self) -> bool {
        let Some((Some(identity), _)) = Some(self.identity.clone()) else {
            return false;
        };
        if self.busy.swap(true, Ordering::SeqCst) {
            return false;
        }
        let events = Arc::clone(&self.events);
        let busy = Arc::clone(&self.busy);
        let snapshot = Arc::clone(&self.peer_snapshot);
        let started_at = self.started_at;
        let account = self.account_hash();
        let device_name = self.name.clone();
        let local_ips: Vec<IpAddr> = mc_discovery::socket::local_ipv4()
            .into_iter()
            .map(IpAddr::V4)
            .collect();
        let spawned = thread::Builder::new()
            .name("mcl-discover".to_owned())
            .spawn(move || {
                let non_zero =
                    (!account.is_empty() && account != "0000").then_some(account.as_str());
                // Run passive BLE scan in parallel with the 3-second mDNS browse.
                let ble_handle = thread::Builder::new()
                    .name("mcl-ble-scan".to_owned())
                    .spawn(|| crate::ble::scan_fc66(Duration::from_millis(2500)))
                    .ok();
                let mdns_peers: Vec<DiscoveredPeer> =
                    native_send::discover_peers(identity, non_zero, Duration::from_secs(3))
                        .unwrap_or_else(|error| {
                            queue_event(
                                &events,
                                None,
                                ServiceEvent::Log(format!("mDNS 发现失败：{error}")),
                            );
                            Vec::new()
                        })
                        .into_iter()
                        .filter(|peer| !peer_is_local(&peer.ip, &local_ips))
                        .collect();
                let ble_hints: Vec<mc_ble::BleHint> = ble_handle
                    .and_then(|handle| handle.join().ok())
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|hint| !local_ips.contains(&IpAddr::V4(hint.ip)))
                    .collect();

                let cache_path = native_send::default_peer_cache_path();
                let all_cached = native_send::load_cached_peers(&cache_path);
                let cached: Vec<DiscoveredPeer> = all_cached
                    .iter()
                    .filter(|peer| !peer_is_local(&peer.ip, &local_ips))
                    .cloned()
                    .collect();
                if cached.len() != all_cached.len() {
                    // Purge stale ids of this computer from the on-disk cache.
                    let _ = native_send::write_cached_peers(&cache_path, &cached);
                }
                let local_did = identity.to_text();
                let plan = plan_probes(&mdns_peers, ble_hints, &cached, Some(&local_did), non_zero);

                let mut fresh: Vec<DiscoveredPeer> = mdns_peers;
                if !plan.targets.is_empty() {
                    let (probed, _failures) = native_send::probe_peers_batch(
                        identity,
                        &device_name,
                        &plan.targets,
                        non_zero,
                        Duration::from_millis(1800),
                    );
                    fresh.extend(probed);
                }

                if !fresh.is_empty() {
                    let _ = native_send::save_cached_peers(&cache_path, &fresh);
                }

                let mut merged = if let Ok(mut guard) = snapshot.lock() {
                    guard.refresh(fresh, started_at.elapsed().as_secs_f64(), None);
                    guard
                        .peers
                        .retain(|peer| !peer_is_local(&peer.ip, &local_ips));
                    guard.peers.clone()
                } else {
                    sort_peers(&mut fresh);
                    fresh
                };
                merged.retain(|peer| !peer_is_local(&peer.ip, &local_ips));

                let discovered: Vec<Discovered> = merged
                    .into_iter()
                    .map(|peer| Discovered {
                        did: peer.did,
                        name: peer.name,
                        ip: peer.ip,
                        port: peer.port,
                        same_account: peer.same_account,
                        source: peer.source,
                    })
                    .collect();
                queue_event(
                    &events,
                    None,
                    ServiceEvent::PeersDiscovered { peers: discovered },
                );
                busy.store(false, Ordering::SeqCst);
            });
        if spawned.is_err() {
            self.busy.store(false, Ordering::SeqCst);
            return false;
        }
        true
    }

    /// Probes a single manually entered `ip:port` address via Lyra Hello and
    /// merges a responding peer into `peers.json` and the live snapshot.
    ///
    /// The responding endpoint is marked [`PeerSource::Manual`] so a later
    /// mDNS refresh with a conflicting (for example misparsed) address cannot
    /// replace it.
    pub fn probe_manual(&self, raw_addr: String) -> bool {
        let Some(identity) = self.identity.0 else {
            return false;
        };
        let events = Arc::clone(&self.events);
        let snapshot = Arc::clone(&self.peer_snapshot);
        let started_at = self.started_at;
        let account = self.account_hash();
        let device_name = self.name.clone();
        thread::Builder::new()
            .name("mcl-probe-manual".to_owned())
            .spawn(move || {
                let parsed = raw_addr.trim().parse::<std::net::SocketAddr>();
                let Ok(addr) = parsed else {
                    queue_event(
                        &events,
                        None,
                        ServiceEvent::ManualPeerProbed {
                            peer: None,
                            error: Some(format!(
                                "地址格式无效（应为 IP:端口，例如 192.168.1.2:35863）：{raw_addr}"
                            )),
                        },
                    );
                    return;
                };
                let non_zero =
                    (!account.is_empty() && account != "0000").then_some(account.as_str());
                match native_send::probe_peer_hello(
                    identity,
                    &device_name,
                    addr,
                    non_zero,
                    Duration::from_secs(3),
                ) {
                    Ok(mut peer) => {
                        // The user entered this address and it answered Hello,
                        // so it outranks mDNS for the same DID until replaced
                        // by something stronger (a live connection).
                        PeerSource::mark_manual(&mut peer);
                        let _ = native_send::save_cached_peers(
                            &native_send::default_peer_cache_path(),
                            std::slice::from_ref(&peer),
                        );
                        if let Ok(mut guard) = snapshot.lock() {
                            guard.refresh(
                                vec![peer.clone()],
                                started_at.elapsed().as_secs_f64(),
                                None,
                            );
                        }
                        let verified = peer.source;
                        queue_event(
                            &events,
                            None,
                            ServiceEvent::ManualPeerProbed {
                                peer: Some(Discovered {
                                    did: peer.did,
                                    name: peer.name,
                                    ip: peer.ip,
                                    port: peer.port,
                                    same_account: peer.same_account,
                                    source: verified,
                                }),
                                error: None,
                            },
                        );
                    }
                    Err(error) => {
                        queue_event(
                            &events,
                            None,
                            ServiceEvent::ManualPeerProbed {
                                peer: None,
                                error: Some(format!("无法连接 {addr}：{error}")),
                            },
                        );
                    }
                }
            })
            .is_ok()
    }

    /// Sends files to a discovered phone.
    ///
    /// The transfer runs on its own thread and reports `SendFinished` or
    /// `SendFailed`. Refuses to start while another job holds the busy flag.
    pub fn send(&mut self, peer: &Discovered, files: Vec<PathBuf>) -> bool {
        let Some(identity) = self.identity.0 else {
            return false;
        };
        if files.is_empty() {
            return false;
        }
        if self.busy.swap(true, Ordering::SeqCst) {
            return false;
        }
        let events = Arc::clone(&self.events);
        let busy = Arc::clone(&self.busy);
        let bundle = if self.use_account {
            mc_identity::cloud_cert::IdentityCertBundle::load(
                &mc_identity::cloud_cert::IdentityCertBundle::default_path(),
            )
            .ok()
        } else {
            None
        };
        let name = self.name.clone();
        let peer_name = peer.name.clone();
        let Ok(addr) = format!("{}:{}", peer.ip, peer.port).parse() else {
            self.busy.store(false, Ordering::SeqCst);
            return false;
        };
        let spawned = thread::Builder::new()
            .name("mcl-native-send".to_owned())
            .spawn(move || {
                let options = native_send::SendOptions {
                    identity,
                    name,
                    peer: addr,
                    files,
                    timeout: std::time::Duration::from_secs(120),
                    identity_bundle: bundle,
                };
                let outcome = native_send::send_files(&options);
                match outcome {
                    Ok(report) => queue_event(
                        &events,
                        None,
                        ServiceEvent::SendFinished {
                            files: report.files_sent,
                            bytes: report.total_bytes,
                            peer: peer_name,
                        },
                    ),
                    Err(error) => queue_event(
                        &events,
                        None,
                        ServiceEvent::SendFailed(format!("发送到 {peer_name} 失败：{error}")),
                    ),
                }
                busy.store(false, Ordering::SeqCst);
            });
        if spawned.is_err() {
            self.busy.store(false, Ordering::SeqCst);
            return false;
        }
        true
    }

    /// Whether a discovery round or a send is running.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    /// Takes every queued event.
    #[must_use]
    pub fn drain(&self) -> Vec<ServiceEvent> {
        let Ok(mut queue) = self.events.lock() else {
            return Vec::new();
        };
        queue.retain(|queued| {
            queued
                .generation
                .is_none_or(|generation| generation == self.generation)
        });
        std::mem::take(&mut *queue)
            .into_iter()
            .map(|queued| queued.event)
            .collect()
    }

    /// Queues an event as if the worker had reported it (headless tests only).
    #[cfg(all(test, feature = "headless-tests"))]
    pub(crate) fn push_event_for_test(&self, event: ServiceEvent) {
        queue_event(&self.events, None, event);
    }
}

impl Default for Service {
    fn default() -> Self {
        Self::new()
    }
}

/// Maps a daemon event onto something the panel can show.
fn map_event(event: NativeEvent) -> ServiceEvent {
    match event {
        NativeEvent::ServerStarted {
            port,
            did,
            account_hash,
            ..
        } => ServiceEvent::Started {
            port,
            did,
            account_hash,
        },
        NativeEvent::PeerConnected {
            peer_did,
            same_account,
            ..
        } => ServiceEvent::PeerConnected {
            did: peer_did,
            same_account,
        },
        NativeEvent::PeerDisconnected { peer_did } => {
            ServiceEvent::PeerDisconnected { did: peer_did }
        }
        NativeEvent::MeshSynced { peer_did } => ServiceEvent::MeshSynced { did: peer_did },
        NativeEvent::ClipboardFailed { error } => ServiceEvent::ClipboardFailed { error },
        NativeEvent::FileReceived {
            path,
            filename,
            bytes,
            ..
        } => ServiceEvent::FileReceived {
            path: PathBuf::from(path),
            name: filename,
            bytes,
        },
        NativeEvent::FileReceiveFailed { error, .. } => {
            ServiceEvent::Log(format!("接收失败：{error}"))
        }
        NativeEvent::ClipboardReceived {
            source_did,
            preview,
            char_count,
            ..
        } => ServiceEvent::ClipboardReceived {
            source_did,
            preview,
            char_count,
        },
        NativeEvent::ClipboardSent {
            sequence,
            channel,
            preview,
        } => ServiceEvent::ClipboardSent {
            sequence,
            channel,
            preview,
        },
        NativeEvent::PhoneNotificationReceived {
            peer_did,
            peer_addr,
            device_name,
            package_name,
            app_name,
            title,
            content,
            verify_code,
            ..
        } => ServiceEvent::PhoneNotification {
            peer_did,
            peer_addr,
            package_name,
            app_name,
            device_name,
            title,
            content,
            verify_code,
        },
        NativeEvent::TrustAuthRequest {
            request_id,
            operation,
            peer_did,
            payload_hex,
        } => ServiceEvent::TrustAuthRequest {
            request_id,
            operation,
            peer_did,
            payload_hex,
        },
        NativeEvent::NotificationSyncStateChanged {
            state,
            subscribed_count,
            message,
            ..
        } => ServiceEvent::NotificationSync {
            state,
            subscribed_count,
            message,
        },
        NativeEvent::EventsDropped { count } => {
            ServiceEvent::Log(format!("事件队列积压，已丢弃 {count} 条旧事件"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_events_keep_the_text_preview() {
        let received = map_event(NativeEvent::ClipboardReceived {
            source_did: "28DD5FF0".to_owned(),
            preview: "手机复制的文本".to_owned(),
            char_count: 7,
            text: "手机复制的文本".to_owned(),
        });
        match received {
            ServiceEvent::ClipboardReceived {
                source_did,
                preview,
                char_count,
            } => {
                assert_eq!(source_did, "28DD5FF0");
                assert_eq!(preview, "手机复制的文本");
                assert_eq!(char_count, 7);
            }
            other => panic!("expected ClipboardReceived, got {other:?}"),
        }

        let sent = map_event(NativeEvent::ClipboardSent {
            sequence: 4,
            channel: "mesh".to_owned(),
            preview: "本机复制的文本".to_owned(),
        });
        match sent {
            ServiceEvent::ClipboardSent {
                sequence,
                channel,
                preview,
            } => {
                assert_eq!(sequence, 4);
                assert_eq!(channel, "mesh");
                assert_eq!(preview, "本机复制的文本");
            }
            other => panic!("expected ClipboardSent, got {other:?}"),
        }
    }

    #[test]
    fn events_from_a_replaced_worker_are_discarded() {
        let mut service = Service::new();
        service.generation = 1;
        queue_event(
            &service.events,
            Some(1),
            ServiceEvent::Started {
                port: 1,
                did: "OLD".to_owned(),
                account_hash: String::new(),
            },
        );

        // A restart starts a new worker generation before the old worker's
        // final Stopped/error events are drained. Those late events must not
        // mark the new, healthy worker as stopped.
        service.generation = 2;
        queue_event(&service.events, Some(1), ServiceEvent::Stopped);
        queue_event(
            &service.events,
            Some(1),
            ServiceEvent::WorkerError("stale error".to_owned()),
        );
        queue_event(
            &service.events,
            Some(2),
            ServiceEvent::Started {
                port: 2,
                did: "NEW".to_owned(),
                account_hash: String::new(),
            },
        );
        // Discovery/send workers are independent of the receiver generation.
        queue_event(
            &service.events,
            None,
            ServiceEvent::Log("discovered".to_owned()),
        );

        let events = service.drain();
        assert_eq!(
            events.len(),
            2,
            "only current-generation and global events remain"
        );
        assert!(matches!(
            &events[0],
            ServiceEvent::Started { port: 2, did, .. } if did == "NEW"
        ));
        assert!(matches!(&events[1], ServiceEvent::Log(line) if line == "discovered"));
    }

    #[test]
    fn running_state_follows_the_worker_thread() {
        let mut service = Service::new();
        assert!(!service.is_running());
        service.join = Some(thread::spawn(|| {}));

        let deadline = Instant::now() + Duration::from_secs(2);
        while service.is_running() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !service.is_running(),
            "a finished worker must no longer count as online"
        );
    }

    #[test]
    fn discovery_ignores_this_hosts_addresses() {
        let local: Vec<IpAddr> = ["10.147.19.26", "192.168.1.2"]
            .into_iter()
            .map(|ip| ip.parse().unwrap())
            .collect();
        assert!(peer_is_local("10.147.19.26", &local));
        assert!(peer_is_local("192.168.1.2", &local));
        assert!(peer_is_local("127.0.0.1", &local));
        assert!(!peer_is_local("192.168.1.6", &local));
        assert!(!peer_is_local("not-an-ip", &local));
    }

    #[test]
    fn mirror_primary_received_file_enters_the_normal_service_event_queue() {
        let service = Service::new();
        let path = PathBuf::from(r"C:\Users\test\Downloads\MiConnect\shared.jpg");
        service.event_reporter().report_received_file(
            path.clone(),
            "shared.jpg".to_owned(),
            1_234_567,
        );
        let events = service.drain();
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            ServiceEvent::FileReceived { path: queued, name, bytes }
                if queued == &path && name == "shared.jpg" && *bytes == 1_234_567
        ));
    }

    #[test]
    fn loopback_nudge_wakes_a_blocking_receiver() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let service = Service::new();
        service
            .listen_port
            .store(socket.local_addr().unwrap().port(), Ordering::Release);

        let started = Instant::now();
        service.nudge_service_socket();
        let mut buffer = [0_u8; 1];
        assert_eq!(socket.recv_from(&mut buffer).unwrap().0, 1);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "the loopback wake datagram must interrupt recv_from"
        );
    }
}
