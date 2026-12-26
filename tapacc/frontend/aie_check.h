#ifndef TAPA_FRONTEND_AIE_CHECK_H_
#define TAPA_FRONTEND_AIE_CHECK_H_

#include <deque>
#include <map>
#include <set>
#include <string>
#include <utility>
#include <vector>

#include "program_builder.h"

namespace tapa::cc {

// Can this definition use the exact mover splices of the owning TU?
bool CanShareAieMovers(const clang::FunctionDecl* def, const TaskModel& task);

// Follow closes to PL leaf outputs, including calls whose definitions
// live in other translation units. No AST pointers survive Collect.
class ProgramBuilder::StreamCloses {
 public:
  void Collect(const TuIndex& tu);
  void Resolve();
  bool Closed(const Endpoint& producer) const;

 private:
  struct Parameters;
  // A formal uses the same position and optional lane as a task endpoint.
  using Selection = std::pair<Parameters*, PortIndex>;
  struct Parameters {
    std::vector<std::vector<Selection>> callers;
    std::set<PortIndex> closed;
  };
  std::map<std::string, Parameters> symbols_;
  std::deque<Parameters> locals_;
  std::map<const TaskModel*, Parameters*> leaves_;
  std::vector<Selection> pending_;
};

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_AIE_CHECK_H_
