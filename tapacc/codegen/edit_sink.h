#ifndef TAPA_CODEGEN_EDIT_SINK_H_
#define TAPA_CODEGEN_EDIT_SINK_H_

#include <map>
#include <optional>
#include <set>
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
  TreeFileBuffer(clang::Rewriter& rewriter, std::set<clang::FileID> files,
                 std::string abs_path)
      : sm_(rewriter.getSourceMgr()),
        rewriter_(rewriter),
        files_(std::move(files)),
        abs_path_(std::move(abs_path)) {}

  const std::set<clang::FileID>& files() const { return files_; }

  // Replaces the character range with `text`. False when the Rewriter
  // rejects the edit (macro locations are not rewritable).
  bool ReplaceWithLineResnap(clang::CharSourceRange range,
                             llvm::StringRef text);

  // Keep subsequent user text at its original presumed location.
  bool ResnapAfterEdit(clang::SourceLocation begin, unsigned length,
                       llvm::StringRef text);

  // The composed form of a pure insertion: text TAPA inserts (guards,
  // interface preambles, stubs, wrappers) carries lines the original file
  // does not have, so a multi-line insertion is prefixed with a marker
  // adopting the synthetic identity `tapa:<original path>` at the anchor's
  // original presumed line. Diagnostics inside the inserted span then name
  // the file and construct it belongs to while saying the text is TAPA's; the
  // trailing re-snap restores the original identity for the text that
  // follows. Insertions without a newline (an attribute prefix decorating
  // one original line) pass through unchanged.
  std::string SyntheticLead(clang::SourceLocation begin,
                            llvm::StringRef text) const;

  bool UneditedCopyOf(llvm::StringRef content) const {
    return !had_edits_ && sm_.getBufferData(*files_.begin()) == content;
  }

  // The whole file: original bytes when unedited, else the rewritten text.
  std::string Render() const { return Render(nullptr).value(); }
  std::optional<std::string> Render(std::string* error) const;

 private:
  std::string LineMarker(clang::SourceLocation at, bool new_line,
                         llvm::StringRef generated = {}) const;
  clang::SourceManager& sm_;
  clang::Rewriter& rewriter_;
  std::set<clang::FileID> files_;
  // Original offsets of the edits to merge in a repeatedly entered file.
  struct Edit {
    unsigned begin, end;
    clang::FileID file;
  };
  std::vector<Edit> edits_;
  std::string abs_path_;
  bool had_edits_ = false;
};

using MirroredFiles = std::map<std::string, std::set<clang::FileID>>;

// One translation unit shares a Rewriter, one buffer per mirrored source
// and one splice per edited macro invocation. Like clang::Rewriter,
// mutation methods return true on failure.
class EditSink {
 public:
  EditSink(clang::ASTContext& ctx, MirroredFiles files,
           const TokenRecording* recording = nullptr);
  // A backend variant shares the recording but has independent edits.
  // The final replacement supplies its line markers.
  EditSink(const EditSink& original, clang::FileID file);
  EditSink(const EditSink&) = delete;
  EditSink& operator=(const EditSink&) = delete;

  TreeFileBuffer* BufferForPath(const std::string& path);
  TreeFileBuffer* BufferForLocation(clang::SourceLocation loc);
  const auto& buffers() const { return buffers_; }
  void FlushMacroSplices();
  llvm::ArrayRef<clang::SourceRange> SkippedRanges() const {
    if (recording_) return recording_->skipped;
    return {};
  }

  void Describe(std::string construct) { construct_ = std::move(construct); }
  bool CanRewrite(clang::SourceRange range);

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
  TokenView TokensAt(clang::SourceLocation loc, bool expanded = false);

  clang::ASTContext& getASTContext() const { return ctx_; }
  clang::CharSourceRange SpelledRange(clang::SourceRange range) const;
  std::string getRewrittenText(clang::SourceRange range) const;
  std::string getRewrittenText(clang::CharSourceRange range) const;
  clang::SourceManager& getSourceMgr() const;
  const clang::LangOptions& getLangOpts() const;

 private:
  // A file location names a mirrored file (reports once when it does not).
  bool Mirrored(clang::SourceLocation loc);
  // The splice a macro-owned location composes into; nullptr after
  // reporting the precise reason.
  ExpansionSplice* MacroSide(clang::SourceLocation loc);
  auto EditedMacros(clang::SourceRange range = {}) const;
  void ReportSpliceReject(clang::SourceLocation loc, llvm::StringRef why);
  bool Replace(clang::CharSourceRange range, llvm::StringRef text);
  bool Insert(clang::SourceLocation loc, llvm::StringRef text, bool after);
  bool ViaSplice(SpliceEdit edit, clang::SourceRange range,
                 llvm::StringRef text);
  bool Finish(clang::SourceLocation begin, unsigned length,
              llvm::StringRef text, bool rejected);

  clang::ASTContext& ctx_;
  clang::Rewriter rewriter_;
  const TokenRecording* recording_;
  std::map<clang::SourceLocation, ExpansionSplice> splices_;
  std::map<std::string, TreeFileBuffer> buffers_;
  // All inclusions of a mirrored file point to the same buffer. A scratch
  // variant tracks its one allowed FileID without emitting line markers.
  std::map<clang::FileID, TreeFileBuffer*> buffers_by_file_;
  std::map<clang::FileID, std::vector<clang::syntax::Token>> unrecorded_;
  std::string construct_ = "source construct";
};

}  // namespace tapa::cc

#endif  // TAPA_CODEGEN_EDIT_SINK_H_
