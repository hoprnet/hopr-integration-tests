//! The parts of edge-client's API that differ between the versions this crate builds against. A
//! `cfg` here comes from `build.rs`; scenarios call these functions and need none of their own.

/// The Entry's PIX settlement configuration, on the network's original deposit pool.
pub fn pix_entry_config(
    strategy: edgli::PixEntryStrategy,
    pool: edgli::PixEntryPool,
) -> edgli::PixEntryConfig {
    edgli::PixEntryConfig {
        #[cfg(edgli_pix_pool_id)]
        pool_id: Default::default(),
        strategy,
        pool,
        // Only the Curvy pool keeps durable state; `pix-test` selects secp256k1, which ignores it.
        state_dir: None,
        state_password: "integration test".to_owned().into(),
    }
}
