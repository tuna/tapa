//! Port metadata embedded in HLS and SLASH ZIPs for `frt-cosim`.

use crate::error::Result;
use tapa_ir::{Graph, Port, Target, WorkState};
use tapa_protocol::{AXI_ADDR_WIDTH, COSIM_STREAM_DEPTH};

fn top_ports(graph: &mut Graph) -> &mut [Port] {
    graph
        .tasks
        .get_mut(&graph.top)
        .map_or(&mut [], |t| &mut t.ports)
}

/// Fill only missing metadata on the archive's top ports.
#[must_use]
pub fn stamp_cosim_port_metadata(mut state: WorkState) -> WorkState {
    for port in top_ports(&mut state.graph) {
        if port.cat.is_stream() {
            port.stream_depth.get_or_insert(COSIM_STREAM_DEPTH);
        } else if port.cat.is_mmap_like() {
            port.mmap_addr_width.get_or_insert(AXI_ADDR_WIDTH);
        }
    }
    state
}

/// All candidates share one SLASH snapshot. Keep only the two metadata
/// fields to restore for the published work checkpoint.
pub fn with_package_state<T>(
    mut state: WorkState,
    implement: bool,
    run: impl FnOnce(&WorkState) -> Result<T>,
) -> Result<(WorkState, T)> {
    let mut prior = Vec::new();
    if implement && state.graph.target == Target::XilinxSlash {
        let ports = top_ports(&mut state.graph);
        prior.extend(ports.iter().map(|p| (p.stream_depth, p.mmap_addr_width)));
        state = stamp_cosim_port_metadata(state);
    }
    let result = run(&state)?;
    for (fields, p) in prior.into_iter().zip(top_ports(&mut state.graph)) {
        (p.stream_depth, p.mmap_addr_width) = fields;
    }
    Ok((state, result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{port, state_with_top, task};
    use tapa_ir::{ArgCategory, Port, Target, TaskLevel};

    fn state_with_ports(ports: Vec<Port>) -> WorkState {
        let mut top = task("Top");
        top.ports = ports;
        top.level = TaskLevel::Upper;
        state_with_top(Target::XilinxHls, top)
    }

    fn stamped_ports(state: &WorkState) -> &[Port] {
        &state.graph.tasks["Top"].ports
    }

    #[test]
    fn stamp_fills_stream_depth_and_mmap_addr_width_where_applicable() {
        let mut state = state_with_ports(vec![
            port("gmem", ArgCategory::Mmap, "int", 32),
            port("amap", ArgCategory::AsyncMmap, "int", 32),
            port("si", ArgCategory::Istream, "int", 32),
            port("so", ArgCategory::Ostreams, "int", 32),
            port("n", ArgCategory::Scalar, "int", 32),
        ]);
        let mut child = task("Child");
        child.ports = stamped_ports(&state).to_vec();
        state.graph.tasks.insert("Child".to_owned(), child);
        let stamped = stamp_cosim_port_metadata(state);
        let ports = stamped_ports(&stamped);
        assert_eq!(ports[0].mmap_addr_width, Some(64), "mmap stamped");
        assert_eq!(ports[1].mmap_addr_width, Some(64), "async_mmap stamped");
        assert_eq!(ports[2].stream_depth, Some(16), "istream stamped");
        assert_eq!(ports[3].stream_depth, Some(16), "ostreams stamped");
        assert_eq!(
            (ports[4].stream_depth, ports[4].mmap_addr_width),
            (None, None),
            "scalar carries neither field",
        );
        for port in ports {
            if port.cat.is_stream() {
                assert_eq!(
                    port.mmap_addr_width, None,
                    "stream ports never grow an addr width: {}",
                    port.name,
                );
            }
        }
        let child = &stamped.graph.tasks["Child"].ports;
        assert_eq!(child[0].mmap_addr_width, None);
        assert_eq!(child[2].stream_depth, None);
    }

    #[test]
    fn stamp_preserves_values_a_producer_already_set() {
        let mut s = port("si", ArgCategory::Istream, "int", 32);
        s.stream_depth = Some(8);
        let stamped = stamp_cosim_port_metadata(state_with_ports(vec![s]));
        assert_eq!(
            stamped_ports(&stamped)[0].stream_depth,
            Some(8),
            "an explicit producer value wins over the documented default",
        );
    }

    #[test]
    fn stamp_tolerates_a_missing_top_task() {
        let mut state = state_with_ports(vec![port("gmem", ArgCategory::Mmap, "int", 32)]);
        state.graph.top = "Gone".to_owned();
        let stamped = stamp_cosim_port_metadata(state);
        assert_eq!(stamped.graph.top, "Gone", "stamping is a no-op");
    }
}
