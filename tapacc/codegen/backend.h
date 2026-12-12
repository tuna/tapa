#ifndef TAPA_CODEGEN_BACKEND_H_
#define TAPA_CODEGEN_BACKEND_H_

#include <string>

#include "clang/AST/Decl.h"
#include "clang/AST/Stmt.h"
#include "edit_sink.h"

#include "code_sink.h"
#include "frontend/classify.h"
#include "frontend/program.h"

namespace tapa::cc {

// Everything a per-port hook needs to branch on: the parameter, its TAPA kind,
// the task's level, and whether it is the top-level task. The level x category
// fan-out is data here, not a method-name explosion.
struct PortContext {
  const clang::ParmVarDecl* param;
  TapaKind kind;
  TaskLevel level;
  bool is_top;
  // A top stream argument a device-memory ring carries (TaskModel::rings).
  bool ring = false;
};

// A synthesis backend (vendor). The base class owns non-virtual routers that
// dispatch by kind; a vendor overrides the small per-category hooks and the
// whole-task operations it needs. Vendors are grouped: one class per family
// (e.g. Xilinx HLS + Vitis via a flag). RTTI-free by construction.
class Backend {
 public:
  virtual ~Backend() = default;

  // Router: emit the interface pragmas + anti-DCE stubs for one port.
  void EmitPortPreamble(const PortContext& p, CodeSink& out) const {
    if (IsStreamInterface(p.kind)) {
      EmitStreamPort(p, out);
    } else if (IsAsyncMmap(p.kind)) {
      EmitAsyncMmapPort(p, out);
    } else if (IsMmapInterface(p.kind)) {
      EmitMmapPort(p, out);
    } else {
      EmitScalarPort(p, out);
    }
  }

  // The per-parameter form of the router above: every parameter's preamble,
  // blank-line separated (the lower-level body preamble / ignore shell).
  void EmitPortPreambles(const TaskModel& task, bool is_top,
                         CodeSink& out) const {
    for (const clang::ParmVarDecl* param : task.def->parameters()) {
      const bool ring = task.rings.count(param->getFunctionScopeIndex()) != 0;
      EmitPortPreamble(
          PortContext{param, ClassifyTapaType(param), task.level, is_top, ring},
          out);
      out.Line("");  // blank line between parameters
    }
  }

  // Generated upper bodies have no original brace to edit. Emit their
  // signature pragmas alongside the shell's interface lines.
  virtual void EmitShellPragmas(const TaskModel&, CodeSink&) const {}

  // Whole-function operations. Signature rewriting depends on the function's
  // own level (a task's TaskModel.level + whether it is the top), so it is
  // applied to every task in a file, not just the current one.
  //  - RewriteSignature: rewrite the parameter list (mmap -> uint64 offset,
  //    Vitis stream -> qdma_axis). Applied to every task func in the file.
  //  - RewriteTaskFunc and RewriteHelperFunc return true when the
  //    original body remains available for further edits.
  //  - RewriteTaskFunc: rewrite the body/shell of the *current* task (top-level
  //    extern-C shell, middle-level connection shell, lower-level preamble).
  //  - StripOtherTask: reduce a non-current task in this file to a signature.
  //  - RewriteHelperFunc: rewrite a non-task helper function (same in every
  //    file).
  //  - LowerPipeline/LowerUnroll: lower a loop attribute to backend pragmas.
  virtual void RewriteSignature(const TaskModel& task, bool is_top,
                                EditSink& edits) const = 0;
  virtual bool RewriteTaskFunc(const TaskModel& task, bool is_top,
                               EditSink& edits) const = 0;
  virtual void StripOtherTask(const clang::FunctionDecl* func,
                              EditSink& edits) const = 0;
  virtual bool RewriteHelperFunc(const clang::FunctionDecl* func,
                                 EditSink& edits) const = 0;
  virtual void LowerPipeline(int ii, const std::string& style,
                             const clang::Stmt* body,
                             EditSink& edits) const = 0;
  virtual void LowerUnroll(int factor, const clang::Stmt* body,
                           EditSink& edits) const = 0;
  //  - LowerFuncPipeline: lower a function-level [[tapa::pipeline]] into
  //    the function body; the loop form's lowering unless overridden.
  virtual void LowerFuncPipeline(int ii, const std::string& style,
                                 const clang::Stmt* body,
                                 EditSink& edits) const {
    LowerPipeline(ii, style, body, edits);
  }
  //  - LowerStmtAttr: lower a non-pipeline/unroll statement attribute
  //    (tripcount, flatten, latency, dependence, balance) attached to a
  //    loop. Backends that ignore attributes need not override.
  //  - LowerDeclAttr: lower a variable attribute (partition, storage,
  //    aggregate, bind_op) attached to a declaration.
  virtual void LowerStmtAttr(const clang::Attr& attr, const clang::Stmt* body,
                             EditSink& edits) const {}
  //  - LowerParamAttr: lower a variable attribute on a function PARAMETER
  //    (array ports); the pragma lands at the top of the body.
  virtual void LowerParamAttr(const clang::Attr& attr,
                              const clang::ParmVarDecl& param,
                              const clang::Stmt* body, EditSink& edits) const {}
  virtual void LowerDeclAttr(const clang::Attr& attr, const clang::VarDecl& var,
                             const clang::DeclStmt& decl,
                             EditSink& edits) const {}
  //  - GenerateMover: the definition of a PL mover (see Mover); only a PL
  //    backend has one.
  virtual std::string GenerateMover(const Mover&) const { return ""; }
  //  - RewritePlKernel: rewrite an AI Engine top's definition into the PL
  //    kernel carrying its frame arguments (see PlKernelGuardDefine): the
  //    top's signature and shell, on the definition alone. Its other
  //    declarations keep the AI Engine spelling, an overload the vendor
  //    leaves aside. Only a PL backend has one.
  virtual void RewritePlKernel(const TaskModel&, EditSink&) const {}

 protected:
  // Per-category port hooks: a vendor overrides only what it needs; the
  // defaults emit nothing.
  virtual void EmitStreamPort(const PortContext&, CodeSink&) const {}
  virtual void EmitMmapPort(const PortContext&, CodeSink&) const {}
  virtual void EmitAsyncMmapPort(const PortContext&, CodeSink&) const {}
  virtual void EmitScalarPort(const PortContext&, CodeSink&) const {}
};

}  // namespace tapa::cc

#endif  // TAPA_CODEGEN_BACKEND_H_
