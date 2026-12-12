#include "emit.h"

#include <algorithm>
#include <string>

#include "clang/AST/Stmt.h"
#include "clang/Basic/TokenKinds.h"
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
  const uint32_t count = array ? ArraySize(param) : 1;
  std::string type;
  if (!IsInputStream(kind)) {
    // A functional cast needs a single type name. The alias accepts
    // multi-token types and still calls explicit default constructors.
    type = qdma ? "qdma_axis<" + std::to_string(AxisDataWidth(param)) +
                      ", 0, 0, 0>"
                : "::std::remove_reference_t<" + ElementTypeName(param) + ">";
  }
  for (uint32_t i = 0; i < count; ++i) {
    const std::string n = array ? ArrayNameAt(name, i) : name;
    if (IsInputStream(kind)) {
      out.Line("void(" + n + ".read());");
      if (!qdma) out.Line("void(" + n + ".peek(nullptr));");
    } else {
      out.Line(n + ".write(" + type + "());");
    }
  }
}

std::vector<std::string> AddressPortNames(const clang::ParmVarDecl* param,
                                          TapaKind kind) {
  const std::string name = TaskPortName(param);
  if (!IsMmapArray(kind) && !IsStreamArrayPort(kind)) return {name};
  std::vector<std::string> names;
  const uint32_t count = ArraySize(param);
  for (uint32_t i = 0; i < count; ++i) {
    names.push_back(ArrayElemName(name, i));
  }
  return names;
}

std::vector<std::string> ControlPortNames(const clang::ParmVarDecl* param,
                                          TapaKind kind, bool ring) {
  if (!ring && !IsMmapInterface(kind)) return {TaskPortName(param)};
  auto names = AddressPortNames(param, kind);
  for (auto& name : names) name = OffsetName(name);
  return names;
}

void EmitDummyRead(const std::string& name, CodeSink& out, bool is_const) {
  const std::string qual = is_const ? "const " : "";
  // Unary + reads the volatile byte before discarding it. A named
  // temporary could shadow the very parameter being read.
  out.Line("void(+reinterpret_cast<volatile " + qual + "uint8_t&>(" + name +
           "));");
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

namespace {

size_t TokenIndex(const clang::SourceManager& sm,
                  llvm::ArrayRef<clang::syntax::Token> tokens,
                  clang::SourceLocation loc) {
  const auto* it = std::lower_bound(
      tokens.begin(), tokens.end(), loc, [&](const auto& t, auto l) {
        return sm.isBeforeInTranslationUnit(t.location(), l);
      });
  return it != tokens.end() && it->location() == loc ? it - tokens.begin()
                                                     : tokens.size();
}

}  // namespace

clang::SourceLocation AttributeListBegin(const clang::Attr& attr,
                                         EditSink& edits) {
  const auto begin = attr.getRange().getBegin();
  if (!begin.isFileID() || !attr.isStandardAttributeSyntax()) return begin;
  const auto tokens = edits.TokensAt(begin);
  size_t i = TokenIndex(edits.getSourceMgr(), tokens, begin);
  if (i == tokens.size()) return begin;
  // Skip paired brackets inside arguments to earlier attributes in the list.
  unsigned depth = 0;
  while (i > 1) {
    const auto kind = tokens[--i].kind();
    if (kind == clang::tok::r_square) ++depth;
    if (kind != clang::tok::l_square) continue;
    if (depth == 0 && tokens[i - 1].kind() == clang::tok::l_square)
      return tokens[i - 1].location();
    if (depth) --depth;
  }
  return begin;
}

void RemoveInline(const clang::FunctionDecl* func, EditSink& edits) {
  if (!func->isInlineSpecified()) return;
  const auto& sm = edits.getSourceMgr();
  const auto tokens = edits.TokensAt(func->getBeginLoc(), /*expanded=*/true);
  const auto start = TokenIndex(sm, tokens, func->getBeginLoc());
  for (const auto& token : tokens.drop_front(start)) {
    if (!sm.isBeforeInTranslationUnit(token.location(), func->getLocation()))
      break;
    if (token.kind() != clang::tok::kw_inline) continue;
    edits.RemoveText(clang::SourceRange(token.location()));
    return;
  }
  llvm::errs() << "Warning: expected 'inline' at the start of a task; not "
                  "removed. Vitis HLS does not support inline tasks.\n";
}

void RemoveLoweredAttrs(EditSink& edits,
                        std::vector<clang::SourceRange> ranges) {
  if (ranges.empty()) return;
  const auto& sm = edits.getSourceMgr();
  // Several declarators can share one attribute spelling.
  std::sort(ranges.begin(), ranges.end(), [&](auto a, auto b) {
    return sm.isBeforeInTranslationUnit(a.getBegin(), b.getBegin());
  });
  ranges.erase(std::unique(ranges.begin(), ranges.end()), ranges.end());
  namespace tok = clang::tok;
  for (size_t i = 0; i < ranges.size(); ++i) {
    const auto range = ranges[i];
    const auto tokens = edits.TokensAt(range.getBegin());
    if (tokens.empty()) continue;
    const auto index = [&](clang::SourceLocation loc) {
      return TokenIndex(sm, tokens, loc);
    };
    size_t first = index(range.getBegin()), last = index(range.getEnd());
    if (first > last || last == tokens.size()) {
      edits.RemoveText(range);  // report a range crossing an expansion boundary
      continue;
    }
    // A run is one entry for delimiter selection. Never claim an unrelated
    // attribute, or step out of the file or invocation owning the tokens.
    while (i + 1 < ranges.size() && last + 2 < tokens.size() &&
           tokens[last + 1].kind() == tok::comma &&
           tokens[last + 2].location() == ranges[i + 1].getBegin()) {
      const auto end = index(ranges[i + 1].getEnd());
      if (end == tokens.size()) break;
      ++i;
      last = end;
    }
    if (last + 2 < tokens.size() && tokens[last + 1].kind() == tok::comma &&
        tokens[last + 2].kind() == tok::r_square) {
      ++last;
    }
    if (first > 0 && tokens[first - 1].kind() == tok::comma) {
      --first;
    } else if (last + 1 < tokens.size() &&
               tokens[last + 1].kind() == tok::comma) {
      ++last;
    } else if (first >= 2 && last + 2 < tokens.size() &&
               tokens[first - 2].kind() == tok::l_square &&
               tokens[first - 1].kind() == tok::l_square &&
               tokens[last + 1].kind() == tok::r_square &&
               tokens[last + 2].kind() == tok::r_square) {
      first -= 2;
      last += 2;
    }
    edits.RemoveText({tokens[first].location(), tokens[last].location()});
  }
}

}  // namespace tapa::cc
