//! Return-path resilience: does a reply stream survive losing one of its relays?
//!
//! # The incident these reproduce
//!
//! On 2026-08-11 a `gnosis_vpn-client` session broke. Post-mortem: ~99.6% of the exit's
//! return SURBs named just three first relayers, so when one went away the return path
//! lost 33–44% of its packets at once — past the ~20% a reliable session tolerates — and
//! the stream corrupted rather than degrading.
//!
//! Two independent weaknesses produced that:
//!
//! 1. **Concentration.** Each return path was drawn with an independent weighted pick
//!    from one cached candidate list, so the highest-scored relayers won nearly every
//!    draw. The fix tempers the weights (`w' = w^0.5`) before sampling, which compresses
//!    the ratio between candidates without reordering them, so a good relayer still wins
//!    more often but a single one no longer owns the return stream (hoprnet#8331).
//!
//!    An earlier attempt bucketed candidates and rotated between K of them. That could
//!    never work: `MAX_SURBS_IN_PACKET` is `PAYLOAD_SIZE / HoprSurb::SIZE` = 2, so K was
//!    pinned at 2 whatever the config said, and the rotation measured 2.97 imbalance --
//!    between the two pre-fix runs rather than below them.
//! 2. **Staleness.** The exit drained its SURB buffer oldest-first, so a return path
//!    that had already changed kept being used until a multi-megabyte backlog was
//!    consumed (hoprnet#8328), and SURBs whose first hop was no longer payable were
//!    used anyway (hoprnet#8329).
//!
//! # How they are measured
//!
//! Both tests open a session whose **forward** path is 0-hop and whose **return** path is
//! 1-hop. The asymmetry is the whole trick: no cluster node relays anything on the way
//! out, so `hopr_packets_count{type="forwarded"}` on each node counts exactly the replies
//! it carried. The per-node deltas are a return-relayer histogram (see
//! [`hoprd_integration_test::relayers`]).
//!
//! - [`return_paths_should_spread_across_distinct_relayers`] measures the mechanism: the
//!   histogram must be spread, not a spike.
//! - [`session_should_survive_return_relayer_loss`] reproduces the incident: kill the
//!   busiest return relayer mid-session and require the stream to keep flowing.
//!
//! Both are `#[ignore]` (they need the external binaries and a chain) and both want more
//! relayer candidates than the throughput tests, so they run their own 5-node cluster.
//!
//! # Running them
//!
//! ```bash
//! HOPRD_KEEP_ARTIFACTS=1 HOPRD_BIN=<hoprd> HOPRD_LOCALCLUSTER_BIN=<localcluster> \
//! TEST_TARGET=return_path TEST_ARGS=--nocapture SCENARIOS=<test name> \
//!   bash scripts/integration/run-binchain.sh > /tmp/run.log 2>&1
//! ```
//!
//! One at a time -- the cluster binds fixed ports. `HOPRD_KEEP_ARTIFACTS=1` always, or the node
//! logs are deleted at teardown and a failed run yields nothing. **Redirect with `>`, never pipe
//! into `tail`**: a pipe buffers the whole run, and the pipeline's exit status becomes `tail`'s, so
//! a failed test reports success. One run was read as passing for exactly that reason.
//!
//! # Which build each participant runs
//!
//! | participant | role | comes from |
//! | ----------- | ---- | ---------- |
//! | entry (`edgli`, in-process) | opens the session, mints SURBs, selects return paths | a Cargo git dependency in `integration/Cargo.toml`, compiled into this binary |
//! | relayers + exit | forward packets, reply | `$HOPRD_BIN` / `$HOPRD_LOCALCLUSTER_BIN` at runtime |
//! | chain | anvil + blokli | nix `result-*` |
//!
//! The entry is a **compile-time** dependency and the nodes are **runtime** binaries, so they can
//! silently be different builds. Before trusting a result, name the participant that owns the
//! behaviour under test and confirm *that* one carries the change -- a `strings` grep for a marker
//! unique to it is enough. Four separate runs were once invalidated this way, and the failure is
//! indistinguishable from "the fix does not work".
//!
//! For the same reason, a behavioural setting has to be stated on **both** sides: the entry
//! configures itself in [`hoprd_integration_test::env`], the nodes through their own config or
//! [`hoprd_integration_test::cluster::request_node_env`]. `SurbPopOrder` once differed between the
//! two ends for a long while, and every reading of return-path behaviour was against a mismatched
//! pair.
//!
//! # Reading a result
//!
//! - Read `outcome` first. `NeverStarted` / `SessionClosed` mean nothing was serving the session,
//!   and every other number in that run is about a stream with no counterparty.
//! - Read `foreign` next. Non-zero means traffic from an earlier phase surfaced in this one; it is
//!   excluded from the figures, but a large value means the drain failed and the phases are mixed.
//! - Check the baseline before anything else. A collapsed pre-kill pump makes every post-kill
//!   number meaningless -- and is itself the finding, since it means the change under test broke a
//!   healthy session.
//! - Healthy-run throughput varies 1-45 %. A single run cannot establish an improvement; compare
//!   against the spread, not against one prior number.
//! - Log timestamps are UTC, file mtimes are local. Compare like with like before concluding a
//!   binary predates a run.
//! - Strip ANSI before grepping structured fields: `tracing` wraps *field names* in escape codes,
//!   so `grep -c 'sessions=1'` returns zero on a line that plainly contains it. Pipe through
//!   `sed -E 's/\x1b\[[0-9;]*m//g'` first.
//! - All lines on the test's own stdout come from the in-process entry; node logs are separate
//!   files. A `hopr_transport` target in stdout is the entry, not a relayer.

use std::time::{Duration, Instant};

use edgli::hopr_lib::exports::transport::SESSION_MTU;
use hoprd_integration_test::{
    Address, HoprSession, IntegrationEnv,
    cluster::{self, NodeInfo, request_cluster_size, request_latency_profile},
    pump::{
        PumpOpts, PumpOutcome, RECORD_SIZE, Transfer, drain_until_quiet, pace_for_rate,
        pace_for_rate_with_chunk, pump_halves, tagged_payload,
    },
    relayers::{self, RelayerSpread},
    session_metrics, surb_store,
};

/// `hoprd-localcluster` caps out here, and every extra node is one more possible return
/// relayer: with 5 nodes the exit has 4, enough for concentration and spread to look
/// nothing alike.
const NODES: usize = 5;

/// Cluster for the two-hop and partition scenarios: seven candidates, so a two-hop path and a
/// partitioned relayer still leave several distinct routes.
const LARGE_NODES: usize = 8;

/// Distinct inbound delays per node, so the relayers do **not** all look alike.
///
/// This is load-bearing, not flavour. On an unshaped local cluster every relayer probes at
/// essentially the same latency, every path weight is equal, and a weighted-random draw is
/// indistinguishable from any other strategy over enough samples — measured: the pre-fix
/// stack produced the same 25/25/25/25 histogram as the fixed one. Tempering is monotone,
/// so with equal weights it is the identity. Concentration only appears
/// when edge scores differ, which is also the condition that produced it in the incident.
///
/// The values are chosen against RFC-0014's **step-function** latency score (summary
/// §6.3), not spread evenly in milliseconds — anything inside the same step scores
/// identically, so evenly-spaced delays waste candidates on duplicate scores:
///
/// | delay   | score |
/// | ------- | ----- |
/// | ≤75 ms  | 1.00  |
/// | ≤125 ms | 0.70  |
/// | ≤200 ms | 0.30  |
/// | >200 ms | 0.15  |
///
/// One node per step gives a 6.7× spread between best and worst, which is what tempering
/// has to compress: `6.7^0.5` is 2.58 before the two-per-packet draw flattens it further.
/// Without a spread there is nothing to compress and nothing to measure. Node 0 is the
/// fastest so that whichever node becomes the exit, the remaining relayers still span
/// several steps.
const LATENCY_PROFILE: &str = r#"
per_node:
  0: "10ms"
  1: "40ms"
  2: "110ms"
  3: "170ms"
  4: "260ms"
  5: "40ms"
  6: "110ms"
  7: "170ms"
"#;

/// Which direction of the session is put on a relay, and therefore which one the kill removes.
///
/// The scenarios differ only in this. Everything else -- the payload, the pacing, the settle, the
/// thresholds, the assertions -- is shared, so a difference in outcome between them is a
/// difference in the protocol rather than in how they were measured.
///
/// # Why one hop and zero
///
/// The relayer histogram counts `hopr_packets_count{type="forwarded"}` per node, which does not
/// say which direction a packet was travelling. Pinning the *other* direction to 0 hops removes
/// the ambiguity: no cluster node relays anything that way, so every forwarded packet belongs to
/// the direction under test and the busiest node is unambiguously its relay.
#[derive(Clone, Copy, Debug)]
struct Topology {
    /// Names the direction in log lines and failure messages.
    direction: &'static str,
    forward_hops: usize,
    return_hops: usize,
    nodes: usize,
    /// Cut only the exit's link to the victim instead of killing it: the victim stays up and Edgli
    /// keeps its own link to it, so only the exit can notice.
    cut_exit_link: bool,
    /// Stall the exit's link to the victim instead: it stays connected but trickles.
    stall_exit_link: bool,
    /// Stall every cluster link of the victim instead: alive and connected everywhere, slow in any
    /// position of a path.
    stall_victim: bool,
    /// After recovering, keep the load on until the dead relayer's probation SURBs are being spent.
    hold_steady: bool,
    /// Close the exit's channels to all but this many relayers before the warm-up. The lab exit
    /// had 3, so a relayer on probation came back as one of 3 return candidates, not one of 7.
    exit_channels: Option<usize>,
}

/// Replies travel over one relay; the request path is direct.
///
/// The shape of the original incident, and the one the entry reassembles.
const RETURN_PATH: Topology = Topology {
    direction: "return",
    forward_hops: 0,
    return_hops: 1,
    nodes: NODES,
    cut_exit_link: false,
    stall_exit_link: false,
    stall_victim: false,
    hold_steady: false,
    exit_channels: None,
};

/// The mirror image: requests travel over one relay, replies come back directly.
///
/// Reassembly happens at the *exit* here, not the entry, so this covers the half of the fix that
/// lives in the hoprd binary rather than in the client. A session that survives return-path loss
/// says nothing about this one -- different process, different build, and in a real deployment
/// they are upgraded separately.
const FORWARD_PATH: Topology = Topology {
    direction: "forward",
    forward_hops: 1,
    return_hops: 0,
    nodes: NODES,
    cut_exit_link: false,
    stall_exit_link: false,
    stall_victim: false,
    hold_steady: false,
    exit_channels: None,
};

