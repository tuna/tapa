#include "aie.h"

#include <string>

#include "clang/AST/ASTContext.h"
#include "clang/AST/Attr.h"
#include "clang/AST/AttrIterator.h"
#include "clang/AST/Decl.h"
#include "clang/AST/DeclTemplate.h"
#include "clang/AST/Stmt.h"

#include "emit.h"
#include "frontend/diag.h"
#include "frontend/discover.h"

namespace tapa::cc {

namespace {

// A frame parameter changes the signature. A specialization with that
// signature no longer names its primary, so give the body its concrete
// wrapper name. For an out-of-namespace definition, reopen its scope.
void DefineFrameEntry(const TaskModel& task, EditSink& edits) {
  const auto* func = task.def;
  const auto* lexical = func->getLexicalDeclContext()->getRedeclContext();
  std::string open, close;
  for (const auto* scope = func->getDeclContext()->getRedeclContext();
       !scope->Equals(lexical);
       scope = scope->getParent()->getRedeclContext()) {
    const auto* ns = llvm::cast<clang::NamespaceDecl>(scope);
    open = "namespace " + ns->getNameAsString() + " { " + open;
    if (ns->isInline()) open = "inline " + open;
    close += " }";
  }
  edits.ReplaceText(func->getTemplateParameterLists().front()->getSourceRange(),
                    open);
  auto name = func->getNameInfo().getSourceRange();
  if (auto qualifier = func->getQualifierLoc())
    name.setBegin(qualifier.getBeginLoc());
  if (const auto* args = func->getTemplateSpecializationArgsAsWritten())
    name.setEnd(args->getRAngleLoc());
  edits.ReplaceText(name, task.name);
  if (!close.empty()) edits.InsertTextAfterToken(func->getEndLoc(), close);
}

template <typename Attr>
bool HasAttr(const clang::Stmt* stmt) {
  const auto* attributed = llvm::dyn_cast_or_null<clang::AttributedStmt>(stmt);
  return attributed && clang::hasSpecificAttr<Attr>(attributed->getAttrs());
}

void ReportUnsupportedAttr(const clang::Attr& attr, EditSink& edits) {
  ReportCustomDiag(edits.getASTContext(), clang::DiagnosticsEngine::Remark,
                   attr.getRange().getBegin(),
                   "[[tapa::%0]] is ignored for the AI Engine")
      << attr.getSpelling();
}

}  // namespace

bool AieBackend::RewriteTaskFunc(const TaskModel& task, bool /*is_top*/,
                                 EditSink& edits) const {
  if (!task.def->hasBody()) return false;
  if (!task.aie_entry.empty() && task.def->getTemplateSpecializationKind() ==
                                     clang::TSK_ExplicitSpecialization)
    DefineFrameEntry(task, edits);
  // chess keeps a large body out of line, and the kernel wrapper then hands
  // it references to its port objects, so every stream or frame access
  // reloads their state from memory. Inlined, that state stays in registers.
  // With nothing spelled before the return type, the task's guard opens at
  // the same offset; appending keeps the marker inside the guard.
  edits.InsertTextAfter(task.def->getTypeSpecStartLoc(), "TAPA_AIE_INLINE ");
  // The signature stub was captured before this runs, so the frame type
  // lands in the task's own variant only; every other variant keeps the
  // portable `tapa::istream<T>&` spelling.
  RewriteFrameParameters(task, task.def, edits);
  return true;
}

void AieBackend::LowerRegionAttr(const clang::Attr& attr,
                                 const clang::Stmt& body, PragmaRegion region,
                                 EditSink& edits) const {
  if (llvm::isa<clang::TapaPipelineAttr>(attr)) {
    if (region == PragmaRegion::kFunction) {
      ReportCustomDiag(
          edits.getASTContext(), clang::DiagnosticsEngine::Remark,
          body.getBeginLoc(),
          "function-level [[tapa::pipeline]] is ignored for the AI "
          "Engine; put it on the loop to pipeline the loop there");
    } else {
      // The body itself can be an unbraced inner loop. Each nested
      // pipeline handles its own descendants, leaving only that loop
      // to its parent pipeline. An explicit unroll always wins.
      VisitStatements(
          &body,
          [&](const auto* stmt, const auto* parent) {
            if (const auto* inner = LoopBody(stmt);
                inner && !HasAttr<clang::TapaUnrollAttr>(parent))
              edits.InsertTextBefore(inner->getBeginLoc(),
                                     "chess_flatten_loop ");
          },
          [](const auto*, const auto* parent) {
            return HasAttr<clang::TapaPipelineAttr>(parent);
          });
      edits.InsertTextBefore(body.getBeginLoc(),
                             "chess_prepare_for_pipelining ");
    }
    return;
  }
  if (const auto* unroll = llvm::dyn_cast<clang::TapaUnrollAttr>(&attr)) {
    const int factor = unroll->getFactor();
    edits.InsertTextBefore(
        body.getBeginLoc(),
        factor == 0 ? std::string("chess_flatten_loop ")
                    : "chess_unroll_loop(" + std::to_string(factor) + ") ");
    return;
  }
  // HLS only reports a trip-count range; chess optimizes on it, so on the AI
  // Engine a loop that runs outside it is undefined.
  if (const auto* tripcount = llvm::dyn_cast<clang::TapaTripcountAttr>(&attr);
      tripcount != nullptr && region == PragmaRegion::kLoop) {
    edits.InsertTextBefore(body.getBeginLoc(),
                           "chess_loop_range(" +
                               std::to_string(tripcount->getMin()) + ", " +
                               std::to_string(tripcount->getMax()) + ") ");
    return;
  }
  // chess has no loop-nest merge. Pipelining unrolls nested loops instead.
  if (attr.getKind() == clang::attr::TapaFlatten) {
    ReportCustomDiag(edits.getASTContext(), clang::DiagnosticsEngine::Remark,
                     attr.getRange().getBegin(),
                     "[[tapa::flatten]] is ignored for the AI Engine; a loop "
                     "nested in a pipelined loop is fully unrolled there "
                     "unless it carries [[tapa::unroll(k)]]");
    return;
  }
  ReportUnsupportedAttr(attr, edits);
}

void AieBackend::LowerVarAttr(const clang::Attr& attr, const clang::VarDecl&,
                              const clang::Stmt&, EditSink& edits) const {
  // Frame and ring annotations are consumed during graph construction.
  if (!llvm::isa<clang::TapaFrameAttr, clang::TapaRingAttr>(attr))
    ReportUnsupportedAttr(attr, edits);
}

}  // namespace tapa::cc
