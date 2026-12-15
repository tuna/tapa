#include "tree_writer.h"

#include <cassert>
#include <set>
#include <utility>

#include "clang/AST/ASTContext.h"
#include "clang/Basic/SourceManager.h"
#include "llvm/ADT/ArrayRef.h"
#include "llvm/ADT/SmallString.h"
#include "llvm/ADT/StringRef.h"
#include "llvm/Support/FileSystem.h"
#include "llvm/Support/MemoryBuffer.h"
#include "llvm/Support/Path.h"
#include "llvm/Support/SHA256.h"
#include "llvm/Support/raw_ostream.h"

namespace tapa::cc {

std::string CanonicalPath(llvm::StringRef name) {
  llvm::SmallString<256> real;
  if (!llvm::sys::fs::real_path(name, real)) return real.str().str();
  return name.str();
}

// ── Include recording ─────────────────────────────────────────────────────

IncludeRecorder::IncludeRecorder(clang::SourceManager& sm,
                                 std::vector<IncludeDirective>* log)
    : pending_(log->size()), sm_(sm), log_(log) {
  for (size_t i = 0; i < log_->size(); ++i) Remember((*log_)[i], i);
}

// A repeated header can resolve the same macro include differently.
size_t IncludeRecorder::Remember(const IncludeDirective& record, size_t index) {
  return sites_
      .try_emplace({record.offset, record.writing_file, record.spelling,
                    record.resolved, record.angled},
                   index)
      .first->second;
}

void IncludeRecorder::LexedFileChanged(clang::FileID file,
                                       LexedFileChangeReason reason,
                                       clang::SrcMgr::CharacteristicKind,
                                       clang::FileID, clang::SourceLocation) {
  if (reason != LexedFileChangeReason::EnterFile || pending_ >= log_->size())
    return;
  auto& record = (*log_)[pending_];
  pending_ = log_->size();
  if (record.resolved_entry &&
      record.resolved_entry == sm_.getFileEntryRefForID(file))
    record.entries.push_back(file);
}

void IncludeRecorder::InclusionDirective(
    clang::SourceLocation hash_loc, const clang::Token& include_tok,
    llvm::StringRef file_name, bool is_angled,
    clang::CharSourceRange filename_range, clang::OptionalFileEntryRef file,
    llvm::StringRef, llvm::StringRef, const clang::Module*, bool,
    clang::SrcMgr::CharacteristicKind file_type) {
  clang::OptionalFileEntryRef writing =
      sm_.getFileEntryRefForID(sm_.getFileID(hash_loc));
  pending_ = log_->size();
  if (!writing) return;  // built-in virtual buffers carry no file entry

  const auto path = [&](llvm::StringRef name) -> const std::string& {
    auto [it, fresh] = paths_.try_emplace(name.str());
    if (fresh) it->second = CanonicalPath(name);
    return it->second;
  };
  IncludeDirective record;
  record.writing_file = path(writing->getName());
  record.offset = sm_.getFileOffset(hash_loc);
  record.spelling = file_name.str();
  record.angled = is_angled;
  if (const auto* id = include_tok.getIdentifierInfo())
    record.include_next = id->getPPKeywordID() == clang::tok::pp_include_next;
  // The characteristic kind is the include lookup's own verdict on the
  // search entry used: C_User for -I and includer-relative quoted
  // lookups, C_System/C_ExternCSystem for -isystem-style entries.
  record.from_system_search = file_type == clang::SrcMgr::C_System ||
                              file_type == clang::SrcMgr::C_ExternCSystem;
  // A computed header name belongs to the preprocessor. Its spelling
  // can be in a file with no parser tokens at all.
  record.filename_range = sm_.getExpansionRange(filename_range);
  if (file) {
    record.resolved = path(file->getName());
    record.resolved_entry = file;
  }
  pending_ = Remember(record, log_->size());
  if (pending_ == log_->size()) log_->push_back(std::move(record));
}

MirroredFiles MirrorFiles(clang::ASTContext& ctx,
                          const std::vector<std::string>& main_files,
                          const std::vector<IncludeDirective>& log) {
  clang::SourceManager& sm = ctx.getSourceManager();
  // Both frontend passes use this predicate so indexing and tree
  // materialization agree about whether a source file is user code.
  std::set<llvm::StringRef> mirrored(main_files.begin(), main_files.end());
  for (const IncludeDirective& record : log) {
    if (!record.resolved.empty() && !record.from_system_search) {
      mirrored.insert(record.resolved);
    }
  }
  MirroredFiles files;
  if (const auto main = sm.getFileEntryRefForID(sm.getMainFileID()))
    files[CanonicalPath(main->getName())].insert(sm.getMainFileID());
  for (const auto& record : log) {
    if (mirrored.count(record.writing_file))
      files[record.writing_file].insert(
          sm.getFileID(record.filename_range.getBegin()));
    if (!record.resolved_entry || !mirrored.count(record.resolved)) continue;
    auto& ids = files[record.resolved];
    ids.insert(record.entries.begin(), record.entries.end());
    // Even a guard-skipped header contributes its source.
    if (ids.empty())
      ids.insert(
          sm.getOrCreateFileID(*record.resolved_entry, clang::SrcMgr::C_User));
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

static std::string ExternalBucket(llvm::StringRef abs_path) {
  llvm::SHA256 sha;
  sha.update(abs_path);
  const auto digest = sha.final();
  return "_external/" + llvm::toHex(llvm::ArrayRef(digest).take_front(4),
                                    /*LowerCase=*/true);
}

std::string TreeLayout::ExternalKey(llvm::StringRef abs_path) {
  return (ExternalBucket(abs_path) + "/" + llvm::sys::path::filename(abs_path))
      .str();
}

std::string TreeLayout::TreeKey(llvm::StringRef abs_path) const {
  return InRoot(abs_path) ? InRootKey(abs_path) : ExternalKey(abs_path);
}

void TreeLayout::Index(llvm::StringRef abs_path) {
  const auto [entry, fresh] = search_.try_emplace(TreeKey(abs_path));
  if (fresh && !InRoot(abs_path))
    buckets_.insert(llvm::sys::path::parent_path(entry->first).str());
}

void TreeLayout::IndexBuckets() {
  if (buckets_.empty()) return;
  // Tree keys are already in bucket order. Add bare names only after all
  // root keys, including any user files inside a bucket, are known.
  for (const auto& [key, dir] : search_) {
    const auto bucket = llvm::sys::path::parent_path(key).str();
    if (buckets_.count(bucket))
      search_.try_emplace(llvm::sys::path::filename(key).str(), bucket);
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
  if (record.resolved.empty() || record.from_system_search) return {};
  const auto resolves_from = [&](llvm::StringRef dir) {
    llvm::SmallString<256> path(dir);
    llvm::sys::path::append(path, record.spelling);
    llvm::sys::path::remove_dots(path, /*remove_dot_dot=*/true);
    return path.str() == record.resolved;
  };
  const bool in_root = InRoot(record.resolved);
  const auto key = TreeKey(record.resolved);
  if (!record.angled) {
    // Two in-root files keep their positions relative to each other.
    if (in_root && InRoot(record.writing_file) &&
        resolves_from(llvm::sys::path::parent_path(record.writing_file)))
      return {};
    // A quoted key tries the includer's directory before the tree root.
    // If that finds a different mirrored file, name the target directly.
    const auto writer = TreeKey(record.writing_file);
    const auto dir = llvm::sys::path::parent_path(writer);
    if (!record.include_next && !dir.empty() &&
        search_.count((dir + "/" + key).str()))
      return "\"" + RelativeKey(key, dir) + "\"";
  }
  if (in_root) {
    if (resolves_from(src_root_)) return {};
  } else if (record.angled &&
             record.spelling == llvm::sys::path::filename(key)) {
    // #include_next resumes a search instead of starting at the root.
    const auto first = search_.find(record.spelling);
    if (record.include_next || first == search_.end() ||
        first->second == llvm::sys::path::parent_path(key))
      return {};
  }
  return record.angled ? "<" + key + ">" : "\"" + key + "\"";
}

[[nodiscard]] static bool Fail(std::string* error, std::string message) {
  *error = std::move(message);
  return false;
}

bool TreeLayout::Register(const std::string& abs_path, std::string* key,
                          std::string* error) {
  std::string assigned = TreeKey(abs_path);
  const auto [owned, inserted] = key_to_path_.try_emplace(assigned, abs_path);
  if (!inserted && owned->second != abs_path)
    return Fail(error,
                "two distinct files map to the same rewritten-tree path '" +
                    assigned + "': '" + owned->second + "' and '" + abs_path +
                    "'");
  *key = std::move(assigned);
  return true;
}

const std::string* TreeLayout::KeyOf(llvm::StringRef abs_path) const {
  const auto it = key_to_path_.find(TreeKey(abs_path));
  return it != key_to_path_.end() && it->second == abs_path ? &it->first
                                                            : nullptr;
}

// ── The writer ────────────────────────────────────────────────────────────

TreeWriter::TreeWriter(std::string out_root,
                       std::vector<std::string> main_files)
    : out_root_(std::move(out_root)),
      main_files_(std::move(main_files)),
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
                       std::string* error) {
  if (rendered_.empty()) layout_.IndexBuckets();
  edits.FlushMacroSplices();
  const auto& sm = edits.getSourceMgr();
  std::map<std::pair<llvm::StringRef, unsigned>, std::string> sites;
  for (const auto& record : log) {
    TreeFileBuffer* const buffer = edits.BufferForPath(record.writing_file);
    if (!buffer) continue;
    const auto replacement = layout_.IncludeReplacement(record);
    // A repeated macro include can resolve to several headers. All can
    // keep the original macro, or all must need the same replacement.
    const auto [it, first] =
        sites.try_emplace({record.writing_file, record.offset}, replacement);
    if (!first && it->second != replacement) {
      const auto line =
          sm.getSpellingLineNumber(record.filename_range.getBegin());
      return Fail(
          error, "include directive in '" + record.writing_file + "' at line " +
                     std::to_string(line) +
                     " needs different rewrites on repeated inclusions");
    }
    if (!first || replacement.empty()) continue;
    if (!buffer->ReplaceWithLineResnap(record.filename_range, replacement))
      return Fail(error, "cannot rewrite the include of '" + record.resolved +
                             "' in '" + record.writing_file + "'");
  }

  // The first TU that sees a file owns it. A header shared by multiple
  // TUs must render identically in all of them, even when their macro
  // definitions differ.
  const std::string tu = CanonicalPath(
      sm.getFilename(sm.getLocForStartOfFile(sm.getMainFileID())));
  for (const auto& [path, buffer] : edits.buffers()) {
    auto bytes = buffer.Render(error);
    if (!bytes) return false;
    const auto [it, inserted] = rendered_.try_emplace(path);
    auto& file = it->second;
    if (inserted) {
      file = {std::move(*bytes), tu, {}};
      continue;
    }
    if (file.content != *bytes)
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
    if (!layout_.InRoot(path)) buckets.insert(ExternalBucket(path));
  return {buckets.begin(), buckets.end()};
}

constexpr char kOwnershipManifestName[] = ".tapa-tree-manifest";
constexpr char kOwnershipManifestHeader[] = "tapa-tree-ownership-v1\n";

namespace {

// Reads the files TAPA owned on the previous run. An absent manifest means
// that this directory has no TAPA-owned files yet; an unrecognized existing
// manifest is a collision, not permission to adopt the directory.
bool ReadOwnershipManifest(const std::string& path,
                           std::set<std::string>* owned, std::string* error) {
  llvm::sys::fs::file_status status;
  std::error_code ec = llvm::sys::fs::status(path, status, /*follow=*/false);
  if (ec == std::errc::no_such_file_or_directory) return true;
  if (ec)
    return Fail(error, "cannot inspect ownership manifest '" + path +
                           "': " + ec.message());
  if (status.type() != llvm::sys::fs::file_type::regular_file)
    return Fail(error,
                "ownership manifest '" + path + "' is not a regular file");
  const auto buffer = llvm::MemoryBuffer::getFile(path);
  if (!buffer)
    return Fail(error, "cannot read ownership manifest '" + path +
                           "': " + buffer.getError().message());
  llvm::StringRef rest = (*buffer)->getBuffer();
  if (!rest.consume_front(kOwnershipManifestHeader))
    return Fail(error,
                "ownership manifest '" + path + "' has an unrecognized format");
  while (!rest.empty()) {
    const size_t end = rest.find('\n');
    if (end == llvm::StringRef::npos || end == 0)
      return Fail(error, "ownership manifest '" + path + "' is malformed");
    owned->insert(rest.substr(0, end).str());
    rest = rest.substr(end + 1);
  }
  return true;
}

bool HasOwnedPrefix(const std::set<std::string>& owned,
                    const std::string& prefix) {
  const auto it = owned.lower_bound(prefix);
  return it != owned.end() && llvm::StringRef(*it).starts_with(prefix);
}

// Prunes only stale files recorded in TAPA's previous ownership manifest.
// Unlisted files and all directories are left alone: -emit-dir may be an
// arbitrary existing directory. Symlinks are never followed; a previously
// owned link is just a file entry that may be removed.
bool PruneDirectory(const std::string& dir, const std::string& prefix,
                    const std::set<std::string>& owned,
                    const TreeLayout& layout, std::string* error) {
  if (owned.empty()) return true;
  std::error_code ec;
  llvm::sys::fs::directory_iterator it(dir, ec);
  if (ec) {
    if (ec == std::errc::no_such_file_or_directory) return true;
    return Fail(error, "cannot scan '" + dir + "': " + ec.message());
  }
  for (; it != llvm::sys::fs::directory_iterator(); it = it.increment(ec)) {
    if (ec) break;
    const std::string path = it->path();
    std::string key = (prefix + llvm::sys::path::filename(path)).str();
    llvm::sys::fs::file_status status;
    if ((ec = llvm::sys::fs::status(path, status, /*follow=*/false))) break;
    if (status.type() == llvm::sys::fs::file_type::directory_file) {
      key += '/';
      if (HasOwnedPrefix(owned, key) &&
          !PruneDirectory(path, key, owned, layout, error))
        return false;
    } else if (owned.count(key) && !layout.registered_paths().count(key)) {
      ec = llvm::sys::fs::remove(path);
    }
    if (ec) break;
  }
  if (ec) return Fail(error, "cannot prune '" + dir + "': " + ec.message());
  return true;
}

}  // namespace

bool TreeWriter::Write(std::string* error) {
  for (auto& [path, file] : rendered_)
    if (!layout_.Register(path, &file.key, error)) return false;
  const auto destination = [&](llvm::StringRef key) {
    llvm::SmallString<256> path(out_root_);
    llvm::sys::path::append(path, key);
    return path.str().str();
  };
  const auto manifest = destination(kOwnershipManifestName);
  std::set<std::string> owned;
  if (!ReadOwnershipManifest(manifest, &owned, error)) return false;

  const std::string manifest_prefix = std::string(kOwnershipManifestName) + "/";
  std::string contents = kOwnershipManifestHeader;
  for (const auto& [key, path] : layout_.registered_paths()) {
    if (key == kOwnershipManifestName ||
        llvm::StringRef(key).starts_with(manifest_prefix))
      return Fail(error, "rewritten-tree path '" + key +
                             "' collides with TAPA's ownership manifest");
    contents.append(key).push_back('\n');
  }

  // Check every destination before pruning or writing anything. In
  // particular, equal bytes do not make an existing unowned file ours.
  for (const auto& [path, file] : rendered_) {
    const auto out = destination(file.key);
    llvm::sys::fs::file_status status;
    const std::error_code ec =
        llvm::sys::fs::status(out, status, /*follow=*/false);
    if (ec == std::errc::no_such_file_or_directory ||
        ec == std::errc::not_a_directory) {
      continue;
    }
    if (ec) return Fail(error, "cannot inspect '" + out + "': " + ec.message());
    if (!llvm::sys::fs::exists(status)) continue;
    if (owned.count(file.key) == 0)
      return Fail(error, "refusing to overwrite unowned path '" + out + "'");
    if (status.type() != llvm::sys::fs::file_type::regular_file)
      return Fail(error, "cannot write '" + out +
                             "': the owned path is not a regular file");
  }

  // The mirror is a pure function of this run's inputs, but only files TAPA
  // itself wrote on an earlier run are eligible for stale pruning.
  if (!PruneDirectory(out_root_, "", owned, layout_, error)) return false;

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
