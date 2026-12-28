//! A VPN Session paid with PIX, over a lossy, long-RTT download link (GnosisVPN, 2026-12-15).
//!
//! The Exit's idle fill sends a cycle's shares home at a fixed rate (≈ 88 pkt/s at piz-palu-prod's
//! 2 h `max_recovery_time`) and does not back off when the link is slow. Cubic over a 350 ms RTT
//! at 1 % loss carries ≈ 40 pkt/s, so the relayer's per-peer queue and QUIC send buffer grow, and
//! the client's pings arrive seconds late behind fill. Prod saw this only with fill on and loss on
//! the download side; fill off, or loss on the upload side only, stayed healthy.
//!
//! Edgli is the Entry. The localcluster relays shape every datagram *to* it by its node index
//! (`per_node`, hoprd#355), so `loss` hits relayer → Entry only. Delay is set both ways, and every
//! run checks it reached the pings: a relayer that dialled Edgli directly would bypass the relay.
//!
//! Each scenario needs a cluster of its own (`just return-fill-stall` runs them one by one).
//!
//! Knobs: `RETURN_FILL_RTT_MS` (350), `RETURN_FILL_LOSS` (0.01), `RETURN_FILL_BURST` (unset, mean
//! drop run), `RETURN_FILL_JITTER_MS` (0), `RETURN_FILL_PIX` (1), `RETURN_FILL_RUN_SECS` (180) and `RETURN_FILL_RECOVERY_SECS` (7200, piz-palu-prod's).

use std::time::{Duration, Instant};

