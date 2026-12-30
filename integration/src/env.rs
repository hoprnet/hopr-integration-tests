//! The integration environment: a running cluster + a booted `edgli` edge client
//! with open channels. Each test builds one via [`IntegrationEnv::setup`] and gets
//! sessions via [`IntegrationEnv::open_unreliable_session`]; it tears down on drop.

use std::time::Duration;

use anyhow::Context as _;
use edgli::{
    BlockchainConnectorConfig, BlokliEndpoint, Edgli, EdgliInitState, PathPlannerConfig,
    hopr_lib::{
        HopRouting, HoprKeys, HoprSessionClientConfig, IdentityRetrievalModes,
        api::{
            chain::ChainKeyOperations as _,
            node::{HasChainApi as _, HasTransportApi as _, HoprSessionClientOperations},
            types::internal::channels::{ChannelEntry, ChannelStatus},
        },
        config::{HoprLibConfig, HostConfig, HostType, ProbeConfig, SafeModule},
        exports::transport::{
            HoprSession, SESSION_MTU, SURB_SIZE, SessionCapability, SessionTarget,
            SurbBalancerConfig,
        },
    },
    strategy::{EdgeStrategyKind, EligibilityConfig, IncentiveConfiguration, default_strategy_cfg},
    traits::EdgeNodeApi,
};

pub use edgli::hopr_lib::api::types::internal::protocol::HoprPseudonym;

/// A fresh random pseudonym, for a Session that has to be re-opened under the identity it had.
pub fn random_pseudonym() -> HoprPseudonym {
    use edgli::hopr_lib::api::types::crypto_random::Randomizable as _;
    HoprPseudonym::random()
}

use crate::{
    Address,
    cluster::{
        self, ClusterHandle, ClusterSummary, ExtraInfo, NodeInfo, cluster_size, p2p_port_base,
    },
};

