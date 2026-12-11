#include "ignore.h"

#include <string>

#include "clang/AST/Decl.h"
#include "edit_sink.h"

#include "code_sink.h"
#include "emit.h"
#include "frontend/classify.h"
#include "frontend/names.h"

namespace tapa::cc {

void IgnoreBackend::EmitStreamPort(const PortContext& p, CodeSink& out) const {
  EmitDummyStreamRW(p.param, p.kind, out, /*qdma=*/false);
}

void IgnoreBackend::EmitMmapPort(const PortContext& p, CodeSink& out) const {
  // The ignored task keeps its original signature, including memory ports.
  EmitDummyRead(TaskPortName(p.param), out,
                p.param->getType().getNonReferenceType().isConstQualified());
}

void IgnoreBackend::EmitAsyncMmapPort(const PortContext& p,
                                      CodeSink& out) const {
  EmitMmapPort(p, out);
}

void IgnoreBackend::EmitScalarPort(const PortContext& p, CodeSink& out) const {
  EmitMmapPort(p, out);
}

bool IgnoreBackend::RewriteTaskFunc(const TaskModel& task, bool /*is_top*/,
                                    EditSink& edits) const {
  const clang::FunctionDecl* func = task.def;
  if (!func->hasBody()) return false;
  // Replace the body with a shell of dummy port reads/writes only.
  CodeSink sink;
  EmitPortPreambles(task, /*is_top=*/false, sink);
  edits.ReplaceText(func->getBody()->getSourceRange(),
                    "{\n" + sink.Str() + "}\n");
  return false;
}

void IgnoreBackend::StripOtherTask(const clang::FunctionDecl* /*func*/,
                                   EditSink& /*edits*/) const {
  // The ignore shell leaves other task functions untouched (unlike the Xilinx
  // backend); only the ignored task becomes a shell and helpers are cleared.
}

bool IgnoreBackend::RewriteHelperFunc(const clang::FunctionDecl* func,
                                      EditSink& edits) const {
  // Clear non-task helper bodies in the ignore shell.
  if (func->hasBody()) {
    edits.ReplaceText(func->getBody()->getSourceRange(), "{}\n");
  }
  return false;
}

}  // namespace tapa::cc
