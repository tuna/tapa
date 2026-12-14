#ifndef TAPA_CODEGEN_BACKEND_H_
#define TAPA_CODEGEN_BACKEND_H_

#include <optional>
#include <string>
#include <vector>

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
  const Port& formal;
  TaskLevel level;
  bool is_top;

  // The names actually present in an upper task's interface shell.
  struct Ring {
    std::string base, host, kernel, shape;
  };
  struct Control {
    std::string name;
    std::optional<Ring> ring = std::nullopt;
  };
  std::vector<Control> controls;
};

enum class PragmaRegion { kFunction, kLoop, kStatement };

// A synthesis backend emits each port in its task context. HLS and Vitis
// share a backend; the AI Engine keeps the original ports unchanged.
class Backend {
 public:
  virtual ~Backend() = default;

  virtual void EmitPortPreamble(const PortContext&, CodeSink&) const {}

  // Ordinary function bodies separate the parameters by a blank line.
  void EmitPortPreambles(const std::vector<PortContext>& ports,
                         CodeSink& out) const {
    for (const auto& port : ports) {
      EmitPortPreamble(port, out);
      out.Line("");  // blank line between parameters
    }
  }

  // Generated upper bodies have no original brace to edit. Emit their
  // signature pragmas alongside the shell's interface lines.
  virtual void EmitShellPragmas(const TaskDecl&,
                                const std::vector<PortContext>&,
                                CodeSink&) const {}

  // PL shells replace memory arguments with offsets and Vitis streams with
  // AXIS ports on every declaration. Other backends keep the signature.
  virtual void RewriteSignature(const TaskDecl&, bool, EditSink&) const {}
  // Return true only when the original body remains available for edits.
  virtual bool RewriteTaskFunc(const TaskDecl& task, bool is_top,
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
