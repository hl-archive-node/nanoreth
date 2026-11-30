use crate::{chainspec::TESTNET_CHAIN_ID, node::types::BlockAndReceipts};
use eyre::WrapErr;
use std::{
    collections::{HashMap, hash_map::Entry},
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
};
use tracing::info;

/// lz4-compressed JSON arrays of `BlockAndReceipts` missing from the upstream testnet block
/// sources:
/// - `testnet_gaps.json.lz4`: 50927214..=50929512
/// - `testnet_gaps_69038325.json.lz4`: 69038325..=69071492, rebuilt with `reth-hl rpc-to-blocks`
///   from another nanoreth node's RPC (hash chain pinned to the S3 blocks on both sides).
/// - `testnet_gaps_70809157.json.lz4`: 70809157..=70809160, rebuilt the same way.
static TESTNET_GAPS_LZ4: &[&[u8]] = &[
    include_bytes!("testnet_gaps.json.lz4"),
    include_bytes!("testnet_gaps_69038325.json.lz4"),
    include_bytes!("testnet_gaps_70809157.json.lz4"),
];

/// Magic number opening an lz4 frame.
const LZ4_FRAME_MAGIC: [u8; 4] = [0x04, 0x22, 0x4d, 0x18];

/// Decode a gap file: a JSON array of `BlockAndReceipts`, optionally lz4-frame compressed.
fn decode_gap_blocks(bytes: &[u8]) -> eyre::Result<Vec<BlockAndReceipts>> {
    if bytes.starts_with(&LZ4_FRAME_MAGIC) {
        let mut json = Vec::new();
        lz4_flex::frame::FrameDecoder::new(bytes).read_to_end(&mut json)?;
        Ok(serde_json::from_slice(&json)?)
    } else {
        Ok(serde_json::from_slice(bytes)?)
    }
}

/// Returns hardcoded testnet gap blocks keyed by block number.
/// These are blocks missing from the upstream testnet block sources.
/// Returns an empty map for non-testnet chains.
pub(crate) fn testnet_gap_blocks(chain_id: u64) -> HashMap<u64, BlockAndReceipts> {
    if chain_id != TESTNET_CHAIN_ID {
        return HashMap::new();
    }
    TESTNET_GAPS_LZ4
        .iter()
        .flat_map(|bytes| decode_gap_blocks(bytes).expect("invalid embedded testnet gap blocks"))
        .map(|b| (b.number(), b))
        .collect()
}

/// Gap blocks loaded from `--gap-blocks` files, keyed by number.
///
/// Shared rather than copied: the config holding it is cloned with the node. `Debug` prints the
/// count, not the blocks.
#[derive(Clone, Default)]
pub struct GapBlocks(Arc<HashMap<u64, BlockAndReceipts>>);

impl GapBlocks {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn blocks(&self) -> impl Iterator<Item = &BlockAndReceipts> {
        self.0.values()
    }
}

impl std::fmt::Debug for GapBlocks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "GapBlocks({} blocks)", self.len())
    }
}

/// Load the files passed with `--gap-blocks` (see [`load_gap_blocks`]). Files may overlap only
/// with identical blocks.
pub(crate) fn load_gap_files(paths: &[PathBuf]) -> eyre::Result<GapBlocks> {
    let mut blocks = HashMap::new();
    for path in paths {
        for block in load_gap_blocks(path)? {
            match blocks.entry(block.number()) {
                Entry::Vacant(entry) => {
                    entry.insert(block);
                }
                Entry::Occupied(entry) => eyre::ensure!(
                    entry.get().hash() == block.hash(),
                    "{} has block {} with hash {}, but an earlier file has {}",
                    path.display(),
                    block.number(),
                    block.hash(),
                    entry.get().hash()
                ),
            }
        }
    }
    Ok(GapBlocks(Arc::new(blocks)))
}

/// Load a gap file passed with `--gap-blocks`, in the format of the embedded files.
///
/// The blocks must form one consecutive range in which every block's parent hash is the hash of
/// the block before it. The ends are not checked against the chain here: importing the first
/// block fails unless it extends the node's chain, and the source's next block must extend the
/// last.
pub(crate) fn load_gap_blocks(path: &Path) -> eyre::Result<Vec<BlockAndReceipts>> {
    let bytes = std::fs::read(path).wrap_err_with(|| format!("reading {}", path.display()))?;
    let mut blocks =
        decode_gap_blocks(&bytes).wrap_err_with(|| format!("decoding {}", path.display()))?;
    blocks.sort_by_key(BlockAndReceipts::number);
    check_gap_chain(&blocks).wrap_err_with(|| format!("checking {}", path.display()))?;
    info!(
        "Loaded {} gap block(s) from {}: {}..={}",
        blocks.len(),
        path.display(),
        blocks[0].number(),
        blocks[blocks.len() - 1].number()
    );
    Ok(blocks)
}

