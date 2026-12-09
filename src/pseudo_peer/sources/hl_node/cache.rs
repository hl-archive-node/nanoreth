use super::{scan::ScanResult, time_utils::TimeUtils};
use crate::node::types::{BlockAndReceipts, EvmBlock};
use rangemap::RangeInclusiveMap;
use reth_network::cache::LruMap;
use std::path::{Path, PathBuf};
use tracing::{info, warn};

/// Where ingest was when a file read made on demand started; see `load_file_read`.
#[derive(Debug, Clone, Copy)]
pub struct FileReadStart {
    ingest_next_height: u64,
    older_than_ingests: bool,
}

#[derive(Debug)]
pub struct LocalBlocksCache {
    cache: LruMap<u64, BlockAndReceipts>,
    cache_size: u32,
    ranges: RangeInclusiveMap<u64, PathBuf>,
    /// The hourly file ingest is reading, once it has one.
    ingest_file: Option<PathBuf>,
    /// The first height ingest has yet to read. It caches each height once, at or above this.
    ingest_next_height: u64,
}

impl LocalBlocksCache {
    pub fn new(cache_size: u32) -> Self {
        Self {
            cache: LruMap::new(cache_size),
            cache_size,
            ranges: RangeInclusiveMap::new(),
            ingest_file: None,
            // No ingest yet.
            ingest_next_height: u64::MAX,
        }
    }

    pub fn load_scan_result(&mut self, scan_result: ScanResult) {
        for blk in scan_result.new_blocks {
            self.insert_block(blk);
        }
        self.load_ranges(scan_result.path, scan_result.new_block_ranges);
    }

    /// Notes where ingest is as a read of `path` made on demand, without the cache lock, starts.
    pub fn start_file_read(&self, path: &Path) -> FileReadStart {
        let older_than_ingests = self.ingest_file.as_deref().is_some_and(|ingest_file| {
            matches!(
                (TimeUtils::datetime_from_path(path), TimeUtils::datetime_from_path(ingest_file)),
                (Some(file), Some(ingest)) if file < ingest
            )
        });
        FileReadStart { ingest_next_height: self.ingest_next_height, older_than_ingests }
    }

    /// Loads an hourly file read on demand so that `height` and the blocks after it, up to the
    /// cache size, are the last ones inserted and so stay cached. Returns the height below
    /// which the read was loaded.
    ///
    /// A file can hold more blocks than the cache (hl-node writes a catch-up file after a
    /// stall). Loading it in file order would evict its first blocks again, while the range index
    /// still points at the file, so `height` could never be served from it.
    ///
    /// Ingest caches each height once, at or above its next one, so below the next height it
    /// had when the read started, the read is at least as new as what is cached. At or above
    /// it, ingest may have read past where the read ended and cached a newer block (a
    /// replacement hl-node appended meanwhile), so those heights are left to it, unless it
    /// cached nothing meanwhile, or the file is older than ingest's, which it never reads
    /// again. Nor is a height loaded that is now indexed to another file (hl-node replaced it
    /// in a later one). The range index is ingest's, but for loaded heights it has no file for:
    /// those were written to this file after ingest left it. A height left to ingest is not
    /// indexed either: a lookup of it would read the whole file again, not wait for ingest.
    pub fn load_file_read(
        &mut self,
        scan_result: ScanResult,
        height: u64,
        start: FileReadStart,
    ) -> u64 {
        let ingest_idle = self.ingest_next_height == start.ingest_next_height;
        let below = if ingest_idle || start.older_than_ingests {
            u64::MAX
        } else {
            start.ingest_next_height
        };
        let window = height..height.saturating_add(u64::from(self.cache_size));
        let (window_blocks, rest): (Vec<_>, Vec<_>) =
            scan_result.new_blocks.into_iter().partition(|blk| window.contains(&block_number(blk)));
        for blk in rest.into_iter().chain(window_blocks) {
            let number = block_number(&blk);
            match self.ranges.get(&number) {
                Some(path) if *path != scan_result.path => continue,
                Some(_) => {}
                // Written to the file after ingest left it.
                None if number < below => {
                    self.ranges.insert(number..=number, scan_result.path.clone())
                }
                None => {}
            }
            if number < below {
                self.insert_block(blk);
            }
        }
        below
    }

