#include <cstdint>
#include <cstdlib>
#include <string>

#include <gflags/gflags.h>

// C++ owns every user-facing FRT flag. Rust never defines a flag; it only
// consumes the `FRT_*` environment variables that `ForwardFlagsToEnv` sets.
DEFINE_bool(xsim_start_gui, false,
            "open the Vivado GUI for interactive xsim debugging");
DEFINE_bool(xsim_save_waveform, false,
            "save xsim waveform output in the work directory");
DEFINE_string(cosim_work_dir, "",
              "if not empty, keep cosim artifacts in the specified directory");
DEFINE_bool(cosim_work_dir_parallel, false,
            "create a unique work directory per concurrent cosim instance");
DEFINE_uint64(cosim_timeout_seconds, 0,
              "stop fast cosim after this many wall-clock seconds; 0 disables "
              "the timeout");
DEFINE_string(xsim_part_num, "",
              "if not empty, override the FPGA part number for xsim");
DEFINE_string(cosim_simulator, "",
              "simulator backend to use: 'xsim' (default) or 'verilator'");
DEFINE_bool(cosim_setup_only, false,
            "generate the cosim work directory but do not run the simulator");
DEFINE_bool(cosim_resume_from_post_sim, false,
            "skip re-running the simulator and execute only post-sim checks");
DEFINE_string(xocl_bdf, "",
              "if not empty, use the specified PCIe Bus:Device:Function for "
              "XRT device selection");
DEFINE_string(vrt_bdf, "", "V80 board BDF for VRT execution");

namespace tapa::internal::frt {
namespace {

// Default flags leave the user's environment intact. Nonzero numbers,
// including true (1), are forwarded in decimal.
void SetEnvIf(const char* name, const std::string& value) {
  if (!value.empty()) setenv(name, value.c_str(), 1);
}
void SetEnvIf(const char* name, uint64_t value) {
  if (value) setenv(name, std::to_string(value).c_str(), 1);
}

}  // namespace

// Which backend runs a bitstream is decided once, in Rust
// (`ExecutionMode::of`), from the same path this flag accompanies. Passing
// the simulator name for a hardware bitstream is harmless: it is ignored.
const char* SimulatorFlag() {
  return FLAGS_cosim_simulator.empty() ? nullptr
                                       : FLAGS_cosim_simulator.c_str();
}

// Forwarded unconditionally: each backend reads only its own variables (VRT
// `FRT_VRT_BDF`, XRT `FRT_XOCL_BDF`, cosim the rest), so no forwarding
// decision has to know the execution mode.
void ForwardFlagsToEnv() {
  SetEnvIf("FRT_VRT_BDF", FLAGS_vrt_bdf);
  SetEnvIf("FRT_XOCL_BDF", FLAGS_xocl_bdf);
  SetEnvIf("FRT_XSIM_START_GUI", FLAGS_xsim_start_gui);
  SetEnvIf("FRT_XSIM_SAVE_WAVEFORM", FLAGS_xsim_save_waveform);
  SetEnvIf("FRT_COSIM_WORK_DIR", FLAGS_cosim_work_dir);
  SetEnvIf("FRT_COSIM_WORK_DIR_PARALLEL", FLAGS_cosim_work_dir_parallel);
  SetEnvIf("FRT_COSIM_TIMEOUT_SECONDS", FLAGS_cosim_timeout_seconds);
  SetEnvIf("FRT_XSIM_PART_NUM", FLAGS_xsim_part_num);
  SetEnvIf("FRT_COSIM_SETUP_ONLY", FLAGS_cosim_setup_only);
  SetEnvIf("FRT_COSIM_RESUME_FROM_POST_SIM", FLAGS_cosim_resume_from_post_sim);
}

}  // namespace tapa::internal::frt
