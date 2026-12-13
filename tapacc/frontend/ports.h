#ifndef TAPA_FRONTEND_PORTS_H_
#define TAPA_FRONTEND_PORTS_H_

#include <vector>

#include "clang/AST/Decl.h"

#include "program.h"

namespace tapa::cc {

// Capture parameter names, categories and stream layouts before merging TUs.
std::vector<Port> IndexPorts(const clang::FunctionDecl* def);

// Complete the same ports at the owning definition after merging annotations.
void CompletePorts(const clang::FunctionDecl* def, TaskModel& task);

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_PORTS_H_
