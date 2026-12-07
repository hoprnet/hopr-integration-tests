//! CORE-1444: a freshly booted entry measures a 1-hop route within seconds, not after the ~30 s
//! idle probe recheck, and can carry traffic over it.

use std::time::Duration;

use hoprd_integration_test::env::IntegrationEnv;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// The route-settle wait includes its 5 s hold. Without the probe wake it took ~35 s.
const MAX_ROUTE_WAIT: Duration = Duration::from_secs(10);
const ECHO_TIMEOUT: Duration = Duration::from_secs(10);

#[test_log::test(tokio::test(flavor = "multi_thread"))]
#[ignore = "requires hoprd/hoprd-localcluster binaries + a chain"]
async fn a_booted_entry_should_find_a_route_within_seconds() -> anyhow::Result<()> {
    let env = IntegrationEnv::setup().await?;
    tracing::info!(route_wait = ?env.route_wait, "entry has a measured 1-hop route");
    anyhow::ensure!(
        env.route_wait <= MAX_ROUTE_WAIT,
        "waited {:?} for a route, at most {MAX_ROUTE_WAIT:?} expected",
        env.route_wait
    );

    // The exit's loopback service echoes; the session is unreliable, so resend until a reply.
    let (mut rx, mut tx) = tokio::io::split(env.open_unreliable_session(1).await?);
    let mut reply = [0u8; 64];
    tokio::time::timeout(ECHO_TIMEOUT, async {
        loop {
            tx.write_all(b"CORE-1444").await?;
            if let Ok(read) =
                tokio::time::timeout(Duration::from_millis(500), rx.read(&mut reply)).await
                && read? > 0
            {
                return anyhow::Ok(());
            }
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("no echo over the 1-hop session within {ECHO_TIMEOUT:?}"))??;
    Ok(())
}