    /// Records where ingest is: the file it reads, once it has one, and the first height it has
    /// yet to read.
    pub fn set_ingest(&mut self, file: Option<PathBuf>, next_height: u64) {
        self.ingest_file = file;
        self.ingest_next_height = next_height;
    }

    fn insert_block(&mut self, blk: BlockAndReceipts) {
        self.cache.insert(block_number(&blk), blk);
    }

    fn load_ranges(&mut self, path: PathBuf, ranges: Vec<std::ops::RangeInclusive<u64>>) {
        for range in ranges {
            self.ranges.insert(range, path.clone());
        }
    }

    pub fn get_block(&mut self, height: u64) -> Option<BlockAndReceipts> {
        self.cache.get(&height).cloned()
    }

    pub fn remove_block(&mut self, height: u64) {
        self.cache.remove(&height);
    }

    pub fn get_path_for_height(&self, height: u64) -> Option<PathBuf> {
        self.ranges.get(&height).cloned()
    }

    /// Highest height hl-node has written, as far as ingest has read.
    pub fn latest_height(&self) -> Option<u64> {
        self.ranges.last_range_value().map(|(range, _)| *range.end())
    }

    pub fn log_range_summary(&self, root: &Path) {
        if self.ranges.is_empty() {
            warn!("No ranges found in {:?}", root);
        } else {
            let (min, max) =
                (self.ranges.first_range_value().unwrap(), self.ranges.last_range_value().unwrap());
            info!(
                "Populated {} ranges (min: {}, max: {})",
                self.ranges.len(),
                min.0.start(),
                max.0.end()
            );
        }
    }
}

fn block_number(blk: &BlockAndReceipts) -> u64 {
    let EvmBlock::Reth115(b) = &blk.block;
    b.header.header.number
}

#[cfg(test)]
mod tests {
    use super::super::scan::ScanResult;
    use super::*;
    use crate::pseudo_peer::sources::test_utils;

    #[test]
    fn invalidation_allows_replacement_at_same_height() {
        let old = test_utils::block(42, 1);
        let new = test_utils::block(42, 2);
        let result = |block| ScanResult {
            path: "/tmp/hour".into(),
            next_expected_height: 43,
            new_blocks: vec![block],
            new_block_ranges: std::iter::once(42..=42).collect(),
        };
        let mut cache = LocalBlocksCache::new(4);

        cache.load_scan_result(result(old.clone()));
        cache.remove_block(42);
        cache.load_scan_result(result(new.clone()));

        let refreshed = cache.get_block(42).unwrap();
        assert_eq!(refreshed.hash(), new.hash());
        assert_eq!(refreshed.highest_precompile_address, new.highest_precompile_address);
        assert_ne!(refreshed.highest_precompile_address, old.highest_precompile_address);
    }

    fn file_scan(heights: std::ops::Range<u64>) -> ScanResult {
        ScanResult {
            path: "/tmp/hour".into(),
            next_expected_height: heights.end,
            new_blocks: heights.clone().map(|h| test_utils::block(h, 1)).collect(),
            new_block_ranges: std::iter::once(heights.start..=heights.end - 1).collect(),
        }
    }

    #[test]
    fn file_larger_than_cache_loses_its_head_in_file_order() {
        let mut cache = LocalBlocksCache::new(4);
        cache.load_scan_result(file_scan(100..106));

        assert!(cache.get_path_for_height(100).is_some());
        assert!(cache.get_block(100).is_none());
        assert!(cache.get_block(105).is_some());
    }

