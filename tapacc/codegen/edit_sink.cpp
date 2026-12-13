#include "edit_sink.h"

#include <algorithm>
#include <utility>

#include "clang/Basic/Diagnostic.h"
#include "clang/Lex/Lexer.h"
#include "llvm/ADT/STLExtras.h"
#include "llvm/Support/raw_ostream.h"

#include "frontend/diag.h"

namespace tapa::cc {

// Preserve insertions at both edges and consume edits inside a replacement.
// Return the original span for line bookkeeping.
static std::optional<unsigned> ReplaceFileRange(clang::Rewriter& rewriter,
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

// ── Per-file buffer with #line re-snap ────────────────────────────────────

namespace {

// Writes the identity of original text at `loc`. In an ordinary file the
// mirror keeps using its canonical physical path. If a user #line directive
// remaps either component, the presumed identity is authoritative so the
// generated marker preserves both __FILE__ and __LINE__.
void WriteOriginalLineIdentity(llvm::raw_ostream& os,
                               const clang::SourceManager& sm,
                               clang::SourceLocation loc,
                               const std::string& physical_path) {
  const clang::PresumedLoc presumed = sm.getPresumedLoc(loc);
  const clang::PresumedLoc physical =
      sm.getPresumedLoc(loc, /*UseLineDirectives=*/false);
  const bool remapped =
      presumed.isValid() &&
      (!physical.isValid() || presumed.getLine() != physical.getLine() ||
       llvm::StringRef(presumed.getFilename()) != physical.getFilename());
  if (remapped) {
    os << presumed.getLine() << " \"" << presumed.getFilename() << "\"";
    return;
  }
  os << (presumed.isValid() ? presumed.getLine()
                            : sm.getSpellingLineNumber(loc))
     << " \"" << physical_path << "\"";
}

}  // namespace

bool TreeFileBuffer::ReplaceWithLineResnap(clang::CharSourceRange range,
                                           llvm::StringRef text) {
  const auto begin = range.getBegin();
  if (!begin.isFileID() || !files_.count(sm_.getFileID(begin))) return false;
  const auto composed = range.isCharRange() && begin == range.getEnd()
                            ? SyntheticLead(begin, text)
                            : text.str();
  const auto length = ReplaceFileRange(rewriter_, range, composed);
  return length && ResnapAfterEdit(begin, *length, composed);
}

std::string TreeFileBuffer::SyntheticLead(clang::SourceLocation begin,
                                          llvm::StringRef text) const {
  if (!begin.isFileID() || text.empty() || !text.contains('\n')) {
    return text.str();
  }
  // The leading newline keeps the marker on its own line whatever precedes
  // the anchor; the trailing one ends it. The anchor's presumed line names
  // the same user construct even when a #line directive remapped it.
  const clang::PresumedLoc presumed = sm_.getPresumedLoc(begin);
  const unsigned line = presumed.isValid() ? presumed.getLine()
                                           : sm_.getSpellingLineNumber(begin);
  return "\n#line " + std::to_string(line) + " \"tapa:" + abs_path_ + "\"\n" +
         text.str();
}

bool TreeFileBuffer::ResnapAfterEdit(clang::SourceLocation begin,
                                     unsigned length, llvm::StringRef text) {
  if (!begin.isFileID() || !files_.count(sm_.getFileID(begin))) return false;
  const auto file = sm_.getFileID(begin);
  const llvm::StringRef original = sm_.getBufferData(file);
  const unsigned begin_offset = sm_.getFileOffset(begin);
  const unsigned end_offset = begin_offset + length;
  const unsigned old_lines =
      llvm::count(original.substr(begin_offset, length), '\n');
  had_edits_ = true;
  if (files_.size() > 1) edits_.push_back({begin_offset, end_offset, file});
  if (old_lines == llvm::count(text, '\n')) return true;  // count preserved

  // The marker must start its own line and pin the line number of the
  // original character that follows the edit, in original coordinates
  // (every line-count change re-snaps immediately, so original numbering
  // stays the truth no matter what earlier edits did physically).
  const llvm::StringRef rest = original.substr(
      std::min(end_offset, static_cast<unsigned>(original.size())));
  if (rest.empty()) return true;  // nothing follows the edit
  unsigned marker_offset = end_offset;
  if (rest.front() == '\n') {
    // The edit ends exactly at a line boundary: pin the NEXT line from its
    // own start (the unchanged newline already terminates the last written
    // line).
    if (rest.size() == 1) return true;  // only the final newline follows
    marker_offset = end_offset + 1;
  }
  const clang::SourceLocation at =
      sm_.getLocForStartOfFile(file).getLocWithOffset(marker_offset);
  if (files_.size() > 1) edits_.push_back({marker_offset, marker_offset, file});
  std::string marker;
  llvm::raw_string_ostream os(marker);
  // The marker always starts its own line, unconditionally: another edit
  // recorded at the same offset (a helper's inline attribute, a guard edge)
  // can be emitted ahead of it, and a `#line` directive glued to prior
  // text is a syntax error. A leading blank line is legal and harmless;
  // pins are absolute.
  os << (begin_offset > 0 ? "\n" : "") << "#line ";
  WriteOriginalLineIdentity(os, sm_, at, abs_path_);
  os << "\n";
  // InsertTextAfter, not Before: an edit at the same offset (a pure
  // insertion's own marker) must land after the inserted text, and
  // RewriteBuffer maps equal offsets through that flag.
  rewriter_.InsertTextAfter(at, marker);
  return true;
}

std::optional<std::string> TreeFileBuffer::Render(std::string* error) const {
  // Untouched files are byte-identical copies of the original. An edited
  // file opens by adopting the original physical identity (`#line 1
  // "<abs>"`), so diagnostics and `__FILE__` in its untouched head cite the
  // user's source, not the mirror. This initial adoption deliberately
  // precedes any user #line directive; re-snap markers use presumed identity
  // for the original text after later edits.
  const auto first = *files_.begin();
  const auto original = sm_.getBufferData(first);
  if (!had_edits_) return original.str();
  std::string out = "#line 1 \"" + abs_path_ + "\"\n";
  if (edits_.empty()) {
    llvm::raw_string_ostream os(out);
    rewriter_.getEditBuffer(first).write(os);
    return out;
  }

  // Clang edits each inclusion in its own coordinates. Disjoint edits
  // compose directly. For an overlap, each contributing inclusion must
  // have rendered the same bytes (including insertions on either edge).
  auto edits = edits_;
  llvm::stable_sort(
      edits, [](const Edit& a, const Edit& b) { return a.begin < b.begin; });
  unsigned cursor = 0;
  for (size_t i = 0; i < edits.size();) {
    const auto begin = edits[i].begin;
    auto end = edits[i].end;
    std::set<clang::FileID> contributors;
    do {
      end = std::max(end, edits[i].end);
      contributors.insert(edits[i++].file);
    } while (i < edits.size() && edits[i].begin <= end);
    out += original.slice(cursor, begin);
    const auto render = [&](clang::FileID file) {
      auto start = sm_.getLocForStartOfFile(file);
      return rewriter_.getRewrittenText(clang::CharSourceRange::getCharRange(
          start.getLocWithOffset(begin), start.getLocWithOffset(end)));
    };
    const auto bytes = render(*contributors.begin());
    for (const auto file : contributors) {
      if (file != *contributors.begin() && render(file) != bytes) {
        if (error)
          *error = "mirrored file '" + abs_path_ + "' at line " +
                   std::to_string(sm_.getLineNumber(file, begin)) +
                   " needs different rewrites on repeated inclusions";
        return std::nullopt;
      }
    }
    out += bytes;
    cursor = end;
  }
  out += original.substr(cursor);
  return out;
}

EditSink::EditSink(clang::ASTContext& ctx, MirroredFiles files,
                   const clang::syntax::TokenBuffer* tokens,
                   std::vector<ExpansionPragma> pragmas)
    : ctx_(ctx), rewriter_(ctx.getSourceManager(), ctx.getLangOpts()) {
  if (tokens) splices_.emplace(*tokens, getSourceMgr(), std::move(pragmas));
  for (auto& [path, ids] : files) {
    auto& buffer = buffers_.try_emplace(path, rewriter_, std::move(ids), path)
                       .first->second;
    for (const auto file : buffer.files()) buffers_by_file_[file] = &buffer;
  }
}

EditSink::EditSink(const EditSink& original, clang::FileID file)
    : ctx_(original.ctx_),
      rewriter_(ctx_.getSourceManager(), ctx_.getLangOpts()),
      buffers_by_file_{{file, nullptr}} {
  if (original.splices_) splices_.emplace(original.splices_->Scratch());
}

TreeFileBuffer* EditSink::BufferForPath(const std::string& path) {
  const auto it = buffers_.find(path);
  return it == buffers_.end() ? nullptr : &it->second;
}

TreeFileBuffer* EditSink::BufferForLocation(clang::SourceLocation loc) {
  if (!loc.isFileID()) return nullptr;
  const auto it = buffers_by_file_.find(getSourceMgr().getFileID(loc));
  return it == buffers_by_file_.end() ? nullptr : it->second;
}

void EditSink::FlushMacroSplices() {
  if (!splices_) return;
  for (const auto* splice : splices_->Edited()) {
    TreeFileBuffer* const buffer =
        BufferForLocation(splice->invocation().getBegin());
    // An unmirrored spelling file was rejected when its edits arrived.
    if (buffer != nullptr) {
      buffer->ReplaceWithLineResnap(splice->invocation(), splice->Render());
    }
  }
}

// A file location must name a mirrored file; the splice of a macro-owned
// edit lands in its invocation's spelled file, which is under the same
// rule as a direct edit.
bool EditSink::Mirrored(clang::SourceLocation loc) {
  clang::SourceManager& sm = rewriter_.getSourceMgr();
  if (buffers_by_file_.count(sm.getFileID(loc)) != 0) return true;
  ReportCustomDiag(ctx_, clang::DiagnosticsEngine::Error, loc,
                   "cannot rewrite %0 in non-mirrored file '%1'")
      << construct_ << sm.getFilename(loc);
  return false;
}

// The splice a macro-owned edit at `loc` composes into. The residual
// impossible cases each get one precise diagnostic.
ExpansionSplice* EditSink::MacroSide(clang::SourceLocation loc) {
  if (!splices_) {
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

bool EditSink::CanRewrite(clang::SourceRange range) {
  const auto begin = range.getBegin(), end = range.getEnd();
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
  if (begin.isMacroID() != end.isMacroID()) {
    ReportCustomDiag(ctx_, clang::DiagnosticsEngine::Error,
                     begin.isMacroID() ? begin : end,
                     "cannot rewrite %0: its range spans from user source "
                     "into a macro expansion")
        << construct_;
    return true;
  }
  ExpansionSplice* splice = MacroSide(begin);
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
  // A run without a preprocessor recording still edits file source.
  auto [it, inserted] = unrecorded_.try_emplace(file);
  if (inserted)
    it->second = clang::syntax::tokenize(file, getSourceMgr(), getLangOpts());
  return it->second;
}

bool EditSink::Finish(clang::SourceLocation begin, unsigned length,
                      llvm::StringRef text, bool rejected) {
  if (rejected) return true;
  auto* buffer = BufferForLocation(begin);
  if (!buffer || buffer->ResnapAfterEdit(begin, length, text)) return false;
  ReportCustomDiag(ctx_, clang::DiagnosticsEngine::Error, begin,
                   "cannot maintain line fidelity while rewriting %0")
      << construct_;
  return true;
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
  if (!CanRewrite({begin, end})) return true;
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
  const auto* buffer = BufferForLocation(loc);
  const auto composed = buffer ? buffer->SyntheticLead(loc, text) : text.str();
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
  if (!splices_ || !range.getBegin().isFileID() || !range.getEnd().isFileID()) {
    return rewriter_.getRewrittenText(range);
  }
  // Until the final flush, a guard's signature stub must read edited
  // invocations wholly in range from their splices.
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
  for (const auto* splice : splices_->Edited()) {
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
