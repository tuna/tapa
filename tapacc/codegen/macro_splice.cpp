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
      slots_(tokens.size() + 1) {}

// The gap before the first token at or after loc, or the trailing gap.
size_t ExpansionSplice::SlotAt(clang::SourceLocation loc) const {
  if (tokens_.empty()) return 0;
  const auto* it = std::lower_bound(
      tokens_.begin(), tokens_.end(), loc, [&](const auto& token, auto anchor) {
        return sm_.isBeforeInTranslationUnit(token.location(), anchor);
      });
  return it - tokens_.begin();
}

bool ExpansionSplice::Apply(SpliceEdit edit, clang::SourceRange range,
                            llvm::StringRef text, std::string* why) {
  // Each edit covers a half-open interval of tokens. At an exact anchor,
  // "after" advances one slot. Between tokens both anchors name the same
  // gap. Reject edits outside the expansion instead of clamping them.
  const auto boundary = [&](clang::SourceLocation loc,
                            bool after) -> std::optional<size_t> {
    const size_t at = SlotAt(loc);
    if (at == tokens_.size() ||
        sm_.isBeforeInTranslationUnit(loc, tokens_.front().location()))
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
  for (size_t i = *first; i < *end; ++i) {
    if (slots_[i].replaced) {
      *why = "it overlaps another replacement of the same invocation";
      return false;
    }
  }
  for (size_t i = *first; i < *end; ++i) slots_[i].replaced = true;
  auto& piece = slots_[*first].text;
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
  slots_[SlotAt(loc)].pragmas += "_Pragma(\"" + literal + "\") ";
}

std::string ExpansionSplice::Render() const {
  std::string out;
  for (size_t i = 0; i < slots_.size(); ++i) {
    const auto& slot = slots_[i];
    out += slot.pragmas;
    out += slot.text;
    if (!slot.text.empty() && slot.text.back() != ' ' &&
        slot.text.back() != '\n')
      out += ' ';
    if (i == tokens_.size() || slot.replaced) continue;
    out += tokens_[i].text(sm_);
    out += ' ';
  }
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
  if (it != splices_.end()) return &it->second;
  ExpansionSplice splice(sm, invocation, ExpansionOf(tokens, sm, invocation));
  if (splice.tokens().empty()) {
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
    splice.KeepPragma(pragma.loc, *pragma.text);
  }
  return &splices_.emplace(key, std::move(splice)).first->second;
}

std::vector<const ExpansionSplice*> MacroSplices::Edited() const {
  std::vector<const ExpansionSplice*> edited;
  for (const auto& entry : splices_) {
    if (entry.second.has_edits()) edited.push_back(&entry.second);
  }
  return edited;
}

}  // namespace tapa::cc
