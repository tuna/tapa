#ifndef TAPA_CODEGEN_BACKEND_H_
#define TAPA_CODEGEN_BACKEND_H_

#include <string>

#include "clang/AST/Decl.h"
#include "clang/AST/Stmt.h"
#include "edit_sink.h"

#include "code_sink.h"
#include "frontend/program.h"

namespace tapa::cc {

// The local declaration supplies type spelling and source locations.
// Its graph port is identified by position even across translation units.
struct PortContext {
  const clang::ParmVarDecl* param;
  const TaskParameter& formal;
  TaskLevel level;
  bool is_top;
};

enum class PragmaRegion { kFunction, kLoop, kStatement };

// A synthesis backend emits each port in its task context. HLS and Vitis
// share a backend; the AI Engine keeps the original ports unchanged.
class Backend {
 public:
  virtual ~Backend() = default;

  virtual void EmitPortPreamble(const PortContext&, CodeSink&) const {}

  // Ordinary function bodies separate the parameters by a blank line.
  void EmitPortPreambles(const TaskModel& task, bool is_top,
                         CodeSink& out) const {
    for (const clang::ParmVarDecl* param : task.def->parameters()) {
      EmitPortPreamble({param, task.Parameter(param), task.level, is_top}, out);
      out.Line("");  // blank line between parameters
    }
  }

  // Generated upper bodies have no original brace to edit. Emit their
  // signature pragmas alongside the shell's interface lines.
  virtual void EmitShellPragmas(const TaskModel&, CodeSink&) const {}

  // PL shells replace memory arguments with offsets and Vitis streams with
  // AXIS ports on every declaration. Other backends keep the signature.
  virtual void RewriteSignature(const TaskModel&, bool, EditSink&) const {}
  // Return true only when the original body remains available for edits.
  virtual bool RewriteTaskFunc(const TaskModel& task, bool is_top,
                               EditSink& edits) const = 0;
  virtual bool RewriteHelperFunc(const clang::FunctionDecl* func,
                                 EditSink& edits) const = 0;
  // The traversal has already selected and validated the pragma's region.
  virtual void LowerRegionAttr(const clang::Attr& attr, const clang::Stmt& body,
                               PragmaRegion region, EditSink& edits) const {}
  // Emit any per-declaration pragmas before explicit attributes.
  virtual void LowerDecl(const clang::DeclStmt&, EditSink&) const {}
  // A local's site is its DeclStmt, a parameter's the function body.
  virtual void LowerVarAttr(const clang::Attr& attr, const clang::VarDecl& var,
                            const clang::Stmt& site, EditSink& edits) const {}
};

}  // namespace tapa::cc

#endif  // TAPA_CODEGEN_BACKEND_H_
