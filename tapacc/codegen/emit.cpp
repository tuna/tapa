#include "emit.h"

#include <algorithm>
#include <string>

#include "clang/AST/DeclTemplate.h"
#include "clang/AST/QualTypeNames.h"
#include "clang/AST/Stmt.h"
#include "clang/AST/TypeLoc.h"
#include "clang/Basic/TokenKinds.h"
#include "edit_sink.h"
#include "llvm/ADT/StringMap.h"
#include "llvm/Support/raw_ostream.h"

#include "conventions.h"
#include "frontend/classify.h"
#include "frontend/diag.h"
#include "frontend/type_args.h"

namespace tapa::cc {

static clang::QualType TypeAtSite(clang::QualType type, const PortDecl& port) {
  const auto& [param, formal, after] = port;
  if (!after) return type;
  const auto* from = param->getDeclContext()->getParent()->getRedeclContext();
  const auto* to = after->getLexicalDeclContext()->getRedeclContext();
  if (from->Equals(to)) return type;
  return clang::TypeName::getFullyQualifiedType(type, param->getASTContext(),
                                                /*WithGlobalNsPrefix=*/true);
}

std::string ElementTypeAtSite(const PortDecl& port) {
  if (port.after && port.formal.prototype)
    return port.formal.prototype->element;
  const auto* arg = ElementArgument(port.param);
  const auto type = TemplateArgType(arg);
  if (!port.after || type.isNull()) return TemplateArgName(arg);
  const clang::TemplateArgument at_site(TypeAtSite(type, port));
  return TemplateArgName(&at_site);
}

std::string ParameterType(const PortDecl& port, std::optional<uint32_t> frame) {
  const auto* prototype = port.after ? port.formal.prototype : nullptr;
  auto policy = port.param->getASTContext().getPrintingPolicy();
  policy.SuppressTagKeyword = true;
  auto type = TypeAtSite(port.param->getType(), port);
  if (!frame)
    return prototype ? prototype->parameter : type.getAsString(policy);
  const auto* pack = type->getAs<clang::PackExpansionType>();
  if (pack) type = pack->getPattern();
  // A type alias may include the reference, so its '&' has no source token.
  const auto value = prototype ? prototype->value
                               : type.getNonReferenceType().getAsString(policy);
  return "tapa::aie::frame_t<" + value + ", " + std::to_string(*frame) + ">&" +
         (pack ? "..." : "");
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
    const auto& formal = task.signature.Parameter(param);
    const auto frame = formal.FrameAttribute();
    const auto* info = param->getTypeSourceInfo();
    if (!frame || !info) continue;
    const auto range = info->getTypeLoc().getSourceRange();
    const auto type = ParameterType({param, formal}, frame);
    if (guard.empty()) {
      edits.ReplaceText(range, type);
    } else {
      edits.InsertTextBefore(range.getBegin(),
                             "\n" + guard + type + "\n#else\n");
      edits.InsertTextAfterToken(range.getEnd(), "\n#endif\n");
    }
  }
}

void EmitDummyStreamRW(const PortDecl& port, CodeSink& out, bool qdma) {
  const auto& formal = port.formal;
  const auto kind = formal.kind;
  const bool array = IsStreamArrayPort(kind);
  if (!array && !IsSingleStreamPort(kind)) return;
  if (qdma && array) {
    out.Line("#error ", TapaTypeName(kind),
             " not supported for qdma-based tasks");
    return;
  }
  std::string type;
  if (!IsInputStream(kind)) {
    // A functional cast needs a single type name. The alias accepts
    // multi-token types and still calls explicit default constructors.
    type = qdma ? "qdma_axis<" + std::to_string(formal.AxisDataWidth()) +
                      ", 0, 0, 0>"
                : "::std::remove_reference_t<" + ElementTypeAtSite(port) + ">";
  }
  for (uint32_t lane = 0; lane < formal.channels; ++lane) {
    const auto n = formal.NameAt(lane);
    if (IsInputStream(kind)) {
      out.Line("void(", n, ".read());");
      if (!qdma) out.Line("void(", n, ".peek(nullptr));");
    } else {
      out.Line(n, ".write(", type, "());");
    }
  }
}

