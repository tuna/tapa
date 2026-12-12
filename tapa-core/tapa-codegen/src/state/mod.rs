//! Enriched topology, attached RTL and memory connection plans.

mod mmap;
pub mod rtl_state;

pub type ModuleTable = std::collections::BTreeMap<String, tapa_rtl::mutation::MutableModule>;
