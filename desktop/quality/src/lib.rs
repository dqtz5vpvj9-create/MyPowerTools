//! Production quality gate, release auditor, process-tree measurement engine,
//! A/B performance comparison harness, and navigation/soak analyzers for
//! the MyPowerTools Rust desktop workspace (`desktop/`).

pub mod audit;
pub mod budget;
pub mod cli;
pub mod compare;
pub mod gate;
pub mod hooks;
pub mod json;
pub mod model;
pub mod process_tree;
pub mod sampler;
pub mod sha256;
pub mod time_util;
pub mod workspace;