/// One relay in each direction: what a real deployment runs.
///
/// Both directions traverse a relay, so a forwarded packet cannot be attributed to one of them and
/// the histogram identifies only "the busiest relay". Weaker as a diagnostic, stronger as an
/// end-to-end check.
const SYMMETRIC: Topology = Topology {
    direction: "symmetric",
    forward_hops: 1,
    return_hops: 1,
    nodes: NODES,
    cut_exit_link: false,
    stall_exit_link: false,
    stall_victim: false,
    hold_steady: false,
    exit_channels: None,
};

/// Replies over one relay whose link to the exit is cut while Edgli still reaches it.
const RETURN_EXIT_CUT: Topology = Topology {
    direction: "return-exit-cut",
    forward_hops: 0,
    return_hops: 1,
    nodes: LARGE_NODES,
    cut_exit_link: true,
    stall_exit_link: false,
    stall_victim: false,
    hold_steady: false,
    exit_channels: None,
};

/// As [`RETURN_EXIT_CUT`] in the shape of the 2026-11-23 lab arm, held under load until well past
/// the verdict lapsing into probation: one hop each way, an exit with channels to three relayers,
/// and an entry with a floor of three and no channel to the exit.
const RETURN_EXIT_CUT_HELD: Topology = Topology {
    direction: "return-exit-cut-held",
    forward_hops: 1,
    hold_steady: true,
    exit_channels: Some(3),
    ..RETURN_EXIT_CUT
};

/// The lab client's `min_paths_anonymity_floor`.
const LAB_ANONYMITY_FLOOR: usize = 3;

/// As [`RETURN_EXIT_CUT`] over two-hop return paths.
const TWO_HOP_RETURN_EXIT_CUT: Topology = Topology {
    direction: "two-hop-return-exit-cut",
    forward_hops: 0,
    return_hops: 2,
    nodes: LARGE_NODES,
    cut_exit_link: true,
    stall_exit_link: false,
    stall_victim: false,
    hold_steady: false,
    exit_channels: None,
};

/// Replies over one relay whose link to the exit stalls periodically: alive, connected, too slow.
const RETURN_EXIT_STALL: Topology = Topology {
    direction: "return-exit-stall",
    forward_hops: 0,
    return_hops: 1,
    nodes: LARGE_NODES,
    cut_exit_link: false,
    stall_exit_link: true,
    stall_victim: false,
    hold_steady: false,
    exit_channels: None,
};

/// Two relays each way, busiest one killed: the victim can sit anywhere on either path,
/// including deeper than the exit or Edgli can see.
const TWO_HOP_SYMMETRIC: Topology = Topology {
    direction: "two-hop-symmetric",
    forward_hops: 2,
    return_hops: 2,
    nodes: LARGE_NODES,
    cut_exit_link: false,
    stall_exit_link: false,
    stall_victim: false,
    hold_steady: false,
    exit_channels: None,
};

/// Three relays each way: a killed relayer sits in the middle or last position of most paths
/// through it, where the exit cannot see it.
const THREE_HOP_SYMMETRIC: Topology = Topology {
    direction: "three-hop-symmetric",
    forward_hops: 3,
    return_hops: 3,
    nodes: LARGE_NODES,
    cut_exit_link: false,
    stall_exit_link: false,
    stall_victim: false,
    hold_steady: false,
    exit_channels: None,
};

/// Three relays each way with the busiest one stalling on every link.
const THREE_HOP_STALL: Topology = Topology {
    direction: "three-hop-stall",
    forward_hops: 3,
    return_hops: 3,
    nodes: LARGE_NODES,
    cut_exit_link: false,
    stall_exit_link: false,
    stall_victim: true,
    hold_steady: false,
    exit_channels: None,
};

/// Warm-up payload: enough packets to make the relayer histogram unambiguous, no more.
///
/// Its only jobs are to establish the baseline rate and to show who is carrying replies. Keeping it
/// small also keeps the session quiet sooner, so the kill lands on an idle session rather than on
/// one still draining.
const WARMUP_BYTES: usize = 2 * 1024 * 1024;

/// How long the survival phase must keep *offering* data after the kill.
///
/// This is the defect that made an earlier version of this test unmeasurable. The session is
/// unreliable -- there is no retransmission -- so bytes lost during the outage never arrive, and a
/// payload handed to the session as fast as it will take it is fully committed within seconds. The
/// entire result was therefore decided inside the pre-detection window, and everything after it was
/// a buffer draining. Recovery can only be observed if load is still being offered when it happens,
/// so the survival phase is paced to span several times the deadline.
const SURVIVAL_LOAD_DURATION: Duration = Duration::from_secs(60);

/// Fraction of the measured baseline rate at which the survival phase offers data.
///
/// Below 1.0 on purpose. `before_kill.mbps` is a *burst* rate: the warm-up drains a SURB buffer
/// that was filled before it started, so it measures what the session can do with SURBs already
/// in hand, not what it sustains. Offering that same rate back after a quarter of the return
/// capacity has gone simply backpressures the writer -- measured, a 60 s offer took 266 s, and
/// the "recovery" at ~270 s was the backlog draining, not the path returning. The pump's own
/// pacing cannot detect this, because backpressure and not [`pace_for_rate`] sets the real rate.
///
/// Must also stay **above** [`RECOVERY_FRACTION`], or the test demands exactly what it offers and
/// any loss at all puts the target out of reach.
const SURVIVAL_LOAD_FRACTION: f64 = 0.7;

const _: () = assert!(
    SURVIVAL_LOAD_FRACTION > RECOVERY_FRACTION,
    "the survival phase must offer more than the recovery target demands"
);
const _: () = assert!(
    SURVIVAL_LOAD_FRACTION < 1.0,
    "offering the full burst baseline backpressures the writer and measures the harness"
);

/// Arrival that counts as the session having answered the question even though the exit closed it.
/// Not the survival gate: its denominator is whatever the writer offered, which moves with machine
/// speed. [`RECOVERY_DEADLINE`] states the bound directly instead.
const NEAR_COMPLETE_ARRIVAL_PCT: f64 = 90.0;

/// Quiet period the survival pump tolerates before calling the stream idle.
///
/// Must exceed [`RECOVERY_DEADLINE`]: the pump exists to observe how long the path takes to come
/// back, so a budget shorter than the deadline ends the measurement before the thing being
/// measured can happen. The pump's own default is shorter, which is why this is stated.
const SURVIVAL_IDLE_BUDGET: Duration = Duration::from_secs(45);

const _: () = assert!(
    SURVIVAL_IDLE_BUDGET.as_secs() > RECOVERY_BUDGET_FROM_KILL.as_secs(),
    "the idle budget must outlive the settle plus the recovery deadline it is measuring"
);

/// Hard cap on how long the survival phase keeps reading after the last byte has been offered.
///
/// The idle budget above cannot bound a trickle. A session returning a few bytes a second is never
/// quiet long enough to look idle and never fast enough to finish, so the phase runs until the
/// overall deadline: one run took 444 s to offer 60 s of data, and the extra seven minutes measured
/// a backlog draining at the end, not a return path recovering. Some of that traffic is not even
/// this phase's -- loopback and earlier-phase records keep the raw stream busy regardless.
///
/// Cutting at a fixed point after the offer changes the question from "how long until everything
/// eventually shows up" to "how much came back in a bounded window", which is the one a survival
/// scenario is asking. Whatever has not returned by then is loss.
///
/// Comfortably longer than [`RECOVERY_DEADLINE`], so a session that recovers within the deadline
/// still has ample room to drain everything it was offered -- the cap bounds a *failing* stream, and
/// must never truncate a healthy one.
const SURVIVAL_TAIL_GRACE: Duration = Duration::from_secs(45);

const _: () = assert!(
    SURVIVAL_TAIL_GRACE.as_secs() > RECOVERY_BUDGET_FROM_KILL.as_secs(),
    "the tail cap must outlive the settle plus the deadline, or it truncates a recovered session"
);

/// How long to wait after the kill before offering any new data.
///
/// Not zero, deliberately. At zero the survival phase's opening seconds race packets that were
/// already in flight when the relayer died, so an early arrival cannot be attributed to a recovered
/// session rather than to one that had not yet noticed. A few seconds of quiet means every byte
/// measured afterwards was offered to a network that has already lost the relayer.
///
/// This window counts against [`RECOVERY_DEADLINE`]: recovery is timed from the kill, not from the
/// first byte offered. Nothing is in flight during the settle, so the mechanism cannot demonstrate
/// itself here -- but the session is broken throughout it, and the clock a user experiences starts
/// when the relay dies, not when the test resumes sending.
///
/// Ten seconds rather than four: detection has been measured at ~9 s from the kill, so a shorter
/// settle offers the opening seconds of the survival phase into a path whose re-plan has not landed
/// yet. Those bytes are lost to an outage the session is still in, and they are charged to arrival
/// as though the recovered path had dropped them.
const KILL_SETTLE: Duration = Duration::from_secs(10);

