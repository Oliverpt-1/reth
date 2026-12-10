//! Best-effort backfill of recent canonical block access lists.

use alloy_consensus::BlockHeader;
use alloy_eips::BlockNumHash;
use alloy_primitives::B256;
use futures::{future, stream, StreamExt, TryStreamExt};
use reth_concurrency::_async::time::sleep;
use reth_metrics::{metrics::Counter, Metrics};
use reth_network_p2p::block_access_lists::client::BlockAccessListsClient;
use reth_storage_api::{
    errors::provider::{ProviderError, ProviderResult},
    BalStoreHandle, BlockHashReader, BlockNumReader, HeaderProvider, RawBal,
};
use std::{iter, ops::RangeInclusive, time::Duration};
use tracing::{debug, error};

const BATCH_SIZE: u64 = 16;
const MAX_IN_FLIGHT: usize = 4;
const PASS_INTERVAL: Duration = Duration::from_secs(30);

/// Downloads missing BALs within a bounded distance of the canonical head.
#[derive(Debug)]
pub struct BalBackfill<P, C> {
    provider: P,
    store: BalStoreHandle,
    client: C,
    distance: u64,
    /// Canonical head of the last pass that filled its entire window.
    covered_head: Option<BlockNumHash>,
    /// First header without a BAL commitment encountered when scanning backwards.
    activation_boundary: Option<BlockNumHash>,
    /// A failed write may have left BALs visible in the store's pending buffer.
    retry_flush: bool,
    metrics: BalBackfillMetrics,
}

