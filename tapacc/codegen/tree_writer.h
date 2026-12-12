#ifndef TAPA_CODEGEN_TREE_WRITER_H_
#define TAPA_CODEGEN_TREE_WRITER_H_

#include <map>
#include <memory>
#include <optional>
#include <set>
#include <string>
#include <tuple>
#include <vector>

#include "clang/Basic/FileEntry.h"
#include "clang/Basic/SourceLocation.h"
#include "clang/Lex/PPCallbacks.h"
#include "clang/Rewrite/Core/Rewriter.h"
#include "clang/Tooling/Syntax/Tokens.h"

#include "edit_sink.h"

namespace clang {
class ASTContext;
class LangOptions;
class SourceManager;
}  // namespace clang

namespace tapa::cc {

// The source-tree mirroring layer of the codegen: mirrors
// the user's sources under a work directory so HLS compiles real files at
// real relative locations, rewriting include lines only where the mirror
// moved a file and emitting `#line` markers so diagnostics keep pointing
// at the original sources.

// One resolved `#include` directive as written in user source.
struct IncludeDirective {
  // The file the directive is written in (canonical absolute path), and
  // where in it: one site, however often its file is entered.
  std::string writing_file;
  unsigned offset = 0;
  // The expanded include argument, without quotes or brackets.
  std::string spelling;
  // The resolved file (canonical absolute path); empty when unresolved.
  std::string resolved;
  // True for <...>, which a rewrite keeps.
  bool angled = false;
  // True when the resolution went through a system search entry (-isystem
  // or a system framework dir): such targets are not mirrored, per the
  // "include closure reached through a non-isystem include" rule.
  bool from_system_search = false;
  // The quoted, bracketed or computed argument in the writing file, driving
  // in-place rewriting. Only valid against the SourceManager of the TU that
  // recorded it.
  clang::CharSourceRange filename_range;
  // The resolved file's entry (null when unresolved), so the writer can
  // fetch the file's bytes without a path re-lookup -- canonical paths do
  // not round-trip through virtual files.
  clang::OptionalFileEntryRef resolved_entry;
  // Actual entries, excluding guard skips. Each gets its own Clang FileID.
  std::vector<clang::FileID> entries;
};

// Records every inclusion directive resolution of one TU into the log, in
// preprocess order, deduplicated. Attach from BeginSourceFileAction:
//   pp.addPPCallbacks(std::make_unique<IncludeRecorder>(pp.getSourceManager(),
//   &log));
class IncludeRecorder : public clang::PPCallbacks {
 public:
  IncludeRecorder(clang::SourceManager& sm, std::vector<IncludeDirective>* log);

  void InclusionDirective(
      clang::SourceLocation hash_loc, const clang::Token& include_tok,
      llvm::StringRef file_name, bool is_angled,
      clang::CharSourceRange filename_range, clang::OptionalFileEntryRef file,
      llvm::StringRef search_path, llvm::StringRef relative_path,
      const clang::Module* suggested_module, bool module_imported,
      clang::SrcMgr::CharacteristicKind file_type) override;

  void LexedFileChanged(clang::FileID file, LexedFileChangeReason reason,
                        clang::SrcMgr::CharacteristicKind, clang::FileID,
                        clang::SourceLocation) override;

 private:
  size_t Remember(const IncludeDirective& record, size_t index);
  using Site =
      std::tuple<unsigned, std::string, std::string, std::string, bool>;
  std::map<Site, size_t> sites_;
  size_t pending_;
  std::map<std::string, std::string> paths_;
  clang::SourceManager& sm_;
  std::vector<IncludeDirective>* log_;
};

// Records every source range the preprocessor skips (the inactive branches of
// `#if`), whose code tapacc never parses.
class SkippedRangeRecorder : public clang::PPCallbacks {
 public:
  explicit SkippedRangeRecorder(std::vector<clang::SourceRange>* ranges)
      : ranges_(ranges) {}

  void SourceRangeSkipped(clang::SourceRange range,
                          clang::SourceLocation /*endif_loc*/) override {
    ranges_->push_back(range);
  }

