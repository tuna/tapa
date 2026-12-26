use std::sync::Arc;

use frt_cosim::metadata::scalar_words;
use tapa_ir::aie::package::{tile_key, MAX_CONTROL_ADDRESS};

use super::api::{check, Api, Kernel, Owned, VaArg, RUN_COMPLETED, SYNC_TO_DEVICE};
use super::metadata::{AieGraph, AieTile, Scalars};
use crate::error::{FrtError, Result};

const KERNEL_NAME: &str = "tapa_aie_pl_control:{controller_1}";
const CORE_CONTROL: u32 = 0x32000;
const CORE_ENABLE: u32 = 1;
const CORE_DISABLE: u32 = 0;

pub(super) struct PlControl {
    // Drop the run before the kernel and its device.
    run: Owned,
    kernel: Kernel,
}

impl PlControl {
    pub(super) fn open(api: &'static Api, device: &Arc<Owned>, uuid: &[u8; 16]) -> Result<Self> {
        let (kernel, run) = api.kernel_run(device, uuid, KERNEL_NAME, false)?;
        Ok(Self { run, kernel })
    }

    /// `Some(values)` starts the graph, even with no scalar arguments.
    /// `None` disables the cores. A run-forever graph may have stopped
    /// mid-run, so reset its cores, DMA channels and locks on every start.
    /// A terminating graph restarts on enable.
    pub(super) fn execute(&self, graph: &AieGraph, values: Option<&Scalars>) -> Result<()> {
        let reset = values.is_some() && graph.run_forever;
        let commands = program(graph, values)?;
        if commands.is_empty() {
            return Err(FrtError::Xrt("empty AIE PL control command".into()));
        }
        let api = self.kernel.api();
        let group = self
            .kernel
            .group(1, "PL command buffer has no memory bank")?;
        // SAFETY: live device handle.
        let bo = unsafe { (api.bo_alloc)(self.kernel.device().raw(), commands.len(), 0, group) };
        // SAFETY: fresh command buffer, used only during this call.
        let bo = unsafe { Owned::new(bo, api.bo_free, "allocate the AIE PL command buffer") }?;
        // SAFETY: `commands` holds `commands.len()` readable bytes.
        let rc = unsafe { (api.bo_write)(bo.raw(), commands.as_ptr().cast(), commands.len(), 0) };
        check(rc, "write the AIE PL command buffer")?;
        // SAFETY: live BO of `commands.len()` bytes.
        let rc = unsafe { (api.bo_sync)(bo.raw(), SYNC_TO_DEVICE, commands.len(), 0) };
        check(rc, "sync the AIE PL command buffer")?;
        let rc = self.kernel.bind(&self.run, 1, VaArg::Buffer(&bo));
        check(rc, "bind the AIE PL command buffer")?;
        let rc = self.kernel.bind(&self.run, 2, VaArg::U32(u32::from(reset)));
        check(rc, "set the AIE PL control reset")?;
        // SAFETY: live run handle with its argument set.
        let rc = unsafe { (api.run_start)(self.run.raw()) };
        check(rc, "start the AIE PL control kernel")?;
        // SAFETY: live run handle.
        let state = unsafe { (api.run_wait)(self.run.raw()) };
        if state != RUN_COMPLETED {
            return Err(FrtError::Xrt(format!(
                "the AIE PL control run ended in state {state}, not completed"
            )));
        }
        Ok(())
    }
}

/// The controller reaches the kernels' tiles only, each through its own
/// packet controller; every runtime parameter and iteration count must lie
/// there, as the graph keeps them (each kernel's stack, and the iteration
/// count beside it, is pinned to the kernel's tile).
fn validate(graph: &AieGraph) -> Result<()> {
    let mut cores = graph.cores.clone();
    cores.sort_unstable();
    if cores.is_empty() {
        return Err(FrtError::Xrt("AIE graph has no kernel tile".into()));
    }
    let unreachable = |what: &str, tile: AieTile| {
        FrtError::Xrt(format!(
            "AIE PL control reaches only the kernels' tiles, not {what} in tile ({}, {})",
            tile.column, tile.row
        ))
    };
    for rtp in &graph.rtps {
        if rtp.ping_address != rtp.pong_address {
            return Err(FrtError::Xrt(format!(
                "AIE PL control requires single-buffered RTP `{}`",
                rtp.alias
            )));
        }
        if cores.binary_search(&rtp.tile).is_err() {
            return Err(unreachable(&format!("RTP `{}`", rtp.alias), rtp.tile));
        }
    }
    for (tile, _) in &graph.iterations {
        if cores.binary_search(tile).is_err() {
            return Err(unreachable("an iteration count", *tile));
        }
    }
    Ok(())
}

