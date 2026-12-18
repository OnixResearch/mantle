#![forbid(unsafe_code)]
//! Mantle DICE: a Buck2-style incremental computation engine (versioned epochs,
//! early cutoff, cycle detection, singleflight) plus zero-IFD monadic dynamic
//! outputs (`dynamic_action`) built on top of it.

pub mod dynamic;
pub mod engine;
pub mod file_tracker;

pub use dynamic::{
    DepfileExpander, DynamicActionPlan, DynamicExpander, DynamicSubAction, DynamicSubgraph, JsonManifestExpander,
    dynamic_node_key, evaluate_dynamic_action,
};
pub use engine::{
    CommitReport, DICE_NODE_SCHEMA, DiceCtx, DiceEngine, DiceError, DiceKey, DiceMeshReceipt, DiceStats, NodeSnapshot,
    hash_bytes,
};
pub use file_tracker::FileTracker;
