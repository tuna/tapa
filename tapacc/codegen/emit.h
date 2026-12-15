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

#include "backend.h"
#include "code_sink.h"
#include "frontend/program.h"

namespace tapa::cc {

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

// Emit dummy reads/writes (and peeks) of a stream port so a vendor compiler
// does not optimize the port away. `qdma` selects the Vitis AXI-stream form
// (no peek; a qdma_axis write type).
void EmitDummyStreamRW(const PortDecl& port, CodeSink& out, bool qdma);

// A local declaration may rename or omit parameters. The graph's names
// supply the shell body and the concrete template wrapper.
std::vector<PortContext> ProjectPorts(
    const TaskDecl& task, const clang::FunctionDecl* decl = nullptr);

void EmitDummyRead(const std::string& name, CodeSink& out,
                   bool is_const = false);

// Insert an HLS pragma at the start of a loop body (after the opening brace of
// a compound statement, or via `_Pragma` before a single statement).
void AddPragmaToBody(EditSink& edits, const clang::Stmt* body,
                     const std::string& pragma);

// Insert an HLS pragma line just after a statement (e.g. a stream declaration).
void AddPragmaAfterStmt(EditSink& edits, const clang::Stmt* stmt,
                        const std::string& pragma);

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
