#include "edit_sink.h"

#include <algorithm>
#include <iterator>
#include <utility>
#include <vector>

#include "clang/Basic/Diagnostic.h"
#include "clang/Lex/Lexer.h"
#include "llvm/ADT/STLExtras.h"
#include "llvm/Support/raw_ostream.h"

#include "frontend/diag.h"

namespace tapa::cc {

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

std::string TreeFileBuffer::SyntheticLead(clang::SourceLocation begin,
                                          llvm::StringRef text) const {
  if (!begin.isFileID() || !text.contains('\n')) return text.str();
  return LineMarker(begin, /*new_line=*/true, text);
}

bool TreeFileBuffer::ReplaceWithLineResnap(clang::CharSourceRange range,
                                           llvm::StringRef text, bool after) {
  range = clang::Lexer::getAsCharRange(range, sm_, lang_);
  const auto begin = range.getBegin(), end = range.getEnd();
  if (range.isInvalid() || begin.isMacroID() || end.isMacroID() ||
      end < begin || !sm_.isWrittenInSameFile(begin, end) ||
      !files_.count(sm_.getFileID(begin)))
    return false;
  // An enclosing replacement owns everything in its interior. In
  // particular, an include inside a removed task body has no text left.
  const auto first = edits_.lower_bound(begin);
  if (first != edits_.begin() && std::prev(first)->second.end > begin)
    return end <= std::prev(first)->second.end;
  if (begin != end) {
    const auto last = edits_.lower_bound(end);
    if (first != last && std::prev(last)->second.end > end) return false;
  }
  auto& edit = edits_.try_emplace(first, begin)->second;
  const bool scratch = abs_path_.empty();
  if (begin == end) {
    edit.prefix.insert(after ? edit.prefix.size() : 0,
                       scratch ? text.str() : SyntheticLead(begin, text));
  } else {
    edits_.erase(edits_.upper_bound(begin), edits_.lower_bound(end));
    edit.end = end;
    edit.text = text.str();
  }
  if (scratch) return true;
  const auto [file, begin_offset] = sm_.getDecomposedLoc(begin);
  const auto original = sm_.getBufferData(file);
  const auto end_offset = sm_.getFileOffset(end);
  const unsigned old_lines =
      llvm::count(original.slice(begin_offset, end_offset), '\n');
  if (old_lines == llvm::count(text, '\n')) return true;  // count preserved

  // If the original newline remains, pin the next line from its start.
  // No marker is needed when nothing else follows the edit.
  const unsigned marker =
      end_offset + original.substr(end_offset).starts_with('\n');
  if (marker >= original.size()) return true;
  const auto at = sm_.getLocForStartOfFile(file).getLocWithOffset(marker);
  // Earlier edits at this offset must precede the marker. They can end
  // mid-line, so keep the directive on its own line.
  edits_[at].prefix += LineMarker(at, begin_offset != 0);
  return true;
}

// The original coordinates apply to definitions, declaration stubs,
// macro boundaries and the finished file. Visit only the edited span.
void TreeFileBuffer::Append(std::string& out, clang::SourceLocation begin,
                            clang::SourceLocation end,
                            clang::SourceLocation skip) const {
  const auto [file, offset] = sm_.getDecomposedLoc(begin);
  const auto source = sm_.getBufferData(file);
  auto cursor = offset;
  out.reserve(out.size() + sm_.getFileOffset(end) - offset);
  for (auto it = edits_.lower_bound(begin);
       it != edits_.end() && it->first <= end; ++it) {
    const auto& [at, edit] = *it;
    const auto pos = sm_.getFileOffset(at);
    out += source.slice(cursor, pos);
    if (at != skip) out += edit.prefix;
    cursor = pos;
    if (at < end && edit.end.isValid()) {
      out += edit.text;
      cursor = sm_.getFileOffset(edit.end);
    }
  }
  out += source.slice(cursor, sm_.getFileOffset(end));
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
  if (edits_.empty()) return original.str();
  std::string out = FormatLineMarker(1, abs_path_);
  if (files_.size() == 1) {
    Append(out, sm_.getLocForStartOfFile(first), sm_.getLocForEndOfFile(first));
    return out;
  }

  // Each inclusion records edits in its own coordinates. Disjoint edits
  // compose directly. For an overlap, each contributing inclusion must
  // have rendered the same bytes (including insertions on either edge).
  struct Span {
    unsigned begin, end;
    clang::FileID file;
  };
  std::vector<Span> edits;
  for (const auto& [at, edit] : edits_) {
    const auto [file, offset] = sm_.getDecomposedLoc(at);
    edits.push_back({offset,
                     edit.end.isValid() ? sm_.getFileOffset(edit.end) : offset,
                     file});
  }
  llvm::stable_sort(
      edits, [](const Span& a, const Span& b) { return a.begin < b.begin; });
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
      std::string text;
      Append(text, start.getLocWithOffset(begin), start.getLocWithOffset(end));
      return text;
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
                   const TokenRecording& recording)
    : ctx_(ctx), recording_(recording) {
  for (auto& [path, ids] : files) {
    auto& buffer =
        buffers_.try_emplace(path, ctx_, std::move(ids), path).first->second;
    for (const auto file : buffer.files()) buffers_by_file_[file] = &buffer;
  }
}

EditSink::EditSink(const EditSink& original, clang::CharSourceRange definition)
    : ctx_(original.ctx_), recording_(original.recording_) {
  const auto begin = definition.getBegin();
  const auto* source = original.BufferForLocation(begin);
  if (!source) return;
  const auto file = getSourceMgr().getFileID(begin);
  auto& scratch =
      buffers_.try_emplace("", ctx_, std::set{file}, "").first->second;
  buffers_by_file_[file] = &scratch;
  // Inherit replacements in the original range. Guard insertions
  // and line markers belong to the enclosing file.
  for (auto it = source->edits_.lower_bound(begin);
       it != source->edits_.end() && it->first <= definition.getEnd(); ++it) {
    const auto& [at, edit] = *it;
    if (edit.end.isValid()) scratch.edits_[at] = {edit.end, {}, edit.text};
  }
}

TreeFileBuffer* EditSink::BufferForPath(const std::string& path) {
  const auto it = buffers_.find(path);
  return it == buffers_.end() ? nullptr : &it->second;
}

TreeFileBuffer* EditSink::BufferForLocation(clang::SourceLocation loc) const {
  if (!loc.isFileID()) return nullptr;
  const auto it = buffers_by_file_.find(getSourceMgr().getFileID(loc));
  return it == buffers_by_file_.end() ? nullptr : it->second;
}

void EditSink::FlushMacroSplices() {
  for (const auto& [begin, splice] : splices_) {
    if (splice.has_edits() && !BufferForLocation(begin)->ReplaceWithLineResnap(
                                  splice.invocation(), splice.Render()))
      ErrorAt(ctx_, begin, "cannot rewrite overlapping macro invocations");
  }
}

// A file location must name a mirrored file; the splice of a macro-owned
// edit lands in its invocation's spelled file, which is under the same
// rule as a direct edit.
bool EditSink::Mirrored(clang::SourceLocation loc) {
  clang::SourceManager& sm = getSourceMgr();
  if (buffers_by_file_.count(sm.getFileID(loc)) != 0) return true;
  ErrorAt(ctx_, loc, "cannot rewrite %0 in non-mirrored file '%1'")
      << construct_ << sm.getFilename(loc);
  return false;
}

// The splice a macro-owned edit at `loc` composes into. The residual
// impossible cases each get one precise diagnostic.
ExpansionSplice* EditSink::MacroSide(clang::SourceLocation loc) {
  const auto key = getSourceMgr().getExpansionLoc(loc);
  const auto it = splices_.lower_bound(key);
  if (it != splices_.end() && it->first == key) return &it->second;
  std::string why;
  auto splice = ExpansionSplice::Create(recording_, key, &why);
  if (!splice) {
    ReportSpliceReject(loc, why);
    return nullptr;
  }
  if (!Mirrored(key)) return nullptr;
  return &splices_.emplace_hint(it, key, std::move(*splice))->second;
}

auto EditSink::BranchesIn(clang::SourceRange span) const {
  const auto at = [&](clang::SourceLocation loc) {
    return llvm::lower_bound(recording_.branches,
                             std::pair{loc, clang::SourceLocation()});
  };
  return llvm::make_range(at(span.getBegin()),
                          at(span.getEnd().getLocWithOffset(1)));
}

// A condition copied with a signature or body can expand __LINE__
// or __FILE__ through a macro. Keep its original source identity.
std::string EditSink::GuardCopy(clang::SourceRange span, std::string text) {
  if (!BranchesIn(span).empty())
    if (auto* file = BufferForLocation(span.getBegin()))
      text.insert(0, file->LineMarker(span.getBegin(), false));
  return text;
}

// Conditional signatures and bodies can share text. Lift each partial
// preprocessing group around the generated definition and its stub,
// moving the skipped alternatives with their directives.
std::pair<std::string, std::string> EditSink::LiftBranches(
    clang::SourceRange definition, clang::SourceLocation brace) {
  const auto source = SpelledRange(definition).getAsRange();
  auto* file = BufferForLocation(source.getBegin());
  if (!file) return {};
  auto& sm = getSourceMgr();
  brace = sm.getExpansionLoc(brace);
  // Clang includes the directives in each skipped range. An active
  // opener or a final #endif needs only its own logical line.
  const auto detach = [&](clang::SourceLocation keyword, bool opening) {
    auto take = [&](clang::SourceRange range) {
      const auto span = clang::CharSourceRange::getCharRange(range);
      auto text = getRewrittenText(span);
      if (!file->ReplaceWithLineResnap(span, {}))
        ErrorAt(ctx_, keyword,
                "cannot move overlapping preprocessing directives");
      if (opening && !file->abs_path_.empty())
        text = file->LineMarker(range.getBegin(), false) + text;
      return text + "\n";
    };
    const auto skipped = llvm::lower_bound(
        recording_.skipped, keyword, [&](auto range, auto at) {
          return sm.isBeforeInTranslationUnit(range.getEnd(), at);
        });
    if (skipped != recording_.skipped.end() && skipped->fullyContains(keyword))
      return take(*skipped);
    const auto tokens = TokensAt(keyword);
    const auto i = tokens.IndexAt(keyword);
    if (!i || i == tokens.size() || tokens[i - 1].kind() != clang::tok::hash) {
      ErrorAt(ctx_, keyword, "cannot locate the preprocessing directive for %0")
          << construct_;
      return std::string();
    }
    const auto start = tokens[i - 1].location();
    const auto [id, offset] = sm.getDecomposedLoc(start);
    const auto data = sm.getBufferData(id);
    clang::Lexer lexer(sm.getLocForStartOfFile(id), getLangOpts(), data.data(),
                       data.data() + offset, data.end());
    lexer.setParsingPreprocessorDirective(true);
    clang::Token token;
    do {
      lexer.LexFromRawLexer(token);
    } while (!token.isOneOf(clang::tok::eod, clang::tok::eof));
    return take({start, token.getLocation()});
  };

  std::string before, after;
  for (const auto& [here, other] : BranchesIn(source)) {
    if (source.fullyContains(other) && (here < brace) == (other < brace))
      continue;
    const auto next = file->edits_.lower_bound(here);
    if (next != file->edits_.begin() && std::prev(next)->second.end > here)
      continue;
    if (here < other)
      before += detach(here, true);
    else
      after += "\n" + detach(here, false);
  }
  return {std::move(before), std::move(after)};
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
  if (text.empty()) {
    for (const auto& token : recording_.tokens.expandedTokens(range)) {
      if (!text.empty()) text += ' ';
      text += token.text(sm);
    }
  }
  return text;
}

TokenView EditSink::TokensAt(clang::SourceLocation loc, bool expanded) {
  const auto& sm = getSourceMgr();
  if (expanded) return {recording_.tokens.expandedTokens(), sm};
  if (loc.isMacroID()) {
    if (auto* splice = MacroSide(loc)) return splice->tokens();
    return {{}, sm};
  }
  return {recording_.tokens.spelledTokens(sm.getFileID(loc)), sm};
}

bool EditSink::ReplaceText(clang::CharSourceRange range, llvm::StringRef text) {
  const auto begin = range.getBegin();
  auto end = range.getEnd();
  // The splice takes inclusive token anchors.
  if (range.isCharRange() && begin != end) end = end.getLocWithOffset(-1);
  if (begin.isMacroID() || end.isMacroID())
    return ViaSplice(SpliceEdit::kReplace, {begin, end}, text);
  if (!CanRewrite({begin, end})) return true;
  std::string moved;
  if (begin != end) {
    const auto [before, after] = LiftBranches({begin, end}, {});
    if (!before.empty() || !after.empty()) {
      moved = ("\n" + before + text + "\n" + after).str();
      text = moved;
    }
  }
  if (BufferForLocation(begin)->ReplaceWithLineResnap(range, text))
    return false;
  ErrorAt(ctx_, begin, "cannot rewrite %0: expected a range in one source file")
      << construct_;
  return true;
}

bool EditSink::Insert(clang::SourceLocation loc, llvm::StringRef text,
                      bool after) {
  if (loc.isMacroID()) {
    // Both insertion orders anchor before the token. Only the file
    // rewriter distinguishes their ordering at the same offset.
    return ViaSplice(SpliceEdit::kBefore, loc, text);
  }
  if (!Mirrored(loc)) return true;
  return !BufferForLocation(loc)->ReplaceWithLineResnap(
      clang::CharSourceRange::getCharRange(loc, loc), text, after);
}

bool EditSink::InsertTextAfterToken(clang::SourceLocation loc,
                                    llvm::StringRef text) {
  if (loc.isMacroID()) return ViaSplice(SpliceEdit::kAfter, loc, text);
  return InsertTextAfter(
      clang::Lexer::getLocForEndOfToken(loc, 0, getSourceMgr(), getLangOpts()),
      text);
}

std::string EditSink::getRewrittenText(clang::CharSourceRange range,
                                       bool stub) const {
  const auto& sm = getSourceMgr();
  const auto& lang = getLangOpts();
  range = clang::Lexer::getAsCharRange(range, sm, lang);
  auto cursor = range.getBegin();
  const auto end = range.getEnd();
  const auto* file = BufferForLocation(cursor);
  if (!file || end < cursor || end.isMacroID() ||
      !sm.isWrittenInSameFile(cursor, end))
    return {};
  // An adjacent declaration can have inserted a guard at the same offset.
  const auto skip = stub ? cursor : clang::SourceLocation();
  std::string text;
  // Pending macro edits compose into the copy before the final flush.
  for (auto it = splices_.lower_bound(cursor);
       it != splices_.end() && it->first < end; ++it) {
    const auto& [begin, splice] = *it;
    if (!splice.has_edits() || begin < cursor) continue;
    const auto invocation_end =
        clang::Lexer::getAsCharRange(splice.invocation(), sm, lang).getEnd();
    if (invocation_end > end) continue;
    file->Append(text, cursor, begin, skip);
    text += splice.Render();
    cursor = invocation_end;
  }
  file->Append(text, cursor, end, skip);
  return text;
}

clang::CharSourceRange EditSink::SpelledRange(clang::SourceRange range) const {
  const auto& sm = getSourceMgr();
  if (range.getEnd().isMacroID()) {
    // A guard may end in the prefix of a splice covering several helpers.
    if (auto expansion =
            recording_.ExpansionAt(sm.getExpansionLoc(range.getEnd())))
      return clang::CharSourceRange::getTokenRange(
          sm.getExpansionLoc(range.getBegin()),
          expansion->Spelled.back().location());
  }
  return sm.getExpansionRange(range);
}

}  // namespace tapa::cc
