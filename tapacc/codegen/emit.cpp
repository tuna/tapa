#include "emit.h"

#include <cctype>
#include <optional>
#include <string>

#include "clang/AST/Stmt.h"
#include "clang/Lex/Lexer.h"
#include "edit_sink.h"

#include "conventions.h"
#include "frontend/names.h"
#include "frontend/type_args.h"

namespace tapa::cc {

void EmitDummyStreamRW(const clang::ParmVarDecl* param, TapaKind kind,
                       CodeSink& out, bool qdma) {
  const bool array = IsStreamArrayPort(kind);
  if (!array && !IsSingleStreamPort(kind)) return;
  if (qdma && array) {
    out.Line(std::string("#error ") + TapaTypeName(kind) +
             " not supported for qdma-based tasks");
    return;
  }
  const std::string name = TaskPortName(param);
  const int64_t count = array ? ArraySize(param) : 1;
  std::string type;
  if (!IsInputStream(kind)) {
    type = qdma ? "qdma_axis<" + std::to_string(AxisDataWidth(param)) +
                      ", 0, 0, 0>"
                : ElementTypeName(param);
  }
  for (int64_t i = 0; i < count; ++i) {
    const std::string n = array ? ArrayNameAt(name, static_cast<int>(i)) : name;
    if (IsInputStream(kind)) {
      out.Line("{ auto val = " + n + ".read(); }");
      if (!qdma) out.Line("{ auto val = " + n + ".peek(nullptr); }");
    } else {
      out.Line(n + ".write(" + type + "());");
    }
  }
}

std::vector<std::string> ControlPortNames(const clang::ParmVarDecl* param,
                                          TapaKind kind) {
  const std::string name = TaskPortName(param);
  if (!IsMmapArray(kind))
    return {IsMmapInterface(kind) ? OffsetName(name) : name};
  std::vector<std::string> names;
  const int64_t count = ArraySize(param);
  for (int64_t i = 0; i < count; ++i) {
    names.push_back(ArrayElemOffset(name, static_cast<int>(i)));
  }
  return names;
}

void EmitDummyRead(const std::string& name, CodeSink& out, bool is_const) {
  const std::string qual = is_const ? "const " : "";
  out.Line("{ auto val = reinterpret_cast<volatile " + qual + "uint8_t&>(" +
           name + "); }");
}

void EmitDummyMmapOrScalarRW(const clang::ParmVarDecl* param, TapaKind kind,
                             CodeSink& out) {
  for (const auto& name : ControlPortNames(param, kind)) {
    EmitDummyRead(name, out,
                  !IsMmapArray(kind) && param->getType().isConstQualified());
  }
}

void AddPragmaToBody(EditSink& edits, const clang::Stmt* body,
                     const std::string& pragma) {
  if (const auto* compound = llvm::dyn_cast<clang::CompoundStmt>(body)) {
    edits.InsertTextAfterToken(compound->getLBracLoc(),
                               "\n#pragma " + pragma + "\n");
  } else {
    edits.InsertTextBefore(body->getBeginLoc(), "_Pragma(\"" + pragma + "\")");
  }
}

void AddPragmaAfterStmt(EditSink& edits, const clang::Stmt* stmt,
                        const std::string& pragma) {
  edits.InsertTextAfterToken(stmt->getEndLoc(), "\n#pragma " + pragma + "\n");
}

void RemoveInline(const clang::FunctionDecl* func, EditSink& edits) {
  if (!func->isInlineSpecified()) return;
  clang::Token token;
  clang::Lexer::getRawToken(func->getBeginLoc(), token, edits.getSourceMgr(),
                            edits.getLangOpts());
  if (token.getRawIdentifier().str() == "inline") {
    edits.RemoveText(token.getLocation(), token.getLength());
  } else {
    llvm::errs() << "Warning: expected 'inline' at the start of a task; not "
                    "removed. Vitis HLS does not support inline tasks.\n";
  }
}

namespace {

// The token-based twin for an attribute spelled by a macro: character
// arithmetic (getLocWithOffset) is meaningless inside an expansion, so the
// attribute's own tokens are dropped, and a neighbouring comma or an
// enclosing `[[ ]]` pair swallowed only when those tokens belong to the same
// invocation -- a bracket in user source stays (that edit would have to span
// the file/expansion boundary).
void RemoveMacroAttrTokens(EditSink& edits, clang::SourceRange attr_range) {
  edits.Describe("lowered attribute");
  const clang::SourceLocation begin = attr_range.getBegin();
  ExpansionSplice* const splice =
      edits.MacroSpliceFor(begin.isMacroID() ? begin : attr_range.getEnd());
  if (splice == nullptr) return;
  const std::optional<size_t> first = splice->IndexAtOrAfter(begin);
  const std::optional<size_t> last =
      splice->IndexAtOrBefore(attr_range.getEnd());
  if (!first || !last || *first > *last) {
    edits.RemoveText(attr_range);  // reports the precise reason
    return;
  }
  size_t lo = *first;
  size_t hi = *last;
  const auto token = [&](size_t i) { return splice->TokenText(i); };
  if (lo > 0 && token(lo - 1) == ",") {
    lo -= 1;
  } else if (hi + 1 < splice->size() && token(hi + 1) == ",") {
    hi += 1;
  } else if (lo >= 2 && hi + 2 < splice->size() && token(lo - 2) == "[" &&
             token(lo - 1) == "[" && token(hi + 1) == "]" &&
             token(hi + 2) == "]") {
    lo -= 2;
    hi += 2;
  }
  edits.DropSpliceTokens(splice, lo, hi, {});
}

}  // namespace

void RemoveLoweredAttr(EditSink& edits, clang::SourceRange attr_range) {
  if (attr_range.getBegin().isMacroID() || attr_range.getEnd().isMacroID()) {
    RemoveMacroAttrTokens(edits, attr_range);
    return;
  }
  auto begin = attr_range.getBegin();
  auto end = attr_range.getEnd();
  auto at = [&](clang::SourceLocation a, clang::SourceLocation b) {
    return edits.getRewrittenText(clang::SourceRange(a, b));
  };
  auto is_space = [&](const std::string& s) {
    return s.empty() || std::isspace(static_cast<unsigned char>(s[0]));
  };
  auto is_alpha = [&](const std::string& s) {
    return !s.empty() && std::isalpha(static_cast<unsigned char>(s[0]));
  };

  // Find the true end of the token.
  for (; is_alpha(at(end.getLocWithOffset(1), end.getLocWithOffset(1)));
       end = end.getLocWithOffset(1)) {
  }
  // Swallow surrounding whitespace.
  for (; is_space(at(begin.getLocWithOffset(-1), begin.getLocWithOffset(-1)));
       begin = begin.getLocWithOffset(-1)) {
  }
  for (; is_space(at(end.getLocWithOffset(1), end.getLocWithOffset(1)));
       end = end.getLocWithOffset(1)) {
  }
  // Swallow a neighbouring comma, or an enclosing [[ ]].
  if (at(begin.getLocWithOffset(-1), begin.getLocWithOffset(-1)) == ",") {
    begin = begin.getLocWithOffset(-1);
  } else if (at(end.getLocWithOffset(1), end.getLocWithOffset(1)) == ",") {
    end = end.getLocWithOffset(1);
  } else if (at(begin.getLocWithOffset(-2), begin.getLocWithOffset(-1)) ==
                 "[[" &&
             at(end.getLocWithOffset(1), end.getLocWithOffset(2)) == "]]") {
    begin = begin.getLocWithOffset(-2);
    end = end.getLocWithOffset(2);
  }
  edits.RemoveText(clang::SourceRange(begin, end));
}

}  // namespace tapa::cc