 private:
  std::vector<clang::SourceRange>* ranges_;
};

// Where each mirrored file lands in the tree. In-root files mirror their
// src-root-relative path (quoted includes keep resolving); out-of-root
// files land in an `_external/<digest8>/<basename>` bucket, one bucket per
// distinct absolute path, digest8 being the first 8 hex chars of the
// sha256 over that path.
class TreeLayout {
 public:
  // The deepest common ancestor directory of the main files (canonical
  // absolute paths); requires at least one input.
  static std::string SrcRoot(const std::vector<std::string>& main_files);

  explicit TreeLayout(std::string src_root);

  // Component-boundary prefix test: root "/a" does not contain "/ab/c.h".
  bool InRoot(llvm::StringRef abs_path) const;
  // The src-root-relative key; call only when InRoot().
  std::string InRootKey(llvm::StringRef abs_path) const;
  // The `_external/<digest8>/<basename>` key; call only when !InRoot().
  static std::string ExternalKey(llvm::StringRef abs_path);
  // The tree key of a mirrored file, in or out of the root.
  std::string TreeKey(llvm::StringRef abs_path) const;

  // Whether the mirror resolves a mirrored include's spelling, as written,
  // to the mirrored copy of the file it resolved to; a directive it does
  // not must be respelled with the target's tree key, or the original
  // file behind a user `-I` would win.
  bool ResolvesAsWritten(const IncludeDirective& record) const;

  // Registers a mirrored path and reports its tree key. A second distinct
  // path mapping to an already-owned key (a truncated-digest collision, or
  // an in-root file sitting under `_external/`) is a hard error.
  bool Register(const std::string& abs_path, std::string* key,
                std::string* error);

  // The registered key for `abs_path`, or nullptr when unregistered.
  const std::string* KeyOf(llvm::StringRef abs_path) const;

 private:
  std::string src_root_;
  std::map<std::string, std::string> key_to_path_;
};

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
  TreeFileBuffer(clang::SourceManager& sm, clang::Rewriter& rewriter,
                 clang::FileID file, std::string abs_path);

  TreeFileBuffer(clang::SourceManager& sm, clang::Rewriter& rewriter,
                 std::set<clang::FileID> files, std::string abs_path);
  const std::set<clang::FileID>& files() const { return files_; }

  // Replaces the character range with `text`. False when the Rewriter
  // rejects the edit (macro locations are not rewritable).
  bool ReplaceWithLineResnap(clang::CharSourceRange range,
                             llvm::StringRef text);

  // Guard text around `range`, inserted as two halves: `opening` right before
  // it, `closing` right after its last token, each followed by a `#line`
  // re-snap (the task `#ifdef`/`#else`/`#endif` shape; both insertions change
  // the line count by construction).
  bool InsertGuardOpening(clang::SourceRange range, llvm::StringRef opening);
  bool InsertGuardClosing(clang::SourceRange range, llvm::StringRef closing);

  // Announces an edit already applied through the shared Rewriter. Emits the
  // re-snap marker when its replacement changed the line count. This is the
  // hook EditSink registers for the per-decl rewrite rules.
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

  // The whole file: original bytes when unedited, else the rewritten text.
  std::string Render() { return Render(nullptr).value(); }
  std::optional<std::string> Render(std::string* error);

 private:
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

// One TU's shared editing session: one Rewriter spans every mirrored file,
// one TreeFileBuffer per file adds exact `#line` bookkeeping, and one EditSink
// routes the reusable per-decl rewrite rules through those buffers -- macro-
// owned edits included, composed into the splices of `tokens` (null when the
// run recorded none; such edits then fail with the precise reason). Construct
// and consume it while the TU's ASTContext is alive, calling
// FlushMacroSplices once after every rewrite rule ran.
class TreeSession {
 public:
  TreeSession(clang::ASTContext& ctx, const std::vector<IncludeDirective>& log,
              const std::vector<std::string>& main_files,
              const clang::syntax::TokenBuffer* tokens,
              std::vector<ExpansionPragma> pragmas = {});