/// Check that `blocks`, sorted by number, are one consecutive range linked by parent hash.
fn check_gap_chain(blocks: &[BlockAndReceipts]) -> eyre::Result<()> {
    eyre::ensure!(!blocks.is_empty(), "no blocks");
    for pair in blocks.windows(2) {
        let (prev, next) = (&pair[0], &pair[1]);
        eyre::ensure!(
            next.number() == prev.number() + 1,
            "blocks {} and {} are not consecutive",
            prev.number(),
            next.number()
        );
        eyre::ensure!(
            next.parent_hash() == prev.hash(),
            "block {} has parent {} but block {} hashes to {}",
            next.number(),
            next.parent_hash(),
            prev.number(),
            prev.hash()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::types::EvmBlock;
    use alloy_primitives::{B256, b256};
    use std::path::PathBuf;

    /// Each embedded range is complete, chains by parent hash, and links to the S3 blocks
    /// around it (hashes of the last block before and the parent hash of the first block after).
    #[test]
    fn embedded_testnet_gaps_chain() {
        let blocks = testnet_gap_blocks(TESTNET_CHAIN_ID);
        for (first, last, before, after_parent) in [
            (
                69_038_325u64,
                69_071_492u64,
                b256!("718af98a59e22cfbaa9fd6ccd124f8fc59d52947eca59ce34f54032ae4ed9b25"),
                b256!("3051f88ba9a3c9960b10aa5a133b8d50f26ae230a94b29751261e0b471a41f8b"),
            ),
            (
                70_809_157,
                70_809_160,
                b256!("eb3fb645009695a73271a8218b563a48f818b068d6029d90c79218371d6ac006"),
                b256!("2633b3a3059a4389a1d4219b4834eb3c7c1328d86fdd2c383d27634d196a47da"),
            ),
        ] {
            let mut parent = before;
            for n in first..=last {
                let b = blocks.get(&n).unwrap_or_else(|| panic!("missing block {n}"));
                assert_eq!(b.parent_hash(), parent, "block {n} parent");
                parent = b.hash();
            }
            assert_eq!(parent, after_parent, "range {first}..={last} end");
        }
        assert!(testnet_gap_blocks(1).is_empty());
    }

    fn write_json(dir: &tempfile::TempDir, name: &str, blocks: &[BlockAndReceipts]) -> PathBuf {
        let path = dir.path().join(name);
        std::fs::write(&path, serde_json::to_vec(blocks).unwrap()).unwrap();
        path
    }

    fn write_lz4(dir: &tempfile::TempDir, name: &str, blocks: &[BlockAndReceipts]) -> PathBuf {
        let mut encoder = lz4_flex::frame::FrameEncoder::new(Vec::new());
        serde_json::to_writer(&mut encoder, blocks).unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, encoder.finish().unwrap()).unwrap();
        path
    }

    fn embedded_range(first: u64, last: u64) -> Vec<BlockAndReceipts> {
        let blocks = testnet_gap_blocks(TESTNET_CHAIN_ID);
        (first..=last).map(|n| blocks[&n].clone()).collect()
    }

    /// Plain and lz4 JSON both load, and the blocks come back sorted by number.
    #[test]
    fn gap_file_loads_plain_and_lz4_json() {
        let dir = tempfile::tempdir().unwrap();
        let blocks = embedded_range(70_809_157, 70_809_160);
        let mut shuffled = blocks.clone();
        shuffled.reverse();
        assert_eq!(load_gap_blocks(&write_json(&dir, "plain", &shuffled)).unwrap(), blocks);
        assert_eq!(load_gap_blocks(&write_lz4(&dir, "lz4", &shuffled)).unwrap(), blocks);
    }

    /// Files may overlap with identical blocks, but not with different ones at a height.
    #[test]
    fn gap_files_must_agree_where_they_overlap() {
        let dir = tempfile::tempdir().unwrap();
        let blocks = embedded_range(70_809_157, 70_809_160);
        let first = write_lz4(&dir, "first", &blocks[..3]);
        let overlapping = write_lz4(&dir, "overlapping", &blocks[2..]);
        assert_eq!(load_gap_files(&[first, overlapping.clone()]).unwrap().len(), 4);

        let mut conflicting = blocks[3].clone();
        let EvmBlock::Reth115(block) = &mut conflicting.block;
        block.header.hash = B256::ZERO;
        let conflicting = write_lz4(&dir, "conflicting", &[conflicting]);
        let err = format!("{:#}", load_gap_files(&[overlapping, conflicting]).unwrap_err());
        assert!(err.contains("an earlier file has"), "{err}");
    }

    /// A file whose blocks skip a height or break the parent-hash chain is rejected.
    #[test]
    fn gap_file_must_be_one_linked_range() {
        let dir = tempfile::tempdir().unwrap();
        let blocks = embedded_range(70_809_157, 70_809_160);

        let skipping = [blocks[0].clone(), blocks[2].clone()];
        let err =
            format!("{:#}", load_gap_blocks(&write_lz4(&dir, "skipping", &skipping)).unwrap_err());
        assert!(err.contains("not consecutive"), "{err}");

        let mut unlinked = blocks.clone();
        let EvmBlock::Reth115(block) = &mut unlinked[2].block;
        block.header.header.parent_hash = B256::ZERO;
        let err =
            format!("{:#}", load_gap_blocks(&write_lz4(&dir, "unlinked", &unlinked)).unwrap_err());
        assert!(err.contains("has parent"), "{err}");

        let path = write_json(&dir, "empty", &[]);
        assert!(load_gap_blocks(&path).is_err());
    }
}
