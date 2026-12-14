#include "tree_writer.h"

#include <array>
#include <cassert>
#include <set>
#include <utility>

#include "clang/AST/ASTContext.h"
#include "clang/Basic/SourceManager.h"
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
    clang::SourceLocation hash_loc, const clang::Token&,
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

std::string TreeLayout::ExternalKey(llvm::StringRef abs_path) {
  llvm::SHA256 sha;
  sha.update(abs_path);
  const std::array<uint8_t, 32> digest = sha.final();
  const std::string hex = llvm::toHex(digest, /*LowerCase=*/true);
  return (llvm::Twine("_external/") + llvm::StringRef(hex).substr(0, 8) + "/" +
          llvm::sys::path::filename(abs_path, llvm::sys::path::Style::native))
      .str();
}

std::string TreeLayout::TreeKey(llvm::StringRef abs_path) const {
  return InRoot(abs_path) ? InRootKey(abs_path) : ExternalKey(abs_path);
}

bool TreeLayout::ResolvesAsWritten(const IncludeDirective& record) const {
  const auto joined = [](llvm::StringRef dir, llvm::StringRef spelling) {
    llvm::SmallString<256> path(dir);
    llvm::sys::path::append(path, spelling);
    llvm::sys::path::remove_dots(path, /*remove_dot_dot=*/true);
    return path.str().str();
  };
  if (!InRoot(record.resolved)) {
    // A quoted spelling always moves to the bucket's key; an angled one
    // resolves through the bucket directory the manifest lists, which
    // holds the file under its bare name.
    return record.angled &&
           record.spelling == llvm::sys::path::filename(record.resolved);
  }
  // In the root, both files keep their relative position, and the tree
  // root itself is on the include path; a directory the user's own `-I`
  // reached is neither.
  if (!record.angled && InRoot(record.writing_file) &&
      joined(llvm::sys::path::parent_path(record.writing_file),
             record.spelling) == record.resolved) {
    return true;
  }
  return joined(src_root_, record.spelling) == record.resolved;
}

[[nodiscard]] static bool Fail(std::string* error, std::string message) {
  *error = std::move(message);
  return false;
}

bool TreeLayout::Register(const std::string& abs_path, std::string* key,
                          std::string* error) {
  const std::string assigned = TreeKey(abs_path);
  const auto [owned, inserted] = key_to_path_.emplace(assigned, abs_path);
  if (!inserted && owned->second != abs_path)
    return Fail(error,
                "two distinct files map to the same rewritten-tree path '" +
                    assigned + "': '" + owned->second + "' and '" + abs_path +
                    "'");
  *key = assigned;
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

bool TreeWriter::AddTu(EditSink& edits,
                       const std::vector<IncludeDirective>& log,
                       std::string* error) {
  edits.FlushMacroSplices();
  const auto& sm = edits.getSourceMgr();
  // Include-line rewriting: an include of a mirrored file whose spelling
  // the mirror does not resolve as written moves to the file's tree key
  // (the tree root is on the include path, so it resolves), keeping its
  // quotes or brackets: every quoted include of an out-of-root mirror, and
  // any include that reached its target through a user `-I` directory. The
  // rest keep what the user wrote. These edits share the same per-file
  // buffers as the caller's decl rewrites.
  std::map<std::pair<llvm::StringRef, unsigned>, std::string> sites;
  for (const auto& record : log) {
    TreeFileBuffer* const buffer = edits.BufferForPath(record.writing_file);
    if (!buffer) continue;
    std::string replacement;
    if (!record.resolved.empty() && !record.from_system_search &&
        !layout_.ResolvesAsWritten(record)) {
      const auto key = layout_.TreeKey(record.resolved);
      replacement = record.angled ? "<" + key + ">" : "\"" + key + "\"";
    }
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
  for (const auto& [path, file] : rendered_) {
    (void)file;
    if (layout_.InRoot(path)) continue;
    buckets.insert(llvm::sys::path::parent_path(TreeLayout::ExternalKey(path),
                                                llvm::sys::path::Style::native)
                       .str());
  }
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
                    const std::set<std::string>& keys, std::string* error) {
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
    const std::string name = llvm::sys::path::filename(path).str();
    llvm::sys::fs::file_status status;
    if ((ec = llvm::sys::fs::status(path, status, /*follow=*/false))) break;
    if (status.type() == llvm::sys::fs::file_type::directory_file) {
      const std::string child_prefix = prefix + name + "/";
      if (HasOwnedPrefix(owned, child_prefix) &&
          !PruneDirectory(path, child_prefix, owned, keys, error)) {
        return false;
      }
    } else if (owned.count(prefix + name) > 0 &&
               keys.count(prefix + name) == 0) {
      ec = llvm::sys::fs::remove(path);
    }
    if (ec) break;
  }
  if (ec) return Fail(error, "cannot prune '" + dir + "': " + ec.message());
  return true;
}

}  // namespace

bool TreeWriter::Write(std::string* error) {
  std::set<std::string> keys;
  for (auto& [path, file] : rendered_) {
    if (!layout_.Register(path, &file.key, error)) return false;
    keys.insert(file.key);
  }
  const auto destination = [&](llvm::StringRef key) {
    llvm::SmallString<256> path(out_root_);
    llvm::sys::path::append(path, key);
    return path.str().str();
  };
  const auto manifest = destination(kOwnershipManifestName);
  std::set<std::string> owned;
  if (!ReadOwnershipManifest(manifest, &owned, error)) return false;

  const std::string manifest_prefix = std::string(kOwnershipManifestName) + "/";
  for (const std::string& key : keys) {
    if (key == kOwnershipManifestName ||
        llvm::StringRef(key).starts_with(manifest_prefix))
      return Fail(error, "rewritten-tree path '" + key +
                             "' collides with TAPA's ownership manifest");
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
  if (!PruneDirectory(out_root_, "", owned, keys, error)) return false;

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
  std::string contents = kOwnershipManifestHeader;
  for (const auto& key : keys) contents.append(key).push_back('\n');
  return write(manifest, contents);
}

}  // namespace tapa::cc
