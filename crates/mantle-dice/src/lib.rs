#![forbid(unsafe_code)]
//! Mantle DICE: a Buck2-style incremental computation engine (versioned epochs,
//! early cutoff, cycle detection, singleflight), bounded parallel batch
//! evaluation, shared BLAKE3 file-digest caching, persistent disk-backed
//! dependency-graph caching, and zero-IFD monadic dynamic outputs
//! (`dynamic_action`).

pub mod dynamic;
pub mod engine;
pub mod file_tracker;
pub mod persistent_cache;

pub use dynamic::DepfileExpander;
pub use dynamic::DynamicActionPlan;
pub use dynamic::DynamicExpander;
pub use dynamic::DynamicSubAction;
pub use dynamic::DynamicSubgraph;
pub use dynamic::JsonManifestExpander;
pub use dynamic::dynamic_node_key;
pub use dynamic::evaluate_dynamic_action;
pub use engine::CommitReport;
pub use engine::DICE_NODE_SCHEMA;
pub use engine::DiceCtx;
pub use engine::DiceEngine;
pub use engine::DiceError;
pub use engine::DiceKey;
pub use engine::DiceMeshReceipt;
pub use engine::DiceStats;
pub use engine::MAX_PARALLEL_BATCH_CONCURRENCY;
pub use engine::NodeSnapshot;
pub use engine::hash_bytes;
pub use file_tracker::DEFAULT_MAX_SHARED_DIGEST_BYTES;
pub use file_tracker::DEFAULT_MAX_SHARED_DIGEST_FILES;
pub use file_tracker::DEFAULT_MAX_TRACKED_FILE_BYTES;
pub use file_tracker::FileDigestRecord;
pub use file_tracker::FileTracker;
pub use file_tracker::FileTrackerConfig;
pub use file_tracker::SharedFileDigestCache;
pub use file_tracker::SharedFileDigestStats;
pub use persistent_cache::DEFAULT_MAX_DEP_FILE_BYTES;
pub use persistent_cache::DEFAULT_MAX_DEP_FILES;
pub use persistent_cache::DEFAULT_MAX_DEP_TOTAL_BYTES;
pub use persistent_cache::DEFAULT_MAX_DISK_ENTRIES;
pub use persistent_cache::DEFAULT_MAX_DISK_ENTRY_BYTES;
pub use persistent_cache::DEFAULT_MAX_DISK_TOTAL_BYTES;
pub use persistent_cache::DEP_GRAPH_CACHE_SCHEMA_V1;
pub use persistent_cache::DepGraphCacheConfig;
pub use persistent_cache::DepGraphCacheStats;
pub use persistent_cache::DepGraphLookup;
pub use persistent_cache::PersistentDepGraphCache;
pub use persistent_cache::VerifiedDepGraphHit;