/// [`KILL_SETTLE`], overridable for a one-off experiment via `HOPRD_KILL_SETTLE_SECS`.
fn kill_settle() -> Duration {
    std::env::var("HOPRD_KILL_SETTLE_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map_or(KILL_SETTLE, Duration::from_secs)
}

/// How long the return stream must be silent before the warm-up counts as finished.
const DRAIN_QUIET: Duration = Duration::from_secs(3);

/// Leftover warm-up bytes above which the phases cannot be told apart.
///
/// Anything still arriving from the warm-up would be counted as survival-phase arrival, which is
/// exactly the contamination that makes a dead stream look like a recovering one.
const MAX_LEFTOVER_BYTES: usize = 64 * 1024;

const PUMP_TIMEOUT: Duration = Duration::from_secs(600);

/// Ignore relayers below this share of the stream: a stray packet from a probe or a
/// single re-plan does not make a node a genuine participant in the return stream.
const ACTIVE_RELAYER_FLOOR: f64 = 0.05;

/// How many fair shares the busiest relayer may carry in the spread gate. Scales with the
/// candidate count, unlike a busiest/least-busy ratio, whose denominator is the noisiest count in
/// the histogram.
const MAX_FAIR_SHARES: f64 = 2.0;

/// Maximum ratio between the busiest and least-busy relayer, for the tempering finding.
///
/// RFC-0014 scores this profile 1.0 / 0.7 / 0.3 / 0.15; two distinct draws per packet predict 2.12
/// tempered (`w^0.5`) and 4.56 raw (pre-fix measured 4.63), so the bound sits between them. The
/// live scores vary from run to run, and the ratio with them: recomputed from the logs of 40
/// runs of the spread scenario (2026-11-03 to 11-06), it ranged 1.27 to 4.47 and exceeded this
/// bound in 17. Hence a finding, not a gate: see [`return_paths_should_track_the_tempered_score`].
const MAX_RELAYER_IMBALANCE: f64 = 3.0;

/// Arrival floor once one of the return relayers is dead.
///
/// Immediately after the kill the share that was aimed at it is lost — ~1/K, so ~25% with
/// 4 relayers — and stays lost until probing drops the dead node from the candidate set.
/// Anything above this floor means the session degraded proportionally instead of
/// collapsing; concentration puts this number near zero.
/// Fraction of the paced baseline's throughput the stream must get back to.
///
/// Losing a relayer costs real capacity, so the bar is not "as before" -- it is that the stream
/// settles at a usable rate instead of trickling or dying.
const RECOVERY_FRACTION: f64 = 0.5;

/// How much longer than the healthy session the post-fault session may take to reach that rate.
///
/// Both are timed from their first byte offered, at the same rate, so the ramp a healthy session
/// needs anyway (queueing, first byte) cancels and only the delay the fault added is left.
const RECOVERY_DEADLINE: Duration = Duration::from_secs(15);

/// [`RECOVERY_DEADLINE`] for three relays each way. Over 60 stalling-relayer runs on main
/// (2026-12-01 to 12-06), 5 missed 15 s (16.0, 17.8, 21.3, 23.2, 33.7 s); passes reached 12.5 s.
const THREE_HOP_RECOVERY_DEADLINE: Duration = Duration::from_secs(30);

fn recovery_deadline(topology: &Topology) -> Duration {
    if topology.forward_hops.max(topology.return_hops) >= 3 {
        THREE_HOP_RECOVERY_DEADLINE
    } else {
        RECOVERY_DEADLINE
    }
}

/// Design target on the same clock as [`RECOVERY_DEADLINE`]. Reported, not asserted.
const RECOVERY_AIM: Duration = Duration::from_secs(5);

/// The longest recovery deadline counted from the kill.
const RECOVERY_BUDGET_FROM_KILL: Duration =
    Duration::from_secs(KILL_SETTLE.as_secs() + THREE_HOP_RECOVERY_DEADLINE.as_secs());

/// How long recovered throughput must hold before it counts as recovered.
///
/// Long enough that a single lucky burst does not read as recovery, short enough to resolve a
/// target measured in seconds.
/// How long the recovered rate has to hold before it counts as recovered rather than a burst.
///
/// Two seconds was too short: a transfer that ended after 1.6s satisfied it from its opening burst
/// alone and reported a recovery that never happened.
const RECOVERY_SUSTAIN_WINDOW: Duration = Duration::from_secs(3);

/// Phase tag for the warm-up payload.
const WARMUP_PHASE: u8 = 1;
/// Phase tag for the post-kill survival payload.
const SURVIVAL_PHASE: u8 = 2;
/// Phase tag for the paced pre-fault baseline payload.
const BASELINE_PHASE: u8 = 4;

/// How long the pre-fault baseline offers load, at the survival phase's rate.
const BASELINE_LOAD_DURATION: Duration = Duration::from_secs(20);

/// The healthy session under the survival phase's own paced load.
///
/// The warm-up rate is a burst drained from a pre-filled SURB buffer, not what the session
/// sustains, so a target derived from it tracks machine speed rather than recovery.
async fn measure_paced_baseline(
    rx: &mut tokio::io::ReadHalf<HoprSession>,
    tx: &mut tokio::io::WriteHalf<HoprSession>,
    offered_mbps: f64,
    label: &str,
) -> anyhow::Result<Transfer> {
    let bytes = (offered_mbps * 1_000_000.0 * BASELINE_LOAD_DURATION.as_secs_f64()) as usize;
    let payload = tagged_payload(BASELINE_PHASE, bytes);
    let baseline = pump_halves(
        rx,
        tx,
        &payload,
        label,
        PUMP_TIMEOUT,
        PumpOpts {
            pace: pace_for_rate(offered_mbps),
            phase: Some(BASELINE_PHASE),
            // The default 10 s budget ends the phase on a healthy-path SURB stall and leaves its
            // backlog to the drain. No tail cap either: a truncated baseline fails the drain too.
            idle_budget: Some(SURVIVAL_IDLE_BUDGET),
            ..PumpOpts::default()
        },
    )
    .await?;
    anyhow::ensure!(
        baseline.arrival_pct() > 50.0,
        "paced baseline only returned {:.1}% before any fault — nothing to recover to",
        baseline.arrival_pct(),
    );
    let leftover = drain_until_quiet(rx, DRAIN_QUIET, label).await;
    anyhow::ensure!(
        leftover <= MAX_LEFTOVER_BYTES,
        "{leftover} B of baseline traffic still arriving after drain (limit {MAX_LEFTOVER_BYTES} B)",
    );
    Ok(baseline)
}

/// Bring up a cluster sized for return-path work and open a 0-hop-out / 1-hop-back
/// session, returning the env, the session, and the nodes that can relay replies.
async fn setup_return_path_env() -> anyhow::Result<(IntegrationEnv, HoprSession, Vec<NodeInfo>)> {
    setup_env_with_hops(0, 1, NODES).await
}

/// As above, with the forward and return hop counts named explicitly.
///
/// `(0, 1)` keeps the relayer histogram attributable — no cluster node relays anything outbound, so
/// every forwarded packet is a reply. `(1, 1)` is the realistic shape but gives up that attribution,
/// since the victim can sit on either direction.
async fn setup_env_with_hops(
    forward_hops: usize,
    return_hops: usize,
    nodes: usize,
) -> anyhow::Result<(IntegrationEnv, HoprSession, Vec<NodeInfo>)> {
    let nodes = std::env::var("HOPRD_RETURN_PATH_NODES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(nodes);
    let size = request_cluster_size(nodes);
    request_latency_profile(LATENCY_PROFILE);
    anyhow::ensure!(
        size >= 3,
        "return-path scenarios need ≥3 nodes to have >1 relayer candidate, got {size}"
    );

    let env = IntegrationEnv::setup().await?;
    let (session, exit) = env
        .open_unreliable_session_paths(forward_hops, return_hops)
        .await?;
    let candidates = env.relayer_candidates(exit)?;
    anyhow::ensure!(
        candidates.len() >= 2,
        "need ≥2 return-relayer candidates to tell spread from concentration, got {}",
        candidates.len()
    );
    tracing::info!(
        %exit,
        candidates = candidates.len(),
        forward_hops,
        return_hops,
        "return-path env ready"
    );
    Ok((env, session, candidates))
}

/// The 2026-11-23 lab arm's shape: before the entry boots, the exit (node 1, as in the other
/// scenarios' runs) closes its channels to all but `keep` relayers and every relayer closes its
/// channel to the exit; the entry then opens channels to every node but the exit. Returns the
/// relayers the exit closed its channel to.
async fn setup_lab_env(
    topology: Topology,
    keep: usize,
) -> anyhow::Result<(IntegrationEnv, HoprSession, Vec<NodeInfo>, Vec<Address>)> {
    request_cluster_size(topology.nodes);
    request_latency_profile(LATENCY_PROFILE);
    cluster::request_lab_entry(LAB_ANONYMITY_FLOOR);
    let mut closed = Vec::new();
    let env = IntegrationEnv::setup_with(async |cluster| {
        let exit = cluster
            .nodes
            .get(1)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("the lab shape needs at least two cluster nodes"))?;
        let relayers: Vec<_> = cluster
            .nodes
            .iter()
            .filter(|n| n.address != exit.address)
            .cloned()
            .collect();
        let (kept, rest) = relayers.split_at(keep.min(relayers.len()));
        close_channels(&exit, rest).await?;
        // The lab exit had no incoming channel at all. Without a relayer -> exit edge in the entry's
        // graph, neither a SURB round-trip nor a loopback probe can be attributed to exit -> relayer.
        for relayer in &relayers {
            close_channels(relayer, std::slice::from_ref(&exit)).await?;
        }
        tracing::info!(
            kept = ?kept.iter().map(|n| n.address).collect::<Vec<_>>(),
            "the exit keeps channels to these return relayers only, and none lead to it"
        );
        closed = rest.iter().map(|n| n.address).collect();
        Ok(Some(exit.address))
    })
    .await?;
    let (session, exit) = env
        .open_unreliable_session_paths(topology.forward_hops, topology.return_hops)
        .await?;
    let candidates = env.relayer_candidates(exit)?;
    // The lab client, once connected, probed at a low dial focused on the exits it was not using.
    env.apply_connected_client_probing(&closed)?;
    tracing::info!(%exit, candidates = candidates.len(), "lab-shaped env ready");
    Ok((env, session, candidates, closed))
}

/// Pump `payload` while sampling the forwarded-packet counters either side of it.
///
/// Takes the session halves by reference so a scenario can pump the *same* session more than once.
async fn pump_and_measure(
    rx: &mut tokio::io::ReadHalf<HoprSession>,
    tx: &mut tokio::io::WriteHalf<HoprSession>,
    candidates: &[NodeInfo],
    payload: &[u8],
    label: &str,
    opts: PumpOpts,
) -> anyhow::Result<(Transfer, RelayerSpread)> {
    let before = relayers::sample(candidates).await;
    let transfer = pump_halves(rx, tx, payload, label, PUMP_TIMEOUT, opts).await?;
    let after = relayers::sample(candidates).await;
    let spread = relayers::spread(&before, &after);
    tracing::info!(
        "{label}: return relayers → {} (total {} pkts, max share {:.0}%)",
        spread.summary(),
        spread.total,
        spread.max_share() * 100.0,
    );
    Ok((transfer, spread))
}

/// The return stream over a skewed-score profile: how many relayers carried it, and how unevenly.
///
/// Shared by the gate and the finding below, which measure the same transfer the same way.
async fn measure_spread() -> anyhow::Result<(RelayerSpread, usize)> {
    let (_env, session, candidates) = setup_return_path_env().await?;
    let payload = tagged_payload(WARMUP_PHASE, WARMUP_BYTES);

    let (mut rx, mut tx) = tokio::io::split(session);
    let (transfer, spread) = pump_and_measure(
        &mut rx,
        &mut tx,
        &candidates,
        &payload,
        "spread",
        PumpOpts {
            phase: Some(WARMUP_PHASE),
            ..PumpOpts::default()
        },
    )
    .await?;

    anyhow::ensure!(
        spread.total > 0,
        "no packets were forwarded by any cluster node — the return path was not 1-hop, \
         so this measures nothing (transfer: {:.1}% arrived)",
        transfer.arrival_pct(),
    );
    tracing::info!(
        imbalance = spread.imbalance(ACTIVE_RELAYER_FLOOR),
        max_imbalance = MAX_RELAYER_IMBALANCE,
        "spread: busiest/least-busy relayer ratio (the tempering finding's measure)"
    );
    Ok((spread, candidates.len()))
}

/// The mechanism: replies must spread over distinct first relayers rather than concentrate on
/// the best-scored one, so losing any single relayer costs a bounded share of the return stream.
///
/// The gate: every candidate but one carries a real share, and none carries more than
/// [`MAX_FAIR_SHARES`]. Whether the split follows the *tempered* score is the separate finding in
/// [`return_paths_should_track_the_tempered_score`].
#[test_log::test(tokio::test(flavor = "multi_thread"))]
#[ignore = "requires hoprd/hoprd-localcluster binaries + a chain"]
async fn return_paths_should_spread_across_distinct_relayers() -> anyhow::Result<()> {
    let (spread, candidates) = measure_spread().await?;

    // Every candidate should appear; require all but one so a single unlucky bucket draw
    // is not a failure, while still ruling out concentration.
    let expected_distinct = (candidates - 1).max(2);
    let active = spread.active_relayers(ACTIVE_RELAYER_FLOOR);
    anyhow::ensure!(
        active.len() >= expected_distinct,
        "return paths concentrated: only {} of {candidates} candidate relayers carried ≥{:.0}% \
         of the replies, expected ≥{expected_distinct} — {}",
        active.len(),
        ACTIVE_RELAYER_FLOOR * 100.0,
        spread.summary(),
    );
    let max_share = MAX_FAIR_SHARES / candidates as f64;
    anyhow::ensure!(
        spread.max_share() <= max_share,
        "return paths concentrated: the busiest relayer carried {:.0}% of the replies, more \
         than {MAX_FAIR_SHARES} fair shares ({:.0}%) of {candidates} candidates — {}",
        spread.max_share() * 100.0,
        max_share * 100.0,
        spread.summary(),
    );
    Ok(())
}

/// The finding: replies should rotate over distinct first relayers in proportion to the
/// *tempered* edge score, not the raw one.
///
/// **A finding, not a gate: held out of every tier (`scripts/integration/lib.sh`).** It fails
/// on both stacks under skewed scores (fixed 2.97, pre-fix 2.28/4.63) and passes on both
/// unshaped (≈1.03) — i.e. it does not yet observe the behaviour hoprnet#8331 intends. That is
/// a finding about the fix, not a threshold to relax: the suspected cause is that diversity is
/// bounded per *packet* rather than across the SURB stream, so bucket selection re-randomises
/// weight-proportionally on every call. See `docs/return-path-scenarios.md` for the measurements
/// and the call-site analysis. Run it on demand with
/// `SCENARIOS=return_paths_should_track_the_tempered_score`.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
#[ignore = "requires hoprd/hoprd-localcluster binaries + a chain"]
async fn return_paths_should_track_the_tempered_score() -> anyhow::Result<()> {
    let (spread, candidates) = measure_spread().await?;
    let imbalance = spread.imbalance(ACTIVE_RELAYER_FLOOR);
    anyhow::ensure!(
        imbalance <= MAX_RELAYER_IMBALANCE,
        "return paths track the raw edge score instead of the tempered one: busiest relayer \
         carried {imbalance:.2}× the least-busy one (max {MAX_RELAYER_IMBALANCE:.2}) across \
         {} candidates. Tempering compresses the score ratio without reordering, so a value \
         up near the untempered ratio means the compression is not being applied and a \
         single relay owns more of the return traffic than intended — {}",
        candidates,
        spread.summary(),
    );
    Ok(())
}

/// The incident, in whichever direction [`Topology`] puts on a relay: with the busiest relay for
/// that direction killed mid-session, the stream must degrade proportionally rather than stop.
///
/// Fails on the pre-fix stack — the killed relayer was carrying essentially the whole stream for
/// its direction, so the second pump returns almost nothing.
///
/// Shared by both scenarios deliberately. The two differ only in the topology, so anything that
/// separates them is the protocol behaving differently, not the measurement.
async fn session_should_survive_relayer_loss(topology: Topology) -> anyhow::Result<()> {
    tracing::info!(
        direction = topology.direction,
        forward_hops = topology.forward_hops,
        return_hops = topology.return_hops,
        "relayer-loss scenario"
    );
    // Held for the cluster lifetime; the scenario itself never opens a second session.
    let (env, session, candidates, closed) = match topology.exit_channels {
        Some(keep) => setup_lab_env(topology, keep).await?,
        None => {
            let (env, session, candidates) =
                setup_env_with_hops(topology.forward_hops, topology.return_hops, topology.nodes)
                    .await?;
            (env, session, candidates, Vec::new())
        }
    };

    // Split once and keep the halves: both phases run over this one session, so what is measured
    // is the *established* stream surviving. A replacement session opened after the kill would
    // instead measure cold-start path selection -- an easier problem, since a fresh session never
    // minted a SURB through the dead relayer.
    let (mut rx, mut tx) = tokio::io::split(session);

    // Phase 1 -- warm up: establish the baseline rate and who is actually carrying replies.
    let warmup_payload = tagged_payload(WARMUP_PHASE, WARMUP_BYTES);
    let (before_kill, spread) = pump_and_measure(
        &mut rx,
        &mut tx,
        &candidates,
        &warmup_payload,
        &format!("{}-before-kill", topology.direction),
        PumpOpts {
            phase: Some(WARMUP_PHASE),
            ..PumpOpts::default()
        },
    )
    .await?;
    anyhow::ensure!(
        before_kill.arrival_pct() > 50.0,
        "baseline pump only returned {:.1}% — the path was already broken before the \
         kill, so the result would say nothing about resilience",
        before_kill.arrival_pct(),
    );
    // Phase 2 -- quiesce: everything still in flight from the warm-up has to land before the kill,
    // or it is counted as survival-phase arrival and a dead stream reads as a recovering one.
    let leftover = drain_until_quiet(&mut rx, DRAIN_QUIET, "warm-up").await;
    anyhow::ensure!(
        leftover <= MAX_LEFTOVER_BYTES,
        "{leftover} B of warm-up traffic was still arriving after the warm-up was declared \
         complete (limit {MAX_LEFTOVER_BYTES} B); the two phases cannot be told apart, so no \
         survival measurement taken here would mean anything",
    );

    let offered_mbps = before_kill.mbps * SURVIVAL_LOAD_FRACTION;
    let baseline = measure_paced_baseline(
        &mut rx,
        &mut tx,
        offered_mbps,
        &format!("{}-baseline", topology.direction),
    )
    .await?;
    // The warm-up rate is a burst: delivered after a long first byte it reads several times what the
    // session sustains. Never offer more than the paced baseline carried.
    let offered_mbps = offered_mbps.min(baseline.mbps);

    // A relayer the exit has no channel to can still carry forward traffic, but no replies.
    let busiest = spread
        .per_relayer
        .iter()
        .map(|(relayer, _)| *relayer)
        .find(|relayer| !closed.contains(relayer))
        .ok_or_else(|| anyhow::anyhow!("no relayer forwarded anything; nothing to kill"))?;
    let victim = candidates
        .iter()
        .find(|n| n.address == busiest)
        .ok_or_else(|| anyhow::anyhow!("busiest relayer {busiest} is not a cluster node"))?;
    tracing::info!(
        victim = %busiest,
        share_pct = spread.max_share() * 100.0,
        direction = topology.direction,
        cut_exit_link = topology.cut_exit_link,
        "taking out the busiest relayer for the direction under test"
    );
    let stall_timing = |key: &str, fallback: u64| {
        Duration::from_millis(
            std::env::var(key)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(fallback),
        )
    };
    if topology.stall_victim {
        let cluster = env.cluster()?;
        for node in cluster.nodes.iter().filter(|n| n.address != victim.address) {
            cluster.stall_link(
                node.address,
                victim.address,
                stall_timing("HOPRD_STALL_PERIOD_MS", 5_000),
                stall_timing("HOPRD_STALL_MS", 4_000),
                stall_timing("HOPRD_STALL_DELAY_MS", 3_000),
            )?;
        }
    } else if topology.cut_exit_link || topology.stall_exit_link {
        let cluster = env.cluster()?;
        let exit = cluster
            .nodes
            .iter()
            .find(|n| candidates.iter().all(|c| c.address != n.address))
            .ok_or_else(|| anyhow::anyhow!("no exit among the cluster nodes"))?;
        if topology.cut_exit_link {
            cluster.cut_link(exit.address, victim.address)?;
        } else {
            let ms = |key: &str, fallback: u64| {
                Duration::from_millis(
                    std::env::var(key)
                        .ok()
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(fallback),
                )
            };
            cluster.stall_link(
                exit.address,
                victim.address,
                ms("HOPRD_STALL_PERIOD_MS", 5_000),
                ms("HOPRD_STALL_MS", 4_000),
                ms("HOPRD_STALL_DELAY_MS", 3_000),
            )?;
        }
    } else {
        victim.kill()?;
    }
    let fault_at = Instant::now();

    // Phase 3 -- settle: let the kill land before any new data is offered.
    //
    // Starting the survival phase at the instant of the kill measures something else entirely: its
    // first seconds race packets that were already in flight when the relayer died, so a byte that
    // arrives cannot be attributed to a session that recovered rather than to one that had not yet
    // noticed. Waiting a few seconds means every byte of the survival phase is offered to a network
    // that has *already* lost the relayer, which is the question being asked.
    let settle = kill_settle();
    tracing::info!(?settle, "letting the kill land before offering new data");
    tokio::time::sleep(settle).await;

    // Phase 4 -- survive: fresh bytes, offered at a steady rate for several times the deadline so
    // that load is still arriving when recovery happens. Sized from the measured baseline rather
    // than fixed, so the offered rate stays a constant fraction of what this cluster can do.
    let survival_bytes =
        (offered_mbps * 1_000_000.0 * SURVIVAL_LOAD_DURATION.as_secs_f64()) as usize;
    tracing::info!(
        "survival phase: offering {:.2} MB at {offered_mbps:.2} MB/s for {SURVIVAL_LOAD_DURATION:?} \
         (warm-up burst {:.2} MB/s, paced baseline {:.2} MB/s)",
        survival_bytes as f64 / 1_000_000.0,
        before_kill.mbps,
        baseline.mbps,
    );
    // Counted at the entry's own session, not from the relayers' node-wide `forwarded` counter.
    // That counter includes probes, keep-alives and every other session those nodes carry, so
    // comparing it against this phase's payload is not a like-for-like measurement -- doing so once
    // produced a two-orders-of-magnitude "delivery gap" that was mostly other traffic. These
    // counters carry a `session_id`, so they say what actually reached this session and what became
    // of it.
    let counters_before = session_metrics::sample();
    // Absolute, not a delta: a gauge that never moves differences to zero. Logged so an experiment
    // on HOPR_SESSION_FRAME_TIMEOUT_MS can tell "the timeout changed nothing" from "the timeout
    // never changed" -- the override is floored at 100 ms and read once at manager construction.
    tracing::info!(
        frame_timeout_ms = ?counters_before.frame_timeout_ms(),
        "sequencer frame timeout in effect for this session"
    );
    let survival_payload = tagged_payload(SURVIVAL_PHASE, survival_bytes);
    let (after_kill, spread_after) = pump_and_measure(
        &mut rx,
        &mut tx,
        &candidates,
        &survival_payload,
        &format!("{}-after-kill", topology.direction),
        PumpOpts {
            pace: pace_for_rate(offered_mbps),
            phase: Some(SURVIVAL_PHASE),
            idle_budget: Some(SURVIVAL_IDLE_BUDGET),
            tail_grace: Some(SURVIVAL_TAIL_GRACE),
            ..PumpOpts::default()
        },
    )
    .await?;
    // Logged whatever the outcome: on a healthy run it confirms the counters track the payload, so
    // the one time they disagree the reading is already trusted.
    let counters = counters_before.delta(&session_metrics::sample());
    tracing::info!("after-kill session counters: {}", counters.summary());
    tracing::info!(
        "after-kill session families that moved: {}",
        counters.nonzero()
    );

    assert_recovered(
        &baseline,
        &after_kill,
        &spread,
        &spread_after,
        recovery_deadline(&topology),
    )?;
    if topology.hold_steady {
        let exit = exit_node(&env, &candidates)?;
        tracing::info!(
            "entry graph before the held load:\n{}",
            env.graph_report().await
        );
        let held =
            hold_steady_past_probation(&exit, &mut rx, &mut tx, offered_mbps, fault_at).await;
        tracing::info!(
            "entry graph after the held load:\n{}",
            env.graph_report().await
        );
        // Diagnostic, off by default. With `HOPRD_HEAL_SECS=<n>` the cut is lifted after the held
        // load and the same paced load is offered for another n seconds. The log then shows whether
        // the relayer comes back: the entry's `relayer revived by a reply` line against `healed`
        // below, and the victim's share of the return packets. Nothing here is gated.
        let heal_secs = std::env::var("HOPRD_HEAL_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        if heal_secs > 0 && topology.cut_exit_link {
            env.cluster()?.restore_links()?;
            let healed_after_fault = fault_at.elapsed();
            tracing::info!(
                "healed: the exit link is restored {:.0} s after the fault",
                healed_after_fault.as_secs_f64()
            );
            drain_until_quiet(&mut rx, DRAIN_QUIET, "steady").await;
            let bytes = (offered_mbps * 1_000_000.0 * heal_secs as f64) as usize;
            let heal = pump_and_measure(
                &mut rx,
                &mut tx,
                &candidates,
                &tagged_payload(HEAL_PHASE, bytes),
                "heal",
                PumpOpts {
                    pace: pace_for_rate_with_chunk(offered_mbps, STEADY_CHUNK),
                    phase: Some(HEAL_PHASE),
                    chunk: Some(STEADY_CHUNK),
                    idle_budget: Some(SURVIVAL_IDLE_BUDGET),
                    tail_grace: Some(SURVIVAL_TAIL_GRACE),
                    ..PumpOpts::default()
                },
            )
            .await;
            match heal {
                Ok((transfer, spread)) => {
                    let lost = transfer.lost_writes();
                    let victim_packets = spread
                        .per_relayer
                        .iter()
                        .find(|(address, _)| *address == victim.address)
                        .map_or(0, |&(_, packets)| packets);
                    tracing::info!(
                        "heal phase: {:.2}% of the load back, {} of {} writes lost (s after the heal: {}); \
                         victim {} forwarded {victim_packets} of {} return packets ({:.1}%)",
                        transfer.arrival_pct(),
                        lost.len(),
                        transfer.offered.len(),
                        format_offer_times(&lost, 0.0, 100),
                        victim.address,
                        spread.total,
                        victim_packets as f64 / spread.total.max(1) as f64 * 100.0,
                    );
                }
                Err(error) => tracing::warn!("the heal phase failed: {error:#}"),
            }
        }
        held?;
    }
    Ok(())
}

/// Phase tag for the load held on after recovery.
const STEADY_PHASE: u8 = 5;

/// Phase tag for the load offered after the exit link is restored.
const HEAL_PHASE: u8 = 6;

/// `+123.4` for each offer time shifted by `offset`, space separated, at most `limit` of them.
fn format_offer_times(times: &[f64], offset: f64, limit: usize) -> String {
    let mut list = times
        .iter()
        .take(limit)
        .map(|at| format!("+{:.1}", at + offset))
        .collect::<Vec<_>>()
        .join(" ");
    if times.len() > limit {
        list.push_str(" ...");
    }
    list
}

/// Upstream `PENDING_SURB_TTL`: a dead verdict lapses into probation once this has passed without
/// a reply through the relayer still due.
const PENDING_SURB_TTL: Duration = Duration::from_secs(60);

/// Upstream `IMPLAUSIBLE_PROBE_INTERVAL`: the planner's exploration may mint one SURB per interval
/// through a relayer on probation. That probe is the only loss probation is meant to cost.
const PROBE_INTERVAL: Duration = Duration::from_secs(1);

/// How long the held load is offered for, after the survival phase.
const STEADY_LOAD_DURATION: Duration = Duration::from_secs(240);

/// The final stretch of the held load that has to come back whole.
const LATE_WINDOW: Duration = Duration::from_secs(60);

const MIN_LATE_ARRIVAL_PCT: f64 = 99.0;

/// One whole-record write per session segment, so a lost reply packet loses exactly one write.
/// Larger writes span 63 segments and turn 1 % packet loss into ~50 % frame loss.
const STEADY_CHUNK: usize = SESSION_MTU / RECORD_SIZE * RECORD_SIZE;

/// Hoprnet#8750: a dead relayer that lapses into probation keeps being drawn for ordinary return
/// paths, and the Exit spends those SURBs FIFO about one stock turnover later, losing the replies.
/// Requires the last [`LATE_WINDOW`] of a long load to come back whole.
async fn hold_steady_past_probation(
    exit: &NodeInfo,
    rx: &mut tokio::io::ReadHalf<HoprSession>,
    tx: &mut tokio::io::WriteHalf<HoprSession>,
    offered_mbps: f64,
    fault_at: Instant,
) -> anyhow::Result<()> {
    drain_until_quiet(rx, DRAIN_QUIET, "survival").await;
    let exit_stock = surb_store::surbs_held(exit).await?;
    let bytes = (offered_mbps * 1_000_000.0 * STEADY_LOAD_DURATION.as_secs_f64()) as usize;
    let started_after_fault = fault_at.elapsed();
    tracing::info!(
        ?started_after_fault,
        ?exit_stock,
        "holding {:.2} MB/s for {STEADY_LOAD_DURATION:?} in {STEADY_CHUNK} B writes",
        offered_mbps
    );
    let steady = pump_halves(
        rx,
        tx,
        &tagged_payload(STEADY_PHASE, bytes),
        "steady",
        PUMP_TIMEOUT,
        PumpOpts {
            pace: pace_for_rate_with_chunk(offered_mbps, STEADY_CHUNK),
            phase: Some(STEADY_PHASE),
            chunk: Some(STEADY_CHUNK),
            idle_budget: Some(SURVIVAL_IDLE_BUDGET),
            tail_grace: Some(SURVIVAL_TAIL_GRACE),
            ..PumpOpts::default()
        },
    )
    .await?;

    let lost = steady.lost_writes();
    let at_fault = started_after_fault.as_secs_f64();
    tracing::info!(
        "held load: {} writes offered, {} lost; lost at (s after the fault): {}",
        steady.offered.len(),
        lost.len(),
        format_offer_times(&lost, at_fault, 600)
    );
    let mut per_30s = vec![
        0usize;
        steady
            .offered
            .last()
            .map_or(0, |&(at, _)| ((at_fault + at) / 30.0) as usize + 1)
    ];
    for at in &lost {
        per_30s[((at_fault + at) / 30.0) as usize] += 1;
    }
    tracing::info!("held load: lost writes per 30 s from the fault: {per_30s:?}");

    let offer_seconds = steady
        .offer_completed_at
        .ok_or_else(|| anyhow::anyhow!("the held load was never fully offered"))?;
    let writes_per_sec = steady.offered.len() as f64 / offer_seconds;
    let window_from_fault =
        started_after_fault.as_secs_f64() + offer_seconds - LATE_WINDOW.as_secs_f64();
    // FIFO: a SURB minted at probation onset is spent one stock turnover later.
    if let Some(stock) = exit_stock {
        let poisoned_spend_from = PENDING_SURB_TTL.as_secs_f64() + stock as f64 / writes_per_sec;
        anyhow::ensure!(
            window_from_fault >= poisoned_spend_from,
            "the late window opens {window_from_fault:.0} s after the fault, before the Exit spends \
             SURBs minted at probation onset (~{poisoned_spend_from:.0} s: {stock} SURBs at \
             {writes_per_sec:.0}/s); lengthen STEADY_LOAD_DURATION"
        );
    }

    let (arrived, offered) = steady
        .late_window_records(LATE_WINDOW)
        .ok_or_else(|| anyhow::anyhow!("the held load ran shorter than {LATE_WINDOW:?}"))?;
    let arrival_pct = arrived as f64 / offered.max(1) as f64 * 100.0;
    let lost_replies_per_sec = (offered - arrived) as f64
        / (STEADY_CHUNK / RECORD_SIZE) as f64
        / LATE_WINDOW.as_secs_f64();
    let probe_budget = 1.0 / PROBE_INTERVAL.as_secs_f64();
    tracing::info!(
        "late window (+{window_from_fault:.0} s to +{:.0} s after the fault): {arrival_pct:.2}% \
         of {offered} records back, {lost_replies_per_sec:.2} replies lost/s against a probe \
         budget of {probe_budget:.0}/s at {writes_per_sec:.0} replies/s; whole load {:.2}%",
        window_from_fault + LATE_WINDOW.as_secs_f64(),
        steady.arrival_pct(),
    );
    anyhow::ensure!(
        arrival_pct >= MIN_LATE_ARRIVAL_PCT,
        "only {arrival_pct:.2}% of the load offered over the last {LATE_WINDOW:?} came back (need \
         {MIN_LATE_ARRIVAL_PCT}%), {window_from_fault:.0} s after the fault: replies are still \
         being spent on SURBs through the dead relayer (hoprnet#8750)"
    );
    anyhow::ensure!(
        lost_replies_per_sec <= probe_budget,
        "{lost_replies_per_sec:.2} replies/s lost over the last {LATE_WINDOW:?}, above the \
         {probe_budget:.0}/s probe budget a relayer on probation may cost (hoprnet#8750)"
    );
    Ok(())
}

/// The original incident: the entry reassembles the reply stream, and a return relay dies under it.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
#[ignore = "requires hoprd/hoprd-localcluster binaries + a chain"]
async fn session_should_survive_return_relayer_loss() -> anyhow::Result<()> {
    session_should_survive_relayer_loss(RETURN_PATH).await
}

/// The other half of the same fix: the **exit** reassembles the request stream, so this exercises
/// the sequencer inside `hoprd` rather than the one linked into the client.
///
/// Worth its own scenario because the two are deployed independently -- shipping the client alone
/// leaves this path on whatever the exit is running -- and because nothing in the return-path
/// result predicts it: different process, different binary, different build.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
#[ignore = "requires hoprd/hoprd-localcluster binaries + a chain"]
async fn session_should_survive_forward_relayer_loss() -> anyhow::Result<()> {
    session_should_survive_relayer_loss(FORWARD_PATH).await
}

/// The exit loses its link to the busiest return relayer while Edgli keeps its own: Edgli sees no
/// disconnect and keeps minting SURBs through it, so only the exit can set those SURBs aside.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
#[ignore = "requires hoprd/hoprd-localcluster binaries + a chain"]
async fn a_one_hop_session_should_survive_exit_losing_its_return_relayer() -> anyhow::Result<()> {
    session_should_survive_relayer_loss(RETURN_EXIT_CUT).await
}

/// As above, then held under load for four more minutes: the dead relayer goes on probation, and
/// the stream must not keep losing the replies sent on SURBs through it (hoprnet#8750).
#[test_log::test(tokio::test(flavor = "multi_thread"))]
#[ignore = "requires hoprd/hoprd-localcluster binaries + a chain"]
async fn a_one_hop_session_should_hold_steady_once_its_dead_return_relayer_is_on_probation()
-> anyhow::Result<()> {
    session_should_survive_relayer_loss(RETURN_EXIT_CUT_HELD).await
}

/// As above over two-hop return paths.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
#[ignore = "requires hoprd/hoprd-localcluster binaries + a chain"]
async fn a_two_hop_session_should_survive_exit_losing_its_return_relayer() -> anyhow::Result<()> {
    session_should_survive_relayer_loss(TWO_HOP_RETURN_EXIT_CUT).await
}

/// The exit's link to the busiest return relayer stalls but never drops: no disconnect fires, so
/// only the exit's own probes to the relayer can see it.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
#[ignore = "requires hoprd/hoprd-localcluster binaries + a chain"]
async fn a_one_hop_session_should_survive_a_stalling_return_relayer() -> anyhow::Result<()> {
    session_should_survive_relayer_loss(RETURN_EXIT_STALL).await
}

/// Two relays each way with the busiest one killed.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
#[ignore = "requires hoprd/hoprd-localcluster binaries + a chain"]
async fn a_two_hop_session_should_survive_relayer_loss() -> anyhow::Result<()> {
    session_should_survive_relayer_loss(TWO_HOP_SYMMETRIC).await
}

/// Three relays each way with the busiest one killed.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
#[ignore = "requires hoprd/hoprd-localcluster binaries + a chain"]
async fn a_three_hop_session_should_survive_relayer_loss() -> anyhow::Result<()> {
    session_should_survive_relayer_loss(THREE_HOP_SYMMETRIC).await
}

/// Three relays each way with the busiest one stalling in every position.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
#[ignore = "requires hoprd/hoprd-localcluster binaries + a chain"]
async fn a_three_hop_session_should_survive_a_stalling_relayer() -> anyhow::Result<()> {
    session_should_survive_relayer_loss(THREE_HOP_STALL).await
}

/// Phase tag for the payload offered *while the outage is in effect*.
///
/// A third tag, distinct from [`SURVIVAL_PHASE`], so the bytes offered into the frozen return path
/// cannot be counted as recovery-phase arrival — the same phase-separation the warm-up drain gives
/// the other scenarios, applied to the outage/recovery boundary here.
const OUTAGE_PHASE: u8 = 3;

/// How long every return relayer stays frozen before being thawed.
///
/// Long enough to outlast detection (~9 s, per [`KILL_SETTLE`]) and a re-plan attempt, so the
/// session is demonstrably *in* the outage — not merely mid-detection — when recovery is triggered.
/// A re-plan cannot help here (every candidate is down at once), so this only has to be long enough
/// that the degradation is unambiguous.
const OUTAGE_DURATION: Duration = Duration::from_secs(20);

/// How long the Session stays quiet before the outage in
/// [`an_idle_session_should_survive_a_long_common_mode_return_outage`].
///
/// An idle Session still hears from its Exit: the Exit reports its SURB level once per
/// `surb_balance_notify_period`, 15 s by default. Two periods and a margin put at least one report
/// more than a period after the last reply, so when the relayers freeze the Entry has heard from the
/// Exit lately, but its last reply is old.
const QUIET_BEFORE_OUTAGE: Duration = Duration::from_secs(35);

/// How long every return relayer stays frozen after the quiet stretch: twice [`OUTAGE_DURATION`].
///
/// Long enough to empty an Exit that nothing refills. It answers every request into the frozen path
/// and spends a SURB on each reply, measured at about 275 a second against a stock of about 7 450 at
/// this load, so it runs dry after some 27 s.
const LONG_OUTAGE: Duration = Duration::from_secs(40);

/// The share of its SURB stock going into the long outage that the Exit must still hold when the
/// return path comes back.
///
/// Measured over that outage (2026-11-15, 80 runs per build): an Entry that keeps the Exit supplied
/// through it left the Exit at 80-88 % of its stock; one that stopped (hoprnet#8682 before its
/// refinement) left it at 66-67 SURBs, 1 %. Half sits far from both, and still catches an Exit
/// nobody refills on a machine that replies at a third of that rate.
const MIN_EXIT_STOCK_AFTER_OUTAGE: f64 = 0.5;

/// What sets the common-mode outage scenarios apart.
struct OutageShape {
    /// Held quiet, no data either way, between the paced baseline and the freeze.
    quiet_before: Duration,
    /// How long every return relayer stays frozen.
    outage: Duration,
    /// How long recovery is left to settle after the thaw, before the drain.
    settle: Duration,
    /// The share of its SURB stock going in that the Exit must still hold at the thaw, if asserted.
    min_exit_stock: Option<f64>,
}

/// Resumes every paused relayer when it drops, so an early return between the freeze and the
/// explicit thaw — a pump error or a failed outage assertion — cannot leave `SIGSTOP`ped `hoprd`
/// processes behind. A stopped process ignores `SIGTERM` until it is continued, so orphans would
/// hold their ports and block the next run's cluster.
struct Thawed<'a>(&'a [NodeInfo]);

