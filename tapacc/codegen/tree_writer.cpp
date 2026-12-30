#include "tree_writer.h"

#include <algorithm>
#include <cassert>
#include <optional>
#include <set>
#include <tuple>
#include <utility>

#include "clang/AST/ASTConsumer.h"
#include "clang/AST/ASTContext.h"
#include "clang/Basic/DiagnosticLex.h"
#include "clang/Basic/SourceManager.h"
#include "clang/Frontend/CompilerInstance.h"
#include "clang/Lex/HeaderSearch.h"
#include "clang/Lex/PPCallbacks.h"
#include "clang/Lex/Pragma.h"
#include "clang/Lex/Preprocessor.h"
#include "clang/Tooling/Tooling.h"
#include "llvm/ADT/ArrayRef.h"
#include "llvm/ADT/DenseMap.h"
#include "llvm/ADT/STLExtras.h"
#include "llvm/ADT/SetVector.h"
#include "llvm/ADT/SmallString.h"
#include "llvm/ADT/SmallVector.h"
#include "llvm/ADT/StringExtras.h"
#include "llvm/ADT/StringRef.h"
#include "llvm/Support/FileSystem.h"
#include "llvm/Support/MemoryBuffer.h"
#include "llvm/Support/Path.h"
#include "llvm/Support/SHA256.h"
#include "llvm/Support/raw_ostream.h"

#include "frontend/vendor_scan.h"

namespace tapa::cc {

std::string CanonicalPath(llvm::StringRef name) {
  llvm::SmallString<256> real;
  if (!llvm::sys::fs::real_path(name, real)) return real.str().str();
  return name.str();
}

// ── Source recording ──────────────────────────────────────────────────────

namespace {

// The preprocessor owns both the include callback and the pragma handler.
// A pragma has one handler, even when the same tokens supply both the
// vendor remark and the text of a rewritten macro expansion.
struct Pragmas final : clang::PragmaHandler, TokenRecording {
  Pragmas(clang::Preprocessor& pp, SourcePass pass, bool record)
      : PragmaHandler(record ? "" : "HLS"),
        TokenRecording{pp.getSourceManager(), {}, {}},
        pass(pass) {
    if (record) collector.emplace(pp);
  }

  void HandlePragma(clang::Preprocessor& pp, clang::PragmaIntroducer introducer,
                    clang::Token& first) override {
    const auto* id = first.getIdentifierInfo();
    const bool vendor =
        pass == SourcePass::kVendorIndex && id && id->getName() == "HLS";
    // A catch-all handler replaces Clang's unknown-pragma warning.
    if (!vendor && pass != SourcePass::kRewrite)
      pp.Diag(first, clang::diag::warn_pragma_ignored);
    auto* splice =
        pending && pending->loc == introducer.Loc ? pending : nullptr;
    if (!vendor && !splice) return;
    llvm::SmallVector<clang::Token, 16> tokens;
    for (clang::Token token = first;
         !token.isOneOf(clang::tok::eod, clang::tok::eof);
         pp.LexUnexpandedToken(token))
      tokens.push_back(token);
    if (vendor) ScanVendorPragma(pp, llvm::ArrayRef(tokens).drop_front());
    if (!splice) return;
    auto& text = splice->text.emplace();
    for (const auto& token : tokens) {
      if (!text.empty() && token.hasLeadingSpace()) text += ' ';
      text += pp.getSpelling(token);
    }
  }

  SourcePass pass;
  std::optional<clang::syntax::TokenCollector> collector;
  ExpansionPragma* pending = nullptr;
};

class SourceRecorder final : public clang::PPCallbacks {
 public:
  SourceRecorder(const SourceRecorder&) = delete;
  static SourceRecorder& Attach(clang::Preprocessor& pp, SourcePass pass,
                                bool record) {
    auto* source = new SourceRecorder(pp);
    pp.addPPCallbacks(std::unique_ptr<SourceRecorder>(source));
    source->vendor_scan_ = pass == SourcePass::kVendorIndex;
    record |= pass == SourcePass::kRewrite;
    if (record || source->vendor_scan_) {
      auto* pragmas = new Pragmas(pp, pass, record);
      pp.AddPragmaHandler(pragmas);
      if (record) source->rewrite_ = pragmas;
    }
    return *source;
  }

