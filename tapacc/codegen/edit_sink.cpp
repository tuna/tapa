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
  if (begin.isMacroID() || range.getEnd().isMacroID()) return std::nullopt;
  range = clang::Lexer::getAsCharRange(range, sm, rewriter.getLangOpts());
  const auto end = range.getEnd();
  if (range.isInvalid() || !sm.isWrittenInSameFile(begin, end) || end < begin)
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
  const int current = rewriter.getRangeSize(range, span);
  if (current < 0 || rewriter.ReplaceText(begin, current, text))
    return std::nullopt;
  return sm.getFileOffset(end) - sm.getFileOffset(begin);
}

// ── Per-file buffer with #line re-snap ────────────────────────────────────

static std::string FormatLineMarker(unsigned line, llvm::StringRef path,
                                    bool new_line = false,
                                    llvm::StringRef generated = {}) {
  std::string marker;
  // 26 bytes cover the directive, ten digits and the synthetic prefix.
  marker.reserve(path.size() + generated.size() + 26);
  llvm::raw_string_ostream out(marker);
  if (new_line) out << '\n';
  out << "#line " << line << " \"";
  if (!generated.empty()) out << "tapa:";
  // #line takes an unevaluated string literal. Keep UTF-8 bytes as they
  // are and use simple escapes only. Separate adjacent question marks
  // so C++14 cannot turn them into a trigraph before lexing the string.
  size_t start = 0;
  for (size_t i = 0; i < path.size(); ++i) {
    const char c = path[i];
    if (c == '\\' || c == '"' || c == '\n' || c == '\r' ||
        (c == '?' && i && path[i - 1] == '?')) {
      const auto escaped = c == '\n' ? 'n' : c == '\r' ? 'r' : c;
      out << path.slice(start, i) << '\\' << escaped;
      start = i + 1;
    }
  }
  out << path.substr(start) << "\"\n" << generated;
  return marker;
}

// Synthetic text always uses the canonical path. For user text, honor
// #line when it changes either component of the physical identity.
std::string TreeFileBuffer::LineMarker(clang::SourceLocation at, bool new_line,
                                       llvm::StringRef generated) const {
  const auto presumed = sm_.getPresumedLoc(at);
  const auto line =
      presumed.isValid() ? presumed.getLine() : sm_.getSpellingLineNumber(at);
  llvm::StringRef path = abs_path_;
  if (generated.empty() && presumed.isValid()) {
    const auto physical = sm_.getPresumedLoc(at, /*UseLineDirectives=*/false);
    if (!physical.isValid() || line != physical.getLine() ||
        llvm::StringRef(presumed.getFilename()) != physical.getFilename())
      path = presumed.getFilename();
  }
  return FormatLineMarker(line, path, new_line, generated);
}

bool TreeFileBuffer::ReplaceWithLineResnap(clang::CharSourceRange range,
                                           llvm::StringRef text) {
  const auto begin = range.getBegin();
  if (!begin.isFileID() || !files_.count(sm_.getFileID(begin))) return false;
  std::string generated;
  if (range.isCharRange() && begin == range.getEnd()) {
    generated = SyntheticLead(begin, text);
    text = generated;
  }
  const auto length = ReplaceFileRange(rewriter_, range, text);
  return length && ResnapAfterEdit(begin, *length, text);
}