impl Drop for Thawed<'_> {
    fn drop(&mut self) {
        for node in self.0 {
            if let Err(e) = node.resume() {
                tracing::warn!(%e, "failed to resume relayer during cleanup");
            }
        }
    }
}

/// The 2026-07-28 incident: a *common-mode* return-path outage.
///
/// Every return relayer freezes at once (SIGSTOP) — the shape of a client whose own uplink degrades,
/// where all exits lose their return path together while SURB supply stays healthy — and then thaws
/// (SIGCONT). The established session must **degrade gracefully** through the outage (stay alive, no
/// per-packet ERROR storm, no flap-thrash) and **recover** once the return path is restored.
///
/// This is deliberately *not* [`session_should_survive_return_relayer_loss`]. That kills one relayer
/// permanently and the session re-plans around it; here there is nothing to re-plan to — every
/// candidate is down simultaneously — so the only recovery is the outage lifting. Killing all
/// relayers would be a permanent outage with no recovery to measure, which is why this freezes and
/// thaws them instead.
///
/// Thresholds are **predicted, not yet measured** (as with the sibling scenarios): SIGSTOP/SIGCONT
/// leaves TCP sessions open but unserviced, so recovery may need a reconnect on thaw and could run
/// closer to [`RECOVERY_DEADLINE`] than the single-relayer case. Re-derive from a measured run
/// before trusting a pass.
///
/// # ERROR-storm check (manual, per the run checklist)
///
/// The "no per-packet ERROR storm" half of the incident is asserted by the `hopr-transport-session`
/// unit tests (`dispatching_to_a_session_whose_sink_closed_should_be_a_quiet_counted_drop` et al.).
/// End-to-end here it requires the entry **and** the nodes to run the dispatch-drop fix; with the
/// entry pinned to that build, `sending on a disconnected channel` / `received data for an
/// unregistered session` must not recur once per packet during the outage. Grep the kept artifacts:
/// `sed -E 's/\x1b\[[0-9;]*m//g' <run.log> | grep -cE 'disconnected channel|unregistered session'`.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
#[ignore = "requires hoprd/hoprd-localcluster binaries + a chain"]
async fn session_should_survive_common_mode_return_outage() -> anyhow::Result<()> {
    common_mode_return_outage(OutageShape {
        quiet_before: Duration::ZERO,
        outage: OUTAGE_DURATION,
        settle: kill_settle(),
        min_exit_stock: None,
    })
    .await
}