/// Edgli's P2P port — one slot beyond the largest cluster, then one per boot.
///
/// Beyond the largest cluster rather than the current one: a chain shared by several clusters keeps
/// the announcements of every frozen node identity that ever ran on it, and a smaller cluster after a
/// larger one put Edgli on the port a node of the earlier cluster was announced at. The new cluster's
/// nodes then dialled Edgli as that node, every connection closed at the handshake, and the scenario
/// timed out waiting for Edgli's peers (the 3-node relay-loss scenarios after the 4-node one).
///
/// A shared cluster boots several edglis in one process, and the previous one's listener is not
/// always released by the time the next binds.
fn edge_p2p_port() -> u16 {
    static BOOTS: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
    p2p_port_base()
        + cluster::MAX_CLUSTER_SIZE as u16
        + BOOTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Response buffer a PIX Session provisions, in bytes (22 SURBs at the 1452 B Session MTU). See
/// `IntegrationEnv::open_pix_session` — this is a share-delivery pipeline depth, not a throughput
/// knob, and small is the point, but not so small that the Exit's ring overflows (hoprnet#8737).
const PIX_RESPONSE_BUFFER_BYTES: u64 = 32_000;
/// Ceiling on artificial SURB generation for a PIX Session, in bits per second.
///
/// Generous on purpose: with a buffer that small the balancer has to refill promptly, and this
/// caps the rate rather than the depth.
const PIX_MAX_SURB_UPSTREAM_BITS: u64 = 20_000_000;

/// gnosis_vpn-client's SURB tiers as (response buffer bytes, SURB upstream bits/s): `SurbBalancing::default`.
pub const VPN_PING_TIER: (u64, u64) = (1_000_000, 512_000);
pub const VPN_MAIN_TIER: (u64, u64) = (10_000_000, 16_000_000);
/// The client's ping→main ramp: 20 s at one step a second (`SurbRampOptions::default`).
const VPN_RAMP_STEPS: u64 = 20;

/// gnosis_vpn-lib's `to_surb_balancer_config`.
pub fn vpn_surb_tier((buffer_bytes, upstream_bits): (u64, u64)) -> SurbBalancerConfig {
    SurbBalancerConfig {
        target_surb_buffer_size: buffer_bytes / SESSION_MTU as u64,
        max_surbs_per_sec: upstream_bits / (8 * SURB_SIZE as u64),
        ..SurbBalancerConfig::default()
    }
}

/// Local checks are cheap in-process/loopback calls; a coarse interval only adds dead time.
const LOCAL_POLL: Duration = Duration::from_millis(500);
const PEER_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(120);

/// How long the entry gets to connect to the rest of a local cluster once it has two peers.
///
/// The last node connects up to 1.7 s after the second (638 local runs), so this is never the wait in
/// practice; it bounds a scenario that took a node out before the entry booted.
const WHOLE_CLUSTER_TIMEOUT: Duration = Duration::from_secs(15);
const WHOLE_CLUSTER_POLL: Duration = Duration::from_millis(100);
const LOCAL_CHANNEL_OPEN_TIMEOUT: Duration = Duration::from_secs(120);
const EXIT_PEER_PROBE_TIMEOUT: Duration = Duration::from_secs(120);
/// Outgoing channels the strategy aims to open for the Rotsee-style path — enough for
/// path-finding to have options, unrelated to any local cluster size.
const ROTSEE_TARGET_CHANNELS: usize = 3;

/// Session destinations, which differ by network.
enum Targets {
    /// Local cluster: 0-hop and 1-hop go to two distinct full-mesh peers.
    Local {
        dest_zero_hop: Address,
        dest_one_hop: Address,
    },
    /// Rotsee: both hop counts target the one configured exit node — only it runs
    /// the loopback exit service; path-finding fills the relay for the 1-hop case.
    Rotsee { exit: Address },
}

/// Edgli network tuning. Peers speak over loopback and probe successfully, so the node
/// announces local addresses and always probes them (both the local integration test and
/// the Rotsee-style test run against a local cluster).
struct NetTuning {
    connector: BlockchainConnectorConfig,
    announce_local: bool,
    prefer_local: bool,
    probe_local: bool,
    path_planner: PathPlannerConfig,
    probe: ProbeConfig,
    strategy_tick: Duration,
    channel_open_timeout: Duration,
}

impl NetTuning {
    fn local() -> Self {
        Self {
            connector: connector_cfg(),
            announce_local: true,
            prefer_local: true,
            // Localcluster peers announce loopback/private addresses; probe them or no dial happens.
            probe_local: true,
            path_planner: PathPlannerConfig {
                min_ack_rate: 0.1, // local cluster probes succeed
                ..Default::default()
            },
            // 40 probes/s, twice the 50 ms default; with probe share 0.4 it held return_path's
            // three-hop stalling relayer 8/8 (recovery 2.0-7.8 s of 15 s).
            probe: ProbeConfig {
                pace: Duration::from_millis(25),
                ..cluster::requested_probe_interval().map_or_else(
                    ProbeConfig::default,
                    |interval| ProbeConfig {
                        timeout: interval,
                        interval,
                        recheck_threshold: interval * 10,
                        ..Default::default()
                    },
                )
            },
            strategy_tick: Duration::from_secs(10),
            channel_open_timeout: LOCAL_CHANNEL_OPEN_TIMEOUT,
        }
    }
}

pub struct IntegrationEnv {
    // Field order matters for drop: edgli first (cancels tasks), then cluster.
    edgli: Edgli,
    _reactor: futures::future::AbortHandle,
    targets: Targets,
    /// The binary-wide cluster; `None` for Rotsee (no local process).
    _cluster: Option<&'static ClusterHandle>,
}

impl Drop for IntegrationEnv {
    fn drop(&mut self) {
        // `futures::AbortHandle`'s own Drop does not abort the reactor — stop it
        // explicitly. The struct's fields then drop in declaration order (edgli
        // cancels its tasks, then the cluster tears down).
        self._reactor.abort();
    }
}

impl IntegrationEnv {
    /// Bring up the local cluster, boot Edgli on the pre-funded extra identity, start
    /// the channel strategy, and wait until at least one outgoing channel is open.
    pub async fn setup() -> anyhow::Result<Self> {
        Self::setup_with(async |_| Ok(None)).await
    }

    /// As [`Self::setup`], but `prepare` runs on the running cluster before the entry boots, so a
    /// fault it injects is there from the entry's first packet rather than discovered later.
    ///
    /// Returns the exit the 1-hop sessions should use, or `None` to leave the choice to the entry.
    /// A scenario that cuts links to one node has to name that node, since it is chosen before the
    /// entry can look at its peers.
    pub async fn setup_with(
        prepare: impl AsyncFnOnce(&ClusterSummary) -> anyhow::Result<Option<Address>>,
    ) -> anyhow::Result<Self> {
        let cluster = cluster::bring_up_shared().await?;
        let summary = cluster.summary.clone();
        let exit = prepare(&summary).await?;
        let extra = summary.extras[0].clone();

        let mut tuning = NetTuning::local();
        let mut channel_allowlist = None;
        if let Some(floor) = cluster::lab_entry_floor() {
            let exit = exit.context("a lab entry needs the scenario to name its exit")?;
            tuning.path_planner.min_paths_anonymity_floor = floor;
            channel_allowlist = Some(
                summary
                    .nodes
                    .iter()
                    .map(|n| n.address)
                    .filter(|address| *address != exit)
                    .collect::<std::collections::HashSet<_>>(),
            );
            tracing::info!(floor, %exit, "entry set up like the lab client: no channel to the exit");
        }
        let (edgli, reactor) = boot_edgli(
            &summary.blokli_url,
            &extra,
            &tuning,
            channel_allowlist
                .as_ref()
                .map_or(cluster_size(), |peers| peers.len()),
            Some(cluster_size()),
            None,
            channel_allowlist,
        )
        .await?;

        let (dest_zero_hop, dest_one_hop) = select_session_targets(&edgli).await?;
        let dest_one_hop = exit.unwrap_or(dest_one_hop);
        await_edgli_route_settled(&edgli, dest_one_hop).await?;

        Ok(Self {
            edgli,
            _reactor: reactor,
            targets: Targets::Local {
                dest_zero_hop,
                dest_one_hop,
            },
            _cluster: Some(cluster),
        })
    }

    /// As [`Self::setup`], but with the cluster configured for PIX and the entry running the PIX
    /// deposit strategy, budgeted at `budget` wxHOPR of deposits.
    ///
    /// `budget` is the parameter that matters, and it is a *budget* rather than a balance: deposits
    /// are paid by the entry's Safe, which also holds its channel stakes, so a scenario cannot
    /// arrange for it to run dry without also deciding what the stakes leave behind. See
    /// [`crate::pix::entry_config`] for how a scenario picks it, and [`crate::pix`] for why
    /// nothing here funds the entry any more.
    pub async fn setup_pix(budget: crate::HoprBalance) -> anyhow::Result<Self> {
        Self::setup_pix_with(crate::pix::entry_config(budget)?).await
    }

    /// As [`Self::setup_pix`], but with the entry's whole PIX settlement configuration supplied.
    ///
    /// A traffic-shape scenario needs this because its price, per-deposit ceiling and budget are
    /// all derived from a geometry 2 500x the demo one: at the demo price a cycle there costs more
    /// than the demo's own `max_ssa_allocation`, so every deposit is refused for being over the
    /// ceiling — which reads from the Exit as an entry that never paid. See
    /// [`crate::shapes::entry_config`].
    pub async fn setup_pix_with(pix: edgli::PixEntryConfig) -> anyhow::Result<Self> {
        cluster::request_pix();
        let cluster = cluster::bring_up_shared().await?;
        let summary = cluster.summary.clone();
        let extra = summary.extras[0].clone();

        let (edgli, reactor) = boot_edgli(
            &summary.blokli_url,
            &extra,
            &NetTuning::local(),
            cluster_size(),
            Some(cluster_size()),
            Some(pix),
            None,
        )
        .await?;

        let (dest_zero_hop, dest_one_hop) = select_session_targets(&edgli).await?;
        await_edgli_route_settled(&edgli, dest_one_hop).await?;

        Ok(Self {
            edgli,
            _reactor: reactor,
            targets: Targets::Local {
                dest_zero_hop,
                dest_one_hop,
            },
            _cluster: Some(cluster),
        })
    }

    /// Boot Edgli on a pre-funded identity read from `EDGLI_ROTSEE_*` env vars (see
    /// [`read_rotsee_env`]) and drive loopback sessions to a single configured exit node.
    /// No cluster is brought up — identity, Safe/module, blokli endpoint, and exit node all
    /// come from the environment (point them at a running local cluster via its
    /// `hoprd-localcluster status`; see `scripts/integration/rotsee-binchain.sh`). Uses
    /// local network tuning: loopback peers must be probed and the fast-chain connector is
    /// required (a public default connector times out against anvil).
    pub async fn setup_rotsee() -> anyhow::Result<Self> {
        let rotsee = read_rotsee_env()?;

        let (edgli, reactor) = boot_edgli(
            &rotsee.blokli_url,
            &rotsee.extra,
            &NetTuning::local(),
            ROTSEE_TARGET_CHANNELS,
            None,
            None,
            None,
        )
        .await?;

        // Rotsee relay nodes do not run the loopback exit service, so the exit must be a
        // node that does — supplied out of band via EDGLI_ROTSEE_EXIT_NODE.
        let exit = rotsee.exit_node.ok_or_else(|| {
            anyhow::anyhow!(
                "EDGLI_ROTSEE_EXIT_NODE is required: Rotsee relays do not run the loopback exit service"
            )
        })?;

        tracing::info!(%exit, "waiting for Rotsee exit node to be connected and probed");
        await_edgli_exit_peer_ready(&edgli, exit).await?;

        Ok(Self {
            edgli,
            _reactor: reactor,
            targets: Targets::Rotsee { exit },
            _cluster: None,
        })
    }

    /// Session destination for a given hop count, resolved against the network.
    pub fn dest_for(&self, hops: usize) -> anyhow::Result<Address> {
        Ok(match (&self.targets, hops) {
            (Targets::Local { dest_zero_hop, .. }, 0) => *dest_zero_hop,
            (Targets::Local { dest_one_hop, .. }, 1..=3) => *dest_one_hop,
            (Targets::Rotsee { exit }, 0..=3) => *exit,
            (_, n) => anyhow::bail!("unsupported hop count {n} (at most 3)"),
        })
    }

    /// Every edge the entry's graph holds, with what it has measured, one line per edge. Nodes are named
    /// by the first characters of their offchain key, as the planner's debug log prints them. For
    /// diagnosing why routing picked or dropped a relay; the verdict itself is not exposed, but a
    /// starved edge reads a score of 0 and no latency.
    pub async fn graph_report(&self) -> String {
        use edgli::hopr_lib::api::graph::{
            NetworkGraphView,
            traits::{
                EdgeImmediateProtocolObservable, EdgeLinkObservable, EdgeNetworkObservableRead,
                EdgeObservableRead, EdgeProtocolObservable,
            },
        };
        use futures::StreamExt as _;

        let graph = self.edgli.graph();
        let nodes: Vec<_> = graph.nodes().collect().await;
        let short =
            |key: &dyn std::fmt::Display| key.to_string().chars().take(8).collect::<String>();
        let mut lines = Vec::new();
        for from in &nodes {
            for to in &nodes {
                if from == to {
                    continue;
                }
                let Some(obs) = graph.edge(from, to) else {
                    continue;
                };
                let immediate = obs.immediate_qos().map(|i| {
                    format!(
                        "connected={:?} ack={:?} latency={:?} score={:?}",
                        i.is_connected(),
                        i.ack_rate(),
                        i.average_latency(),
                        i.score()
                    )
                });
                let intermediate = obs.intermediate_qos().map(|i| {
                    format!(
                        "rate={:?} latency={:?} balance={:?} score={:?}",
                        i.average_probe_rate(),
                        i.average_latency(),
                        i.balance().is_some(),
                        i.score()
                    )
                });
                lines.push(format!(
                    "{} -> {}  total={:?}  imm[{}]  int[{}]",
                    short(from),
                    short(to),
                    obs.score(),
                    immediate.unwrap_or_default(),
                    intermediate.unwrap_or_default()
                ));
            }
        }
        lines.sort();
        lines.join("\n")
    }

    /// The cluster this env owns; an error for a Rotsee env, which has none.
    /// Probes the way gnosis_vpn-client does once connected: `Dial::LOW`, focused on `focus` (the
    /// client focuses on the exits it is *not* connected to; `apply_probing` in gnosis_vpn-lib).
    /// `HOPRD_LAB_PROBING=off` stops probing instead, to tell probe evidence from SURB evidence.
    pub fn apply_connected_client_probing(&self, focus: &[Address]) -> anyhow::Result<()> {
        if std::env::var("HOPRD_LAB_PROBING").is_ok_and(|v| v == "off") {
            tracing::info!("entry probing stopped (HOPRD_LAB_PROBING=off)");
            self.edgli.set_probing_dial(None);
            return Ok(());
        }
        let chain = self.edgli.chain_api();
        let keys = focus
            .iter()
            .map(|address| {
                chain
                    .chain_key_to_packet_key(address)
                    .map_err(|e| anyhow::anyhow!("{e}"))?
                    .ok_or_else(|| anyhow::anyhow!("{address} has no packet key on chain"))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        self.edgli.set_probing_dial(Some(edgli::Dial::LOW));
        self.edgli.set_probing_focus(keys);
        Ok(())
    }

    pub fn cluster(&self) -> anyhow::Result<&ClusterSummary> {
        self._cluster
            .as_ref()
            .map(|c| &c.summary)
            .ok_or_else(|| anyhow::anyhow!("no local cluster (Rotsee env)"))
    }

    /// Cluster nodes that can carry a return path for a session exiting at `exit` — every
    /// node but the exit itself. The cluster is a full mesh, so each of them has an open
    /// channel from the exit and is a legitimate first hop back towards Edgli.
    pub fn relayer_candidates(&self, exit: Address) -> anyhow::Result<Vec<NodeInfo>> {
        Ok(self
            .cluster()?
            .nodes
            .iter()
            .filter(|n| n.address != exit)
            .cloned()
            .collect())
    }

    /// Open a non-PIX unreliable (`Segmentation | NoDelay`) session to an arbitrary
    /// [`SessionTarget`], using the library's default `max_surbs_per_data_packet` and the caller's
    /// SURB balancer configuration.
    ///
    /// Unlike [`Self::open_unreliable_session_paths`], this deliberately omits [`SessionCapability::UsePIX`]
    /// even on a v5 cluster so traffic-overhead benchmarks measure VPN datagram packing and SURB
    /// piggybacking independently of PIX fill cycles.
    pub async fn open_unreliable_session_to(
        &self,
        hops: usize,
        target: SessionTarget,
        surb_management: Option<SurbBalancerConfig>,
    ) -> anyhow::Result<(HoprSession, Address)> {
        let dest = self.dest_for(hops)?;
        let (session, _) = self
            .edgli
            .connect_to(
                dest,
                target,
                HoprSessionClientConfig {
                    forward_path: HopRouting::try_from(hops)?,
                    return_path: HopRouting::try_from(hops)?,
                    capabilities: SessionCapability::Segmentation | SessionCapability::NoDelay,
                    surb_management,
                    ..Default::default()
                },
            )
            .await?;
        Ok((session, dest))
    }

    /// Open an unreliable (`Segmentation`-only, no retransmission) session over
    /// `hops` relays to the exit node's built-in loopback service. Rate control
    /// is left ON.
    pub async fn open_unreliable_session(&self, hops: usize) -> anyhow::Result<HoprSession> {
        Ok(self.open_unreliable_session_paths(hops, hops).await?.0)
    }

    /// As [`Self::open_unreliable_session`], but with the forward and return hop counts
    /// chosen independently; also returns the exit address.
    ///
    /// A 0-hop forward paired with a 1-hop return isolates the return direction: the only
    /// packets any cluster node then forwards are replies travelling `exit → relayer →
    /// edgli`, so per-node forwarding counters read directly as a return-relayer
    /// histogram. The exit is selected by the forward hop count.
    pub async fn open_unreliable_session_paths(
        &self,
        forward_hops: usize,
        return_hops: usize,
    ) -> anyhow::Result<(HoprSession, Address)> {
        // A cluster brought up for PIX wants the PIX Session config, and a scenario should not
        // have to know that: `setup_pix` already said so once.
        if cluster::pix_enabled() {
            return self.open_pix_session(forward_hops, return_hops).await;
        }
        self.open_unreliable_session_paths_with(forward_hops, return_hops, true)
            .await
    }

    /// As [`Self::open_unreliable_session_paths`], but with no entry-side SURB balancer.
    ///
    /// Without it the entry delivers SURBs only organically, alongside data it is actually sending,
    /// so a session that goes quiet stops replenishing its exit. That is what makes an *abandoned*
    /// session model an initiator that has gone away: with the balancer on, its keep-alives go on
    /// feeding the exit SURBs long after the application has stopped, and the exit never starves —
    /// measured, on a session abandoned for 105 s that never missed a beat.
    pub async fn open_unreliable_session_unbalanced(
        &self,
        forward_hops: usize,
        return_hops: usize,
    ) -> anyhow::Result<(HoprSession, Address)> {
        self.open_unreliable_session_paths_with(forward_hops, return_hops, false)
            .await
    }

    async fn open_unreliable_session_paths_with(
        &self,
        forward_hops: usize,
        return_hops: usize,
        balance_surbs: bool,
    ) -> anyhow::Result<(HoprSession, Address)> {
        let dest = self.dest_for(forward_hops)?;
        let main = vpn_surb_tier(VPN_MAIN_TIER);
        let (session, _) = self
            .edgli
            .connect_to(
                dest,
                SessionTarget::ExitNode(0), // built-in loopback service
                HoprSessionClientConfig {
                    forward_path: HopRouting::try_from(forward_hops)?,
                    return_path: HopRouting::try_from(return_hops)?,
                    // Mirror gnosis_vpn-client's main (WG) data session — the real
                    // high-throughput config (gnosis_vpn-lib connection/options.rs +
                    // up/runner.rs). A too-low SURB mint ceiling starves the exit's
                    // return path under sustained downlink; provision it like production.
                    capabilities: SessionCapability::Segmentation | SessionCapability::NoDelay,
                    // gnosis documents `true` as 2 SURBs per packet and `false` as 1.
                    max_surbs_per_data_packet: if balance_surbs { 2 } else { 1 },
                    surb_management: balance_surbs.then_some(SurbBalancerConfig {
                        // gnosis main: 10 MB response buffer, 16 Mb/s SURB upstream.
                        target_surb_buffer_size: std::env::var("HOPRD_SURB_TARGET")
                            .ok()
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(main.target_surb_buffer_size),
                        // Experiment knob: HOPRD_SURB_MAX_PER_SEC caps the mint rate (default: the
                        // 16 Mb/s SURB upstream gnosis_vpn-client provisions).
                        max_surbs_per_sec: std::env::var("HOPRD_SURB_MAX_PER_SEC")
                            .ok()
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(main.max_surbs_per_sec),
                        // Everything else stays at the default, as in `vpn_surb_tier`.
                        //
                        // In particular `sustain_on_return_path_loss` is left off. It was set here
                        // once, on the reasoning that a lost return relayer reads as a well-stocked
                        // exit because consumption is only observed when a reply gets home. That may
                        // be true, but no client sets it, so a scenario that did was measuring a
                        // configuration nobody runs.
                        ..SurbBalancerConfig::default()
                    }),
                    ..Default::default()
                },
            )
            .await?;
        Ok((session, dest))
    }

    /// Open a PIX Session: unreliable, opted into PIX, and tuned so SSA shares actually flow.
    ///
    /// Reached through [`Self::open_unreliable_session_paths`] on a cluster brought up by
    /// [`Self::setup_pix`], not called directly.
    ///
    /// Two departures from [`Self::open_unreliable_session_paths`], both required rather than
    /// preferred.
    ///
    /// **PIX is switched on through `Edgli::with_pix`**, which adds the `UsePIX` capability *and*
    /// fills the announced quota from this node's own `protocol.pix`. One call rather than two
    /// fields because either alone is a defect the node can only report at open time.
    ///
    /// **The SURB buffer is small** — 32 kB against the throughput tests' 10 MB — and this is the
    /// least obvious knob in the whole scenario. A PIX share is baked into a SURB when the SURB is
    /// *minted*, and the exit spends its buffer roughly in order, so the buffer is a pipeline delay
    /// between share generation and share delivery. At 10 MB the exit works through SURBs minted
    /// during SSA #1 long before it touches one carrying an SSA #2 share, so cycles stop completing
    /// — which reads as a broken strategy rather than a mis-set buffer. 32 kB is 22 SURBs, so a
    /// new SSA's shares start landing within seconds of its commitment.
    ///
    /// Measured, not reasoned: the same scenario run at 10 MB recovered and swept **1** cycle where
    /// 16 kB recovered and swept **6**, and failed on the deposit-confirmation assertion.
    ///
    /// Nor smaller: the Exit's ring holds 1.5 x the target, at least 16. At 16 kB (11 SURBs) that
    /// ring stayed full, the SURBs of each `SsaCommit` evicted share-bearing ones, and half the
    /// sweep runs left an SSA one share short (hoprnet#8737). At 32 kB, none of 30 did.
    ///
    /// Only the **return** path needs a relay. The share encryption key is derived from the first
    /// *return* relayer's acknowledgement, so a zero-hop return path has nothing to derive it from
    /// and the Session is refused outright — but the forward path may be direct, and a scenario that
    /// wants to read the return-relayer histogram needs it to be (see `RETURN_ONLY` in
    /// `tests/pix_relay_loss.rs`).
    async fn open_pix_session(
        &self,
        forward_hops: usize,
        return_hops: usize,
    ) -> anyhow::Result<(HoprSession, Address)> {
        // Only the *return* path needs a relay: the share encryption key derives from the first
        // return relayer's acknowledgement. A direct forward path carries no share and needs none.
        anyhow::ensure!(
            return_hops >= 1,
            "PIX needs at least one relay on the return path (got {forward_hops} forward, \
             {return_hops} return): the share encryption key derives from the first return \
             relayer's acknowledgement, so a zero-hop return path is refused"
        );
        self.open_pix_session_with_pseudonym(forward_hops, return_hops, None)
            .await
    }

    /// [`open_pix_session`](Self::open_pix_session) under an explicit pseudonym; see
    /// [`open_pix_session_as`](Self::open_pix_session_as). `None` is the plain open.
    pub async fn open_pix_session_with_pseudonym(
        &self,
        forward_hops: usize,
        return_hops: usize,
        pseudonym: Option<HoprPseudonym>,
    ) -> anyhow::Result<(HoprSession, Address)> {
        self.open_pix_session_as(
            forward_hops,
            return_hops,
            SurbBalancerConfig {
                target_surb_buffer_size: PIX_RESPONSE_BUFFER_BYTES / SESSION_MTU as u64,
                max_surbs_per_sec: PIX_MAX_SURB_UPSTREAM_BITS / (8 * SURB_SIZE as u64),
                ..SurbBalancerConfig::default()
            },
            SessionTarget::ExitNode(0),
            pseudonym,
        )
        .await
    }

    /// [`open_pix_session`](Self::open_pix_session) with the SURB balancer and the target named by
    /// the caller.
    ///
    /// Both are what a traffic-shape scenario has to own rather than inherit:
    ///
    /// * the **balancer** because buffer depth is the knob with a measured failure on both sides —
    ///   too shallow starves the Exit mid-cycle, too deep parks share-less SURBs ahead of the
    ///   cycle's own — and the right depth is a fraction of a cycle, so it moves with the geometry
    ///   rather than being a constant. See `crate::shapes::surb_buffer_target`.
    /// * the **target** because `ExitNode(0)` is the Exit's built-in loopback, which echoes every
    ///   byte back. That makes every shape byte-symmetric, and PIX is paid for the *return*
    ///   direction — so the shapes that matter most to it, a bulk upload with almost nothing coming
    ///   back, cannot be expressed against a loopback at all. A `UdpStream` target pointed at an
    ///   asymmetric service is how they are.
    pub async fn open_pix_session_with(
        &self,
        forward_hops: usize,
        return_hops: usize,
        surb_management: SurbBalancerConfig,
        target: SessionTarget,
    ) -> anyhow::Result<(HoprSession, Address)> {
        self.open_pix_session_as(forward_hops, return_hops, surb_management, target, None)
            .await
    }

    /// [`open_pix_session_with`](Self::open_pix_session_with) under an explicit **pseudonym**.
    ///
    /// A client that is forced to reconnect re-opens its Session under the pseudonym it had, and an
    /// Exit holding that Session's funded cycle hands it back instead of starting a new one, so the
    /// client does not pay another deposit (`tests/pix_resume.rs`). `None` leaves the choice to the
    /// node, which draws a fresh random one per Session: that is what every other caller wants.
    pub async fn open_pix_session_as(
        &self,
        forward_hops: usize,
        return_hops: usize,
        surb_management: SurbBalancerConfig,
        target: SessionTarget,
        pseudonym: Option<HoprPseudonym>,
    ) -> anyhow::Result<(HoprSession, Address)> {
        // Only the *return* path needs a relay: the share encryption key derives from the first
        // return relayer's acknowledgement. A direct forward path carries no share and needs none.
        anyhow::ensure!(
            return_hops >= 1,
            "PIX needs at least one relay on the return path (got {forward_hops} forward, \
             {return_hops} return): the share encryption key derives from the first return \
             relayer's acknowledgement, so a zero-hop return path is refused"
        );
        let dest = self.dest_for(forward_hops)?;
        let base = HoprSessionClientConfig {
            forward_path: HopRouting::try_from(forward_hops)?,
            return_path: HopRouting::try_from(return_hops)?,
            capabilities: SessionCapability::Segmentation | SessionCapability::NoDelay,
            // Not `usize::MAX`, as the throughput sessions use: at a 3246 B payload a small write
            // has room for several SURBs, each carrying a share of the SSA it was minted in, and
            // an uncapped supply buries the next SSA's shares under the current one's — cycle 2
            // then never recovers. `1` is upstream's gate on the balancer's target, which keeps
            // the buffer at the depth the balancer was given.
            max_surbs_per_data_packet: 1,
            surb_management: Some(surb_management),
            pseudonym,
            ..Default::default()
        };
        let (session, _) = self
            .edgli
            .connect_to(dest, target, self.edgli.with_pix(base)?)
            .await?;
        Ok((session, dest))
    }

    /// gnosis_vpn-client's WireGuard data session, 1 hop each way (`connection/up/runner.rs`).
    /// Opens on the ping SURB tier and slews to `main_tier` over the client's 20 s ramp, 1 s a step.
    /// PIX stays off, as testenv runs these tests, so a failure is attributable to the transport alone.
    pub async fn open_vpn_session(
        &self,
        target: SessionTarget,
        capabilities: edgli::hopr_lib::exports::transport::SessionCapabilities,
        main_tier: SurbBalancerConfig,
    ) -> anyhow::Result<HoprSession> {
        use edgli::hopr_lib::exports::transport::PACKET_PAYLOAD_SIZE;

        let ping_tier = vpn_surb_tier(VPN_PING_TIER);
        let (session, configurator) = self
            .edgli
            .connect_to(
                self.dest_for(1)?,
                target,
                HoprSessionClientConfig {
                    forward_path: HopRouting::try_from(1)?,
                    return_path: HopRouting::try_from(1)?,
                    capabilities,
                    max_surbs_per_data_packet: PACKET_PAYLOAD_SIZE / SURB_SIZE,
                    surb_management: Some(ping_tier),
                    ..Default::default()
                },
            )
            .await?;
        tokio::spawn(async move {
            let lerp = |from: u64, to: u64, step: u64| {
                (from as i128 + (to as i128 - from as i128) * step as i128 / VPN_RAMP_STEPS as i128)
                    as u64
            };
            // An absolute schedule, so a late wake does not push the main tier past a caller's
            // ramp wait.
            let ramp_start = tokio::time::Instant::now();
            for step in 1..=VPN_RAMP_STEPS {
                tokio::time::sleep_until(ramp_start + Duration::from_secs(step)).await;
                let next = SurbBalancerConfig {
                    target_surb_buffer_size: lerp(
                        ping_tier.target_surb_buffer_size,
                        main_tier.target_surb_buffer_size,
                        step,
                    ),
                    max_surbs_per_sec: lerp(
                        ping_tier.max_surbs_per_sec,
                        main_tier.max_surbs_per_sec,
                        step,
                    ),
                    ..main_tier
                };
                if let Err(error) = configurator.update_surb_balancer_config(next) {
                    tracing::debug!(%error, "SURB ramp stopped: the session is gone");
                    return;
                }
            }
        });
        Ok(session)
    }

    /// Unallocated wxHOPR in the entry's Safe — the float PIX deposits are paid from.
    ///
    /// The Safe and not the node's own account: since hopr-types 4.0.0 a deposit settles through
    /// the Safe module, so that is the balance that moves. `describe_current_capacity_allocations`
    /// reports it as the `safe` allocation, which is the figure an operator running PIX is told to
    /// watch — and "unallocated" is what makes it the right one, since wxHOPR already staked into a
    /// channel is not available to a deposit.
    ///
    /// It is not a PIX-only figure. The channel-lifecycle strategy stakes and tops up from the same
    /// Safe, so read a *decrease* here as an upper bound on PIX spend rather than as a measurement
    /// of it; `pix::PixCounters::deposits` is what counts deposits.
    pub async fn entry_safe_balance(&self) -> anyhow::Result<crate::HoprBalance> {
        Ok(self
            .edgli
            .describe_current_capacity_allocations()
            .await?
            .safe
            .stake)
    }

    /// Session tuned to expose tokio executor starvation for the profiling harness:
    /// rate control OFF and a small SURB pool, so a non-yielding writer that holds a
    /// worker thread visibly starves the SURB balancer (throughput collapses). See
    /// `tests/profiling.rs`.
    pub async fn open_profiling_session(&self, hops: usize) -> anyhow::Result<HoprSession> {
        let dest = self.dest_for(hops)?;
        let (session, _) = self
            .edgli
            .connect_to(
                dest,
                SessionTarget::ExitNode(0),
                HoprSessionClientConfig {
                    forward_path: HopRouting::try_from(hops)?,
                    return_path: HopRouting::try_from(hops)?,
                    capabilities: SessionCapability::Segmentation
                        | SessionCapability::NoRateControl,
                    surb_management: Some(SurbBalancerConfig {
                        target_surb_buffer_size: 600,
                        max_surbs_per_sec: 300,
                        ..SurbBalancerConfig::default()
                    }),
                    ..Default::default()
                },
            )
            .await?;
        Ok(session)
    }
}

/// Boot Edgli on `extra`, connect to peers, start the channel-lifecycle strategy, and
/// wait until at least one outgoing channel is open. Shared by the local and Rotsee
/// setups. `target_channels` is how many outgoing channels the strategy aims to open to
/// discovered peers; any pre-existing "genesis" Open channels to non-peer accounts (a
/// pre-funded identity may hold some) are added on top so the target still reaches live
/// peers. `cluster_nodes` is the size of the local cluster the entry should be connected to
/// before a scenario opens a Session (see [`await_edgli_whole_cluster`]); `None` on Rotsee,
/// where two peers are all there is to wait for. `pix` adds the Entry-side PIX settlement strategy;
/// without it the entry cannot pay, so it cannot hold a PIX Session open.
async fn boot_edgli(
    blokli_url: &str,
    extra: &ExtraInfo,
    tuning: &NetTuning,
    target_channels: usize,
    cluster_nodes: Option<usize>,
    pix: Option<edgli::PixEntryConfig>,
    channel_allowlist: Option<std::collections::HashSet<Address>>,
) -> anyhow::Result<(Edgli, futures::future::AbortHandle)> {
    tracing::info!(safe = %extra.safe_address, "booting Edgli");
    // A stable per-identity store keeps issued ticket indices across the tests of one binary;
    // redb locks it while a previous Edgli is still shutting down, so retry on that error only.
    let ticket_store = extra.keystore_path.with_extension("tickets.redb");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let edgli = loop {
        let hopr_keys: HoprKeys = IdentityRetrievalModes::FromFile {
            password: &extra.password,
            id_path: extra.keystore_path.to_str().unwrap(),
        }
        .try_into()?;
        match Edgli::new(
            edgli_config(&extra.safe_address, &extra.module_address, tuning),
            hopr_keys,
            BlokliEndpoint::new(blokli_url.parse()?),
            Some(tuning.connector),
            tuning.probe_local,
            Some(ticket_store.clone()),
            |s: EdgliInitState| tracing::info!(?s, "edgli init"),
        )
        .await
        {
            Err(e)
                if {
                    let msg = format!("{e:?}").to_lowercase();
                    msg.contains("already open") || msg.contains("alreadyopen")
                } && tokio::time::Instant::now() < deadline =>
            {
                tracing::debug!("ticket store still locked by the previous Edgli, retrying");
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            res => break res?,
        }
    };
    tracing::info!("waiting for Edgli to connect to ≥2 peers");
    await_edgli_peers_connected(&edgli, 2).await?;
    if let Some(nodes) = cluster_nodes {
        await_edgli_whole_cluster(&edgli, nodes).await?;
    }

    // A pre-funded identity (especially on Rotsee) may already hold Open channels to
    // accounts that are not currently connected peers. The strategy counts all Open
    // channels, so add those to the target to still open `target_channels` to live peers.
    let peers: std::collections::HashSet<Address> = edgli
        .connected_peer_addresses()
        .await?
        .into_iter()
        .collect();
    let genesis_channels = edgli
        .my_outgoing_channels()
        .await?
        .into_iter()
        .filter(|c| c.status == ChannelStatus::Open && !peers.contains(&c.destination))
        .count();
    if genesis_channels > 0 {
        tracing::info!(
            genesis_channels,
            "compensating for pre-existing channels in target"
        );
    }

    // The population floor is the target, so the close pass can never run: it stops as soon as
    // `remaining_open <= min_open_channels`, and with the two equal there is nothing it may close.
    //
    // A floor of one let it close two of three channels ten minutes into a quiet Session, after
    // which every forward send failed with `cannot find 1 hop path` — 16 866 times in one run,
    // while the Session itself was healthy and had just completed a PIX cycle. Zeroing
    // `close_below_quality_score` below removes the *quality* trigger but not the others, and no
    // scenario in this crate relies on the strategy closing a channel: the one that needs a
    // relayer gone kills its process instead. So the floor is the reliable guard, and the quality
    // threshold stays as defence in depth.
    let sizing = IncentiveConfiguration {
        min_open_channels: target_channels + genesis_channels,
        target_open_channels: target_channels + genesis_channels,
        ..Default::default()
    };
    // Sync and sizing-only since edge-client#136: the strategy resolves capacities to balances
    // each tick against the live winning probability, so nothing is read from the chain here.
    // `channel_capacity` is left at its default deliberately -- raising it also raises the safe
    // gate below which the node opens *zero* channels, which is not what this scenario measures.
    let mut strat_cfg = default_strategy_cfg(&sizing)?;
    for kind in &mut strat_cfg.strategies {
        if let EdgeStrategyKind::ChannelLifecycle(lc) = kind {
            lc.eligibility = EligibilityConfig {
                min_peer_quality_score: 0.0,
                require_observed_since_start: false,
                allowlist: channel_allowlist.clone(),
                ..Default::default()
            };
            // Never close a channel over its peer's quality score.
            //
            // Eligibility above governs which peers are worth *opening* to; this governs closing,
            // and on a local cluster the two disagree in a way that ends long scenarios. Probing
            // needs traffic to score a peer, and a Session that is deliberately quiet — an idle
            // PIX shape sends 32 bytes every 25 s — produces almost none, so the score decays
            // below the 0.3 default and the strategy closes the channel underneath a Session that
            // is working perfectly. Measured: channels opened at T+0 were closed at T+10m07s,
            // after which every forward send failed with `cannot find 1 hop path` — 17 522 times
            // in one run.
            //
            // Zeroed rather than lowered, for the reason `min_peer_quality_score` above is: the
            // three relays in a local cluster are the only ones there are, so closing one on
            // quality does not reroute around a bad peer, it removes the path. Scenarios that
            // *want* a peer gone kill the process instead — see `tests/return_path.rs`.
            lc.closure.close_below_quality_score = 0.0;
            lc.tick_interval = tuning.strategy_tick;
        }
    }
    if let Some(pix) = pix {
        tracing::info!(
            price_per_byte = %pix.strategy.price_per_byte,
            max_ssa_allocation = %pix.strategy.max_ssa_allocation,
            "entry will run the PIX deposit strategy"
        );
        strat_cfg
            .strategies
            .push(EdgeStrategyKind::Pix(Box::new(pix)));
    }
    let reactor = edgli.run_reactor_from_cfg(strat_cfg)?.abort_handle;

    // Require one channel *beyond* any pre-existing genesis channels, so the gate proves the
    // strategy opened a fresh channel to a live peer rather than passing on genesis alone
    // (otherwise a pre-funded Rotsee identity satisfies it immediately and the later
    // connect_to fails with an opaque session timeout).
    tracing::info!("waiting for strategy to open ≥1 new outgoing channel");
    await_edgli_channels_open(&edgli, 1 + genesis_channels, tuning.channel_open_timeout).await?;

    Ok((edgli, reactor))
}

/// How long a measured route must hold before the entry counts as settled.
const ROUTE_SETTLED_FOR: Duration = Duration::from_secs(5);
const ROUTE_SETTLE_TIMEOUT: Duration = Duration::from_secs(90);

/// Waits until some relay carries a 1-hop route to `exit` both ways, every edge scored above zero.
/// A booting entry's first loopbacks fail and read its relays as dead for ~20-30 s (edge-client#272),
/// and a session opened meanwhile finds no path. Warns on timeout; the scenario decides.
async fn await_edgli_route_settled(edgli: &Edgli, exit: Address) -> anyhow::Result<()> {
    use edgli::hopr_lib::api::graph::{NetworkGraphView, traits::EdgeObservableRead};
    use futures::StreamExt as _;

    let key = |address: Address| -> anyhow::Result<_> {
        edgli
            .chain_api()
            .chain_key_to_packet_key(&address)
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .ok_or_else(|| anyhow::anyhow!("{address} has no packet key on chain"))
    };
    let (me, exit) = (key(edgli.me_onchain())?, key(exit)?);
    let started = tokio::time::Instant::now();
    let mut settled_since = None;
    loop {
        let graph = edgli.graph();
        let measured = |from, to| {
            graph
                .edge(from, to)
                .and_then(|obs| obs.score())
                .is_some_and(|score| score > 0.0)
        };
        let relays: Vec<_> = graph.nodes().collect().await;
        let routed = relays.iter().any(|relay| {
            *relay != me
                && *relay != exit
                && measured(&me, relay)
                && measured(relay, &exit)
                && measured(&exit, relay)
                && measured(relay, &me)
        });
        let now = tokio::time::Instant::now();
        if !routed {
            settled_since = None;
        } else if now - *settled_since.get_or_insert(now) >= ROUTE_SETTLED_FOR {
            tracing::info!(waited = ?started.elapsed(), "Edgli has a measured route to the exit");
            return Ok(());
        }
        if started.elapsed() >= ROUTE_SETTLE_TIMEOUT {
            tracing::warn!(%exit, "Edgli has no measured route to the exit; sessions may find no path");
            return Ok(());
        }
        tokio::time::sleep(LOCAL_POLL).await;
    }
}

/// Connector tuning every chain-touching path here needs.
///
/// Left at the default it submits the transaction, waits for a confirmation blokli has not indexed
/// yet, and returns "operation timed out at the client" while the transfer is in fact mined.
///
/// Private again since the PIX float stopped needing its own funding transaction — it used to be
/// `pub(crate)` for the side connector that made it.
fn connector_cfg() -> BlockchainConnectorConfig {
    BlockchainConnectorConfig {
        // Default tx-confirmation budget is too tight for blokli's SSE indexing on Anvil.
        tx_timeout_multiplier: 10,
        ..Default::default()
    }
}

fn edgli_config(
    safe_address: &Address,
    module_address: &Address,
    tuning: &NetTuning,
) -> HoprLibConfig {
    use edgli::hopr_lib::{
        config::{HoprPacketPipelineConfig, TransportConfig},
        exports::transport::{
            HoprProtocolConfig,
            config::{StreamProtocolConfig, SurbPopOrder, SurbStoreConfig},
        },
    };
    let mut cfg = HoprLibConfig {
        host: HostConfig {
            address: HostType::IPv4("0.0.0.0".to_string()),
            port: edge_p2p_port(),
        },
        publish: true,
        protocol: HoprProtocolConfig {
            transport: TransportConfig {
                announce_local_addresses: tuning.announce_local,
                prefer_local_addresses: tuning.prefer_local,
            },
            path_planner: tuning.path_planner,
            probe: tuning.probe,
            // Experiment: hopr-lib 61120e77 reuses this 2 s default as a write-stall timeout that evicts
            // a peer's stream with every queued packet and ack. Raised to test it as the 1-hop regression.
            stream: StreamProtocolConfig {
                egress_backpressure_timeout: Duration::from_secs(30),
                ..Default::default()
            },
            packet: HoprPacketPipelineConfig {
                surb_store: SurbStoreConfig {
                    // FIFO-only since hoprnet#8473; matches the Exit, so the cluster measures one order.
                    pop_order: SurbPopOrder::Fifo,
                    // A scenario may shrink the reply-opener cache to bring its overflow into a
                    // CI-length window; otherwise the library default (100 000) stands.
                    max_openers_per_pseudonym: cluster::edgli_max_openers()
                        .unwrap_or(SurbStoreConfig::default().max_openers_per_pseudonym),
                    ..Default::default()
                },
                ..Default::default()
            },
            // edgli derives the quota it announces from these dimensions and nothing else, and the
            // Exit refuses any Session whose quota falls outside its `quota_range`.
            pix: crate::pix::dimensions(),
            ..Default::default()
        },
        safe_module: SafeModule {
            safe_address: *safe_address,
            module_address: *module_address,
        },
        ..Default::default()
    };
    // Slots probes keep while session data is queued (hoprnet#8705, default 0.1). Entry only; see
    // the probe pace in NetTuning::local.
    cfg.protocol.output_priority.probe_share = 0.4;
    cfg
}

/// Rotsee configuration read from the environment.
struct RotseeConfig {
    blokli_url: String,
    extra: ExtraInfo,
    exit_node: Option<Address>,
}

/// Read the Rotsee identity + network config from `EDGLI_ROTSEE_*` env vars.
fn read_rotsee_env() -> anyhow::Result<RotseeConfig> {
    fn required(var: &str) -> anyhow::Result<String> {
        std::env::var(var).map_err(|_| {
            anyhow::anyhow!(
                "{var} is not set. The Rotsee test needs a pre-funded, on-chain-registered \
                 Gnosis identity supplied via: EDGLI_ROTSEE_BLOKLI_URL, EDGLI_ROTSEE_IDENTITY_FILE, \
                 EDGLI_ROTSEE_IDENTITY_PASSWORD, EDGLI_ROTSEE_SAFE_ADDRESS, EDGLI_ROTSEE_MODULE_ADDRESS \
                 (plus EDGLI_ROTSEE_EXIT_NODE for the loopback exit)."
            )
        })
    }

    let blokli_url = required("EDGLI_ROTSEE_BLOKLI_URL")?;
    let keystore_path = std::path::PathBuf::from(required("EDGLI_ROTSEE_IDENTITY_FILE")?);
    let password = required("EDGLI_ROTSEE_IDENTITY_PASSWORD")?;
    let safe_address = required("EDGLI_ROTSEE_SAFE_ADDRESS")?
        .parse::<Address>()
        .context("EDGLI_ROTSEE_SAFE_ADDRESS: invalid address")?;
    let module_address = required("EDGLI_ROTSEE_MODULE_ADDRESS")?
        .parse::<Address>()
        .context("EDGLI_ROTSEE_MODULE_ADDRESS: invalid address")?;
    let exit_node = std::env::var("EDGLI_ROTSEE_EXIT_NODE")
        .ok()
        .map(|s| s.parse::<Address>())
        .transpose()
        .context("EDGLI_ROTSEE_EXIT_NODE: invalid address")?;

    tracing::info!(%blokli_url, %safe_address, %module_address, ?exit_node, "Rotsee config from env");
    Ok(RotseeConfig {
        blokli_url,
        extra: ExtraInfo {
            safe_address,
            module_address,
            keystore_path,
            password,
        },
        exit_node,
    })
}

/// Wait until `target` is a connected, probed peer in Edgli's network graph.
///
/// Path-finding scores edges from probe observations (RFC-0010 §6.2); before the exit
/// is in the graph, session construction to it times out. Polls until the exit's chain
/// address resolves to an offchain key via the on-chain registry AND that key appears in
/// `all_network_peers(0.0)` (quality floor 0.0 = connected AND at least one probe). The
/// chain-key lookup is done inside the loop: right after boot the connector may not have
/// indexed the exit's account yet, so a one-shot resolve could fail spuriously.
async fn await_edgli_exit_peer_ready(edgli: &Edgli, target: Address) -> anyhow::Result<()> {
    poll_until(
        EXIT_PEER_PROBE_TIMEOUT,
        Duration::from_secs(5),
        "Rotsee exit peer connected + probed",
        || async {
            let Some(offchain_key) = edgli
                .chain_api()
                .chain_key_to_packet_key(&target)
                .map_err(|e| anyhow::anyhow!("{e}"))?
            else {
                // Not yet indexed on chain — keep waiting.
                return Ok(false);
            };
            let peers = edgli
                .transport()
                .all_network_peers(0.0)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            Ok(peers.iter().any(|(k, _)| k == &offchain_key))
        },
    )
    .await
}

async fn await_edgli_peers_connected(edgli: &Edgli, min_peers: usize) -> anyhow::Result<()> {
    poll_until(
        PEER_DISCOVERY_TIMEOUT,
        LOCAL_POLL,
        "Edgli peer discovery",
        || async {
            let peers = edgli.connected_peer_addresses().await?;
            Ok(peers.len() >= min_peers)
        },
    )
    .await
}

/// Waits until the entry is connected to all `nodes` of the local cluster.
///
/// A Session draws its first SURBs, a whole stock of them, over the relayers connected when it opens,
/// and the entry used to open it as soon as two peers were there. Measured over 638 local runs, the
/// Session opened before every node was connected in 7 of 10, and the busiest relayer's share of the
/// replies followed the nodes still missing: 27-33 % with none, 30-36 % with one, 40-45 % with two, and
/// 66-76 % with three of four relayers missing, which is what failed
/// `return_paths_should_spread_across_distinct_relayers`. With this wait (150 runs each way) it never
/// opened early, and the busiest share stayed at or below 42 % against 69 %.
///
/// Connected is all it waits for, deliberately. Waiting for every node to be probed as well, or for a
/// probe round after that, opens the Session while the first scores are coming in, one relayer at a
/// time, and the planner then favours the relayers it has scores for: the busiest share went up, not
/// down (median 37 against 34 % probed, 36 against 34 % and up to 50 % a round later).
///
/// Not an error when the cluster does not come together within [`WHOLE_CLUSTER_TIMEOUT`]: two peers
/// are all a Session needs, and a scenario may have taken a node out before the entry booted. It
/// says so, because the relayers still missing get none of the Session's first SURBs.
async fn await_edgli_whole_cluster(edgli: &Edgli, nodes: usize) -> anyhow::Result<()> {
    let started = tokio::time::Instant::now();
    loop {
        let connected = edgli.connected_peer_addresses().await?.len();
        if connected >= nodes {
            tracing::info!(connected, waited = ?started.elapsed(), "Edgli is connected to the whole cluster");
            return Ok(());
        }
        if started.elapsed() >= WHOLE_CLUSTER_TIMEOUT {
            tracing::warn!(
                connected,
                nodes,
                "Edgli is not connected to the whole cluster yet; a Session opened now draws its first \
                 SURBs over the relayers connected so far"
            );
            return Ok(());
        }
        tokio::time::sleep(WHOLE_CLUSTER_POLL).await;
    }
}

async fn await_edgli_channels_open(
    edgli: &Edgli,
    min_open: usize,
    timeout: Duration,
) -> anyhow::Result<()> {
    poll_until(timeout, LOCAL_POLL, "Edgli channel open", || async {
        let channels: Vec<ChannelEntry> = edgli.my_outgoing_channels().await?;
        Ok(channels
            .iter()
            .filter(|c| c.status == ChannelStatus::Open)
            .count()
            >= min_open)
    })
    .await
}

async fn select_session_targets(edgli: &Edgli) -> anyhow::Result<(Address, Address)> {
    let (raw_channels, peers) = tokio::try_join!(
        edgli.my_outgoing_channels(),
        edgli.connected_peer_addresses()
    )?;
    // On a shared chain edgli keeps channels to identities a larger earlier cluster ran, now offline.
    let zero_hop = raw_channels
        .into_iter()
        .find(|c| c.status == ChannelStatus::Open && peers.contains(&c.destination))
        .ok_or_else(|| anyhow::anyhow!("no open outgoing channel to a connected peer"))?
        .destination;
    let one_hop = peers
        .into_iter()
        .find(|a| *a != zero_hop)
        .ok_or_else(|| anyhow::anyhow!("need ≥2 distinct connected peers for 1-hop"))?;
    tracing::info!(zero_hop = %zero_hop, one_hop = %one_hop, "session targets selected");
    Ok((zero_hop, one_hop))
}

async fn poll_until<F, Fut>(
    timeout: Duration,
    sleep: Duration,
    what: &str,
    mut check: F,
) -> anyhow::Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<bool>>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if check().await? {
            return Ok(());
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "timeout ({timeout:?}) waiting for {what}"
        );
        tokio::time::sleep(sleep).await;
    }
}
