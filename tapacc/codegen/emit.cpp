#include "emit.h"

#include <algorithm>
#include <set>
#include <string>

#include "clang/AST/DeclTemplate.h"
#include "clang/AST/Stmt.h"
#include "clang/AST/TypeLoc.h"
#include "clang/Basic/TokenKinds.h"
#include "edit_sink.h"
#include "llvm/Support/raw_ostream.h"

#include "conventions.h"
#include "frontend/classify.h"
#include "frontend/diag.h"
#include "frontend/type_args.h"

namespace tapa::cc {

std::string ParameterType(const clang::ParmVarDecl* param,
                          std::optional<uint32_t> frame) {
  auto policy = param->getASTContext().getPrintingPolicy();
  policy.SuppressTagKeyword = true;
  auto type = param->getType();
  if (!frame) return type.getAsString(policy);
  const auto* pack = type->getAs<clang::PackExpansionType>();
  if (pack) type = pack->getPattern();
  // A type alias may include the reference, so its '&' has no source token.
  return "tapa::aie::frame_t<" +
         type.getNonReferenceType().getAsString(policy) + ", " +
         std::to_string(*frame) + ">&" + (pack ? "..." : "");
}

void RewriteFrameParameters(const TaskDecl& task,
                            const clang::FunctionDecl* decl, EditSink& edits,
                            const std::string& guard) {
  // A framed template becomes an overload. Preserve the original declaration
  // for explicit siblings, including when a macro spells the declaration.
  if (const auto* primary = decl->getDescribedFunctionTemplate();
      primary && task.signature.HasFrame()) {
    auto policy = decl->getASTContext().getPrintingPolicy();
    policy.TerseOutput = true;
    policy.PolishForDeclaration = true;
    std::string original = guard.empty() ? "" : "\n" + guard;
    llvm::raw_string_ostream out(original);
    primary->print(out, policy);
    out << ";\n";
    if (!guard.empty()) out << "#endif\n";
    edits.InsertTextAfter(primary->getBeginLoc(), original);
  }
  for (const auto* param : decl->parameters()) {
    const auto frame = task.signature.Parameter(param).FrameAttribute();
    const auto* info = param->getTypeSourceInfo();
    if (!frame || !info) continue;
    const auto range = info->getTypeLoc().getSourceRange();
    const auto type = ParameterType(param, frame);
    if (guard.empty()) {
      edits.ReplaceText(range, type);
    } else {
      edits.InsertTextBefore(range.getBegin(),
                             "\n" + guard + type + "\n#else\n");
      edits.InsertTextAfterToken(range.getEnd(), "\n#endif\n");
    }
  }
}

void EmitDummyStreamRW(const clang::ParmVarDecl* param, const Port& formal,
                       CodeSink& out, bool qdma) {
  const auto kind = formal.kind;
  const bool array = IsStreamArrayPort(kind);
  if (!array && !IsSingleStreamPort(kind)) return;
  if (qdma && array) {
    out.Line(std::string("#error ") + TapaTypeName(kind) +
             " not supported for qdma-based tasks");
    return;
  }
  const auto& name = formal.name;
  std::string type;
  if (!IsInputStream(kind)) {
    // A functional cast needs a single type name. The alias accepts
    // multi-token types and still calls explicit default constructors.
    type = qdma ? "qdma_axis<" + std::to_string(formal.AxisDataWidth()) +
                      ", 0, 0, 0>"
                : "::std::remove_reference_t<" + ElementTypeName(param) + ">";
  }
  for (uint32_t i = 0; i < formal.channels; ++i) {
    const std::string n = array ? ArrayNameAt(name, i) : name;
    if (IsInputStream(kind)) {
      out.Line("void(" + n + ".read());");
      if (!qdma) out.Line("void(" + n + ".peek(nullptr));");
    } else {
      out.Line(n + ".write(" + type + "());");
    }
  }
}

std::vector<PortContext> ProjectPorts(const TaskDecl& task,
                                      const clang::FunctionDecl* decl) {
  const auto params = (decl ? decl : task.def)->parameters();
  std::vector<PortContext> ports;
  ports.reserve(params.size());
  std::set<std::string> taken;
  for (const auto* param : params) {
    const auto& formal = task.signature.Parameter(param);
    ports.push_back({param, formal, {}});
    if (task.signature.level == TaskLevel::kLower) continue;

    auto& controls = ports.back().controls;
    const auto name = decl ? param->getNameAsString() : formal.name;
    if (!formal.HasBaseAddress()) {
      taken.insert(name);
      controls.push_back({name});
      continue;
    }
    for (uint32_t i = 0; i < formal.channels; ++i) {
      auto& control = controls.emplace_back();
      // Preserve the arity of unnamed parameters on forward declarations.
      if (name.empty()) {
        if (formal.ring) control.ring.emplace();
        continue;
      }
      const auto base = formal.IsArray() ? ArrayElemName(name, i) : name;
      control.name = OffsetName(base);
      if (formal.ring)
        control.ring =
            PortContext::Ring{base, RingHostFramesName(base),
                              RingKernelFramesName(base), RingShapeName(base)};
    }
  }

  if (task.signature.level == TaskLevel::kLower) return ports;

  // No natural control ends in _tapa, so escaping a conflict cannot
  // take the name of a later control. See tapa_ir::port::ControlNames.
  const auto claim = [&](std::string& name) {
    while (!name.empty() && !taken.insert(name).second) name += "_tapa";
  };
  for (auto& port : ports) {
    if (!port.formal.HasBaseAddress()) continue;
    for (auto& control : port.controls) {
      claim(control.name);
      if (auto& ring = control.ring) {
        claim(ring->host);
        claim(ring->kernel);
        claim(ring->shape);
      }
    }
  }
  return ports;
}

std::string Backend::GenerateWrapper(const TaskDecl& binding) const {
  const auto& task = binding.signature;
  // The concrete signature, call and interface pragmas follow the same
  // parameter order. An upper task's wrapper is just its interface shell.
  const bool upper = task.level == TaskLevel::kUpper;
  std::vector<std::string> params;
  std::vector<std::string> args;
  CodeSink sink;
  const auto ports = ProjectPorts(binding);
  EmitShellPragmas(binding, ports, sink);
  for (const auto& port : ports) {
    EmitPortPreamble(port, sink);
    const auto& formal = port.formal;
    if (upper && IsMmapInterface(formal.kind)) {
      for (const auto& control : port.controls) {
        params.push_back("uint64_t " + control.name);
      }
    } else {
      const auto& name = formal.name;
      const auto frame =
          task.IsAieKernel() ? formal.FrameAttribute() : std::nullopt;
      params.push_back(ParameterType(port.param, frame) + " " + name);
      if (!upper) args.push_back(name);
    }
  }

  // A helper or parameter at the insertion site can shadow the task.
  return sink.Wrapper(task.name, params, upper ? "" : "::" + task.readable_name,
                      args, task.aie_entry.empty() ? "" : "TAPA_AIE_INLINE ");
}

void EmitDummyRead(const std::string& name, CodeSink& out, bool is_const) {
  const std::string qual = is_const ? "const " : "";
  // Unary + reads the volatile byte before discarding it. A named
  // temporary could shadow the very parameter being read.
  out.Line("void(+reinterpret_cast<volatile " + qual + "uint8_t&>(" + name +
           "));");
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

// In [[using tapa: ...]] Clang can anchor an attribute at the namespace
// or the name. Find the expanded keyword even when a macro spells it.
clang::SourceLocation AttributePrefix(clang::SourceLocation loc,
                                      EditSink& edits) {
  const auto& sm = edits.getSourceMgr();
  const auto tokens = edits.TokensAt(loc, /*expanded=*/true);
  auto index = TokenIndex(sm, tokens, loc);
  if (index == tokens.size()) return loc;
  if (index >= 3 && tokens[index - 1].kind() == clang::tok::colon) index -= 2;
  if (!index || tokens[index - 1].kind() != clang::tok::kw_using) return loc;
  const auto prefix = tokens[index - 1].location();
  return loc.isFileID() ? sm.getExpansionLoc(prefix) : prefix;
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

void RemoveEmptyParameter(const clang::FunctionDecl* decl, unsigned index,
                          bool has_previous, EditSink& edits) {
  namespace tok = clang::tok;
  const auto& sm = edits.getSourceMgr();
  const auto loc = decl->getParamDecl(index)->getBeginLoc();
  const auto tokens = edits.TokensAt(loc, /*expanded=*/true);
  // The separator precedes the next declarator and any attributes on it.
  // Start at the AST anchor so commas in types and defaults never count.
  const auto boundary = [&](unsigned i) {
    if (i == decl->getNumParams())
      return TokenIndex(sm, tokens, decl->getFunctionTypeLoc().getRParenLoc());
    auto at = TokenIndex(sm, tokens, decl->getParamDecl(i)->getBeginLoc());
    if (at == tokens.size()) return at;
    unsigned depth = 0;
    while (at > 0) {
      const auto kind = tokens[--at].kind();
      if (!depth && (kind == tok::comma || kind == tok::l_paren)) return at;
      if (kind == tok::r_paren || kind == tok::r_square) ++depth;
      if (depth && (kind == tok::l_paren || kind == tok::l_square)) --depth;
    }
    return tokens.size();
  };
  size_t first = boundary(index), end = boundary(index + 1);
  if (first >= end || end == tokens.size()) {
    ReportCustomDiag(decl->getASTContext(), clang::DiagnosticsEngine::Error,
                     loc,
                     "cannot locate the delimiters of an empty task parameter");
    return;
  }
  // Leading empty parameters each consume the following comma. Once a
  // parameter survives, every empty parameter takes its preceding comma.
  if (!has_previous) {
    ++first;
    if (tokens[end].kind() == tok::comma) ++end;
  }
  // A macro can provide just the type, the separator or several parameters.
  for (const auto& token : tokens.slice(first, end - first))
    edits.RemoveText(clang::SourceRange(token.location()));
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
    // Adjacent attributes share delimiters. In a C++17 using-list
    // several AST ranges can also start at the same namespace token.
    // Consume their union once, within this file or macro invocation.
    while (i + 1 < ranges.size()) {
      const auto next = index(ranges[i + 1].getBegin());
      if (next == tokens.size() ||
          (next > last &&
           (next != last + 2 || tokens[last + 1].kind() != tok::comma)))
        break;
      const auto end = index(ranges[i + 1].getEnd());
      if (end == tokens.size()) break;
      ++i;
      last = std::max(last, end);
    }
    const bool comma =
        last + 2 < tokens.size() && tokens[last + 1].kind() == tok::comma;
    if (comma && tokens[last + 2].kind() != tok::r_square) {
      // The next entry still needs the shared namespace.
      if (tokens[first + 1].kind() == tok::colon) first += 2;
    } else {
      // Own the prefix only within the current file or expansion.
      first = std::min(first, index(AttributePrefix(range.getBegin(), edits)));
      if (comma) ++last;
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