/// The common-mode outage after the Session went idle, long enough to empty an Exit nobody refills.
///
/// [`session_should_survive_common_mode_return_outage`] freezes the relayers right after traffic, so
/// the last thing the Entry heard from the Exit was a reply. A Session that went idle first has heard
/// only the Exit's SURB-level reports since, and its return path can fail all the same. Through the
/// outage the Exit answers every request into the frozen path and spends a SURB on each reply, while
/// the Entry sees nothing come back. Unless the Entry keeps supplying it anyway, the Exit runs dry,
/// and once the path is back every reply waits for a refill. With hoprnet#8682 before its refinement
/// the Exit fell from about 7 450 SURBs to 67, was refilled 14 s after the thaw, and the outage's
/// backlog then arrived inside the survival phase.
///
/// Three settings differ from the sibling: [`QUIET_BEFORE_OUTAGE`] of quiet before the freeze,
/// [`LONG_OUTAGE`], and no [`KILL_SETTLE`] after the thaw, which would give a late refill time to
/// land unseen. On top of the sibling's gates, the Exit must still hold
/// [`MIN_EXIT_STOCK_AFTER_OUTAGE`] of its SURB stock when the path comes back, read from its
/// `hopr_surb_store_surbs_held`.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
#[ignore = "requires hoprd/hoprd-localcluster binaries + a chain"]
async fn an_idle_session_should_survive_a_long_common_mode_return_outage() -> anyhow::Result<()> {
    common_mode_return_outage(OutageShape {
        quiet_before: QUIET_BEFORE_OUTAGE,
        outage: LONG_OUTAGE,
        settle: Duration::ZERO,
        min_exit_stock: Some(MIN_EXIT_STOCK_AFTER_OUTAGE),
    })
    .await
}