std::string TreeFileBuffer::SyntheticLead(clang::SourceLocation begin,
                                          llvm::StringRef text) const {
  if (!begin.isFileID() || !text.contains('\n')) return text.str();
  return LineMarker(begin, /*new_line=*/true, text);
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

  // If the original newline remains, pin the next line from its start.
  // No marker is needed when nothing else follows the edit.
  const unsigned marker =
      end_offset + original.substr(end_offset).starts_with('\n');
  if (marker >= original.size()) return true;
  const auto at = sm_.getLocForStartOfFile(file).getLocWithOffset(marker);
  if (files_.size() > 1) edits_.push_back({marker, marker, file});
  // Earlier edits at this offset must precede the marker. They can end
  // mid-line, so keep the directive on its own line.
  rewriter_.InsertTextAfter(at, LineMarker(at, begin_offset != 0));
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
  std::string out = FormatLineMarker(1, abs_path_);
  if (edits_.empty()) {
    const auto& buffer = rewriter_.getEditBuffer(first);
    out.reserve(out.size() + buffer.size());
    llvm::raw_string_ostream os(out);
    buffer.write(os);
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
                   const TokenRecording* recording)
    : ctx_(ctx),
      rewriter_(ctx.getSourceManager(), ctx.getLangOpts()),
      recording_(recording) {
  for (auto& [path, ids] : files) {
    auto& buffer = buffers_.try_emplace(path, rewriter_, std::move(ids), path)
                       .first->second;
    for (const auto file : buffer.files()) buffers_by_file_[file] = &buffer;
  }
}

EditSink::EditSink(const EditSink& original, clang::CharSourceRange definition,
                   llvm::ArrayRef<Replacement> inherited)
    : ctx_(original.ctx_),
      rewriter_(ctx_.getSourceManager(), ctx_.getLangOpts()),
      recording_(original.recording_),
      buffers_by_file_{
          {getSourceMgr().getFileID(definition.getBegin()), nullptr}} {
  for (const auto& [range, text] : inherited)
    if (definition.getAsRange().fullyContains(range.getBegin()))
      ReplaceText(range, text);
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

auto EditSink::EditedMacros(clang::SourceRange range) const {
  // A signature needs only invocations starting inside its file range.
  // Raw locations are ordered within a FileID. The final flush visits all.
  auto first = splices_.begin(), last = splices_.end();
  const auto begin = range.getBegin(), end = range.getEnd();
  if (range.isValid() && begin <= end &&
      getSourceMgr().isWrittenInSameFile(begin, end)) {
    first = splices_.lower_bound(begin);
    last = splices_.upper_bound(end);
  }
  return llvm::make_filter_range(
      llvm::make_range(first, last),
      [](const auto& entry) { return entry.second.has_edits(); });
}

void EditSink::FlushMacroSplices() {
  for (const auto& [begin, splice] : EditedMacros()) {
    // An unmirrored spelling file was rejected when its edits arrived.
    if (auto* buffer = BufferForLocation(begin))
      buffer->ReplaceWithLineResnap(splice.invocation(), splice.Render());
  }
}

// A file location must name a mirrored file; the splice of a macro-owned
// edit lands in its invocation's spelled file, which is under the same
// rule as a direct edit.
bool EditSink::Mirrored(clang::SourceLocation loc) {
  clang::SourceManager& sm = rewriter_.getSourceMgr();
  if (buffers_by_file_.count(sm.getFileID(loc)) != 0) return true;
  ErrorAt(ctx_, loc, "cannot rewrite %0 in non-mirrored file '%1'")
      << construct_ << sm.getFilename(loc);
  return false;
}

// The splice a macro-owned edit at `loc` composes into. The residual
// impossible cases each get one precise diagnostic.
ExpansionSplice* EditSink::MacroSide(clang::SourceLocation loc) {
  if (!recording_) {
    ErrorAt(ctx_, loc,
            "cannot rewrite %0 inside a macro expansion: this run "
            "recorded no token stream to expand it through")
        << construct_;
    return nullptr;
  }
  const auto key = getSourceMgr().getExpansionLoc(loc);
  const auto it = splices_.lower_bound(key);
  if (it != splices_.end() && it->first == key) return &it->second;
  std::string why;
  auto splice = recording_->SpliceFor(key, &why);
  if (!splice) {
    ReportSpliceReject(loc, why);
    return nullptr;
  }
  if (!Mirrored(key)) return nullptr;
  return &splices_.emplace_hint(it, key, std::move(*splice))->second;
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
  ErrorAt(ctx_, loc, "cannot rewrite %0 inside a macro expansion: %1")
      << construct_ << why.str();
}

// Routes one macro-owned edit through its splice; a splice that cannot
// compose it is the residual case and reports precisely here.
bool EditSink::ViaSplice(SpliceEdit edit, clang::SourceRange range,
                         llvm::StringRef text) {
  const auto begin = range.getBegin(), end = range.getEnd();
  if (begin.isMacroID() != end.isMacroID()) {
    ErrorAt(ctx_, begin.isMacroID() ? begin : end,
            "cannot rewrite %0: its range spans from user source "
            "into a macro expansion")
        << construct_;
    return true;
  }
  ExpansionSplice* splice = MacroSide(begin);
  if (splice == nullptr) return true;
  std::string why;
  if (splice->Apply(edit, range, text, &why)) return false;
  ReportSpliceReject(begin, why);
  return true;
}

std::string EditSink::TokenText(clang::SourceRange range) const {
  const auto& sm = getSourceMgr();
  auto text =
      clang::Lexer::getSourceText(clang::CharSourceRange::getTokenRange(range),
                                  sm, getLangOpts())
          .str();
  if (text.empty() && recording_) {
    for (const auto& token : recording_->tokens.expandedTokens(range)) {
      if (!text.empty()) text += ' ';
      text += token.text(sm);
    }
  }
  return text;
}

TokenView EditSink::TokensAt(clang::SourceLocation loc, bool expanded) {
  const auto& sm = getSourceMgr();
  if (expanded && recording_) return {recording_->tokens.expandedTokens(), sm};
  if (loc.isMacroID()) {
    if (auto* splice = MacroSide(loc)) return splice->tokens();
    return {{}, sm};
  }
  const auto file = sm.getFileID(loc);
  if (recording_) return {recording_->tokens.spelledTokens(file), sm};
  // A run without a preprocessor recording still edits file source.
  auto [it, inserted] = unrecorded_.try_emplace(file);
  if (inserted) it->second = clang::syntax::tokenize(file, sm, getLangOpts());
  return {it->second, sm};
}

bool EditSink::Finish(clang::SourceLocation begin, unsigned length,
                      llvm::StringRef text, bool rejected) {
  if (rejected) return true;
  auto* buffer = BufferForLocation(begin);
  if (!buffer || buffer->ResnapAfterEdit(begin, length, text)) return false;
  ErrorAt(ctx_, begin, "cannot maintain line fidelity while rewriting %0")
      << construct_;
  return true;
}

bool EditSink::ReplaceText(clang::CharSourceRange range, llvm::StringRef text) {
  const auto begin = range.getBegin();
  auto end = range.getEnd();
  // The splice takes inclusive token anchors.
  if (range.isCharRange() && begin != end) end = end.getLocWithOffset(-1);
  if (begin.isMacroID() || end.isMacroID())
    return ViaSplice(SpliceEdit::kReplace, {begin, end}, text);
  if (!CanRewrite({begin, end})) return true;
  const auto length = ReplaceFileRange(rewriter_, range, text);
  if (!length) {
    ErrorAt(ctx_, begin,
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
    return ViaSplice(SpliceEdit::kBefore, loc, text);
  }
  if (!Mirrored(loc)) return true;
  const auto* buffer = BufferForLocation(loc);
  const auto composed = buffer ? buffer->SyntheticLead(loc, text) : text.str();
  return Finish(loc, 0, composed, rewriter_.InsertText(loc, composed, after));
}

bool EditSink::InsertTextAfterToken(clang::SourceLocation loc,
                                    llvm::StringRef text) {
  if (loc.isMacroID()) return ViaSplice(SpliceEdit::kAfter, loc, text);
  return InsertTextAfter(
      clang::Lexer::getLocForEndOfToken(loc, 0, getSourceMgr(), getLangOpts()),
      text);
}

std::string EditSink::getRewrittenText(clang::CharSourceRange range) const {
  if (!recording_ || !range.getBegin().isFileID() ||
      !range.getEnd().isFileID()) {
    return rewriter_.getRewrittenText(range);
  }
  // Until the final flush, a guard's signature stub must read edited
  // invocations wholly in range from their splices.
  const auto& sm = getSourceMgr();
  const auto& lang = getLangOpts();
  const auto end = clang::Lexer::getAsCharRange(range, sm, lang).getEnd();
  auto cursor = range.getBegin();
  std::string text;
  for (const auto& [begin, splice] : EditedMacros({cursor, end})) {
    const auto invocation_end =
        clang::Lexer::getAsCharRange(splice.invocation(), sm, lang).getEnd();
    if (!sm.isWrittenInSameFile(begin, cursor) ||
        sm.isBeforeInTranslationUnit(begin, cursor) ||
        sm.isBeforeInTranslationUnit(end, invocation_end))
      continue;
    text += rewriter_.getRewrittenText(
        clang::CharSourceRange::getCharRange(cursor, begin));
    text += splice.Render();
    cursor = invocation_end;
  }
  return text + rewriter_.getRewrittenText(
                    clang::CharSourceRange::getCharRange(cursor, end));
}

clang::CharSourceRange EditSink::SpelledRange(clang::SourceRange range) const {
  const auto& sm = getSourceMgr();
  if (recording_ && range.getEnd().isMacroID()) {
    // A guard may end in the prefix of a splice covering several helpers.
    if (auto expansion =
            recording_->ExpansionAt(sm.getExpansionLoc(range.getEnd())))
      return clang::CharSourceRange::getTokenRange(
          sm.getExpansionLoc(range.getBegin()),
          expansion->Spelled.back().location());
  }
  return sm.getExpansionRange(range);
}

clang::SourceManager& EditSink::getSourceMgr() const {
  return rewriter_.getSourceMgr();
}

const clang::LangOptions& EditSink::getLangOpts() const {
  return rewriter_.getLangOpts();
}

}  // namespace tapa::cc
