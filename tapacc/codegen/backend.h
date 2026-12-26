#ifndef TAPA_CODEGEN_BACKEND_H_
#define TAPA_CODEGEN_BACKEND_H_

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
struct PortContext : PortDecl {
  // Addresses and unchanged controls stay in parameter order. Only
  // rings add a second group of registers after the last parameter.
  std::vector<std::string> controls;
  struct Ring {
    std::string base, host, kernel, shape;
  };
  std::vector<Ring> rings;
};

// Only the host-facing Vitis kernel needs the top interface. In plain
// Vitis HLS the top task has the same interface as other upper tasks.
enum class InterfaceLevel { kTop, kMiddle, kLower };

enum class PragmaRegion { kFunction, kLoop, kStatement };

// A task's signature, wrapper and shell use one declaration and layout.
// A shared template body gets one backend per variant.
class Backend {
 public:
  Backend(const TaskDecl& task, bool vitis_kernel);
  const TaskDecl& task() const { return task_; }

  void EmitPortPreamble(const PortContext& port, CodeSink& out) const;
  std::string GenerateWrapper() const;

  // PL shells rewrite every declaration. The PL variant of an AI Engine
  // top changes only its definition, keeping portable declarations.
  void RewriteSignature(EditSink& edits) const;
  void RewritePlKernel(EditSink& edits) const;
  bool RewriteTaskFunc(EditSink& edits) const;

 private:
  void RewriteDeclSignature(const clang::FunctionDecl* decl,
                            EditSink& edits) const;
  void EmitShellPragmas(CodeSink& out) const;
  void RewriteAieTask(EditSink& edits) const;

  const TaskDecl task_;
  const InterfaceLevel level_;
  const std::vector<PortContext> ports_;
};

// Only PL helpers need an inlining policy. Attribute lowering uses the
// selected target for both helpers and tasks.
void ApplyInlinePolicy(const clang::FunctionDecl* func, EditSink& edits);
void LowerRegionAttr(SynthTarget target, const clang::Attr& attr,
                     const clang::Stmt& body, PragmaRegion region,
                     EditSink& edits);
void LowerDecl(SynthTarget target, const clang::DeclStmt& decl,
               EditSink& edits);
void LowerVarAttr(SynthTarget target, const clang::Attr& attr,
                  const clang::VarDecl& var, const clang::Stmt& site,
                  EditSink& edits);

}  // namespace tapa::cc

#endif  // TAPA_CODEGEN_BACKEND_H_
