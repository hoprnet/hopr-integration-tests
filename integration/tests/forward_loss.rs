//! Forward-path loss on gnosis_vpn-client's WireGuard Session (hoprnet#8874). The Session runs 1 hop
//! forward and 0 back, so a relayer fault is a forward fault alone; a 1/s ping like the client's
//! health ping shows what the Exit does with the frames behind a lost one.

use std::time::{Duration, Instant};

use edgli::hopr_lib::exports::transport::{SessionCapabilities, SessionCapability};
use hoprd_integration_test::{
    Address, HoprSession, IntegrationEnv,
    cluster::{ClusterSummary, request_cluster_size, request_latency_profile, request_node_env},
    env::{VPN_MAIN_TIER, vpn_surb_tier},
    udp_service::{self, Mode, PROBE_MAGIC},
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// Link rules need the localcluster's latency relays, which only run with a latency profile.
const FLAT_LATENCY: &str = "default: \"1ms\"\n";
/// The Exit and four relayers, so a cut relayer leaves three paths.
const CLUSTER_SIZE: usize = 5;
/// An ICMP echo of the client's health ping inside a WireGuard data message.
const PING_DATAGRAM: usize = 128;
const PING_EVERY: Duration = Duration::from_secs(1);
/// The client's ping timeout.
const PING_LOST_AFTER: Duration = Duration::from_secs(15);
const RAMP_WAIT: Duration = Duration::from_secs(25);
/// The Exit's `max_frame_timeout` when `FORWARD_LOSS_EXIT_FRAME_TIMEOUT_MS` does not set one.
const DEFAULT_FRAME_TIMEOUT: Duration = Duration::from_secs(3);
/// A ping slower than this waited on something; a healthy local ping takes milliseconds.
const HELD: Duration = Duration::from_millis(1500);

/// `FORWARD_LOSS_EXIT_FRAME_TIMEOUT_MS` sets every node's `max_frame_timeout`, the Exit's included.
fn exit_frame_timeout() -> Duration {
    std::env::var("FORWARD_LOSS_EXIT_FRAME_TIMEOUT_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_FRAME_TIMEOUT)
}

async fn forward_env() -> anyhow::Result<IntegrationEnv> {
    request_cluster_size(CLUSTER_SIZE);
    request_latency_profile(FLAT_LATENCY);
    if let Ok(ms) = std::env::var("FORWARD_LOSS_EXIT_FRAME_TIMEOUT_MS") {
        request_node_env([("HOPR_SESSION_FRAME_TIMEOUT_MS", ms)]);
    }
    IntegrationEnv::setup_with(async |cluster| {
        cluster.clear_link_rules()?;
        Ok(None)
    })
    .await
}

fn wg_capabilities() -> SessionCapabilities {
    SessionCapability::Segmentation | SessionCapability::NoDelay
}

/// The client's WireGuard Session to a UDP echo at the Exit, 1 hop forward and 0 back, warmed up.
async fn open_forward_only(env: &IntegrationEnv) -> anyhow::Result<(HoprSession, udp_service::UdpService)> {
    let far_end = udp_service::spawn(Mode::Echo).await?;
    let session = env
        .open_vpn_session_hops(far_end.target(), wg_capabilities(), vpn_surb_tier(VPN_MAIN_TIER), 1, 0)
        .await?;
    tokio::time::sleep(RAMP_WAIT).await;
    Ok((session, far_end))
}

/// Every cluster node but the Exit: the relayers a 1-hop forward path can take.
fn relayers(cluster: &ClusterSummary, exit: Address) -> Vec<Address> {
    cluster.nodes.iter().map(|n| n.address).filter(|a| *a != exit).collect()
}

/// One ping: when it went out (since the start) and its round trip, `None` when lost.
#[derive(Debug, Clone, Copy)]
struct Ping {
    sent: Duration,
    rtt: Option<Duration>,
}

/// Pings through `session` every [`PING_EVERY`] for `duration`, running `faults` beside it.
async fn ping_while(
    session: HoprSession,
    duration: Duration,
    faults: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<Vec<Ping>> {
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
            let sent = PING_EVERY * seq as u32;
            let rtt = start.elapsed().saturating_sub(sent);
            if let Some(slot) = back.get_mut(seq).filter(|s| s.is_none() && rtt <= PING_LOST_AFTER) {
                *slot = Some(rtt);
            }
        }
        Ok::<_, anyhow::Error>(back)
    };

    let (sent, back, faulted) = tokio::join!(send, recv, faults);
    sent?;
    faulted?;
    Ok(back?
        .into_iter()
        .enumerate()
        .map(|(seq, rtt)| Ping {
            sent: PING_EVERY * seq as u32,
            rtt,
        })
        .collect())
}

fn report(label: &str, pings: &[Ping]) -> (usize, usize) {
    let lost = pings.iter().filter(|p| p.rtt.is_none()).count();
    let held: Vec<&Ping> = pings.iter().filter(|p| p.rtt.is_some_and(|r| r >= HELD)).collect();
    let mut rtts: Vec<Duration> = pings.iter().filter_map(|p| p.rtt).collect();
    rtts.sort();
    let q = |f: f64| rtts.get(((rtts.len() as f64 * f) as usize).min(rtts.len().saturating_sub(1)));
    tracing::info!(
        "{label}: {} pings, {lost} lost, {} held >= {HELD:?}, rtt p50 {:?} p99 {:?} max {:?}",
        pings.len(),
        held.len(),
        q(0.5),
        q(0.99),
        rtts.last()
    );
    for p in pings.iter().filter(|p| p.rtt.is_none_or(|r| r >= HELD)) {
        tracing::info!("{label}: ping at {:>6.1} s {}", p.sent.as_secs_f64(), match p.rtt {
            Some(r) => format!("back after {:.2} s", r.as_secs_f64()),
            None => "lost".into(),
        });
    }
    (lost, held.len())
}

/// A lost forward frame makes the Exit hold the next ones for its whole `max_frame_timeout`: a quiet
/// Session has no reordering samples. A relayer losing the Exit drops frames until judged dead (a
/// short cut only stalls the relay stream). `FORWARD_LOSS_EXIT_FRAME_TIMEOUT_MS=500` shrinks the hold.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
#[ignore = "requires hoprd/hoprd-localcluster binaries and a chain"]
async fn a_ping_after_a_forward_gap_should_not_wait_for_the_frame_timeout() -> anyhow::Result<()> {
    let env = forward_env().await?;
    let cluster = env.cluster()?.clone();
    let exit = env.dest_for(1)?;
    let dead = relayers(&cluster, exit)[0];
    let (session, _far_end) = open_forward_only(&env).await?;

    const RUN: Duration = Duration::from_secs(60);
    cluster.cut_link(dead, exit)?;
    let pings = ping_while(session, RUN, async { Ok(()) }).await;
    cluster.restore_links()?;
    let pings = pings?;
    let (lost, held) = report("forward gaps", &pings);

    let timeout = exit_frame_timeout();
    let at_timeout = pings
        .iter()
        .filter(|p| p.rtt.is_some_and(|r| r + Duration::from_millis(1100) >= timeout && r >= HELD))
        .count();
    tracing::info!(lost, held, at_timeout, ?timeout, "pings held up to the Exit's frame timeout");
    anyhow::ensure!(lost > 0, "the dead relayer lost no ping, so nothing was tested");
    anyhow::ensure!(
        held == 0,
        "{held} pings waited >= {HELD:?} behind a forward gap ({at_timeout} within 1.1 s of the \
         Exit's {timeout:?} frame timeout)"
    );
    Ok(())
}

/// A forward relayer judged dead is excluded for `FORWARD_VERDICT_TTL` (30 s), then drawn for live
/// packets again, and each relapse loses pings. One relayer loses the Exit for the whole run; after
/// the first minute no ping should be lost.
#[test_log::test(tokio::test(flavor = "multi_thread"))]
#[ignore = "requires hoprd/hoprd-localcluster binaries and a chain"]
async fn a_dead_forward_relayer_should_stay_excluded() -> anyhow::Result<()> {
    let env = forward_env().await?;
    let cluster = env.cluster()?.clone();
    let exit = env.dest_for(1)?;
    let dead = relayers(&cluster, exit)[0];
    let (session, _far_end) = open_forward_only(&env).await?;

    const RUN: Duration = Duration::from_secs(240);
    const SETTLE: Duration = Duration::from_secs(60);
    cluster.cut_link(dead, exit)?;
    let pings = ping_while(session, RUN, async { Ok(()) }).await;
    cluster.restore_links()?;
    let pings = pings?;
    report("dead relayer", &pings);

    let late: Vec<&Ping> = pings.iter().filter(|p| p.sent >= SETTLE).collect();
    let late_lost = late.iter().filter(|p| p.rtt.is_none()).count();
    tracing::info!(%dead, late_lost, late = late.len(), "pings lost after the first verdict could stand");
    anyhow::ensure!(
        late_lost == 0,
        "{late_lost} of {} pings lost after {SETTLE:?} with relayer {dead} dead the whole run",
        late.len()
    );
    Ok(())
}
