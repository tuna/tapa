#ifndef TAPA_FRONTEND_AIE_CHECK_H_
#define TAPA_FRONTEND_AIE_CHECK_H_

#include <deque>
#include <map>
#include <optional>
#include <set>
#include <string>
#include <vector>

#include "program.h"

namespace tapa::cc {

// A reference to the whole interface may use every channel in a helper.
struct MemoryUse {
  bool reads = false;
  bool writes = false;
  bool responses = false;
};

// Check AI Engine port and operation restrictions. For a leaf, one walk
// of the kernel and its callees also sizes the stack and records the
// memory directions used at each async_mmap parameter position.
std::map<unsigned, MemoryUse> AnalyzeAieTask(const clang::FunctionDecl* def,
                                             TaskModel& task);

// Follow closes to PL leaf outputs, including calls whose definitions
// live in other translation units. No AST pointers survive Collect.
class StreamCloses {
 public:
  void Collect(clang::ASTContext& ctx, const Program& view,
               const std::map<const clang::FunctionDecl*, TaskModel*>& leaves);
  void Resolve();
  bool Closed(const Endpoint& producer) const;

 private:
  struct Parameter;
  // A missing lane means a single stream or the whole array.
  struct Selection {
    Parameter* param;
    std::optional<uint32_t> lane;
  };
  struct Parameter {
    std::vector<Selection> callers;
    std::set<std::optional<uint32_t>> closed;
  };
  using Parameters = std::map<unsigned, Parameter>;
  std::map<std::string, Parameters> symbols_;
  std::deque<Parameters> locals_;
  std::map<const TaskModel*, Parameters*> leaves_;
  std::vector<Selection> pending_;
};

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_AIE_CHECK_H_