  std::set<clang::FileID> FileIds() const;
  EditSink& edits() { return edits_; }
  // Splices of their own for an edit sink that rewrites a scratch copy of
  // a definition, over the same recorded tokens and pragmas; left empty
  // when this session recorded none.
  void ScratchSplices(std::optional<MacroSplices>& splices) const;
  TreeFileBuffer* BufferForPath(llvm::StringRef path);
  TreeFileBuffer* BufferForLocation(clang::SourceLocation loc);
  bool InsertGuardOpening(clang::SourceRange range, llvm::StringRef opening,
                          std::string construct);
  bool InsertGuardClosing(clang::SourceRange range, llvm::StringRef closing,
                          std::string construct);
  // Renders every edited macro expansion and replaces its spelled
  // invocation through the file's buffer in one edit: the `#line` re-snap
  // and the same-line neighbors are handled by the ordinary path.
  void FlushMacroSplices();
  const std::map<std::string, std::unique_ptr<TreeFileBuffer>>& buffers()
      const {
    return buffers_;
  }

 private:
  clang::Rewriter rewriter_;
  EditSink edits_;
  const clang::syntax::TokenBuffer* tokens_;
  std::vector<ExpansionPragma> pragmas_;
  std::optional<MacroSplices> splices_;
  std::map<std::string, std::unique_ptr<TreeFileBuffer>> buffers_;
  std::map<clang::FileID, TreeFileBuffer*> buffers_by_file_;
};

// Materializes the mirror tree: which files to mirror (the `-f` inputs
// plus every non-system include target recorded across TUs), where
// (TreeLayout), and with what bytes (a TreeFileBuffer per file rewritten,
// byte-identical copies for the rest). Deterministic: the same inputs,
// logs and edit sequence produce the same bytes, and files whose on-disk
// bytes already match are left untouched.
//
// ASTs never outlive their TU, so the SM-bound work (include rewriting,
// rendering) happens per TU inside AddTu, while that TU's SourceManager
// is still alive -- the same shape as tapacc's index/rewrite passes.
// Write() then works on plain bytes only.
class TreeWriter {
 public:
  // `main_files` are the `-f` inputs as canonical absolute paths;
  // `out_root` is the directory the tree materializes under.
  TreeWriter(std::string out_root, std::vector<std::string> main_files);

  const std::vector<std::string>& main_files() const { return main_files_; }

  // Absorbs one TU's include log and renders the files that TU owns: its
  // main file, every file its records are written in, and every header it
  // resolved that no earlier TU has rendered. Include rewrites land here.
  // Call once per TU, in input order.
  bool AddTu(clang::ASTContext& ctx, std::vector<IncludeDirective> log,
             std::string* error);

  // As above, but consumes a session on which the caller has already applied
  // per-decl rewrites. Include edits land in the same buffers before render.
  bool AddTu(clang::ASTContext& ctx, std::vector<IncludeDirective> log,
             TreeSession& session, std::string* error);

  // The exact bytes accepted by AddTu, also used to check for leaked
  // attributes.
  llvm::StringRef Rendered(const std::string& path) const {
    return rendered_.at(path).content;
  }

  // The same tree-relative path used when mirroring a translation unit.
  std::string MainFileKey(llvm::StringRef path) const {
    return layout_.TreeKey(path);
  }

  // Every `_external/<digest8>` bucket used by the rendered closure, sorted
  // and deduplicated: the manifest's non-root include dirs.
  std::vector<std::string> ExternalBuckets() const;

  // Checks the layout for key collisions and writes every rendered file
  // under out_root, creating directories as needed. The output directory may
  // contain unrelated files: .tapa-tree-manifest records TAPA's own files so
  // reuse prunes only those files, and an unowned destination is an error.
  bool Write(std::string* error);

 private:
  std::string out_root_;
  std::vector<std::string> main_files_;
  TreeLayout layout_;
  struct File {
    std::string content;
    std::string owner;  // First TU, for divergent rewrite diagnostics.
    std::string key;    // Validated before any output is written.
  };
  std::map<std::string, File> rendered_;
};

// The canonical form used for every recorded path: the on-disk realpath
// (symlinks resolved), or the path as named when nothing sits there
// (virtual files).
std::string CanonicalPath(llvm::StringRef name);

// The subset of a TU's mirror closure for which its SourceManager has bytes,
// keyed by canonical path. The index and rewrite passes build their FileID
// filters from this same mapping; TreeSession builds its buffers from it.
std::map<std::string, std::set<clang::FileID>> MirrorFiles(
    clang::ASTContext& ctx, const std::vector<std::string>& main_files,
    const std::vector<IncludeDirective>& log);

}  // namespace tapa::cc

#endif  // TAPA_CODEGEN_TREE_WRITER_H_