  void Finish(clang::ASTContext& ctx, InspectSource inspect) {
    if (rewrite_ && rewrite_->collector) {
      rewrite_->tokens = std::move(*rewrite_->collector).consume();
      rewrite_->collector.reset();
      rewrite_->pending = nullptr;
      llvm::sort(rewrite_->branches);
    }
    inspect(ctx, log_, rewrite_);
  }

 private:
  explicit SourceRecorder(clang::Preprocessor& pp) : pp_(pp) {}

  void Endif(clang::SourceLocation end, clang::SourceLocation begin) override {
    if (!rewrite_ || !rewrite_->collector) return;
    rewrite_->branches.emplace_back(begin, end);
    rewrite_->branches.emplace_back(end, begin);
  }

  void SourceRangeSkipped(clang::SourceRange range,
                          clang::SourceLocation) override {
    if (rewrite_ && rewrite_->collector) rewrite_->skipped.push_back(range);
  }

  void PragmaDirective(clang::SourceLocation loc,
                       clang::PragmaIntroducerKind kind) override {
    if (!rewrite_ || !rewrite_->collector || kind != clang::PIK__Pragma ||
        !loc.isMacroID())
      return;
    const auto site =
        rewrite_->pragmas.emplace(pp_.getSourceManager().getExpansionLoc(loc),
                                  ExpansionPragma{loc, std::nullopt});
    rewrite_->pending = &site->second;
  }

  void LexedFileChanged(clang::FileID file, LexedFileChangeReason reason,
                        clang::SrcMgr::CharacteristicKind, clang::FileID,
                        clang::SourceLocation) override {
    if (reason != LexedFileChangeReason::EnterFile || pending_ >= log_.size())
      return;
    auto& record = log_[pending_];
    pending_ = log_.size();
    if (record.target && record.target->entry ==
                             pp_.getSourceManager().getFileEntryRefForID(file))
      record.visits.back().entered = file;
  }

  void InclusionDirective(
      clang::SourceLocation hash_loc, const clang::Token& include_tok,
      llvm::StringRef file_name, bool is_angled,
      clang::CharSourceRange filename_range, clang::OptionalFileEntryRef file,
      llvm::StringRef search_path, llvm::StringRef, const clang::Module*, bool,
      clang::SrcMgr::CharacteristicKind file_type) override {
    auto& sm = pp_.getSourceManager();
    if (vendor_scan_) ScanVendorInclude(sm, hash_loc, file_name);
    clang::OptionalFileEntryRef writing =
        sm.getFileEntryRefForID(sm.getFileID(hash_loc));
    pending_ = log_.size();
    if (!writing) return;  // built-in virtual buffers carry no file entry

    const auto bind = [&](clang::FileEntryRef ref) {
      auto& source = files_[ref];
      if (source) {
        if (source->entry.isSameRef(ref)) return source;
        // #pragma once and #import bind aliases to the same header. Other
        // spellings may resolve relative includes in different directories.
        const auto* info = pp_.getHeaderSearchInfo().getExistingFileInfo(ref);
        if (info && (info->isPragmaOnce || info->isImport)) return source;
      }
      using File = IncludeDirective::File;
      source = std::make_shared<File>(File{ref, CanonicalPath(ref.getName())});
      return source;
    };
    auto& record = log_.emplace_back();
    record.writer = bind(*writing);
    record.offset = sm.getFileOffset(hash_loc);
    record.spelling = file_name.str();
    record.angled = is_angled;
    const auto& lookup = pp_.getHeaderSearchInfo();
    record.quote_search = lookup.quoted_dir_begin() != lookup.quoted_dir_end();
    if (const auto* id = include_tok.getIdentifierInfo())
      record.include_next = id->getPPKeywordID() == clang::tok::pp_include_next;
    // A computed header name belongs to the preprocessor. Its spelling
    // can be in a file with no parser tokens at all.
    record.computed = filename_range.getBegin().isMacroID();
    if (file) {
      record.target = bind(*file);
      if (file_type == clang::SrcMgr::C_System ||
          file_type == clang::SrcMgr::C_ExternCSystem) {
        // A quoted sibling inherits the includer's system classification.
        const bool local = !is_angled && !record.include_next &&
                           !search_path.empty() &&
                           search_path == writing->getDir().getName();
        record.search =
            local ? IncludeDirective::kRelative : IncludeDirective::kSystem;
      }
    }
    const auto [it, fresh] = sites_.insert(log_.size() - 1);
    if (!fresh) {
      // The same relative include can inherit different search kinds on
      // repeated visits. A user lookup counts even if a guard skipped it.
      log_[*it].search = std::min(log_[*it].search, record.search);
      log_.pop_back();
    }
    pending_ = *it;
    log_[pending_].visits.push_back({sm.getExpansionRange(filename_range), {}});
  }

