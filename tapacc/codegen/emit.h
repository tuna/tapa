#ifndef TAPA_CODEGEN_EMIT_H_
#define TAPA_CODEGEN_EMIT_H_

#include <cstdint>
#include <optional>
#include <string>
#include <vector>

#include "clang/AST/Attr.h"
#include "clang/AST/Decl.h"
#include "clang/AST/Stmt.h"
#include "edit_sink.h"
#include "llvm/ADT/StringRef.h"

#include "backend.h"
#include "code_sink.h"
#include "frontend/program.h"

namespace tapa::cc {

// Use one spelling in diagnostics for both forms accepted by Clang.
inline llvm::StringRef TapaAttrName(const clang::Attr& attr) {
  if (!attr.getAttrName()) return {};
  const auto scope = attr.getNormalizedScopeName();
  auto name = attr.getNormalizedAttrName(scope);
  if (scope == "tapa" ||
      (attr.getSyntax() == clang::AttributeCommonInfo::AS_GNU &&
       name.consume_front("tapa_")))
    return name;
  return {};
}

void LowerAieRegion(const clang::Attr& attr, const clang::Stmt& body,
                    PragmaRegion region, EditSink& edits);
void LowerAieVar(const clang::Attr& attr, EditSink& edits);

// A concrete wrapper or mover can appear in its caller's namespace.
std::string ElementTypeAtSite(const PortDecl& port);

// A concrete wrapper and its source function take the same port type.
// Only an AI Engine frame changes the stream's portable spelling.
std::string ParameterType(const PortDecl& port, std::optional<uint32_t> frame);

// Only a task's active AI Engine variant accepts frame buffers. A
// declaration outside its definition guard needs both type spellings.
void RewriteFrameParameters(const TaskDecl& task,
                            const clang::FunctionDecl* decl, EditSink& edits,
                            const std::string& guard = {});

std::string GenerateMover(const TaskModel& mover, bool writes,
                          const PortDecl& site);

// The Vitis signature and dummy writes use the same byte-aligned TDATA.
inline std::string QdmaAxisType(const Port& port) {
  return "qdma_axis<" + std::to_string((port.width + 7) / 8 * 8) + ", 0, 0, 0>";
}

// Emit dummy reads/writes (and peeks) of a stream port so a vendor compiler
// does not optimize the port away. `qdma` selects the Vitis AXI-stream form
// (no peek; a qdma_axis write type).
void EmitDummyStreamRW(const PortContext& port, CodeSink& out, bool qdma);

// A zero-lane expansion contributes no argument or separator to the shell.
void RemoveEmptyParameter(const clang::FunctionDecl* decl, unsigned index,
                          bool has_previous, EditSink& edits);

// Vitis HLS rejects `inline` on task functions; strips the keyword
// from this declaration's spelling (call for every redeclaration).
void RemoveInline(const clang::FunctionDecl* func, EditSink& edits);

// The opening brackets of a standard attribute written in a file.
// Clang can anchor an attribute at its name or its namespace.
clang::SourceLocation AttributeListBegin(const clang::Attr& attr,
                                         EditSink& edits);

// Remove consumed entries together so adjacent attributes own a separator
// only once. Preserve other entries in the same list.
void RemoveLoweredAttrs(EditSink& edits,
                        std::vector<clang::SourceRange> ranges);

}  // namespace tapa::cc

#endif  // TAPA_CODEGEN_EMIT_H_
