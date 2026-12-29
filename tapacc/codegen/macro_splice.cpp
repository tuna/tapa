#include "macro_splice.h"

#include "clang/Basic/SourceManager.h"
#include "llvm/ADT/STLExtras.h"

namespace tapa::cc {

// ── One invocation's splice ───────────────────────────────────────────────

// The gap before the first token at or after loc, or the trailing gap.
size_t TokenView::SlotAt(clang::SourceLocation loc) const {
  if (empty()) return 0;
  const auto before = [&](const auto& token, auto anchor) {
    return sm.isBeforeInTranslationUnit(token.location(), anchor);
  };
  return llvm::lower_bound(*this, loc, before) - begin();
}

bool ExpansionSplice::Apply(SpliceEdit edit, clang::SourceRange range,
                            llvm::StringRef text, std::string* why) {
  // Each edit covers a half-open interval of tokens. At an exact anchor,
  // "after" advances one slot. Between tokens both anchors name the same
  // gap. Reject edits outside the expansion instead of clamping them.
  const auto boundary = [&](clang::SourceLocation loc,
                            bool after) -> std::optional<size_t> {
    const size_t at = tokens_.SlotAt(loc);
    if (at == tokens_.size() ||
        tokens_.sm.isBeforeInTranslationUnit(loc, tokens_.front().location()))
      return std::nullopt;
    if (after && tokens_[at].location() == loc) return at + 1;
    if (after && at == 0) return std::nullopt;
    return at;
  };
  const auto first = boundary(range.getBegin(), edit == SpliceEdit::kAfter);
  const auto end =
      edit == SpliceEdit::kReplace ? boundary(range.getEnd(), true) : first;
  if (!first || !end || (edit == SpliceEdit::kReplace && *first >= *end)) {
    *why = "the edit anchors outside the invocation's recorded tokens";
    return false;
  }
  // A failed replacement must leave every previously free slot intact.
  if (replaced_.find_first_in(*first, *end) >= 0) {
    *why = "it overlaps another replacement of the same invocation";
    return false;
  }
  replaced_.set(*first, *end);
  auto& piece = slots_[*first].piece;
  if (!piece.empty() && piece.back() != '\n') piece += ' ';
  piece += text;
  edited_ = true;
  return true;
}

void ExpansionSplice::KeepPragma(clang::SourceLocation loc,
                                 llvm::StringRef text) {
  std::string literal;
  for (const char c : text) {
    if (c == '"' || c == '\\') literal += '\\';
    literal += c;
  }
  slots_[tokens_.SlotAt(loc)].pragmas += "_Pragma(\"" + literal + "\") ";
}

std::string ExpansionSplice::Render() const {
  std::string out;
  auto slot = slots_.begin();
  for (size_t i = 0; i <= tokens_.size(); ++i) {
    if (slot != slots_.end() && slot->first == i) {
      const auto& [pragmas, piece] = (slot++)->second;
      out += pragmas;
      out += piece;
      if (!piece.empty() && piece.back() != ' ' && piece.back() != '\n')
        out += ' ';
    }
    if (i == tokens_.size() || replaced_[i]) continue;
    out += tokens_[i].text(tokens_.sm);
    out += ' ';
  }
  while (!out.empty() && out.back() == ' ') out.pop_back();
  return out;
}

// ── The TU's splices ──────────────────────────────────────────────────────

std::optional<ExpansionSplice> TokenRecording::SpliceFor(
    clang::SourceLocation loc, std::string* why) const {
  const auto& sm = tokens.sourceManager();
  const auto key = sm.getExpansionLoc(loc);
  const auto expansion = ExpansionAt(key);
  if (!expansion || expansion->Expanded.empty()) {
    *why = "the token stream records no expansion for its invocation";
    return std::nullopt;
  }
  const auto invocation = clang::CharSourceRange::getTokenRange(
      key, expansion->Spelled.back().location());
  ExpansionSplice splice(sm, invocation, expansion->Expanded);
  for (const auto& [site, pragma] :
       llvm::make_range(pragmas.equal_range(key))) {
    if (!pragma.text) {
      *why =
          "its expansion carries a _Pragma that a rendered expansion "
          "cannot reproduce";
      return std::nullopt;
    }
    splice.KeepPragma(pragma.loc, *pragma.text);
  }
  return splice;
}

}  // namespace tapa::cc
