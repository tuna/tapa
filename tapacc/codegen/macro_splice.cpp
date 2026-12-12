#include "macro_splice.h"

#include <algorithm>
#include <utility>

#include "clang/Basic/SourceManager.h"
#include "clang/Lex/PPCallbacks.h"
#include "clang/Lex/Pragma.h"
#include "clang/Lex/Preprocessor.h"
#include "llvm/ADT/iterator_range.h"

namespace tapa::cc {

// ── Recording ─────────────────────────────────────────────────────────────

namespace {

// Notes every `_Pragma` a macro expansion carries, before any handler runs.
class PragmaSites : public clang::PPCallbacks {
 public:
  explicit PragmaSites(std::shared_ptr<std::vector<ExpansionPragma>> out)
      : out_(std::move(out)) {}

  void PragmaDirective(clang::SourceLocation loc,
                       clang::PragmaIntroducerKind kind) override {
    if (kind == clang::PIK__Pragma && loc.isMacroID()) {
      out_->push_back(ExpansionPragma{loc, std::nullopt});
    }
  }

 private:
  std::shared_ptr<std::vector<ExpansionPragma>> out_;
};

// The handler of every pragma no other handler claims, the vendor's
// (`HLS ...`) among them: reads its text for the site PragmaSites noted.
class PragmaTexts : public clang::PragmaHandler {
 public:
  explicit PragmaTexts(std::shared_ptr<std::vector<ExpansionPragma>> out)
      : PragmaHandler(""), out_(std::move(out)) {}

  void HandlePragma(clang::Preprocessor& pp, clang::PragmaIntroducer introducer,
                    clang::Token& first) override {
    std::string text;
    for (clang::Token token = first;
         !token.isOneOf(clang::tok::eod, clang::tok::eof);
         pp.LexUnexpandedToken(token)) {
      if (!text.empty() && token.hasLeadingSpace()) text += ' ';
      text += pp.getSpelling(token);
    }
    if (!out_->empty() && out_->back().loc == introducer.Loc) {
      out_->back().text = std::move(text);
    }
  }