impl<P, C> BalBackfill<P, C>
where
    P: HeaderProvider + BlockHashReader + BlockNumReader + Sync,
    C: BlockAccessListsClient,
{
    /// Creates a worker. The distance must already be capped by the store's persisted retention.
    pub fn new(provider: P, store: BalStoreHandle, client: C, distance: u64) -> Self {
        Self {
            provider,
            store,
            client,
            distance,
            covered_head: None,
            activation_boundary: None,
            retry_flush: false,
            metrics: Default::default(),
        }
    }

    /// Runs a pass at startup and periodically thereafter. Run on a shutdown-aware blocking
    /// executor because header reads, hashing, and store writes are synchronous.
    pub async fn run(mut self) {
        loop {
            if let Err(err) = self.backfill().await {
                error!(target: "reth::bal", %err, "BAL backfill pass failed");
            }
            sleep(PASS_INTERVAL).await;
        }
    }

    async fn backfill(&mut self) -> ProviderResult<()> {
        let result = self.fill_window().await;
        self.retry_flush = result.is_err();
        result
    }

    async fn fill_window(&mut self) -> ProviderResult<()> {
        let tip = self.provider.chain_info()?;
        let Some(head) = self.provider.sealed_header_by_hash(tip.best_hash)? else { return Ok(()) };
        if head.block_access_list_hash().is_none() {
            self.covered_head = None;
            self.activation_boundary = Some(head.num_hash());
            return Ok(());
        }
        if self.covered_head == Some(head.num_hash()) {
            return Ok(());
        }

        let mut start = head.number().saturating_sub(self.distance);
        if let Some(covered) = self.covered_head {
            if covered.number >= start &&
                covered.number < head.number() &&
                self.provider.block_hash(covered.number)? == Some(covered.hash)
            {
                start = covered.number + 1;
            } else {
                self.covered_head = None;
            }
        }

        let mut boundary = self.activation_boundary;
        if let Some(cached) = boundary &&
            cached.number >= start
        {
            if cached.number < head.number() &&
                self.provider.block_hash(cached.number)? == Some(cached.hash)
            {
                start = cached.number + 1;
            } else {
                boundary = None;
            }
        }

        let mut upper = Some(head.number());
        let batches = iter::from_fn(|| {
            let end = upper?;
            let lower = end.saturating_sub(BATCH_SIZE - 1).max(start);
            let result = self.missing(lower..=end, &mut boundary);
            upper = (lower > start && boundary.is_none_or(|block| block.number < lower))
                .then(|| lower - 1);
            Some(result)
        });

        let complete = stream::iter(batches)
            .map(|batch| async { self.download(batch?).await })
            .buffer_unordered(MAX_IN_FLIGHT)
            .try_fold(true, |complete, filled| future::ready(Ok(complete && filled)))
            .await;
        self.activation_boundary = boundary;

        if complete? && self.provider.block_hash(head.number())? == Some(head.hash()) {
            self.covered_head = Some(head.num_hash());
        }
        Ok(())
    }

    fn missing(
        &self,
        range: RangeInclusive<u64>,
        boundary: &mut Option<BlockNumHash>,
    ) -> ProviderResult<Vec<(BlockNumHash, B256)>> {
        let mut expected = *range.end();
        let start = *range.start();
        let headers = self.provider.sealed_headers_range(range)?;
        let mut candidates = Vec::with_capacity(headers.len());
        let mut headers = headers.into_iter().rev();
        loop {
            let header = headers
                .next()
                .filter(|header| header.number() == expected)
                .ok_or_else(|| ProviderError::HeaderNotFound(expected.into()))?;
            let Some(commitment) = header.block_access_list_hash() else {
                *boundary = Some(header.num_hash());
                break;
            };
            candidates.push((header.num_hash(), commitment));
            if expected == start {
                break;
            }
            expected -= 1;
        }
        if candidates.is_empty() {
            return Ok(candidates);
        }

        if self.retry_flush {
            let blocks = candidates.iter().map(|(block, _)| *block).collect::<Vec<_>>();
            self.store.flush(&blocks)?;
        }
        let hashes = candidates.iter().map(|(block, _)| block.hash).collect::<Vec<_>>();
        let mut stored = self.store.get_by_hashes(&hashes)?.into_iter();
        candidates.retain(|_| stored.next().flatten().is_none());
        self.metrics.skipped.increment((hashes.len() - candidates.len()) as u64);
        Ok(candidates)
    }

    async fn download(&self, candidates: Vec<(BlockNumHash, B256)>) -> ProviderResult<bool> {
        if candidates.is_empty() {
            return Ok(true);
        }
        self.metrics.requested.increment(candidates.len() as u64);
        let hashes = candidates.iter().map(|(block, _)| block.hash).collect();
        // Hold the slot while the fetcher queues the request and enforces its peer timeout.
        let (peer, response) = match self.client.get_block_access_lists(hashes).await {
            Ok(response) => response.split(),
            Err(err) => {
                self.metrics.unavailable.increment(candidates.len() as u64);
                debug!(target: "reth::bal", %err, "BAL request unavailable");
                return Ok(false);
            }
        };

        if response.0.len() > candidates.len() {
            self.client.report_bad_message(peer);
            self.metrics.invalid.increment(1);
            return Ok(false);
        }

        let mut unavailable = candidates.len() - response.0.len();
        let mut invalid = 0;
        let mut entries = Vec::with_capacity(response.0.len());
        for ((block, expected), bytes) in candidates.into_iter().zip(response.0) {
            let Some(bytes) = bytes else {
                unavailable += 1;
                continue;
            };
            let raw = RawBal::new(bytes);
            if raw.ensure_hash(expected).is_err() {
                invalid += 1;
                continue;
            }
            entries.push((block, raw));
        }
        self.metrics.unavailable.increment(unavailable as u64);
        if invalid != 0 {
            self.client.report_bad_message(peer);
            self.metrics.invalid.increment(invalid);
        }
        let persisted = self.persist(entries)?;
        // Short responses only cover the returned prefix. A later pass can fill the suffix.
        Ok(persisted && unavailable == 0 && invalid == 0)
    }

    fn persist(&self, mut entries: Vec<(BlockNumHash, RawBal)>) -> ProviderResult<bool> {
        let Some(((newest, _), (oldest, _))) = entries.first().zip(entries.last()) else {
            return Ok(true);
        };
        let tip = self.provider.best_block_number()?;
        let start = oldest.number.max(tip.saturating_sub(self.distance));
        let Some(end) = newest.number.min(tip).checked_add(1) else { return Ok(false) };
        if start >= end {
            return Ok(false);
        }
        // One canonical snapshot for the full batch. A shortened range cannot be indexed by height.
        let hashes = self.provider.canonical_hashes_range(start, end)?;
        if hashes.len() as u64 != end - start {
            return Ok(false);
        }

        let expected = entries.len();
        entries.retain(|(block, _)| {
            (start..end).contains(&block.number) &&
                hashes[(block.number - start) as usize] == block.hash
        });
        let count = entries.len();
        if count != 0 {
            // The store keys durable BALs by height and hash, as on the engine persistence path.
            let blocks = entries.iter().map(|(block, _)| *block).collect::<Vec<_>>();
            self.store.insert_many(entries)?;
            self.store.flush(&blocks)?;
            self.metrics.persisted.increment(count as u64);
            debug!(target: "reth::bal", count, "Persisted backfilled BALs");
        }
        Ok(count == expected)
    }
}

#[derive(Metrics)]
#[metrics(scope = "downloaders.bal")]
struct BalBackfillMetrics {
    /// BALs requested from peers.
    requested: Counter,
    /// BALs already present in the store.
    skipped: Counter,
    /// BALs missing from responses or lost to request failure.
    unavailable: Counter,
    /// Invalid response entries or oversized response lists.
    invalid: Counter,
    /// Downloaded BALs successfully flushed to disk.
    persisted: Counter,
}

#[cfg(test)]
mod tests;