    #[test]
    fn file_read_for_height_keeps_the_requested_window() {
        let mut cache = LocalBlocksCache::new(4);
        cache.load_scan_result(file_scan(100..106));
        assert!(cache.get_block(100).is_none());

        let start = cache.start_file_read(Path::new("/tmp/hour"));
        cache.load_file_read(file_scan(100..106), 100, start);
        for height in 100..104 {
            assert!(cache.get_block(height).is_some(), "height {height} should be cached");
        }
        assert!(cache.get_block(104).is_none());
        assert!(cache.get_block(105).is_none());

        // The rest of the file can be loaded the same way.
        cache.load_file_read(file_scan(100..106), 104, start);
        assert!(cache.get_block(104).is_some());
        assert!(cache.get_block(105).is_some());
    }

    fn replacement(height: u64) -> ScanResult {
        ScanResult {
            path: "/tmp/hour".into(),
            next_expected_height: height + 1,
            new_blocks: vec![test_utils::block(height, 2)],
            new_block_ranges: std::iter::once(height..=height).collect(),
        }
    }

    #[test]
    fn file_read_leaves_the_heights_ingest_reached_while_it_ran() {
        let mut cache = LocalBlocksCache::new(8);
        cache.load_scan_result(ScanResult { new_blocks: Vec::new(), ..file_scan(99..101) });
        cache.set_ingest(Some("/tmp/hour".into()), 100);

        let start = cache.start_file_read(Path::new("/tmp/hour"));
        let read = file_scan(99..102);
        // While the file is read, ingest reads on and caches the replacement hl-node appended
        // for 100 meanwhile. It has yet to reach 101.
        cache.load_scan_result(replacement(100));
        cache.set_ingest(Some("/tmp/hour".into()), 101);

        assert_eq!(cache.load_file_read(read, 99, start), 100);

        assert!(cache.get_block(99).is_some());
        assert_eq!(cache.get_block(100).unwrap().hash(), test_utils::block(100, 2).hash());
        // Neither cached nor indexed: a lookup of it waits for ingest.
        assert!(cache.get_block(101).is_none());
        assert_eq!(cache.get_path_for_height(101), None);
    }

    #[test]
    fn file_read_is_loaded_whole_when_ingest_cached_nothing_of_it_meanwhile() {
        // Ingest is idle.
        let mut cache = LocalBlocksCache::new(8);
        cache.load_scan_result(ScanResult { new_blocks: Vec::new(), ..file_scan(99..102) });
        cache.set_ingest(Some("/tmp/hour".into()), 100);
        let start = cache.start_file_read(Path::new("/tmp/hour"));
        assert_eq!(cache.load_file_read(file_scan(99..102), 99, start), u64::MAX);
        assert!(cache.get_block(101).is_some());

        // Ingest reads on, but in a later file.
        let older =
            |heights| ScanResult { path: "/tmp/hourly/20250101/3".into(), ..file_scan(heights) };
        let mut cache = LocalBlocksCache::new(8);
        cache.load_scan_result(ScanResult { new_blocks: Vec::new(), ..older(100..103) });
        cache.set_ingest(Some("/tmp/hourly/20250101/4".into()), 100);
        let start = cache.start_file_read(Path::new("/tmp/hourly/20250101/3"));
        cache.set_ingest(Some("/tmp/hourly/20250101/4".into()), 201);
        assert_eq!(cache.load_file_read(older(100..103), 100, start), u64::MAX);
        assert!(cache.get_block(102).is_some());
    }

    #[test]
    fn file_read_follows_the_index_and_adds_heights_it_lacks() {
        let mut cache = LocalBlocksCache::new(8);
        cache.load_scan_result(ScanResult { new_blocks: Vec::new(), ..file_scan(100..103) });
        // hl-node replaced 101 in a later file.
        cache.load_scan_result(ScanResult {
            path: "/tmp/later-hour".into(),
            next_expected_height: 102,
            new_blocks: Vec::new(),
            new_block_ranges: std::iter::once(101..=101).collect(),
        });

        let start = cache.start_file_read(Path::new("/tmp/hour"));
        cache.load_file_read(file_scan(100..104), 100, start);

        assert!(cache.get_block(100).is_some());
        assert!(cache.get_block(101).is_none());
        // Written to the file after ingest left it.
        assert_eq!(cache.get_path_for_height(103), Some(PathBuf::from("/tmp/hour")));
        assert!(cache.get_block(103).is_some());
    }
}
