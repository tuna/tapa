#include "edit_sink.h"

#include <utility>

#include "clang/Basic/Diagnostic.h"
#include "clang/Lex/Lexer.h"

#include "frontend/diag.h"

namespace tapa::cc {

EditSink::EditSink(clang::ASTContext& ctx, clang::Rewriter& rewriter)
    : ctx_(ctx), rewriter_(rewriter) {}

void EditSink::TrackFile(clang::FileID file, Resnap resnap) {
  resnaps_[file] = std::move(resnap);
}

bool EditSink::CanRewrite(clang::SourceRange range) {
  return CanEdit(range.getBegin(), range.getEnd());
}

bool EditSink::CanRewrite(clang::CharSourceRange range) {
  return CanRewrite(clang::SourceRange(range.getBegin(), range.getEnd()));
}

// A file location must name a mirrored file; the splice of a macro-owned
// edit lands in its invocation's spelled file, which is under the same
// rule as a direct edit.
bool EditSink::Mirrored(clang::SourceLocation loc) {
  clang::SourceManager& sm = rewriter_.getSourceMgr();
  if (resnaps_.count(sm.getFileID(loc)) != 0) return true;
  ReportCustomDiag(ctx_, clang::DiagnosticsEngine::Error, loc,
                   "cannot rewrite %0 in non-mirrored file '%1'")
      << construct_ << sm.getFilename(loc);
  return false;
}

// The splice a macro-owned edit at `loc` composes into. The residual
// impossible cases each get one precise diagnostic.
ExpansionSplice* EditSink::MacroSide(clang::SourceLocation loc) {
  if (splices_ == nullptr) {
    ReportCustomDiag(ctx_, clang::DiagnosticsEngine::Error, loc,
                     "cannot rewrite %0 inside a macro expansion: this run "
                     "recorded no token stream to expand it through")
        << construct_;
    return nullptr;
  }
  std::string why;
  ExpansionSplice* splice = splices_->SpliceFor(loc, &why);
  if (splice == nullptr) {
    ReportSpliceReject(loc, why);
    return nullptr;
  }
  return Mirrored(splice->invocation().getBegin()) ? splice : nullptr;
}

// The one splice an edit over [begin, end] composes into: the whole range
// must live in one invocation. A range crossing the file/expansion
// boundary cannot be replaced through either home.
ExpansionSplice* EditSink::MacroHome(clang::SourceLocation begin,
                                     clang::SourceLocation end) {
  if (begin.isMacroID() != end.isMacroID()) {
    ReportCustomDiag(ctx_, clang::DiagnosticsEngine::Error,
                     begin.isMacroID() ? begin : end,
                     "cannot rewrite %0: its range spans from user source "
                     "into a macro expansion")
        << construct_;
    return nullptr;
  }
  return MacroSide(begin.isMacroID() ? begin : end);
}

bool EditSink::CanEdit(clang::SourceLocation begin, clang::SourceLocation end) {
  // Each end needs a home (a mirrored file or an invocation's splice); the
  // edit then anchors at one end or the other. A task whose body is spelled
  // by a macro is exactly this shape: file signature, expansion-owned end.
  const auto can_edit = [&](clang::SourceLocation loc) {
    return loc.isMacroID() ? MacroSide(loc) != nullptr : Mirrored(loc);
  };
  const bool first = can_edit(begin);
  return begin == end ? first : can_edit(end) && first;
}

void EditSink::ReportSpliceReject(clang::SourceLocation loc,
                                  llvm::StringRef why) {
  ReportCustomDiag(ctx_, clang::DiagnosticsEngine::Error, loc,
                   "cannot rewrite %0 inside a macro expansion: %1")
      << construct_ << why.str();
}

// Routes one macro-owned edit through its splice; a splice that cannot
// compose it is the residual case and reports precisely here.
template <typename F>
bool EditSink::ViaSplice(clang::SourceLocation begin, clang::SourceLocation end,
                         F&& apply) {
  ExpansionSplice* splice = MacroHome(begin, end);
  if (splice == nullptr) return true;
  std::string why;
  if (apply(splice, &why)) return false;
  ReportSpliceReject(begin, why);
  return true;
}

llvm::ArrayRef<clang::syntax::Token> EditSink::TokensAt(
    clang::SourceLocation loc, bool expanded) {
  if (expanded && splices_) return splices_->tokens().expandedTokens();
  if (loc.isMacroID()) {
    if (auto* splice = MacroSide(loc)) return splice->tokens();
    return {};
  }
  const auto file = getSourceMgr().getFileID(loc);
  if (splices_) return splices_->tokens().spelledTokens(file);
  // A session without a preprocessor recording still edits file source.
  auto [it, inserted] = unrecorded_.try_emplace(file);
  if (inserted)
    it->second = clang::syntax::tokenize(file, getSourceMgr(), getLangOpts());
  return it->second;
}

bool EditSink::Finish(clang::SourceLocation begin, unsigned length,
                      llvm::StringRef text, bool rejected) {
  if (rejected) return rejected;
  const clang::FileID file = rewriter_.getSourceMgr().getFileID(begin);
  if (resnaps_.at(file)(begin, length, text)) return false;
  ReportCustomDiag(ctx_, clang::DiagnosticsEngine::Error, begin,
                   "cannot maintain line fidelity while rewriting %0")
      << construct_;
  return true;
}

std::optional<unsigned> ReplaceFileRange(clang::Rewriter& rewriter,
                                         clang::CharSourceRange range,
                                         llvm::StringRef text) {
  auto& sm = rewriter.getSourceMgr();
  const auto begin = range.getBegin();
  auto end = range.getEnd();
  if (begin.isMacroID() || end.isMacroID()) return std::nullopt;
  if (range.isTokenRange())
    end = clang::Lexer::getLocForEndOfToken(end, 0, sm, rewriter.getLangOpts());
  if (begin.isInvalid() || end.isInvalid() || end < begin ||
      sm.getFileID(begin) != sm.getFileID(end))
    return std::nullopt;
  // A zero-length replacement records its delta after the resnap marker.
  // Use an insertion so the marker follows the new text.
  if (begin == end) {
    if (rewriter.InsertTextAfter(begin, text)) return std::nullopt;
    return 0;
  }
  clang::Rewriter::RewriteOptions span;
  span.IncludeInsertsAtBeginOfRange = false;
  span.IncludeInsertsAtEndOfRange = false;
  const int current = rewriter.getRangeSize(
      clang::CharSourceRange::getCharRange(begin, end), span);
  if (current < 0 || rewriter.ReplaceText(begin, current, text))
    return std::nullopt;
  return sm.getFileOffset(end) - sm.getFileOffset(begin);
}

bool EditSink::Replace(clang::CharSourceRange range, llvm::StringRef text) {
  const auto begin = range.getBegin();
  auto end = range.getEnd();
  // The splice takes inclusive token anchors.
  if (range.isCharRange() && begin != end) end = end.getLocWithOffset(-1);
  if (begin.isMacroID() || end.isMacroID()) {
    return ViaSplice(begin, end,
                     [&](ExpansionSplice* splice, std::string* why) {
                       return splice->Replace(begin, end, text, why);
                     });
  }
  if (!CanEdit(begin, end)) return true;
  const auto length = ReplaceFileRange(rewriter_, range, text);
  if (!length) {
    ReportCustomDiag(ctx_, clang::DiagnosticsEngine::Error, begin,
                     "cannot rewrite %0: expected a range in one source file")
        << construct_;
    return true;
  }
  return Finish(begin, *length, text, false);
}

bool EditSink::Insert(clang::SourceLocation loc, llvm::StringRef text,
                      bool after) {
  if (loc.isMacroID()) {
    // Both insertion orders anchor before the token. Only the file
    // rewriter distinguishes their ordering at the same offset.
    return ViaSplice(loc, loc, [&](ExpansionSplice* splice, std::string* why) {
      return splice->InsertBefore(loc, text, why);
    });
  }
  if (!Mirrored(loc)) return true;
  const auto composed = lead_ ? lead_(loc, text) : text.str();
  return Finish(loc, 0, composed, rewriter_.InsertText(loc, composed, after));
}

bool EditSink::InsertTextAfterToken(clang::SourceLocation loc,
                                    llvm::StringRef text) {
  if (loc.isMacroID()) {
    return ViaSplice(loc, loc, [&](ExpansionSplice* splice, std::string* why) {
      return splice->InsertAfter(loc, text, why);
    });
  }
  return InsertTextAfter(
      clang::Lexer::getLocForEndOfToken(loc, 0, getSourceMgr(), getLangOpts()),
      text);
}

std::string EditSink::getRewrittenText(clang::SourceRange range) const {
  return getRewrittenText(clang::CharSourceRange::getTokenRange(range));
}

std::string EditSink::getRewrittenText(clang::CharSourceRange range) const {
  if (splices_ == nullptr || !range.getBegin().isFileID() ||
      !range.getEnd().isFileID()) {
    return rewriter_.getRewrittenText(range);
  }
  // An edit inside a macro invocation waits in its splice until the session
  // flushes it, so text read before then -- a guard's signature stub --
  // takes each edited invocation wholly in range as its splice renders it.
  const clang::SourceManager& sm = rewriter_.getSourceMgr();
  const clang::LangOptions& lang = rewriter_.getLangOpts();
  const auto end_of = [&](const clang::CharSourceRange& r) {
    return r.isTokenRange()
               ? clang::Lexer::getLocForEndOfToken(r.getEnd(), 0, sm, lang)
               : r.getEnd();
  };
  const clang::SourceLocation end = end_of(range);
  clang::SourceLocation cursor = range.getBegin();
  std::string text;
  for (ExpansionSplice* splice : splices_->Edited()) {
    const clang::CharSourceRange invocation = splice->invocation();
    const clang::SourceLocation invocation_end = end_of(invocation);
    if (!cursor.isFileID() || !invocation.getBegin().isFileID() ||
        sm.getFileID(invocation.getBegin()) != sm.getFileID(cursor) ||
        sm.isBeforeInTranslationUnit(invocation.getBegin(), cursor) ||
        sm.isBeforeInTranslationUnit(end, invocation_end)) {
      continue;
    }
    text += rewriter_.getRewrittenText(
        clang::CharSourceRange::getCharRange(cursor, invocation.getBegin()));
    text += splice->Render();
    cursor = invocation_end;
  }
  return text + rewriter_.getRewrittenText(
                    clang::CharSourceRange::getCharRange(cursor, end));
}

clang::SourceManager& EditSink::getSourceMgr() const {
  return rewriter_.getSourceMgr();
}

const clang::LangOptions& EditSink::getLangOpts() const {
  return rewriter_.getLangOpts();
}

}  // namespace tapa::cc