 private:
  std::shared_ptr<std::vector<ExpansionPragma>> out_;
};

}  // namespace

TokenRecorder::TokenRecorder(clang::Preprocessor& pp)
    : collector_(std::make_unique<clang::syntax::TokenCollector>(pp)),
      pragmas_(std::make_shared<std::vector<ExpansionPragma>>()) {
  pp.addPPCallbacks(std::make_unique<PragmaSites>(pragmas_));
  pp.AddPragmaHandler(new PragmaTexts(pragmas_));
}

const clang::syntax::TokenBuffer& TokenRecorder::Consume() {
  if (buffer_ == nullptr) {
    buffer_ = std::make_unique<clang::syntax::TokenBuffer>(
        std::move(*collector_).consume());
    collector_.reset();
  }
  return *buffer_;
}

// ── The owning invocation ─────────────────────────────────────────────────

clang::CharSourceRange OutermostInvocation(const clang::SourceManager& sm,
                                           clang::SourceLocation loc) {
  clang::CharSourceRange range = sm.getImmediateExpansionRange(loc);
  while (range.getBegin().isMacroID()) {
    range = sm.getImmediateExpansionRange(range.getBegin());
  }
  return range;
}

// The expanded tokens of one outermost invocation, straight from the token
// buffer's own mapping: it records only outermost expansions, so macros used
// inside a macro body or in an argument fold into the outer one -- exactly
// the semantics selective expansion asks for.
static llvm::ArrayRef<clang::syntax::Token> ExpansionOf(
    const clang::syntax::TokenBuffer& tokens, const clang::SourceManager& sm,
    const clang::CharSourceRange& invocation) {
  const clang::syntax::Token* first =
      tokens.spelledTokenContaining(sm.getExpansionLoc(invocation.getBegin()));
  if (first == nullptr) return {};
  const std::optional<clang::syntax::TokenBuffer::Expansion> expansion =
      tokens.expansionStartingAt(first);
  if (!expansion) return {};
  return expansion->Expanded;
}

// ── One invocation's splice ───────────────────────────────────────────────

ExpansionSplice::ExpansionSplice(const clang::SourceManager& sm,
                                 clang::CharSourceRange invocation,
                                 llvm::ArrayRef<clang::syntax::Token> tokens)
    : sm_(sm),
      invocation_(invocation),
      tokens_(tokens),
      kept_(tokens.size() + 1),
      slots_(tokens.size() + 1) {}

// First expanded token at or after `loc`, in translation-unit order. An
// anchor before the first token or past the last one is outside the
// invocation: there is no honest slot for it.
std::optional<size_t> ExpansionSplice::IndexAtOrAfter(
    clang::SourceLocation loc) const {
  if (tokens_.empty() ||
      sm_.isBeforeInTranslationUnit(loc, tokens_.front().location())) {
    return std::nullopt;
  }
  // The tokens are in translation-unit order with distinct locations, so
  // the lower bound is also the exact match when one exists.
  const auto* it = std::lower_bound(
      tokens_.begin(), tokens_.end(), loc,
      [&](const clang::syntax::Token& t, clang::SourceLocation l) {
        return sm_.isBeforeInTranslationUnit(t.location(), l);
      });
  if (it == tokens_.end()) return std::nullopt;
  return static_cast<size_t>(it - tokens_.begin());
}

// Last expanded token at or before `loc`. Anchors past the last token's
// start are outside the invocation: no edit lands after the expansion's
// last token by mapping alone (an InsertAfter the invocation's end is a
// file-level edit at the spelled range, not a splice edit).
std::optional<size_t> ExpansionSplice::IndexAtOrBefore(
    clang::SourceLocation loc) const {
  const std::optional<size_t> after = IndexAtOrAfter(loc);
  if (!after) return std::nullopt;
  if (tokens_[*after].location() == loc) return *after;
  if (*after == 0) return std::nullopt;
  return *after - 1;
}

bool ExpansionSplice::InsertBefore(clang::SourceLocation loc,
                                   llvm::StringRef text, std::string* why) {
  const std::optional<size_t> at = IndexAtOrAfter(loc);
  if (!at) {
    *why = "the edit anchors outside the invocation's recorded tokens";
    return false;
  }
  Append(*at, text);
  return true;
}

bool ExpansionSplice::InsertAfter(clang::SourceLocation loc,
                                  llvm::StringRef text, std::string* why) {
  const std::optional<size_t> at = IndexAtOrBefore(loc);
  if (!at) {
    *why = "the edit anchors outside the invocation's recorded tokens";
    return false;
  }
  Append(*at + 1, text);
  return true;
}

bool ExpansionSplice::Replace(clang::SourceLocation begin,
                              clang::SourceLocation end, llvm::StringRef text,
                              std::string* why) {
  const std::optional<size_t> first = IndexAtOrAfter(begin);
  const std::optional<size_t> last = IndexAtOrBefore(end);
  if (!first || !last || *first > *last) {
    *why = "the edit anchors outside the invocation's recorded tokens";
    return false;
  }
  return DropTokens(*first, *last, text, why);
}

bool ExpansionSplice::DropTokens(size_t first, size_t last,
                                 llvm::StringRef text, std::string* why) {
  if (first > last || last >= tokens_.size()) {
    *why = "the edit anchors outside the invocation's recorded tokens";
    return false;
  }
  // Two replacements claiming one token have no single honest rendering:
  // compose-order would silently decide which text survives.
  for (size_t i = first; i <= last; ++i) {
    if (dropped_.count(i) != 0) {
      *why = "it overlaps another replacement of the same invocation";
      return false;
    }
  }
  for (size_t i = first; i <= last; ++i) dropped_.insert(i);
  Append(first, text);
  edited_ = true;
  return true;
}

void ExpansionSplice::Append(size_t slot, llvm::StringRef text) {
  std::string& piece = slots_[slot];
  if (!piece.empty() && piece.back() != '\n') piece += ' ';
  piece += text.str();
  edited_ = true;
}

void ExpansionSplice::KeepPragma(clang::SourceLocation loc,
                                 llvm::StringRef text) {
  std::string literal;
  for (const char c : text) {
    if (c == '"' || c == '\\') literal += '\\';
    literal += c;
  }
  // A pragma ahead of every recorded token belongs before the first.
  const size_t slot = tokens_.empty() || sm_.isBeforeInTranslationUnit(
                                             loc, tokens_.front().location())
                          ? 0
                          : IndexAtOrAfter(loc).value_or(tokens_.size());
  kept_[slot] += "_Pragma(\"" + literal + "\") ";
}

std::string ExpansionSplice::Render() const {
  std::string out;
  const auto append_piece = [&out](const std::string& piece) {
    if (piece.empty()) return;
    out += piece;
    if (piece.back() != ' ' && piece.back() != '\n') out += ' ';
  };
  for (size_t i = 0; i < tokens_.size(); ++i) {
    append_piece(kept_[i]);
    append_piece(slots_[i]);
    if (dropped_.count(i) != 0) continue;
    out += tokens_[i].text(sm_).str();
    out += ' ';
  }
  append_piece(kept_[tokens_.size()]);
  append_piece(slots_[tokens_.size()]);
  while (!out.empty() && out.back() == ' ') out.pop_back();
  return out;
}

// ── The TU's splices ──────────────────────────────────────────────────────

MacroSplices::MacroSplices(const clang::syntax::TokenBuffer& tokens,
                           const clang::SourceManager& sm,
                           std::vector<ExpansionPragma> pragmas) {
  Input input{tokens, sm, {}};
  for (auto& pragma : pragmas) {
    const auto key = OutermostInvocation(sm, pragma.loc).getBegin();
    input.pragmas.emplace(key, std::move(pragma));
  }
  input_ = std::make_shared<const Input>(std::move(input));
}

ExpansionSplice* MacroSplices::SpliceFor(clang::SourceLocation loc,
                                         std::string* why) {
  const auto& [tokens, sm, pragmas] = *input_;
  const auto invocation = OutermostInvocation(sm, loc);
  const clang::SourceLocation key = invocation.getBegin();
  const auto it = splices_.find(key);
  if (it != splices_.end()) return it->second.get();
  auto splice = std::make_unique<ExpansionSplice>(
      sm, invocation, ExpansionOf(tokens, sm, invocation));
  if (splice->tokens().empty()) {
    *why = "the token stream records no expansion for its invocation";
    return nullptr;
  }
  for (const auto& [site, pragma] :
       llvm::make_range(pragmas.equal_range(key))) {
    if (!pragma.text) {
      *why =
          "its expansion carries a _Pragma that a rendered expansion "
          "cannot reproduce";
      return nullptr;
    }
    splice->KeepPragma(pragma.loc, *pragma.text);
  }
  ExpansionSplice* const raw = splice.get();
  splices_.emplace(key, std::move(splice));
  return raw;
}

std::vector<ExpansionSplice*> MacroSplices::Edited() {
  std::vector<ExpansionSplice*> edited;
  for (auto& [key, splice] : splices_) {
    (void)key;
    if (splice->has_edits()) edited.push_back(splice.get());
  }
  return edited;
}

}  // namespace tapa::cc