/// One common-mode outage of the given shape: warm up, measure the paced baseline, stay quiet if the
/// shape says so, freeze every return relayer under load, thaw, settle, and require recovery.
async fn common_mode_return_outage(shape: OutageShape) -> anyhow::Result<()> {
    // 0-hop out / 1-hop back: every reply traverses a cluster relayer, so freezing the relayer set
    // takes the whole return path down while requests still reach the exit directly.
    let (env, session, candidates) = setup_env_with_hops(0, 1, NODES).await?;
    let exit = exit_node(&env, &candidates)?;
    let (mut rx, mut tx) = tokio::io::split(session);

    // Phase 1 — warm up: baseline rate, and confirm replies actually traverse the relayers we are
    // about to freeze (otherwise the outage would be a no-op and the test would measure nothing).
    let warmup = tagged_payload(WARMUP_PHASE, WARMUP_BYTES);
    let (before, spread) = pump_and_measure(
        &mut rx,
        &mut tx,
        &candidates,
        &warmup,
        "common-mode-before",
        PumpOpts {
            phase: Some(WARMUP_PHASE),
            ..PumpOpts::default()
        },
    )
    .await?;
    anyhow::ensure!(
        before.arrival_pct() > 50.0,
        "baseline pump only returned {:.1}% — the path was already broken before the outage",
        before.arrival_pct(),
    );
    anyhow::ensure!(
        spread.total > 0,
        "no replies traversed the cluster relayers — the return path was not 1-hop, so freezing \
         the relayer set would take nothing down and the test would measure nothing",
    );

    // Phase 2 — quiesce: warm-up traffic must land before the outage, or it is counted against a
    // later phase and a backlog draining reads as the session working through the outage.
    let leftover = drain_until_quiet(&mut rx, DRAIN_QUIET, "warm-up").await;
    anyhow::ensure!(
        leftover <= MAX_LEFTOVER_BYTES,
        "{leftover} B of warm-up traffic still arriving after drain (limit {MAX_LEFTOVER_BYTES} B); \
         the phases cannot be told apart",
    );
    let offered_mbps = before.mbps * SURVIVAL_LOAD_FRACTION;
    let baseline =
        measure_paced_baseline(&mut rx, &mut tx, offered_mbps, "common-mode-baseline").await?;
    // Same cap as the relayer-loss scenarios; overdriving the outage drains the exit's SURBs.
    let offered_mbps = offered_mbps.min(baseline.mbps);

    // An idle stretch, when the shape has one: no data either way, so that what the Entry last heard
    // before the freeze is the Exit's SURB-level reports, not a reply.
    if !shape.quiet_before.is_zero() {
        let late = drain_until_quiet(&mut rx, shape.quiet_before, "quiet").await;
        tracing::info!(
            quiet = ?shape.quiet_before,
            late_bytes = late,
            "the session was quiet before the outage"
        );
    }
    // The Exit is never frozen, so its stock can be read on both sides of the outage.
    let exit_stock_before = surb_store::surbs_held(&exit).await;

    // Phase 3 — freeze EVERY return relayer at once: the common-mode outage.
    tracing::info!(
        frozen = candidates.len(),
        max_share_pct = spread.max_share() * 100.0,
        "freezing all return relayers — common-mode outage begins",
    );
    // Bind the cleanup guard BEFORE pausing anything, so a failure partway through the pause loop
    // still resumes whatever was already frozen. Its Drop also covers an early return from the
    // outage phase — a stopped process would otherwise ignore cluster teardown's SIGTERM and orphan
    // itself on its ports.
    let thawed = Thawed(&candidates);
    for node in &candidates {
        node.pause()?;
    }

    // Phase 4 — offer load into the outage. The return path is fully down, so an unreliable session
    // legitimately delivers little; the point is that it degrades *cleanly* — the pump completes
    // rather than the session panicking, thrashing, or wedging the writer permanently.
    let outage_bytes = (offered_mbps * 1_000_000.0 * shape.outage.as_secs_f64()) as usize;
    let counters_before = session_metrics::sample();
    let outage_payload = tagged_payload(OUTAGE_PHASE, outage_bytes);
    // Pump directly, without `pump_and_measure`: the relayer histogram is sampled over each node's
    // REST API, and those nodes are SIGSTOPped right now, so sampling them would hang. The entry's
    // own in-process counters (`session_metrics`, below) are the readable signal during the outage.
    //
    // `idle_budget = shape.outage` is what actually bounds the freeze: with the return path down
    // nothing comes back, so the pump is idle from the first byte and stops one budget later. That
    // keeps the real outage ~`shape.outage` instead of running to the default idle budget or the
    // pump timeout, so recovery figures stay comparable with the relayer-loss scenario.
    let during = pump_halves(
        &mut rx,
        &mut tx,
        &outage_payload,
        "common-mode-during-outage",
        PUMP_TIMEOUT,
        PumpOpts {
            pace: pace_for_rate(offered_mbps),
            phase: Some(OUTAGE_PHASE),
            idle_budget: Some(shape.outage),
            tail_grace: Some(shape.outage),
            ..PumpOpts::default()
        },
    )
    .await?;
    tracing::info!(
        arrival_pct = during.arrival_pct(),
        outcome = ?during.outcome,
        "offered load through the outage (low arrival expected; the assertion is clean degradation)",
    );
    // Clean degradation, not collapse: the session must not have been *torn down* while the relayers
    // were merely frozen. Only `SessionClosed` means that — `NeverStarted` is the expected outcome of
    // a full outage (zero bytes attributed), so `exit_stopped_serving()` cannot be used here; it
    // conflates the two and would fail a healthy degrade.
    anyhow::ensure!(
        during.outcome != PumpOutcome::SessionClosed,
        "the session was torn down during the outage ({:?}) instead of degrading — this is the \
         ungraceful collapse the fix must prevent",
        during.outcome,
    );
    let during_counters = counters_before.delta(&session_metrics::sample());
    tracing::info!(
        "during-outage session families that moved: {}",
        during_counters.nonzero()
    );
    // What the Exit has left to answer with once the path is back. Asserted before the thaw, since
    // an Exit run dry fails the survival phase too, but there only as a backlog leaking into it.
    let exit_stock_after = surb_store::surbs_held(&exit).await;
    tracing::info!(
        before = ?exit_stock_before,
        after = ?exit_stock_after,
        "the Exit's SURB stock across the outage"
    );
    if let Some(floor) = shape.min_exit_stock {
        assert_exit_kept_its_stock(exit_stock_before?, exit_stock_after?, floor)?;
    }

    // Phase 5 — thaw every relayer: the outage lifts and the return path is restored. Dropping the
    // guard resumes them exactly once here on the normal path (and is the safety net on early exit).
    drop(thawed);
    let settle = shape.settle;
    tracing::info!(
        ?settle,
        frozen = candidates.len(),
        "thawed all return relayers — letting recovery settle"
    );
    // The outage left gaps in the frame sequence, and the sequencer holds frames behind a gap for
    // up to the frame timeout per timer tick, so a drain that gives up sooner leaves them to the
    // survival phase.
    tokio::time::sleep(settle).await;
    let frame_timeout =
        Duration::from_millis(session_metrics::sample().frame_timeout_ms().unwrap_or(3000));
    drain_until_quiet(&mut rx, DRAIN_QUIET + 2 * frame_timeout, "outage").await;

    // Phase 6 — recovery: with the path restored, a fresh survival load must come back to a usable
    // rate within the deadline. Reuses the shared recovery assertion so this scenario is held to the
    // same bar as the single-relayer one.
    let survival_bytes =
        (offered_mbps * 1_000_000.0 * SURVIVAL_LOAD_DURATION.as_secs_f64()) as usize;
    let recovery_payload = tagged_payload(SURVIVAL_PHASE, survival_bytes);
    let (after, spread_after) = pump_and_measure(
        &mut rx,
        &mut tx,
        &candidates,
        &recovery_payload,
        "common-mode-after-recovery",
        PumpOpts {
            pace: pace_for_rate(offered_mbps),
            phase: Some(SURVIVAL_PHASE),
            idle_budget: Some(SURVIVAL_IDLE_BUDGET),
            tail_grace: Some(SURVIVAL_TAIL_GRACE),
            ..PumpOpts::default()
        },
    )
    .await?;

    assert_recovered(&baseline, &after, &spread, &spread_after, RECOVERY_DEADLINE)
}