  Pragmas* rewrite_ = nullptr;  // Owned by the preprocessor.
  bool vendor_scan_ = false;
  clang::Preprocessor& pp_;
  std::vector<IncludeDirective> log_;

  // A repeated header can resolve the same macro include differently.
  // Indices survive log growth. The key excludes search kind and visits.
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
  // FileEntry identity includes hard links and virtual aliases.
  llvm::DenseMap<clang::FileEntryRef,
                 std::shared_ptr<const IncludeDirective::File>>
      files_;
};

}  // namespace

bool RunSource(RunTool run, SourcePass pass, bool single,
               clang::DiagnosticConsumer* diags, InspectSource inspect) {
  struct Consumer final : clang::ASTConsumer {
    Consumer(SourceRecorder& source, InspectSource inspect)
        : source(source), inspect(inspect) {}
    void HandleTranslationUnit(clang::ASTContext& ctx) override {
      source.Finish(ctx, inspect);
    }
    SourceRecorder& source;
    InspectSource inspect;
  };
  struct Action final : clang::tooling::SourceFileCallbacks {
    Action(SourcePass pass, bool single, clang::DiagnosticConsumer* diags,
           InspectSource inspect)
        : pass(pass), single(single), diags(diags), inspect(inspect) {}
    bool handleBeginSource(clang::CompilerInstance& ci) override {
      if (diags) ci.getDiagnostics().setClient(diags, /*OwnsClient=*/false);
      source = &SourceRecorder::Attach(ci.getPreprocessor(), pass, single);
      return true;
    }
    std::unique_ptr<clang::ASTConsumer> newASTConsumer() {
      return std::make_unique<Consumer>(*source, inspect);
    }
    SourcePass pass;
    bool single;
    clang::DiagnosticConsumer* diags;
    InspectSource inspect;
    SourceRecorder* source = nullptr;
  } action(pass, single, diags, inspect);
  return run(*clang::tooling::newFrontendActionFactory(&action, &action));
}

MirroredFiles MirrorFiles(clang::ASTContext& ctx,
                          const std::vector<std::string>& main_files,
                          const std::vector<IncludeDirective>& log) {
  clang::SourceManager& sm = ctx.getSourceManager();
  // User visibility belongs to the Clang file. Preserve the spelling of
  // each visit separately for relative lookup and tree placement.
  const std::set<llvm::StringRef> mains(main_files.begin(), main_files.end());
  llvm::SmallSetVector<clang::FileEntryRef, 8> mirrored;
  llvm::DenseMap<clang::FileEntryRef, llvm::SmallVector<clang::FileEntryRef, 1>>
      local;
  for (const auto& record : log) {
    if (mains.count(record.writer->path)) mirrored.insert(record.writer->entry);
    if (!record.target || record.target->path.empty()) continue;
    if (record.search == IncludeDirective::kUser ||
        mains.count(record.target->path))
      mirrored.insert(record.target->entry);
    else if (record.search == IncludeDirective::kRelative)
      local[record.writer->entry].push_back(record.target->entry);
  }
  // A later user lookup can promote a guarded header without re-entering
  // it. Follow only the includes Clang resolved relative to it.
  for (size_t i = 0; !local.empty() && i < mirrored.size(); ++i) {
    const auto found = local.find(mirrored[i]);
    if (found != local.end())
      mirrored.insert(found->second.begin(), found->second.end());
  }
  MirroredFiles files;
  if (const auto main = sm.getFileEntryRefForID(sm.getMainFileID()))
    files[CanonicalPath(main->getName())].insert(sm.getMainFileID());
  for (const auto& record : log) {
    if (mirrored.contains(record.writer->entry))
      for (const auto& visit : record.visits)
        files[record.writer->path].insert(
            sm.getFileID(visit.operand.getBegin()));
    if (!record.target || !mirrored.contains(record.target->entry)) continue;
    auto& ids = files[record.target->path];
    for (const auto& visit : record.visits)
      if (visit.entered.isValid()) ids.insert(visit.entered);
    // Even a guard-skipped header contributes its source.
    if (ids.empty()) {
      const auto entry = record.target->entry;
      auto id = sm.getOrCreateFileID(entry, clang::SrcMgr::C_User);
      // A skipped hard link can reuse another mirror's FileID. Keep its
      // original bytes without stealing the entered file's edits.
      if (const auto first = sm.getFileEntryRefForID(id);
          first && !first->isSameRef(entry)) {
        const auto owner = files.find(CanonicalPath(first->getName()));
        if (owner != files.end() && owner->second.count(id))
          id = sm.createFileID(entry, record.visits.front().operand.getBegin(),
                               clang::SrcMgr::C_User);
      }
      ids.insert(id);
    }
  }
  return files;
}

// ── Mirror layout ─────────────────────────────────────────────────────────

// Match a directory boundary so "/a" never contains "/ab/main.cpp".
static bool Under(llvm::StringRef root, llvm::StringRef path) {
  return path.consume_front(root) && (root == "/" || path.starts_with("/"));
}

std::string TreeLayout::SrcRoot(const std::vector<std::string>& main_files) {
  assert(!main_files.empty());
  auto root = llvm::sys::path::parent_path(main_files.front());
  for (const auto& file : main_files)
    while (!root.empty() && !Under(root, file))
      root = llvm::sys::path::parent_path(root);
  return root.str();
}

TreeLayout::TreeLayout(std::string src_root) : src_root_(std::move(src_root)) {
  // SrcRoot never leaves a trailing separator, but stay robust to one so
  // InRoot's boundary check keeps meaning component boundaries.
  while (src_root_.size() > 1 && src_root_.back() == '/') src_root_.pop_back();
}

bool TreeLayout::InRoot(llvm::StringRef abs_path) const {
  return Under(src_root_, abs_path);
}

std::string TreeLayout::InRootKey(llvm::StringRef abs_path) const {
  llvm::StringRef key = abs_path.substr(src_root_.size());
  return key.starts_with("/") ? key.substr(1).str() : key.str();
}

std::string TreeLayout::ExternalKey(llvm::StringRef abs_path) {
  llvm::SHA256 sha;
  sha.update(abs_path);
  const auto digest = sha.final();
  const auto bucket = llvm::toHex(llvm::ArrayRef(digest).take_front(4),
                                  /*LowerCase=*/true);
  return ("_external/" + bucket + "/" + llvm::sys::path::filename(abs_path))
      .str();
}

std::string TreeLayout::TreeKey(llvm::StringRef abs_path) const {
  return InRoot(abs_path) ? InRootKey(abs_path) : ExternalKey(abs_path);
}

void TreeLayout::Index(llvm::StringRef abs_path) {
  const auto [entry, fresh] = search_.try_emplace(TreeKey(abs_path), abs_path);
  if (fresh && !InRoot(abs_path))
    buckets_.insert(llvm::sys::path::parent_path(entry->first).str());
}

void TreeLayout::IndexBuckets() {
  if (buckets_.empty()) return;
  // Tree keys are already in bucket order. Add bare names only after all
  // root keys, including any user files inside a bucket, are known.
  for (const auto& [key, path] : search_) {
    const auto bucket = llvm::sys::path::parent_path(key).str();
    if (buckets_.count(bucket))
      search_.try_emplace(llvm::sys::path::filename(key).str(), path);
  }
  buckets_.clear();
}

// Mirror keys are normalized paths. Walk up to the common directory
// lexically, before any of the destination files exist.
static std::string RelativeKey(llvm::StringRef key, llvm::StringRef dir) {
  llvm::SmallString<128> path;
  while (!dir.empty() && dir != key && !Under(dir, key)) {
    llvm::sys::path::append(path, "..");
    dir = llvm::sys::path::parent_path(dir);
  }
  if (dir != key)
    llvm::sys::path::append(path,
                            dir.empty() ? key : key.substr(dir.size() + 1));
  return path.empty() ? "." : path.str().str();
}

std::string TreeLayout::IncludeReplacement(
    const IncludeDirective& record) const {
  if (!record.target || record.target->path.empty()) return {};
  const auto key = TreeKey(record.target->path);
  if (record.search == IncludeDirective::kSystem) {
    // Redirect literal aliases to a user's copy for #pragma once. Macros
    // can select other headers, and #include_next may skip the mirror root.
    const auto found = search_.find(key);
    if (record.computed || record.include_next || found == search_.end() ||
        found->second != record.target->path)
      return {};
  }
  const auto resolves_from = [&](llvm::StringRef dir) {
    llvm::SmallString<256> path(dir);
    llvm::sys::path::append(path, record.spelling);
    llvm::sys::path::remove_dots(path, /*remove_dot_dot=*/true);
    return path.str() == record.target->path;
  };
  const bool in_root = InRoot(record.target->path);
  bool use_angle = record.angled;
  if (!record.angled) {
    // Two in-root files keep their positions relative to each other.
    if (in_root && InRoot(record.writer->path) &&
        resolves_from(llvm::sys::path::parent_path(record.writer->path)))
      return {};
    // A quoted key tries the includer's directory before the tree root.
    // If that finds a different mirrored file, name the target directly.
    const auto writer = TreeKey(record.writer->path);
    const auto dir = llvm::sys::path::parent_path(writer);
    if (!record.include_next && !dir.empty()) {
      if (search_.count((dir + "/" + key).str()))
        return "\"" + RelativeKey(key, dir) + "\"";
      // A moved key must reach the tree root before any -iquote paths.
      use_angle = record.quote_search;
    }
  }
  if (in_root) {
    if (resolves_from(src_root_)) return {};
  } else if (record.angled &&
             record.spelling == llvm::sys::path::filename(key)) {
    // #include_next resumes a search instead of starting at the root.
    const auto first = search_.find(record.spelling);
    if (record.include_next || first == search_.end() ||
        first->second == record.target->path)
      return {};
  }
  return use_angle ? "<" + key + ">" : "\"" + key + "\"";
}

[[nodiscard]] static bool Fail(std::string* error, std::string message) {
  *error = std::move(message);
  return false;
}

// ── The writer ────────────────────────────────────────────────────────────

static std::vector<std::string> CanonicalPaths(std::vector<std::string> paths) {
  for (auto& path : paths) path = CanonicalPath(path);
  std::set<std::string> seen;
  if (paths.size() > 1)
    llvm::erase_if(paths,
                   [&](const auto& p) { return !seen.insert(p).second; });
  return paths;
}

TreeWriter::TreeWriter(std::string out_root,
                       std::vector<std::string> main_files)
    : out_root_(std::move(out_root)),
      main_files_(CanonicalPaths(std::move(main_files))),
      layout_(TreeLayout::SrcRoot(main_files_)) {}

std::set<clang::FileID> TreeWriter::Index(const MirroredFiles& files) {
  std::set<clang::FileID> ids;
  for (const auto& [path, entries] : files) {
    layout_.Index(path);
    ids.insert(entries.begin(), entries.end());
  }
  return ids;
}

bool TreeWriter::AddTu(EditSink& edits,
                       const std::vector<IncludeDirective>& log,
                       llvm::function_ref<void(EditSink&)> rewrite,
                       std::string* error) {
  if (rendered_.empty()) layout_.IndexBuckets();
  const auto& sm = edits.getSourceMgr();
  std::map<std::pair<llvm::StringRef, unsigned>, std::string> sites;
  for (const auto& record : log) {
    TreeFileBuffer* const buffer = edits.BufferForPath(record.writer->path);
    if (!buffer) continue;
    const auto replacement = layout_.IncludeReplacement(record);
    // A repeated macro include can resolve to several headers. All can
    // keep the original macro, or all must need the same replacement.
    const auto [it, first] =
        sites.try_emplace({record.writer->path, record.offset}, replacement);
    if (!first && it->second != replacement) {
      const auto line =
          sm.getSpellingLineNumber(record.visits.front().operand.getBegin());
      return Fail(
          error, "include directive in '" + record.writer->path + "' at line " +
                     std::to_string(line) +
                     " needs different rewrites on repeated inclusions");
    }
    if (replacement.empty()) continue;
    for (const auto& visit : record.visits)
      if (!buffer->ReplaceWithLineResnap(visit.operand, replacement))
        return Fail(error, "cannot rewrite the include of '" +
                               record.target->path + "' in '" +
                               record.writer->path + "'");
  }

  rewrite(edits);
  edits.FlushMacroSplices();

  // The first TU that sees a file owns it. A header shared by multiple
  // TUs must render identically in all of them, even when their macro
  // definitions differ.
  const std::string tu = CanonicalPath(
      sm.getFilename(sm.getLocForStartOfFile(sm.getMainFileID())));
  for (const auto& [path, buffer] : edits.buffers()) {
    const auto it = rendered_.lower_bound(path);
    const bool first = it == rendered_.end() || it->first != path;
    if (!first && buffer.UneditedCopyOf(it->second.content)) continue;
    auto bytes = buffer.Render(error);
    if (!bytes) return false;
    if (first)
      rendered_.emplace_hint(
          it, path, File{std::move(*bytes), tu, layout_.TreeKey(path)});
    else if (const auto& file = it->second; file.content != *bytes)
      return Fail(error,
                  "mirrored file '" + path +
                      "' is rewritten differently by translation units '" +
                      file.owner + "' and '" + tu +
                      "'; a file shared across translation units must rewrite "
                      "identically in each (divergence can only come from "
                      "context-dependent rewrites such as a macro expanding "
                      "differently per translation unit)");
  }
  return true;
}

std::vector<std::string> TreeWriter::ExternalBuckets() const {
  std::set<std::string> buckets;
  for (const auto& [path, file] : rendered_)
    if (!layout_.InRoot(path))
      buckets.insert(llvm::sys::path::parent_path(file.key).str());
  return {buckets.begin(), buckets.end()};
}

constexpr char kOwnershipManifestName[] = ".tapa-tree-manifest";
constexpr char kOwnershipManifestHeader[] = "tapa-tree-ownership-v1\n";

namespace {

struct TreeEntry {
  const std::string* source = nullptr;
  bool owned = false;      // Listed in the previous manifest.
  bool required = false;   // Ancestor of a current file.
  bool directory = false;  // Existing directory in the output tree.
};
using TreePaths = std::map<llvm::StringRef, TreeEntry>;

// Reads the files TAPA owned on the previous run. An absent manifest means
// that this directory has no TAPA-owned files yet; an unrecognized existing
// manifest is a collision, not permission to adopt the directory.
bool ReadOwnershipManifest(const std::string& path, TreePaths& paths,
                           std::unique_ptr<llvm::MemoryBuffer>& previous,
                           std::string* error) {
  llvm::sys::fs::file_status status;
  std::error_code ec = llvm::sys::fs::status(path, status, /*follow=*/false);
  if (ec == std::errc::no_such_file_or_directory) return true;
  if (ec)
    return Fail(error, "cannot inspect ownership manifest '" + path +
                           "': " + ec.message());
  if (status.type() != llvm::sys::fs::file_type::regular_file)
    return Fail(error,
                "ownership manifest '" + path + "' is not a regular file");
  auto buffer = llvm::MemoryBuffer::getFile(path);
  if (!buffer)
    return Fail(error, "cannot read ownership manifest '" + path +
                           "': " + buffer.getError().message());
  previous = std::move(*buffer);
  llvm::StringRef rest = previous->getBuffer();
  if (!rest.consume_front(kOwnershipManifestHeader))
    return Fail(error,
                "ownership manifest '" + path + "' has an unrecognized format");
  while (!rest.empty()) {
    const size_t end = rest.find('\n');
    if (end == llvm::StringRef::npos || end == 0)
      return Fail(error, "ownership manifest '" + path + "' is malformed");
    paths[rest.take_front(end)].owned = true;
    rest = rest.substr(end + 1);
  }
  return true;
}

}  // namespace

bool TreeWriter::Write(std::string* error) const {
  // Borrow keys from the current files and the previous manifest. Check
  // source collisions first, then check the tree in key order.
  std::unique_ptr<llvm::MemoryBuffer> previous;
  TreePaths paths;
  for (const auto& [path, file] : rendered_) {
    const auto [it, fresh] = paths.emplace(file.key, TreeEntry{&path});
    if (!fresh)
      return Fail(
          error, "two distinct files map to the same rewritten-tree path '" +
                     file.key + "': '" + *it->second.source + "' and '" + path +
                     "'");
  }
  const auto destination = [&](llvm::StringRef key) {
    llvm::SmallString<256> path(out_root_);
    llvm::sys::path::append(path, key);
    return path.str().str();
  };
  const auto manifest = destination(kOwnershipManifestName);
  if (!ReadOwnershipManifest(manifest, paths, previous, error)) return false;

  // Include every parent in the same index. A parent always sorts before
  // the current key, so inserting one here cannot extend this traversal.
  std::string contents = kOwnershipManifestHeader;
  for (const auto& [key, entry] : paths) {
    if (key.split('/').first == kOwnershipManifestName)
      return Fail(error, "rewritten-tree path '" + key.str() +
                             "' collides with TAPA's ownership manifest");
    if (entry.source) contents.append(key).push_back('\n');
    for (const auto name : llvm::split(key, '/')) {
      if (name.empty() || name == "." || name == ".." || name.contains('\0') ||
          name.contains('\n'))
        return Fail(error, "invalid rewritten-tree path '" + key.str() + "'");
      if (name.end() != key.end())
        paths[key.take_front(name.end() - key.begin())].required |=
            entry.source != nullptr;
    }
  }

  // Inspect each path once and only through real directories. Check
  // every destination before pruning, including a stale symlink that
  // will give way to a directory in this run.
  namespace fs = llvm::sys::fs;
  std::vector<std::string> stale;
  for (auto& [key, entry] : paths) {
    if (entry.source && entry.required)
      return Fail(error, "rewritten-tree path '" + key.str() +
                             "' needs to be both a file and a directory");
    const auto parent = llvm::sys::path::parent_path(key);
    if (!parent.empty() && !paths.at(parent).directory) continue;
    auto out = destination(key);
    fs::file_status status;
    const auto ec = fs::status(out, status, /*follow=*/false);
    if (ec == std::errc::no_such_file_or_directory) continue;
    if (ec) return Fail(error, "cannot inspect '" + out + "': " + ec.message());
    entry.directory = fs::is_directory(status);
    if (entry.directory && !entry.source) continue;
    if (!entry.owned) {
      if (entry.source || entry.required)
        return Fail(error, "refusing to overwrite unowned path '" + out + "'");
    } else if (!entry.source) {
      stale.push_back(std::move(out));
    } else if (!fs::is_regular_file(status)) {
      return Fail(error, "cannot write '" + out +
                             "': the owned path is not a regular file");
    }
  }
  for (const auto& path : stale)
    if (auto ec = fs::remove(path))
      return Fail(error, "cannot prune '" + path + "': " + ec.message());

  // Write only changed bytes, then publish the manifest last.
  const auto write = [&](const std::string& path, llvm::StringRef content) {
    if (const auto existing = llvm::MemoryBuffer::getFile(path);
        existing && (*existing)->getBuffer() == content)
      return true;
    const auto parent = llvm::sys::path::parent_path(path);
    if (std::error_code ec = llvm::sys::fs::create_directories(parent))
      return Fail(error, "cannot create directory '" + parent.str() +
                             "': " + ec.message());
    std::error_code ec;
    llvm::raw_fd_ostream stream(path, ec);
    if (!ec) {
      stream << content;
      stream.close();
      ec = stream.error();
      // LLVM treats an unconsumed stream error as fatal.
      stream.clear_error();
    }
    if (!ec) return true;
    const char* label = path == manifest ? "cannot write ownership manifest '"
                                         : "cannot write '";
    return Fail(error, label + path + "': " + ec.message());
  };
  for (const auto& [path, file] : rendered_) {
    if (!write(destination(file.key), file.content)) return false;
  }
  return write(manifest, contents);
}

}  // namespace tapa::cc
