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

#include "code_sink.h"
#include "frontend/program.h"

namespace tapa::cc {

// A concrete wrapper and its source function take the same port type.
// Only an AI Engine frame changes the stream's portable spelling.
std::string ParameterType(const clang::ParmVarDecl* param,
                          std::optional<uint32_t> frame);

// Only a task's active AI Engine variant accepts frame buffers. A
// declaration outside its definition guard needs both type spellings.
void RewriteFrameParameters(const TaskModel& task,
                            const clang::FunctionDecl* decl, EditSink& edits,
                            const std::string& guard = {});

// Emit dummy reads/writes (and peeks) of a stream port so a vendor compiler
// does not optimize the port away. `qdma` selects the Vitis AXI-stream form
// (no peek; a qdma_axis write type).
void EmitDummyStreamRW(const clang::ParmVarDecl* param,
                       const TaskParameter& formal, CodeSink& out, bool qdma);

// A memory interface or a host ring has one base address per lane.
std::vector<std::string> AddressPortNames(const TaskParameter& formal,
                                          const std::string& spelling);

// Upper-task control registers, in signature order.
std::vector<std::string> ControlPortNames(const TaskParameter& formal);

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
// The parser records the attribute name as its first token.
clang::SourceLocation AttributeListBegin(const clang::Attr& attr,
                                         EditSink& edits);

// Remove consumed entries together so adjacent attributes own a separator
// only once. Preserve other entries in the same list.
void RemoveLoweredAttrs(EditSink& edits,
                        std::vector<clang::SourceRange> ranges);

}  // namespace tapa::cc

#endif  // TAPA_CODEGEN_EMIT_H_