use anyhow::Context as _;
use edgli::hopr_lib::exports::transport::{SessionCapabilities, SessionCapability};
use hoprd_integration_test::{
    Address, HoprSession, IntegrationEnv,
    cluster::{self, NodeInfo},
    env::{self, VPN_MAIN_TIER, vpn_surb_tier},
    pix, pix_exit, prod_pix, session_metrics,
    udp_service::{self, Mode, PROBE_MAGIC},
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// The Exit and two relayers, as piz-palu-prod's Singapore Exit had two local relayers.
const NODES: usize = 3;
/// An ICMP echo of the client's health ping inside a WireGuard data message.
const PING_DATAGRAM: usize = 128;
const PING_EVERY: Duration = Duration::from_secs(1);
/// The client's ping timeout.
const PING_LOST_AFTER: Duration = Duration::from_secs(15);
/// A frame behind a gap is dropped after `max_frame_age` (2 s with `robust()`).
const LATE: Duration = Duration::from_secs(2);
const RAMP_WAIT: Duration = Duration::from_secs(25);
const DEPOSIT_WAIT: Duration = Duration::from_secs(120);
/// Late or lost pings a healthy run may have, and a stalled one exceeds.
const MAX_BAD_SHARE: f64 = 0.05;

fn env_or<T: std::str::FromStr>(key: &str, default: T) -> T {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn rtt() -> Duration {
    Duration::from_millis(env_or("RETURN_FILL_RTT_MS", 350))
}

fn run_for() -> Duration {
    Duration::from_secs(env_or("RETURN_FILL_RUN_SECS", 180))
}

/// Half the RTT each way between Edgli and every node; loss on what Edgli receives (download) and
/// on what it sends (upload, `per_link` loss).
fn shape_yaml(entry: usize, download_loss: f64, upload_loss: f64) -> String {
    let one_way = rtt().as_millis() / 2;
    // Per-datagram jitter lets the relay reorder QUIC packets, which a real path does not do.
    let jitter: u128 = env_or("RETURN_FILL_JITTER_MS", 0);
    let delay = match jitter {
        0 => format!("\"{one_way}ms\""),
        j => format!("\"{one_way}ms±{j}ms\""),
    };
    let burst = std::env::var("RETURN_FILL_BURST")
        .map(|b| format!(", burst: {b}"))
        .unwrap_or_default();
    let mut yaml = format!(
        "default: \"1ms\"\nper_node:\n  {entry}: {{ delay: {delay}, loss: {download_loss}{burst} }}\nper_link:\n"
    );
    for node in 0..NODES {
        yaml +=
            &format!("  - {{ from: {entry}, to: {node}, delay: {delay}, loss: {upload_loss} }}\n");
    }
    yaml
}

/// The Entry's PIX profile at prod geometry, with the Exit's fill on or off, over a shaped download.
async fn shaped_env(
    fill: bool,
    download_loss: f64,
    upload_loss: f64,
) -> anyhow::Result<IntegrationEnv> {
    let entry = env::next_edge_node_index();
    let yaml = shape_yaml(entry, download_loss, upload_loss);
    tracing::info!(entry, fill, "link shape:\n{yaml}");
    cluster::request_cluster_size(NODES);
    anyhow::ensure!(
        cluster::request_latency_profile(yaml.clone()) == yaml,
        "another scenario in this process already shaped the cluster: run each scenario on its own"
    );
    // First call wins, so it has to carry what `install_profile` would have set.
    cluster::request_node_env([
        (
            "HOPRD_NODE_TOKEN_TARGET".to_string(),
            prod_pix::node_token_target(),
        ),
        (
            "RUST_LOG".to_string(),
            "info,hopr_transport::protocol::stream=debug".to_string(),
        ),
    ]);
    // Idle fill paces a cycle to `max_recovery_time`: prod's 2 h doubles the rate of upstream's 4 h.
    let recovery = recovery_secs();
    let pix_yaml = prod_pix::cluster_pix_yaml()
        .replace(
            &format!(
                "max_recovery_time: {}s",
                prod_pix::MAX_RECOVERY_TIME.as_secs()
            ),
            &format!("max_recovery_time: {recovery}s"),
        )
        .replace(
            &format!("fill_enabled: {}", prod_pix::fill_enabled()),
            &format!("fill_enabled: {fill}"),
        );
    cluster::request_pix_settings(pix_yaml);
    prod_pix::install_profile();
    IntegrationEnv::setup_pix_with(prod_pix::entry_config()?).await
}

fn wg_capabilities() -> SessionCapabilities {
    SessionCapability::Segmentation | SessionCapability::NoDelay
}

fn node_for(env: &IntegrationEnv, address: Address) -> anyhow::Result<NodeInfo> {
    env.cluster()?
        .nodes
        .iter()
        .find(|n| n.address == address)
        .cloned()
        .with_context(|| format!("no cluster node at {address}"))
}

/// Times the Exit's fill sent less than planned, by reason (`surb_reserve`, `stalled`). The fill
/// packet counter itself is a `hopr_session_*` family, which hoprd's `/metrics` strips.
async fn fill_backoffs(exit: &NodeInfo) -> anyhow::Result<(u64, u64)> {
    let t = pix_exit::sample(exit).await?;
    let backoffs = |reason| {
        t.counter("hopr_pix_fill_backoff_total", "reason", reason)
            .unwrap_or(0)
    };
    Ok((backoffs("surb_reserve"), backoffs("stalled")))
}

async fn await_deposit(exit: &NodeInfo) -> anyhow::Result<()> {
    let deadline = Instant::now() + DEPOSIT_WAIT;
    loop {
        if pix::sample_exit(exit)
            .await?
            .deposits_confirmed()
            .unwrap_or(0)
            > 0
        {
            return Ok(());
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "no deposit confirmed at the Exit in {DEPOSIT_WAIT:?}"
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// One ping: when it went out (since the start) and its round trip, `None` when lost.
#[derive(Debug, Clone, Copy)]
struct Ping {
    sent: Duration,
    rtt: Option<Duration>,
}

async fn ping_for(session: HoprSession, duration: Duration) -> anyhow::Result<Vec<Ping>> {
    let (mut rx, mut tx) = tokio::io::split(session);
    let start = Instant::now();
    let count = (duration.as_millis() / PING_EVERY.as_millis()) as usize;

    let send = async {
        let mut probe = vec![0u8; PING_DATAGRAM];
        probe[..4].copy_from_slice(&PROBE_MAGIC);
        for seq in 0..count as u64 {
            tokio::time::sleep_until((start + PING_EVERY * seq as u32).into()).await;
            probe[4..12].copy_from_slice(&seq.to_le_bytes());
            tx.write_all(&probe).await?;
            tx.flush().await?;
        }
        Ok::<_, anyhow::Error>(())
    };

    let recv = async {
        let mut back: Vec<Option<Duration>> = vec![None; count];
        let mut buf = vec![0u8; 64 * 1024];
        let end = start + duration + PING_LOST_AFTER;
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            let Ok(read) = tokio::time::timeout(left, rx.read(&mut buf)).await else {
                break;
            };
            let n = read?;
            anyhow::ensure!(n > 0, "the session closed while pinging");
            if n < 12 || buf[..4] != PROBE_MAGIC {
                continue;
            }
            let seq = u64::from_le_bytes(buf[4..12].try_into()?) as usize;
            let rtt = start.elapsed().saturating_sub(PING_EVERY * seq as u32);
            if let Some(slot) = back
                .get_mut(seq)
                .filter(|s| s.is_none() && rtt <= PING_LOST_AFTER)
            {
                *slot = Some(rtt);
            }
        }
        Ok::<_, anyhow::Error>(back)
    };

    let (sent, back) = tokio::join!(send, recv);
    sent?;
    Ok(back?
        .into_iter()
        .enumerate()
        .map(|(seq, rtt)| Ping {
            sent: PING_EVERY * seq as u32,
            rtt,
        })
        .collect())
}

/// What a run measured, and whether its pings were healthy.
struct Outcome {
    bad_share: f64,
    min_rtt: Option<Duration>,
    fill_pps: f64,
}

/// Opens the client's WireGuard Session with PIX, waits for the deposit, then pings through it.
async fn run(
    label: &str,
    env: &IntegrationEnv,
    flow_control: Option<edgli::FlowControlConfig>,
) -> anyhow::Result<Outcome> {
    let far_end = udp_service::spawn(Mode::Echo).await?;
    let exit = node_for(env, env.dest_for(1)?)?;
    let session = env
        .open_vpn_session_as(
            far_end.target(),
            wg_capabilities(),
            vpn_surb_tier(VPN_MAIN_TIER),
            pix_on(),
            flow_control,
        )
        .await;
    let session = match session {
        Ok(session) => session,
        Err(error) => {
            tracing::error!(
                "{label}: no session; the entry's graph:\n{}",
                env.graph_report().await
            );
            return Err(error);
        }
    };
    // A connected client probes at `Dial::LOW`; the harness's own 40 probes/s would fill a lossy link.
    env.apply_connected_client_probing(&[])?;
    tokio::time::sleep(RAMP_WAIT).await;
    if pix_on() {
        await_deposit(&exit).await?;
    }
    tracing::info!(
        label,
        "deposit confirmed at the Exit: fill starts now, as at 02:24:46 in prod"
    );

    let entry_before = session_metrics::sample();
    let backoffs_before = fill_backoffs(&exit).await?;
    let started = Instant::now();
    let pings = ping_for(session, run_for()).await?;
    let timeline: Vec<String> = pings
        .iter()
        .map(|p| {
            p.rtt
                .map_or("x".into(), |r| format!("{:.1}", r.as_secs_f64()))
        })
        .collect();
    tracing::info!(
        "{label}: ping RTTs in s, one per second (x = lost): {}",
        timeline.join(" ")
    );
    let entry = entry_before.delta(&session_metrics::sample());
    // What reached the Entry: fill plus the pings' echoes, capped by the link when it is lossy.
    let fill_pps = entry.packets_in().unwrap_or(0) as f64 / started.elapsed().as_secs_f64();
    let backoffs = fill_backoffs(&exit).await?;
    let backoffs = (
        backoffs.0 - backoffs_before.0,
        backoffs.1 - backoffs_before.1,
    );

    let bad: Vec<&Ping> = pings
        .iter()
        .filter(|p| p.rtt.is_none_or(|r| r >= LATE))
        .collect();
    let mut rtts: Vec<Duration> = pings.iter().filter_map(|p| p.rtt).collect();
    rtts.sort();
    let q = |f: f64| rtts.get(((rtts.len() as f64 * f) as usize).min(rtts.len().saturating_sub(1)));
    let lost = pings.iter().filter(|p| p.rtt.is_none()).count();
    tracing::info!(
        "{label}: {} pings, {lost} lost, {} late >= {LATE:?}, rtt min {:?} p50 {:?} p95 {:?} max {:?}; \
         arrivals {fill_pps:.1} pkt/s; fill backoffs surb_reserve/stalled {backoffs:?}; entry: {}",
        pings.len(),
        bad.len() - lost,
        rtts.first(),
        q(0.5),
        q(0.95),
        rtts.last(),
        entry.summary()
    );
    tracing::info!("{label}: entry counters moved: {}", entry.nonzero());
    for p in &bad {
        tracing::info!(
            "{label}: ping at {:>6.1} s {}",
            p.sent.as_secs_f64(),
            match p.rtt {
                Some(r) => format!("back after {:.2} s", r.as_secs_f64()),
                None => "lost".into(),
            }
        );
    }
    Ok(Outcome {
        bad_share: bad.len() as f64 / pings.len().max(1) as f64,
        min_rtt: rtts.first().copied(),
        fill_pps,
    })
}

/// The run is void unless the shaping reached the pings and the Exit was filling.
fn ensure_shaped(outcome: &Outcome, fill: bool) -> anyhow::Result<()> {
    let floor = rtt().mul_f64(0.8);
    // No ping back at all is a stall, not a bypass: only a returned ping can show a short RTT.
    anyhow::ensure!(
        outcome.min_rtt.is_none_or(|r| r >= floor),
        "fastest ping {:?} is under {floor:?}: Edgli's links bypassed the latency relays, so the \
         loss never reached them either",
        outcome.min_rtt
    );
    // Half the planned idle fill, or whatever the lossy link lets through, whichever is lower.
    let floor_pps = (expected_fill_pps() / 2.0).min(20.0);
    if fill {
        anyhow::ensure!(
            outcome.fill_pps >= floor_pps,
            "only {:.1} pkt/s reached the Entry (floor {floor_pps:.1}): fill was not running",
            outcome.fill_pps
        );
    }
    Ok(())
}

fn ensure_healthy(label: &str, outcome: &Outcome) -> anyhow::Result<()> {
    anyhow::ensure!(
        outcome.bad_share <= MAX_BAD_SHARE,
        "{label}: {:.0} % of pings were late (>= {LATE:?}) or lost, at {:.1} pkt/s reaching the Entry",
        outcome.bad_share * 100.0,
        outcome.fill_pps
    );
    Ok(())
}

/// `RETURN_FILL_PIX=0` opens the Session without PIX, to tell a PIX effect from a transport one.
fn pix_on() -> bool {
    env_or("RETURN_FILL_PIX", 1) != 0
}

fn recovery_secs() -> u64 {
    env_or("RETURN_FILL_RECOVERY_SECS", 7200)
}

/// The Exit's idle fill rate: a cycle's packets, plus the loss margin, over 0.75 of the recovery time.
fn expected_fill_pps() -> f64 {
    prod_pix::CYCLE_PACKETS as f64 * 1.05
        / (prod_pix::FILL_FINISH_FRACTION * recovery_secs() as f64)
}

fn link_loss() -> f64 {
    env_or("RETURN_FILL_LOSS", 0.01)
}

/// Run A: the long RTT alone, with fill on, keeps up.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
#[ignore = "requires PIX-enabled hoprd and a hoprd-localcluster with per-link loss (hoprd#355)"]
async fn clean_long_link_fill_on_should_keep_pings_on_time() -> anyhow::Result<()> {
    let env = shaped_env(true, 0.0, 0.0).await?;
    let outcome = run("clean", &env, Some(edgli::FlowControlConfig::robust())).await?;
    ensure_shaped(&outcome, true)?;
    ensure_healthy("clean", &outcome)
}

/// Run B, the incident: fill over a lossy download. Fails while fill outruns the lossy link.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
#[ignore = "requires PIX-enabled hoprd and a hoprd-localcluster with per-link loss (hoprd#355)"]
async fn lossy_download_fill_on_should_keep_pings_on_time() -> anyhow::Result<()> {
    let env = shaped_env(true, link_loss(), 0.0).await?;
    let outcome = run(
        "lossy download",
        &env,
        Some(edgli::FlowControlConfig::robust()),
    )
    .await?;
    ensure_shaped(&outcome, true)?;
    ensure_healthy("lossy download", &outcome)
}

/// Run C, the control: the same loss on the upload only (`per_link`), with fill on, is healthy.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
#[ignore = "requires PIX-enabled hoprd and a hoprd-localcluster with per-link loss (hoprd#355)"]
async fn lossy_upload_fill_on_should_keep_pings_on_time() -> anyhow::Result<()> {
    let env = shaped_env(true, 0.0, link_loss()).await?;
    let outcome = run(
        "lossy upload",
        &env,
        Some(edgli::FlowControlConfig::robust()),
    )
    .await?;
    ensure_shaped(&outcome, true)?;
    ensure_healthy("lossy upload", &outcome)
}

/// Run D, the control: the same lossy download without fill is healthy.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
#[ignore = "requires PIX-enabled hoprd and a hoprd-localcluster with per-link loss (hoprd#355)"]
async fn lossy_download_fill_off_should_keep_pings_on_time() -> anyhow::Result<()> {
    let env = shaped_env(false, link_loss(), 0.0).await?;
    let outcome = run(
        "lossy download, no fill",
        &env,
        Some(edgli::FlowControlConfig::robust()),
    )
    .await?;
    ensure_shaped(&outcome, false)?;
    ensure_healthy("lossy download, no fill", &outcome)
}

/// Run E: run B with gnosis_vpn-client#1144's session config (no `flow_control`, no 2 s frame age).
/// Late frames are then delivered instead of dropped, but late is still late.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
#[ignore = "requires PIX-enabled hoprd and a hoprd-localcluster with per-link loss (hoprd#355)"]
async fn lossy_download_fill_on_no_frame_age_should_keep_pings_on_time() -> anyhow::Result<()> {
    let env = shaped_env(true, link_loss(), 0.0).await?;
    let outcome = run("lossy download, no frame age", &env, None).await?;
    ensure_shaped(&outcome, true)?;
    ensure_healthy("lossy download, no frame age", &outcome)
}