/// The cluster node outside `candidates`: the Exit, which [`IntegrationEnv::relayer_candidates`]
/// leaves out.
/// Closes `from`'s channels to each of `to`, and waits until `from`'s chain view agrees.
async fn close_channels(from: &NodeInfo, to: &[NodeInfo]) -> anyhow::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let open = cluster::open_outgoing_channels(from).await?;
        let still_open: Vec<_> = to
            .iter()
            .filter(|peer| {
                open.iter()
                    .any(|(address, _)| address.eq_ignore_ascii_case(&peer.address.to_string()))
            })
            .collect();
        if still_open.is_empty() {
            return Ok(());
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "{} still lists channels it closed as open: {open:?}",
            from.address
        );
        // The close tx often lands although the REST call times out waiting for it, so the chain
        // view decides, not the status code.
        for peer in still_open {
            if let Err(error) = cluster::close_outgoing_channel(from, peer.address).await {
                tracing::warn!(from = %from.address, to = %peer.address, "closing a channel: {error:#}");
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

fn exit_node(env: &IntegrationEnv, candidates: &[NodeInfo]) -> anyhow::Result<NodeInfo> {
    let mut others = env
        .cluster()?
        .nodes
        .iter()
        .filter(|n| candidates.iter().all(|c| c.address != n.address));
    let exit = others
        .next()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("every cluster node is a relayer candidate: no Exit"))?;
    anyhow::ensure!(
        others.next().is_none(),
        "more than one cluster node is outside the relayer candidates, so the Exit is ambiguous"
    );
    Ok(exit)
}

/// The Exit must still hold `floor` of the SURBs it held going into the outage.
fn assert_exit_kept_its_stock(
    before: Option<u64>,
    after: Option<u64>,
    floor: f64,
) -> anyhow::Result<()> {
    let (Some(before), Some(after)) = (before, after) else {
        anyhow::bail!(
            "the Exit exports no hopr_surb_store_surbs_held{{class=\"admitted\"}}, so its SURB stock \
             was not measured: it was built without `hopr-transport/telemetry`, or predates the \
             gauge. That is not a zero."
        );
    };
    anyhow::ensure!(
        before > 0,
        "the Exit held no SURBs going into the outage, so the outage had nothing to drain and this \
         measured nothing"
    );
    let kept = after as f64 / before as f64;
    anyhow::ensure!(
        kept >= floor,
        "the Exit held {after} SURBs when the return path came back, {:.0} % of the {before} it held \
         going in (floor {:.0} %): nothing kept it supplied while no reply came back, so it spent \
         its stock into the frozen path and its replies now wait for a refill",
        kept * 100.0,
        floor * 100.0,
    );
    Ok(())
}

/// Report every measurement, then assert on them in combination.
///
/// Each statistic alone has a way of being satisfied by a stream that is dead. `time_to_sustain`
/// once reported "recovered after 381.3s" for one, because an opening burst filled the window and
/// nothing was required of the stream afterwards. Aggregate arrival folds recovery latency,
/// steady-state rate and transfer length into one number whose run-to-run spread (measured: 19-45%
/// on identical builds) is wider than the effect being detected. The conjunction is what has no
/// such hole: the stream must reach the rate in time, *still* be carrying it when the pump ends,
/// and never have gone quiet for longer than the deadline on the way.
fn assert_recovered(
    baseline: &Transfer,
    after_kill: &Transfer,
    spread: &RelayerSpread,
    spread_after: &RelayerSpread,
    deadline: Duration,
) -> anyhow::Result<()> {
    let target_mbps = baseline.mbps * RECOVERY_FRACTION;
    let healthy_ramp = baseline
        .time_to_sustain(target_mbps, RECOVERY_SUSTAIN_WINDOW)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "the healthy baseline never held {target_mbps:.2} MB/s for \
                 {RECOVERY_SUSTAIN_WINDOW:?}, so there is no ramp to measure recovery against"
            )
        })?;
    let recovery = after_kill
        .time_to_sustain(target_mbps, RECOVERY_SUSTAIN_WINDOW)
        .map(|s| (s - healthy_ramp).max(0.0));
    let steady_state = after_kill.steady_state_mbps(RECOVERY_SUSTAIN_WINDOW);
    let longest_stall = after_kill.longest_stall();

    // Nothing on the other end is serving the session, so no amount of further waiting can change
    // the answer. Report that as its own finding rather than as a recovery that ran out of time --
    // "the exit stopped echoing" and "the return path is slow" call for entirely different work.
    // Only when the close actually prevented the measurement. A session that delivered almost
    // everything and then closed has answered the question; failing it as "never got the chance to
    // recover" would be plainly false, and was -- a run reporting exactly that had already returned
    // 93.6% of its payload.
    anyhow::ensure!(
        !after_kill.outcome.exit_stopped_serving()
            || after_kill.arrival_pct() >= NEAR_COMPLETE_ARRIVAL_PCT,
        "the exit stopped serving the session before it could recover ({:?} after {:.1}s, only \
         {:.1}% of {} B returned) — {}",
        after_kill.outcome,
        after_kill.wall_seconds,
        after_kill.arrival_pct(),
        after_kill.sent_bytes,
        spread_after.summary(),
    );

    // Any warm-up bytes that surfaced during the survival phase are a backlog releasing, not this
    // phase recovering. They are excluded from every figure above by construction; report them, and
    // refuse the run if there are enough of them to mean the drain did not work.
    if after_kill.foreign_bytes > 0 {
        tracing::warn!(
            "{} B of earlier-phase traffic arrived during the survival phase and was excluded",
            after_kill.foreign_bytes,
        );
    }
    anyhow::ensure!(
        after_kill.foreign_bytes <= MAX_LEFTOVER_BYTES,
        "{} B of warm-up traffic arrived during the survival phase (limit {MAX_LEFTOVER_BYTES} B); \
         the drain did not separate the phases, so the session was still working off a backlog \
         rather than carrying new load",
        after_kill.foreign_bytes,
    );

    // A pump shorter than the sustain window cannot answer the question at all. `time_to_sustain`
    // already refuses to guess, but say so explicitly rather than let it read as "never recovered".
    anyhow::ensure!(
        after_kill.wall_seconds > RECOVERY_SUSTAIN_WINDOW.as_secs_f64(),
        "after-kill pump ran only {:.2}s, shorter than the {RECOVERY_SUSTAIN_WINDOW:?} sustain \
         window, so recovery cannot be measured at all ({:.1}% arrived)",
        after_kill.wall_seconds,
        after_kill.arrival_pct(),
    );

    tracing::info!(
        "after-kill measurements: outcome {:?} | recovery {} (aim {}s, boundary {}s){} | steady state over the \
         final {RECOVERY_SUSTAIN_WINDOW:?} {steady_state:.2} MB/s vs target {target_mbps:.2} | \
         ttfb {} | longest stall {longest_stall:.1}s | inter-arrival p50 {} / p95 {} | \
         arrival {:.1}% ({} B of {} B) | wall {:.1}s",
        after_kill.outcome,
        recovery.map_or("never reached".to_string(), |s| format!(
            "{s:.1}s beyond the healthy {healthy_ramp:.1}s ramp"
        )),
        RECOVERY_AIM.as_secs(),
        deadline.as_secs(),
        // Both thresholds, in order. The earlier version only compared against the aim and then
        // claimed the boundary had been met regardless, so a 270s recovery against a 20s boundary
        // printed "PASSES the boundary" -- the opposite of the truth, in the one line a reader
        // scans first. Neither threshold is asserted, which is exactly why the wording has to be
        // right: this string is the only place the run says whether it hit them.
        match recovery {
            None => " (MISSES the boundary: never reached)",
            Some(s) if s > deadline.as_secs_f64() => " (MISSES the boundary, and the aim)",
            Some(s) if s > RECOVERY_AIM.as_secs_f64() => " (passes the boundary, MISSES the aim)",
            Some(_) => " (passes the boundary and the aim)",
        },
        after_kill
            .time_to_first_byte()
            .map_or("never".to_string(), |s| format!("{s:.1}s")),
        after_kill
            .inter_arrival_quantile(0.5)
            .map_or("n/a".to_string(), |s| format!("{s:.3}s")),
        after_kill
            .inter_arrival_quantile(0.95)
            .map_or("n/a".to_string(), |s| format!("{s:.3}s")),
        after_kill.arrival_pct(),
        after_kill.received_bytes,
        after_kill.sent_bytes,
        after_kill.wall_seconds,
    );
    // The rate the session actually delivered, measured to the point where the bulk had returned
    // rather than to whenever the last straggler landed. `mbps` above spans first arrival to last,
    // which a single late packet can move by a third.
    tracing::info!(
        "delivered throughput: {} to 95% of the payload, {} to 50% (offered {:.2} MB/s)",
        after_kill
            .throughput_at(0.95)
            .map_or("never reached 95%".to_string(), |r| format!("{r:.2} MB/s")),
        after_kill
            .throughput_at(0.50)
            .map_or("never reached 50%".to_string(), |r| format!("{r:.2} MB/s")),
        baseline.sent_bytes as f64 / 1_000_000.0 / BASELINE_LOAD_DURATION.as_secs_f64(),
    );

    // 1. It got back to half the healthy rate no more than the deadline later than the healthy
    //    session did.
    anyhow::ensure!(
        recovery.is_some_and(|s| s <= deadline.as_secs_f64()),
        "session did not survive the relayer loss: {} (need ≤{}s beyond the healthy \
         {healthy_ramp:.1}s ramp at ≥{:.2} MB/s, {:.0}% of the {:.2} MB/s sustained before the \
         fault); {:.1}% of {} B came back, the lost relayer had carried {:.0}% of replies — {}",
        recovery.map_or("never reached the target rate".to_string(), |s| format!(
            "took {s:.1}s longer than the healthy session"
        )),
        deadline.as_secs(),
        target_mbps,
        RECOVERY_FRACTION * 100.0,
        baseline.mbps,
        after_kill.arrival_pct(),
        after_kill.sent_bytes,
        spread.max_share() * 100.0,
        spread_after.summary(),
    );

    // 2. It never went quiet for longer than the deadline. A stream that stalls for a minute
    //    mid-transfer can still satisfy both of the above, and is not a recovered stream.
    anyhow::ensure!(
        longest_stall <= deadline.as_secs_f64(),
        "return path went quiet for {longest_stall:.1}s, longer than the {deadline:?} \
         deadline, despite recovering at {} — {}",
        recovery.map_or("never".to_string(), |s| format!("{s:.1}s")),
        spread_after.summary(),
    );

    // Both sides must speak in attributed bytes. `sha_ok` for a phased pump is computed over
    // this phase's records alone, so comparing it against the *raw* `received_bytes` -- which
    // includes the earlier phase's backlog -- lets foreign traffic push the count past the
    // budget while some of this phase's records are still missing, and reports a merely lossy
    // stream as corrupted.
    anyhow::ensure!(
        after_kill.attributed_bytes < after_kill.sent_bytes || after_kill.sha_ok,
        "full payload returned after the kill but corrupted (SHA-256 mismatch)",
    );
    tracing::info!(
        "survived relayer loss: {:.1}% → {:.1}% arrival, replies rerouted to {}",
        baseline.arrival_pct(),
        after_kill.arrival_pct(),
        spread_after.summary(),
    );
    Ok(())
}

/// The shape a real deployment runs: one relay in each direction.
///
/// Kept as its own scenario because it is the only one where the histogram cannot attribute a
/// packet to a direction -- both directions traverse a relay, so the victim is "the busiest relay"
/// without saying which stream it was carrying. That makes it a weaker diagnostic than the two
/// single-sided scenarios and a better end-to-end check than either.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
#[ignore = "requires hoprd/hoprd-localcluster binaries + a chain"]
async fn a_symmetric_session_should_survive_relayer_loss() -> anyhow::Result<()> {
    session_should_survive_relayer_loss(SYMMETRIC).await
}
