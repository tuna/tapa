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

// Can this definition use the exact mover splices of the owning TU?
bool CanShareAieMovers(const clang::FunctionDecl* def, const TaskModel& task);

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
