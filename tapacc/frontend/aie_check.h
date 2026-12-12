#ifndef TAPA_FRONTEND_AIE_CHECK_H_
#define TAPA_FRONTEND_AIE_CHECK_H_

#include <map>

#include "program.h"

namespace tapa::cc {

// The directions a body uses of its async_mmap parameter: reads when it
// names `read_addr` or `read_data`, writes when it names `write_addr`,
// `write_data` or `write_resp`, and responses when it names `write_resp`;
// all of them when it hands the parameter on whole (to a helper, say),
// since the members are then out of sight.
struct MemoryUse {
  bool reads = false;
  bool writes = false;
  bool responses = false;
};

// Check AI Engine port and operation restrictions. For a leaf, one walk
// of the kernel and its callees also sizes the stack and records the
// memory directions used at each async_mmap parameter position.
std::map<unsigned, MemoryUse> AnalyzeAieTask(TaskModel& task);

// Follow close and try_close to the corresponding leaf output lanes.
// A dynamic subscript can close any lane in its array.
void RecordClosedPorts(TaskModel& task);

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_AIE_CHECK_H_