std::vector<PortContext> ProjectPorts(const TaskDecl& task,
                                      const clang::FunctionDecl* decl) {
  const auto params = (decl ? decl : task.def)->parameters();
  std::vector<PortContext> ports;
  ports.reserve(params.size());
  const auto name_of = [decl](const PortContext& p) -> llvm::StringRef {
    return decl ? p.param->getName() : llvm::StringRef(p.formal.name);
  };
  llvm::StringMap<const Port*> declared;
  const bool upper = task.signature.level == TaskLevel::kUpper;
  for (const auto* param : params) {
    const auto& formal = task.signature.Parameter(param);
    ports.push_back({{param, formal, task.invoker}, {}, {}});
    if (!upper) continue;
    auto& port = ports.back();
    const auto name = name_of(port);
    // Empty mmaps have no entry in the task graph.
    if (!name.empty() && (formal.kind != TapaKind::kMmaps || formal.channels))
      declared.try_emplace(name, &formal);
    if (!formal.HasBaseAddress()) port.controls.push_back(name.str());
  }
  if (!upper) return ports;

  // Keep the numbered channels of each group together. A direct memory
  // may be named exactly like one of them. No generated lane ends in
  // _tapa, so only declared names can occupy a candidate alias.
  const auto address = [&](llvm::StringRef name) {
    const auto [group, index] = name.rsplit('_');
    const auto* array = declared.lookup(group);
    auto base = name.str();
    uint32_t lane;
    if (array && array->HasBaseAddress() && array->IsArray() &&
        !index.getAsInteger(10, lane) && lane < array->channels &&
        index == std::to_string(lane)) {
      do {
        base += "_tapa";
      } while (declared.contains(base));
    }
    return base;
  };
  // Distinct bases give distinct controls. Only the source parameters
  // left in place can occupy a control. See tapa_ir::port::ControlNames.
  const auto claim = [&](std::string name) {
    while (const auto* param = declared.lookup(name)) {
      if (param->HasBaseAddress()) break;
      name += "_tapa";
    }
    return name;
  };
  for (auto& port : ports) {
    const auto& formal = port.formal;
    if (!formal.HasBaseAddress()) continue;
    port.controls.resize(formal.channels);
    if (formal.ring) port.rings.resize(formal.channels);
    const auto name = name_of(port);
    // Preserve the arity of unnamed parameters on forward declarations.
    if (name.empty()) continue;
    for (uint32_t i = 0; i < formal.channels; ++i) {
      const auto base =
          formal.IsArray() ? ArrayElemName(name, i) : address(name);
      port.controls[i] = claim(OffsetName(base));
      if (formal.ring)
        port.rings[i] = {base, claim(RingHostFramesName(base)),
                         claim(RingKernelFramesName(base)),
                         claim(RingShapeName(base))};
    }
  }
  return ports;
}

// A wrapper and an ordinary PL body each need one layout. Portable
// AI Engine definitions change only the types of frame parameters.
Backend::Backend(const TaskDecl& task, bool vitis_kernel)
    : target_(task.target),
      level_(task.signature.level == TaskLevel::kLower ? InterfaceLevel::kLower
             : vitis_kernel ? InterfaceLevel::kTop
                            : InterfaceLevel::kMiddle),
      ports_(task.invoker || (target_ != SynthTarget::Aie &&
                              task.def->isThisDeclarationADefinition())
                 ? ProjectPorts(task)
                 : std::vector<PortContext>{}) {}

void EmitDummyRead(const std::string& name, CodeSink& out, bool is_const) {
  // Unary + reads the volatile byte before discarding it. A named
  // temporary could shadow the very parameter being read.
  out.Line("void(+reinterpret_cast<volatile ", is_const ? "const " : "",
           "uint8_t&>(", name, "));");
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

// In [[using tapa: ...]] Clang can anchor an attribute at the namespace
// or the name. Find the expanded keyword even when a macro spells it.
clang::SourceLocation AttributePrefix(clang::SourceLocation loc,
                                      EditSink& edits) {
  const auto tokens = edits.TokensAt(loc, /*expanded=*/true);
  auto index = tokens.IndexAt(loc);
  if (index == tokens.size()) return loc;
  if (index >= 3 && tokens[index - 1].kind() == clang::tok::colon) index -= 2;
  if (!index || tokens[index - 1].kind() != clang::tok::kw_using) return loc;
  const auto prefix = tokens[index - 1].location();
  return loc.isFileID() ? tokens.sm.getExpansionLoc(prefix) : prefix;
}

}  // namespace

clang::SourceLocation AttributeListBegin(const clang::Attr& attr,
                                         EditSink& edits) {
  const auto begin = attr.getRange().getBegin();
  if (!begin.isFileID() || !attr.isStandardAttributeSyntax()) return begin;
  const auto tokens = edits.TokensAt(begin);
  size_t i = tokens.IndexAt(begin);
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
  const auto loc = decl->getParamDecl(index)->getBeginLoc();
  const auto tokens = edits.TokensAt(loc, /*expanded=*/true);
  // The separator precedes the next declarator and any attributes on it.
  // Start at the AST anchor so commas in types and defaults never count.
  const auto boundary = [&](unsigned i) {
    if (i == decl->getNumParams())
      return tokens.IndexAt(decl->getFunctionTypeLoc().getRParenLoc());
    auto at = tokens.IndexAt(decl->getParamDecl(i)->getBeginLoc());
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
    ErrorAt(decl->getASTContext(), loc,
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
  const auto tokens = edits.TokensAt(func->getBeginLoc(), /*expanded=*/true);
  const auto start = tokens.IndexAt(func->getBeginLoc());
  for (const auto& token : tokens.drop_front(start)) {
    if (!tokens.sm.isBeforeInTranslationUnit(token.location(),
                                             func->getLocation()))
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
    size_t first = tokens.IndexAt(range.getBegin()),
           last = tokens.IndexAt(range.getEnd());
    if (first > last || last == tokens.size()) {
      edits.RemoveText(range);  // report a range crossing an expansion boundary
      continue;
    }
    // Adjacent attributes share delimiters. In a C++17 using-list
    // several AST ranges can also start at the same namespace token.
    // Consume their union once, within this file or macro invocation.
    while (i + 1 < ranges.size()) {
      const auto next = tokens.IndexAt(ranges[i + 1].getBegin());
      if (next == tokens.size() ||
          (next > last &&
           (next != last + 2 || tokens[last + 1].kind() != tok::comma)))
        break;
      const auto end = tokens.IndexAt(ranges[i + 1].getEnd());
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
      first = std::min(
          first, tokens.IndexAt(AttributePrefix(range.getBegin(), edits)));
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
