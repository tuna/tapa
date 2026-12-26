#ifndef TAPA_CODEGEN_TREE_WRITER_H_
#define TAPA_CODEGEN_TREE_WRITER_H_

#include <map>
#include <memory>
#include <set>
#include <string>
#include <tuple>
#include <vector>

#include "clang/Basic/FileEntry.h"
#include "clang/Basic/SourceLocation.h"
#include "clang/Lex/PPCallbacks.h"

#include "edit_sink.h"
#include "frontend/vendor_scan.h"
#include "macro_splice.h"

namespace clang {
class ASTContext;
class Preprocessor;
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
  // Preserve the exact file reference for virtual paths. Copied records
  // retain the canonical spelling after Clang releases the source manager.
  struct File {
    clang::FileEntryRef entry;
    std::string path;
  };
  std::shared_ptr<const File> writer, target;  // No target when unresolved.
  unsigned offset = 0;
  // The expanded include argument, without quotes or brackets.
  std::string spelling;
  // True for <...>, which a rewrite keeps.
  bool angled = false;
  // #include_next resumes after the directory that supplied the includer.
  bool include_next = false;
  // True when the resolution went through a system search entry (-isystem
  // or a system framework dir): such targets are not mirrored, per the
  // "include closure reached through a non-isystem include" rule.
  bool from_system_search = false;
  bool MirrorsTarget() const {
    return target && !target->path.empty() && !from_system_search;
  }
  // The quoted, bracketed or computed argument in the writing file, driving
  // in-place rewriting. Only valid against the SourceManager of the TU that
  // recorded it.
  clang::CharSourceRange filename_range;
  // Actual entries, excluding guard skips. Each gets its own Clang FileID.
  std::vector<clang::FileID> entries;
};

enum class SourcePass { kIndex, kVendorIndex, kRewrite };

// One preprocessor owns the include log and, on the rewrite pass, the
// expanded tokens, skipped regions and macro pragmas for its translation unit.
class SourceRecorder : public clang::PPCallbacks {
 public:
  SourceRecorder(const SourceRecorder&) = delete;
  static SourceRecorder& Attach(clang::Preprocessor& pp, SourcePass pass);
  auto call_check() const { return vendor_scan_ ? ScanVendorCall : nullptr; }
  const auto& includes() const { return log_; }
  // Called from HandleTranslationUnit after preprocessing is complete.
  const TokenRecording* Consume();

 private:
  explicit SourceRecorder(clang::SourceManager& sm) : sm_(sm) {}
  void SourceRangeSkipped(clang::SourceRange range,
                          clang::SourceLocation) override;
  void PragmaDirective(clang::SourceLocation loc,
                       clang::PragmaIntroducerKind kind) override;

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

  struct Rewrite;
  std::shared_ptr<Rewrite> rewrite_;
  bool vendor_scan_ = false;
  clang::SourceManager& sm_;
  std::vector<IncludeDirective> log_;

  // A repeated header can resolve the same macro include differently.
  // Indices survive log growth. Only entries change after indexing.
  struct ByResolution {
    const std::vector<IncludeDirective>& log;
    auto Key(size_t index) const {
      const auto& r = log[index];
      static const std::string unresolved;
      return std::tie(r.offset, r.writer->path, r.spelling,
                      r.target ? r.target->path : unresolved, r.angled);
    }
    bool operator()(size_t a, size_t b) const { return Key(a) < Key(b); }
  };
  std::set<size_t, ByResolution> sites_{ByResolution{log_}};
  size_t pending_ = 0;
  // FileEntryRef equality ignores distinct spellings of the same file.
  std::map<const clang::FileEntryRef::MapEntry*,
           std::shared_ptr<const IncludeDirective::File>>
      files_;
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

  // Search keys cover the entire input closure before rewriting starts.
  // Indexing a file grants no permission to write it.
  void Index(llvm::StringRef abs_path);
  void IndexBuckets();

  // Empty if the original spelling can stay, otherwise the new operand.
  std::string IncludeReplacement(const IncludeDirective& record) const;

 private:
  std::string src_root_;
  // Spelling -> first matching include directory (root, then sorted buckets).
  std::map<std::string, std::string> search_;
  std::set<std::string> buckets_;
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
  // `main_files` are the input paths, canonicalized here before layout;
  // `out_root` is the directory the tree materializes under.
  TreeWriter(std::string out_root, std::vector<std::string> main_files);

  const std::string& out_root() const { return out_root_; }
  const std::vector<std::string>& main_files() const { return main_files_; }

  // Record the tree keys seen by both passes and return this TU's FileIDs.
  std::set<clang::FileID> Index(const MirroredFiles& files);

  // Finish macro edits and include rewrites in the declaration buffers,
  // then merge the rendered files. Call once per TU, in input order.
  bool AddTu(EditSink& edits, const std::vector<IncludeDirective>& log,
             std::string* error);

  // The exact bytes accepted by AddTu, also used to check for leaked
  // attributes.
  const std::string& Rendered(const std::string& path) const {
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
  bool Write(std::string* error) const;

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
// filters from this same mapping. EditSink builds its buffers from it.
MirroredFiles MirrorFiles(clang::ASTContext& ctx,
                          const std::vector<std::string>& main_files,
                          const std::vector<IncludeDirective>& log);

}  // namespace tapa::cc

#endif  // TAPA_CODEGEN_TREE_WRITER_H_
