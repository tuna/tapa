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

// One task's synthesis target and the enclosing flow select its shell,
// signature and pragma rules. A shared template body gets one per variant.
class Backend {
 public:
  Backend(SynthTarget target, FlowTarget flow)
      : target_(target), is_vitis_(flow != FlowTarget::kXilinxHls) {}

  void EmitPortPreamble(const PortContext& port, CodeSink& out) const;
  std::string GenerateWrapper(const TaskDecl& task) const;
  std::string GenerateMover(const Mover& mover) const;

  // PL shells rewrite every declaration. The PL variant of an AI Engine
  // top changes only its definition, keeping portable declarations.
  void RewriteSignature(const TaskDecl& task, bool is_top,
                        EditSink& edits) const;
  void RewritePlKernel(const TaskDecl& top, EditSink& edits) const;
  // Only retained bodies receive further edits.
  bool RewriteTaskFunc(const TaskDecl& task, bool is_top,
                       EditSink& edits) const;
  bool RewriteHelperFunc(const clang::FunctionDecl* func,
                         EditSink& edits) const;

  void LowerRegionAttr(const clang::Attr& attr, const clang::Stmt& body,
                       PragmaRegion region, EditSink& edits) const;
  void LowerDecl(const clang::DeclStmt& decl, EditSink& edits) const;
  void LowerVarAttr(const clang::Attr& attr, const clang::VarDecl& var,
                    const clang::Stmt& site, EditSink& edits) const;

 private:
  void EmitPreamble(const TaskDecl& task, const std::vector<PortContext>& ports,
                    bool separate, CodeSink& out) const;
  static void RewriteAieTask(const TaskDecl& task, EditSink& edits);
  static void LowerAieRegion(const clang::Attr& attr, const clang::Stmt& body,
                             PragmaRegion region, EditSink& edits);
  static void LowerAieVar(const clang::Attr& attr, EditSink& edits);

  const SynthTarget target_;
  const bool is_vitis_;
};

}  // namespace tapa::cc

#endif  // TAPA_CODEGEN_BACKEND_H_
