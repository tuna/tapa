#include "aie.h"

#include <string>

#include "clang/AST/ASTContext.h"
#include "clang/AST/Attr.h"
#include "clang/AST/Decl.h"
#include "clang/AST/Stmt.h"
#include "clang/AST/TypeLoc.h"

#include "frontend/diag.h"
#include "frontend/discover.h"

namespace tapa::cc {

bool AieBackend::RewriteTaskFunc(const TaskModel& task, bool /*is_top*/,
                                 EditSink& edits) const {
  if (!task.def->hasBody()) return false;
  // chess keeps a large body out of line, and the kernel wrapper then hands
  // it references to its port objects, so every stream or frame access
  // reloads their state from memory. Inlined, that state stays in registers.
  // With nothing spelled before the return type, the task's guard opens at
  // the same offset; appending keeps the marker inside the guard.
  edits.InsertTextAfter(task.def->getTypeSpecStartLoc(), "TAPA_AIE_INLINE ");
  // The signature stub was captured before this runs, so the frame type
  // lands in the task's own variant only; every other variant keeps the
  // portable `tapa::istream<T>&` spelling.
  for (unsigned index = 0; index < task.def->getNumParams(); ++index) {
    const clang::ParmVarDecl* param = task.def->getParamDecl(index);
    const clang::TapaFrameAttr* frame = nullptr;
    for (const clang::FunctionDecl* decl : task.def->redecls()) {
      if (index < decl->getNumParams()) {
        if (const auto* attr =
                decl->getParamDecl(index)->getAttr<clang::TapaFrameAttr>()) {
          frame = attr;
        }
      }
    }
    const clang::TypeSourceInfo* info = param->getTypeSourceInfo();
    if (frame == nullptr || info == nullptr) continue;
    const auto ref = info->getTypeLoc().getAs<clang::ReferenceTypeLoc>();
    if (ref.isNull()) continue;
    const clang::SourceRange stream = ref.getPointeeLoc().getSourceRange();
    edits.InsertTextBefore(stream.getBegin(), "tapa::aie::frame_t<");
    edits.InsertTextAfterToken(stream.getEnd(),
                               ", " + std::to_string(frame->getSize()) + ">");
  }
  return true;
}

namespace {

bool HasUnrollAttr(const clang::Stmt* stmt) {
  const auto* attributed = clang::dyn_cast<clang::AttributedStmt>(stmt);
  if (attributed == nullptr) return false;
  for (const clang::Attr* attr : attributed->getAttrs()) {
    if (attr->getKind() == clang::attr::TapaUnroll) return true;
  }
  return false;
}

void UnrollNestedLoops(const clang::Stmt* stmt, EditSink& edits) {
  for (const clang::Stmt* child : stmt->children()) {
    if (child == nullptr) continue;
    if (HasUnrollAttr(child)) {
      const clang::Stmt* body =
          LoopBody(clang::cast<clang::AttributedStmt>(child)->getSubStmt());
      if (body != nullptr) UnrollNestedLoops(body, edits);
      continue;
    }
    if (const clang::Stmt* body = LoopBody(child)) {
      edits.InsertTextBefore(body->getBeginLoc(), "chess_flatten_loop ");
    }
    UnrollNestedLoops(child, edits);
  }
}

void ReportUnsupportedAttr(const clang::Attr& attr, EditSink& edits) {
  ReportCustomDiag(edits.getASTContext(), clang::DiagnosticsEngine::Remark,
                   attr.getRange().getBegin(),
                   "[[tapa::%0]] is ignored for the AI Engine")
      << attr.getSpelling();
}

}  // namespace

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
      // Match HLS by fully unrolling inner loops without an unroll attribute.
      UnrollNestedLoops(&body, edits);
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

void AieBackend::LowerDeclAttr(const clang::Attr& attr, const clang::VarDecl&,
                               const clang::DeclStmt&, EditSink& edits) const {
  if (attr.getKind() == clang::attr::TapaFrame) return;
  ReportUnsupportedAttr(attr, edits);
}

void AieBackend::LowerParamAttr(const clang::Attr& attr,
                                const clang::ParmVarDecl&, const clang::Stmt*,
                                EditSink& edits) const {
  // Read by the frontend; nothing to lower.
  if (attr.getKind() == clang::attr::TapaFrame ||
      attr.getKind() == clang::attr::TapaRing) {
    return;
  }
  ReportUnsupportedAttr(attr, edits);
}
}  // namespace tapa::cc
