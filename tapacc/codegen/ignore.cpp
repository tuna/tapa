#include "ignore.h"

#include <string>

#include "clang/AST/Decl.h"
#include "edit_sink.h"

#include "code_sink.h"
#include "emit.h"
#include "frontend/classify.h"
#include "frontend/names.h"

namespace tapa::cc {

void IgnoreBackend::EmitPortPreamble(const PortContext& p,
                                     CodeSink& out) const {
  if (IsStreamInterface(p.kind)) {
    EmitDummyStreamRW(p.param, p.kind, out, /*qdma=*/false);
  } else {
    // The ignored task keeps its original signature, including memory ports.
    EmitDummyRead(TaskPortName(p.param), out,
                  p.param->getType().getNonReferenceType().isConstQualified());
  }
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
