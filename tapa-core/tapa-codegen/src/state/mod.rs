//! Enriched topology, attached RTL and memory connection plans.

mod mmap;
pub mod rtl_state;

/// Candidate floorplans share source headers. Only the active parent
/// needs an editable copy.
pub type ModuleTable = std::collections::BTreeMap<String, std::sync::Arc<tapa_rtl::VerilogModule>>;
