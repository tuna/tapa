#ifndef TAPA_CODEGEN_EDIT_SINK_H_
#define TAPA_CODEGEN_EDIT_SINK_H_

#include <functional>
#include <map>
#include <optional>
#include <string>
#include <utility>
#include <vector>

#include "clang/AST/ASTContext.h"
#include "clang/Basic/LangOptions.h"
#include "clang/Basic/SourceLocation.h"
#include "clang/Basic/SourceManager.h"
#include "clang/Rewrite/Core/Rewriter.h"
#include "llvm/ADT/StringRef.h"

#include "macro_splice.h"

namespace tapa::cc {

// Apply one file edit, keeping insertions at both boundaries and consuming
// edits inside. Return the original number of bytes for line bookkeeping,
// or nullopt when the edit cannot be applied.
std::optional<unsigned> ReplaceFileRange(clang::Rewriter& rewriter,
                                         clang::CharSourceRange range,
                                         llvm::StringRef text);

// The edit surface every decl-rewrite rule writes through: the exact
// clang::Rewriter calls the rules make, behind one type. The caller
// registers one tracker per mirrored file, so every edit gets `#line`
// re-snap bookkeeping, while a rewrite outside the mirror is a hard
// diagnostic. A macro-owned edit never reaches the Rewriter: it composes
// into token slots on the outermost spelled invocation owning it
// (MacroSplices) and the invocation is spliced once at session end.
//
// Return-value convention, stated once: the mutation methods return true
// when the edit was REJECTED (the clang::Rewriter convention), while
// CanRewrite returns true when a range can anchor an edit. TreeSession's
// guard helpers invert back to true-on-success, as their callers read
// them.
class EditSink {
 public:
  using Resnap =
      std::function<bool(clang::SourceLocation, unsigned, llvm::StringRef)>;
  // Maps an insertion anchor and its text to the bytes actually inserted.
  using Lead =
      std::function<std::string(clang::SourceLocation, llvm::StringRef)>;

  // Rejected edits report through `ctx`; call TrackFile for every mirrored
  // FileID before applying rewrite rules.
  explicit EditSink(clang::ASTContext& ctx, clang::Rewriter& rewriter);

  void TrackFile(clang::FileID file, Resnap resnap);
  // Installs the composition every pure insertion passes through (the
  // session's buffers prefix multi-line tool text with its synthetic
  // `tapa:` line identity; see TreeFileBuffer::SyntheticLead).
  void ComposeInsertions(Lead compose) { lead_ = std::move(compose); }
  // Installs the splice queue for macro-owned edits (requires a recorded
  // token stream).
  void RouteMacroEdits(MacroSplices* splices) { splices_ = splices; }
  void Describe(std::string construct) { construct_ = std::move(construct); }
  bool CanRewrite(clang::SourceRange range);
  bool CanRewrite(clang::CharSourceRange range);

  bool ReplaceText(clang::SourceRange range, llvm::StringRef text) {
    return Replace(clang::CharSourceRange::getTokenRange(range), text);
  }
  bool ReplaceText(clang::SourceLocation start, unsigned length,
                   llvm::StringRef text) {
    return Replace(clang::CharSourceRange::getCharRange(
                       start, start.getLocWithOffset(length)),
                   text);
  }
  bool InsertTextBefore(clang::SourceLocation loc, llvm::StringRef text) {
    return Insert(loc, text, /*after=*/false);
  }
  bool InsertTextAfter(clang::SourceLocation loc, llvm::StringRef text) {
    return Insert(loc, text, /*after=*/true);
  }
  bool InsertTextAfterToken(clang::SourceLocation loc, llvm::StringRef text);
  bool RemoveText(clang::SourceLocation start, unsigned length) {
    return ReplaceText(start, length, {});
  }
  bool RemoveText(clang::SourceRange range) { return ReplaceText(range, {}); }

  // Neighbors in the same editable source: the spelled file or the
  // expansion of one macro invocation, never across that boundary.
  // Request expanded tokens for searches that can span several sources.
  llvm::ArrayRef<clang::syntax::Token> TokensAt(clang::SourceLocation loc,
                                                bool expanded = false);

  clang::ASTContext& getASTContext() const { return ctx_; }
  std::string getRewrittenText(clang::SourceRange range) const;
  std::string getRewrittenText(clang::CharSourceRange range) const;
  clang::SourceManager& getSourceMgr() const;
  const clang::LangOptions& getLangOpts() const;

 private:
  bool CanEdit(clang::SourceLocation begin, clang::SourceLocation end);
  // A file location names a mirrored file (reports once when it does not).
  bool Mirrored(clang::SourceLocation loc);
  // The splice a macro-owned location composes into; nullptr after
  // reporting the precise reason.
  ExpansionSplice* MacroSide(clang::SourceLocation loc);
  // The one splice an edit over [begin, end] composes into: the whole
  // range in one invocation, spelled in a mirrored file.
  ExpansionSplice* MacroHome(clang::SourceLocation begin,
                             clang::SourceLocation end);
  void ReportSpliceReject(clang::SourceLocation loc, llvm::StringRef why);
  bool Replace(clang::CharSourceRange range, llvm::StringRef text);
  bool Insert(clang::SourceLocation loc, llvm::StringRef text, bool after);
  // Routes one macro-owned edit through MacroHome; reports and returns
  // true (rejected) when the splice cannot compose it.
  template <typename F>
  bool ViaSplice(clang::SourceLocation begin, clang::SourceLocation end,
                 F&& apply);
  bool Finish(clang::SourceLocation begin, unsigned length,
              llvm::StringRef text, bool rejected);

  clang::ASTContext& ctx_;
  clang::Rewriter& rewriter_;
  MacroSplices* splices_ = nullptr;
  std::map<clang::FileID, Resnap> resnaps_;
  std::map<clang::FileID, std::vector<clang::syntax::Token>> unrecorded_;
  Lead lead_;
  std::string construct_ = "source construct";
};

}  // namespace tapa::cc

#endif  // TAPA_CODEGEN_EDIT_SINK_H_
