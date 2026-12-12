#ifndef TAPA_FRONTEND_AIE_CHECK_H_
#define TAPA_FRONTEND_AIE_CHECK_H_

#include <map>
#include <set>
#include <string>

#include "clang/AST/Decl.h"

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

// The stream ports a leaf body closes (`close()` / `try_close()`).
std::set<std::string> ClosedPorts(const clang::FunctionDecl* def);

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_AIE_CHECK_H_
