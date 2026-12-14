#ifndef TAPA_CODEGEN_XILINX_H_
#define TAPA_CODEGEN_XILINX_H_

#include "backend.h"

namespace tapa::cc {

// The Xilinx backend, covering both Vitis HLS (`is_vitis = false`) and Vitis
// (`is_vitis = true`) via one grouped class.
class XilinxBackend final : public Backend {
 public:
  explicit XilinxBackend(bool is_vitis) : is_vitis_(is_vitis) {}

  void EmitShellPragmas(const TaskDecl& task,
                        const std::vector<PortContext>& ports,
                        CodeSink& out) const override;
  void RewriteSignature(const TaskDecl& task, bool is_top,
                        EditSink& edits) const override;
  void EmitPortPreamble(const PortContext&, CodeSink&) const override;
  bool RewriteTaskFunc(const TaskDecl& task, bool is_top,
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
  void RewritePlKernel(const TaskDecl& top, EditSink& edits) const;

 private:
  bool is_vitis_;
};

}  // namespace tapa::cc

#endif  // TAPA_CODEGEN_XILINX_H_
