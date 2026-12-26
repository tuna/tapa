#ifndef TAPA_FRONTEND_PORTS_H_
#define TAPA_FRONTEND_PORTS_H_

#include <vector>

#include "clang/AST/Decl.h"

#include "program.h"

namespace tapa::cc {

// Width of this parameter at its declaration, zero if not yet known.
uint64_t PortWidth(const clang::ParmVarDecl* param, TapaKind kind);

// Capture parameter names, categories and widths before merging TUs.
std::vector<Port> IndexPorts(const clang::FunctionDecl* def);

// Complete the same ports at the owning definition after merging annotations.
void CompletePorts(const clang::FunctionDecl* def, TaskModel& task);

}  // namespace tapa::cc

#endif  // TAPA_FRONTEND_PORTS_H_
