#ifndef TAPA_CODEGEN_EDIT_SINK_H_
#define TAPA_CODEGEN_EDIT_SINK_H_

#include <map>
#include <optional>
#include <set>
#include <string>
#include <utility>

#include "clang/AST/ASTContext.h"
#include "clang/Basic/LangOptions.h"
#include "clang/Basic/SourceLocation.h"
#include "clang/Basic/SourceManager.h"
#include "llvm/ADT/ArrayRef.h"
#include "llvm/ADT/StringRef.h"

#include "macro_splice.h"

namespace tapa::cc {

// One mirrored file under rewrite: its original bytes plus edits, with
// `#line` bookkeeping keeping diagnostics pointed at the original file.
// Every edit that changes the line count is followed by a `#line` marker
// re-snapping the following text to its original presumed identity (or its
// canonical physical identity when no user #line directive remaps it).
// Markers are computed in original-file coordinates: each line-count change
// re-snaps immediately, so a later edit's marker is correct no matter how
// many earlier edits shifted the text physically.
class TreeFileBuffer {
 public:
  TreeFileBuffer(clang::ASTContext& ctx, std::set<clang::FileID> files,
                 std::string abs_path)
      : sm_(ctx.getSourceManager()),
        lang_(ctx.getLangOpts()),
        files_(std::move(files)),
        abs_path_(std::move(abs_path)) {}

  const std::set<clang::FileID>& files() const { return files_; }

  // True if the include, macro expansion or guard was applied to this file.
  bool ReplaceWithLineResnap(clang::CharSourceRange range, llvm::StringRef text,
                             bool after = true);
  // A generated block uses tapa:<physical path> at its anchor's presumed
  // line. A trailing line marker restores the user's original identity.
  std::string SyntheticLead(clang::SourceLocation begin,
                            llvm::StringRef text) const;

  bool UneditedCopyOf(llvm::StringRef content) const {
    return edits_.empty() && sm_.getBufferData(*files_.begin()) == content;
  }

  // The whole file: original bytes when unedited, else the rewritten text.
  std::string Render() const { return Render(nullptr).value(); }
  std::optional<std::string> Render(std::string* error) const;

 private:
  friend class EditSink;
  void Append(std::string& text, clang::SourceLocation begin,
              clang::SourceLocation end, clang::SourceLocation skip = {}) const;
  std::string LineMarker(clang::SourceLocation at, bool new_line,
                         llvm::StringRef generated = {}) const;
  clang::SourceManager& sm_;
  const clang::LangOptions& lang_;
  std::set<clang::FileID> files_;
  // Replacing [at,end) retains insertions at both edges. An insertion
  // needs no end and no replacement text.
  struct Edit {
    clang::SourceLocation end;
    std::string prefix, text;
  };
  std::map<clang::SourceLocation, Edit> edits_;
  std::string abs_path_;
};

using MirroredFiles = std::map<std::string, std::set<clang::FileID>>;

// One translation unit has one buffer per mirrored source
// and one splice per edited macro invocation. Like clang::Rewriter,
// mutation methods return true on failure.
class EditSink {
 public:
  EditSink(clang::ASTContext& ctx, MirroredFiles files,
           const TokenRecording& recording);
  // A variant inherits replacements inside its definition.
  // The final replacement supplies its line markers.
  EditSink(const EditSink& original, clang::CharSourceRange definition);
  EditSink(const EditSink&) = delete;
  EditSink& operator=(const EditSink&) = delete;

  TreeFileBuffer* BufferForPath(const std::string& path);
  TreeFileBuffer* BufferForLocation(clang::SourceLocation loc) const;
  const auto& buffers() const { return buffers_; }
  void FlushMacroSplices();
  llvm::ArrayRef<clang::SourceRange> SkippedRanges() const {
    return recording_.skipped;
  }

  void Describe(std::string construct) { construct_ = std::move(construct); }
  bool CanRewrite(clang::SourceRange range);
  std::string GuardCopy(clang::SourceRange span, std::string text);
  std::pair<std::string, std::string> LiftBranches(
      clang::SourceRange definition, clang::SourceLocation brace);

  bool ReplaceText(clang::SourceRange range, llvm::StringRef text) {
    return ReplaceText(clang::CharSourceRange::getTokenRange(range), text);
  }
  bool ReplaceText(clang::CharSourceRange range, llvm::StringRef text);
  bool InsertTextBefore(clang::SourceLocation loc, llvm::StringRef text) {
    return Insert(loc, text, /*after=*/false);
  }
  bool InsertTextAfter(clang::SourceLocation loc, llvm::StringRef text) {
    return Insert(loc, text, /*after=*/true);
  }
  bool InsertTextAfterToken(clang::SourceLocation loc, llvm::StringRef text);
  bool RemoveText(clang::SourceRange range) { return ReplaceText(range, {}); }

  // Neighbors in the same editable source: the spelled file or the
  // expansion of one macro invocation, never across that boundary.
  // Request expanded tokens for searches that can span several sources.
  TokenView TokensAt(clang::SourceLocation loc, bool expanded = false);
  // Prefer file spelling. A subexpression inside a macro body may only
  // have an expanded token range.
  std::string TokenText(clang::SourceRange range) const;

  clang::ASTContext& getASTContext() const { return ctx_; }
  clang::CharSourceRange SpelledRange(clang::SourceRange range) const;
  std::string getRewrittenText(clang::CharSourceRange range,
                               bool stub = false) const;
  clang::SourceManager& getSourceMgr() const { return ctx_.getSourceManager(); }
  const clang::LangOptions& getLangOpts() const { return ctx_.getLangOpts(); }

 private:
  // A file location names a mirrored file (reports once when it does not).
  bool Mirrored(clang::SourceLocation loc);
  auto BranchesIn(clang::SourceRange span) const;
  // The splice a macro-owned location composes into; nullptr after
  // reporting the precise reason.
  ExpansionSplice* MacroSide(clang::SourceLocation loc);
  void ReportSpliceReject(clang::SourceLocation loc, llvm::StringRef why);
  bool Insert(clang::SourceLocation loc, llvm::StringRef text, bool after);
  bool ViaSplice(SpliceEdit edit, clang::SourceRange range,
                 llvm::StringRef text);

  clang::ASTContext& ctx_;
  const TokenRecording& recording_;
  std::map<clang::SourceLocation, ExpansionSplice> splices_;
  std::map<std::string, TreeFileBuffer> buffers_;
  // Inclusions of a mirrored file share a buffer. A scratch variant
  // uses one FileID and an empty path to suppress its own markers.
  std::map<clang::FileID, TreeFileBuffer*> buffers_by_file_;
  std::string construct_ = "source construct";
};

}  // namespace tapa::cc

#endif  // TAPA_CODEGEN_EDIT_SINK_H_
