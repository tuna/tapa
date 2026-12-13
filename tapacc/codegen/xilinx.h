#ifndef TAPA_CODEGEN_XILINX_H_
#define TAPA_CODEGEN_XILINX_H_

#include "backend.h"

namespace tapa::cc {

// The Xilinx backend, covering both Vitis HLS (`is_vitis = false`) and Vitis
// (`is_vitis = true`) via one grouped class.
class XilinxBackend final : public Backend {
 public:
  explicit XilinxBackend(bool is_vitis) : is_vitis_(is_vitis) {}

  void EmitShellPragmas(const TaskModel& task, CodeSink& out) const override;
  void RewriteSignature(const TaskModel& task, bool is_top,
                        EditSink& edits) const override;
  void EmitPortPreamble(const PortContext&, CodeSink&) const override;
  bool RewriteTaskFunc(const TaskModel& task, bool is_top,
                       EditSink& edits) const override;
  bool RewriteHelperFunc(const clang::FunctionDecl* func,
                         EditSink& edits) const override;
  void LowerRegionAttr(const clang::Attr& attr, const clang::Stmt& body,
                       PragmaRegion region, EditSink& edits) const override;
  void LowerDecl(const clang::DeclStmt& decl, EditSink& edits) const override;
  void LowerVarAttr(const clang::Attr& attr, const clang::VarDecl& var,
                    const clang::Stmt& site, EditSink& edits) const override;
  std::string GenerateMover(const Mover& mover) const;
  // The PL variant of an AI Engine top owns only its definition.
  // The declarations keep the original signature for the AI Engine.
  void RewritePlKernel(const TaskModel& top, EditSink& edits) const;

 private:
  // One non-defining declaration of the Vitis top, wrapped in extern "C"
  // after its trailing semicolon: the declaration-level half of the
  // top-level rewrite RewriteTaskFunc applies to every redeclaration.
  void WrapTaskDeclExternC(const clang::FunctionDecl* decl,
                           EditSink& edits) const;
  // The interface pragmas of a task's shell or body preamble: every port's,
  // and on a Vitis top each ring's registers.
  std::string InterfaceLines(const TaskModel& task, bool is_top) const;

  bool is_vitis_;
};

}  // namespace tapa::cc

#endif  // TAPA_CODEGEN_XILINX_H_
