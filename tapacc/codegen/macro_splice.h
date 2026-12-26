#ifndef TAPA_CODEGEN_MACRO_SPLICE_H_
#define TAPA_CODEGEN_MACRO_SPLICE_H_

#include <map>
#include <memory>
#include <optional>
#include <string>
#include <utility>
#include <vector>

#include "clang/Basic/SourceLocation.h"
#include "clang/Basic/SourceManager.h"
#include "clang/Tooling/Syntax/Tokens.h"
#include "llvm/ADT/ArrayRef.h"
#include "llvm/ADT/SmallVector.h"
#include "llvm/ADT/StringRef.h"

namespace clang {
class Preprocessor;
}  // namespace clang

namespace tapa::cc {

// Selective macro expansion: a rewrite edit anchored
// inside a macro expansion is composed into token slots on the OUTERMOST
// spelled invocation that owns it. At the end of the rewrite, its spelled
// range is replaced once by the rendered expansion, so invocations holding
// no rewrite stay spelled and neighbors on the same line are untouched.

// A `_Pragma` operator in a macro expansion. The token stream holds only
// the tokens the parser sees, and a pragma leaves none behind, so rendering
// an expansion from it would drop the user's vendor pragma; a splice puts
// the operator back where it stood instead. `text` is the destringized
// pragma, or nullopt for one a handler of its own consumed, which no splice
// can reproduce.
struct ExpansionPragma {
  clang::SourceLocation loc;
  std::optional<std::string> text;
};

class ExpansionSplice;

// One completed parse. Source edits and scratch variants borrow this
// recording while the TU and its source manager are alive. A multimap
// retains the encounter order within each outermost invocation.
struct TokenRecording {
  clang::syntax::TokenBuffer tokens;
  std::vector<clang::SourceRange> skipped;
  std::multimap<clang::SourceLocation, ExpansionPragma> pragmas;

  // An alias can name another macro whose arguments follow in the file.
  // Clang records the entire invocation even for an edit in the prefix.
  auto ExpansionAt(clang::SourceLocation begin) const {
    const auto* first = tokens.spelledTokenContaining(begin);
    return first ? tokens.expansionStartingAt(first) : std::nullopt;
  }

  // Start a fresh splice of the outermost invocation containing loc.
  std::optional<ExpansionSplice> SpliceFor(clang::SourceLocation loc,
                                           std::string* why) const;
};

struct RecordedDirectives;

// Install before preprocessing. The expanded tokens are complete only
// once ParseAST calls HandleTranslationUnit.
class TokenRecorder {
 public:
  explicit TokenRecorder(clang::Preprocessor& pp);
  const TokenRecording& Consume();

 private:
  std::unique_ptr<clang::syntax::TokenCollector> collector_;
  std::shared_ptr<RecordedDirectives> directives_;
  std::optional<TokenRecording> recording_;
};

// Token order belongs to a translation unit, including in macro expansions.
struct TokenView : llvm::ArrayRef<clang::syntax::Token> {
  const clang::SourceManager& sm;
  size_t SlotAt(clang::SourceLocation loc) const;
  // Require an exact anchor. A location in a gap has no token.
  size_t IndexAt(clang::SourceLocation loc) const {
    const auto i = SlotAt(loc);
    return i < size() && (*this)[i].location() == loc ? i : size();
  }
};

enum class SpliceEdit { kBefore, kAfter, kReplace };

// One invocation under splice: the recorded expanded tokens with an edit
// slot before each one (and after the last). Edits compose deterministically
// in arrival order; token ranges replaced or removed by one edit may not
// overlap another's. Rendering joins kept token spellings with single
// spaces -- valid (distinct tokens never merge across a space) and a pure
// function of the recorded spellings and the edit list.
class ExpansionSplice {
 public:
  ExpansionSplice(const clang::SourceManager& sm,
                  clang::CharSourceRange invocation,
                  llvm::ArrayRef<clang::syntax::Token> tokens);

  const clang::CharSourceRange& invocation() const { return invocation_; }
  bool has_edits() const { return edited_; }

  // An insertion names one token anchor, a replacement an inclusive
  // token range. Both place text at the resulting slot.
  bool Apply(SpliceEdit edit, clang::SourceRange range, llvm::StringRef text,
             std::string* why);

  TokenView tokens() const { return tokens_; }

  std::string Render() const;

  // Puts `_Pragma("<text>")` back before the first token at or after
  // `loc`, where the expansion carried it; part of the expansion, not an
  // edit.
  void KeepPragma(clang::SourceLocation loc, llvm::StringRef text);

 private:
  clang::CharSourceRange invocation_;
  TokenView tokens_;
  std::vector<std::string> slots_;
  std::map<size_t, std::string> pragmas_;
  llvm::SmallVector<bool, 8> replaced_;
  bool edited_ = false;
};

}  // namespace tapa::cc

#endif  // TAPA_CODEGEN_MACRO_SPLICE_H_
