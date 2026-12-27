#ifndef TAPA_CODEGEN_BACKEND_H_
#define TAPA_CODEGEN_BACKEND_H_

#include <string>
#include <vector>

#include "clang/AST/Decl.h"
#include "clang/AST/Stmt.h"
#include "edit_sink.h"
#include "llvm/ADT/ArrayRef.h"

#include "code_sink.h"
#include "frontend/program.h"

namespace tapa::cc {

// The local declaration supplies type spelling and source locations.
// Its graph port is identified by position even across translation units.
struct PortContext : PortDecl {
  // One graph name, or a contiguous slice of the shell's expanded lanes.
  llvm::ArrayRef<std::string> names;
};

enum class PragmaRegion { kFunction, kLoop, kStatement };

// A task's signature, wrapper and shell use one declaration and layout.
// A shared template body gets one backend per variant.
class Backend {
 public:
  explicit Backend(const TaskDecl& task);
  // Port views must move together with the vector that owns their strings.
  Backend(Backend&&) = default;
  Backend(const Backend&) = delete;

  void EmitPortPreamble(unsigned index, CodeSink& out) const;
  std::string GenerateWrapper() const;

  // PL shells rewrite every declaration. The PL variant of an AI Engine
  // top changes only its definition, keeping portable declarations.
  void RewriteSignature(EditSink& edits) const;
  bool RewriteTaskFunc(EditSink& edits) const;

 private:
  void RewriteDeclSignature(EditSink& edits) const;
  void EmitRingControls(CodeSink& out) const;
  void EmitShellPragmas(CodeSink& out) const;
  void RewriteAieTask(EditSink& edits) const;

  const TaskDecl task_;
  std::vector<std::string> lanes_;
  std::vector<PortContext> ports_;
  struct Ring {
    std::string base, host, kernel, shape;
  };
  std::vector<Ring> rings_;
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