/// The word count, then each tile key, tile-local address and value.
/// Start programs set each parameter and iteration count before enabling
/// every core. Stop programs only disable the cores.
fn program(graph: &AieGraph, values: Option<&Scalars>) -> Result<Vec<u8>> {
    let cores = &graph.cores;
    let mut setup = Vec::new();
    let (iterations, control) = if let Some(values) = values {
        validate(graph)?;
        setup.reserve(graph.rtps.len());
        for rtp in &graph.rtps {
            let value = rtp.scalar_value(values)?;
            for (offset, word) in (0..).step_by(4).zip(scalar_words(value)) {
                let address = rtp.ping_address.checked_add(offset).ok_or_else(|| {
                    FrtError::Xrt(format!("RTP address overflows for `{}`", rtp.alias))
                })?;
                setup.push((rtp.tile, address, word));
            }
        }
        (graph.iterations.as_slice(), CORE_ENABLE)
    } else {
        (&[][..], CORE_DISABLE)
    };
    let words = (setup.len() + iterations.len() + cores.len())
        .checked_mul(3)
        .and_then(|words| u32::try_from(words).ok())
        .ok_or_else(|| FrtError::Xrt("AIE PL control program is too large".into()))?;
    let mut out = Vec::with_capacity((words as usize + 1) * 4);
    out.extend_from_slice(&words.to_le_bytes());
    let count = if graph.run_forever { u32::MAX } else { 1 };
    let iterations = iterations.iter().map(|&(tile, addr)| (tile, addr, count));
    let controls = cores.iter().map(|&tile| (tile, CORE_CONTROL, control));
    for (tile, address, value) in setup.into_iter().chain(iterations).chain(controls) {
        let key = tile_key(tile).map_err(|err| FrtError::Xrt(err.0))?;
        if address > MAX_CONTROL_ADDRESS {
            return Err(FrtError::Xrt(format!(
                "AIE PL control address {address:#x} exceeds 18 bits"
            )));
        }
        for word in [key, address, value] {
            out.extend_from_slice(&word.to_le_bytes());
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xrt::metadata::AieRtp;

    const T0: AieTile = AieTile { column: 24, row: 0 };
    const T1: AieTile = AieTile { column: 25, row: 0 };
    const K0: u32 = 0x18_0000;
    const K1: u32 = 0x19_0000;

    /// Two kernels on T0 and T1; T0's holds the runtime parameter and the
    /// iteration count.
    fn graph(run_forever: bool) -> AieGraph {
        AieGraph {
            run_forever,
            cores: vec![T0, T1],
            iterations: vec![(T0, 0x2004)],
            rtps: vec![AieRtp {
                alias: "g.n".into(),
                arg: 3,
                bytes: 4,
                tile: T0,
                ping_address: 0x1fe0,
                pong_address: 0x1fe0,
            }],
            drains: Vec::new(),
        }
    }

    fn bindings(raw: &[u8]) -> Scalars {
        Scalars::from([(3, frt_cosim::metadata::scalar_word(raw))])
    }

    #[track_caller]
    fn assert_program(actual: &[u8], count: u32, writes: &[[u32; 3]]) {
        let words = std::iter::once(count).chain(writes.as_flattened().iter().copied());
        assert_eq!(actual, words.flat_map(u32::to_le_bytes).collect::<Vec<_>>());
    }

    #[test]
    fn start_and_stop_have_exact_programs() {
        for (graph, raw, value, iterations) in [
            (graph(true), &[64, 0, 0, 0][..], 64, u32::MAX),
            (graph(false), &[7], 7, 1),
        ] {
            let start = program(&graph, Some(&bindings(raw))).expect("encode start");
            assert_program(
                &start,
                12,
                &[
                    [K0, 0x1fe0, value],
                    [K0, 0x2004, iterations],
                    [K0, CORE_CONTROL, CORE_ENABLE],
                    [K1, CORE_CONTROL, CORE_ENABLE],
                ],
            );
            let stop = program(&graph, None).expect("encode stop");
            assert_program(
                &stop,
                6,
                &[
                    [K0, CORE_CONTROL, CORE_DISABLE],
                    [K1, CORE_CONTROL, CORE_DISABLE],
                ],
            );
        }
    }

    #[test]
    fn wide_rtp_values_use_consecutive_words() {
        let mut graph = graph(false);
        graph.rtps[0].bytes = 8;
        graph.cores.pop();
        let start = program(&graph, Some(&bindings(&[1, 2]))).expect("encode wide RTP");
        assert_program(
            &start,
            12,
            &[
                [K0, 0x1fe0, 0x0201],
                [K0, 0x1fe4, 0],
                [K0, 0x2004, 1],
                [K0, CORE_CONTROL, CORE_ENABLE],
            ],
        );
    }

    #[test]
    fn each_iteration_count_goes_to_its_own_tile() {
        let mut graph = graph(false);
        graph.iterations.push((T1, 0x2004));
        let start = program(&graph, Some(&bindings(&[64]))).expect("encode multi-kernel start");
        // The same address on two tiles is two writes.
        assert_program(
            &start,
            15,
            &[
                [K0, 0x1fe0, 64],
                [K0, 0x2004, 1],
                [K1, 0x2004, 1],
                [K0, CORE_CONTROL, CORE_ENABLE],
                [K1, CORE_CONTROL, CORE_ENABLE],
            ],
        );
    }

    #[test]
    fn oversized_control_words_do_not_alias_another_tile_or_address() {
        let command = |column, row, address| {
            let tile = AieTile { column, row };
            let mut g = graph(false);
            g.cores = vec![tile];
            g.iterations.clear();
            g.rtps[0].tile = tile;
            g.rtps[0].ping_address = address;
            g.rtps[0].pong_address = address;
            program(&g, Some(&bindings(&[7])))
        };
        let last = command(0xffff, 0xffff, 0x3_ffff).expect("all command bits usable");
        assert_program(
            &last,
            6,
            &[
                [u32::MAX, 0x3_ffff, 7],
                [u32::MAX, CORE_CONTROL, CORE_ENABLE],
            ],
        );
        command(0x1_0000, 0, 0).expect_err("column overflows");
        command(0, 0x1_0000, 0).expect_err("row overlaps column");

        let mut graph = graph(false);
        let values = bindings(&[7]);
        graph.rtps[0].ping_address = 0x3_fffc;
        graph.rtps[0].pong_address = 0x3_fffc;
        program(&graph, Some(&values)).expect("last aligned word");
        graph.rtps[0].bytes = 8;
        let err = program(&graph, Some(&values)).expect_err("second word crosses address limit");
        assert!(err.to_string().contains("18 bits"), "{err}");
    }

    #[test]
    fn parameters_outside_the_kernels_tiles_or_double_buffered_are_rejected() {
        let values = Scalars::new();
        let error = |graph: &AieGraph| program(graph, Some(&values)).unwrap_err().to_string();
        let mut double = graph(false);
        double.rtps[0].pong_address = 0x2000;
        assert!(error(&double).contains("single-buffered"));
        let mut far = graph(false);
        far.rtps[0].tile = AieTile { column: 25, row: 1 };
        assert!(
            error(&far).contains("not RTP `g.n` in tile (25, 1)"),
            "{}",
            error(&far)
        );
        let mut far = graph(false);
        far.iterations[0].0 = AieTile { column: 25, row: 1 };
        assert!(error(&far).contains("not an iteration count in tile (25, 1)"));
    }

    #[test]
    fn missing_scalars_are_errors() {
        let error = program(&graph(false), Some(&Scalars::new())).unwrap_err();
        assert!(error.to_string().contains("not a scalar"), "{error}");
    }
}
