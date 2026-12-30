#include <map>
#include <set>
#include <string>
#include <utility>
#include <vector>

#include "clang/AST/ASTLambda.h"
#include "clang/AST/Attr.h"
#include "clang/AST/Decl.h"
#include "clang/AST/DeclTemplate.h"
#include "clang/AST/Stmt.h"
#include "clang/Basic/Attributes.h"
#include "clang/Basic/SourceManager.h"
#include "clang/Lex/Lexer.h"
#include "edit_sink.h"
#include "llvm/ADT/ArrayRef.h"
#include "llvm/ADT/STLExtras.h"
#include "llvm/ADT/STLFunctionalExtras.h"
#include "llvm/ADT/SmallPtrSet.h"
#include "llvm/ADT/SmallString.h"
#include "llvm/ADT/SmallVector.h"
#include "llvm/ADT/StringExtras.h"
#include "llvm/ADT/StringRef.h"
#include "llvm/ADT/Twine.h"

#include "backend.h"
#include "conventions.h"
#include "emit.h"
#include "tree_writer.h"

#include "frontend/build_program.h"
#include "frontend/classify.h"
#include "frontend/diag.h"
#include "frontend/discover.h"
#include "frontend/program_builder.h"

namespace tapa::cc {

namespace {

void AttributeError(const clang::Attr& attr, EditSink& edits,
                    llvm::StringRef problem) {
  ErrorAt(edits.getASTContext(), attr.getRange().getBegin(), "[[tapa::%0]] %1")
      << TapaAttrName(attr) << problem;
}

// Consume the complete signature before copying a stub, even when
// its body is unreachable or emitted separately in a mangled wrapper.
void CleanSignature(const clang::FunctionDecl* func, EditSink& edits,
                    const TaskDecl* task = nullptr) {
  std::vector<clang::SourceRange> lowered;
  for (const auto* attr : func->attrs()) {
    if (llvm::isa<clang::TapaPipelineAttr>(attr) &&
        !func->isThisDeclarationADefinition()) {
      AttributeError(*attr, edits,
                     "on a function declaration: the pragma lowers into the "
                     "body, so put it on the definition");
    }
    if (llvm::isa<clang::TapaPipelineAttr, clang::TapaTargetAttr>(attr))
      lowered.push_back(attr->getRange());
  }
  // A parameter with no channels owns its full spelling. Handle its
  // attributes here too so a macro invocation is edited exactly once.
  bool has_previous = false;
  for (const auto* param : func->parameters()) {
    if (task && task->Omits(param)) {
      RemoveEmptyParameter(func, param->getFunctionScopeIndex(), has_previous,
                           edits);
      continue;
    }
    has_previous = true;
    for (const auto* attr : param->attrs()) {
      if (!TapaAttrName(*attr).empty()) lowered.push_back(attr->getRange());
    }
  }
  RemoveLoweredAttrs(edits, std::move(lowered));
}

// Only retained bodies still have an insertion point at their opening brace.
// Preserve pragma order when function and parameter attributes share it.
void LowerSignaturePragmas(const clang::FunctionDecl* func, SynthTarget target,
                           EditSink& edits, bool params_first = true) {
  const auto* body = func->getBody();
  if (!body) return;
  const auto pipeline = [&] {
    for (const auto* attr : func->specific_attrs<clang::TapaPipelineAttr>())
      LowerRegionAttr(target, *attr, *body, PragmaRegion::kFunction, edits);
  };
  if (!params_first) pipeline();
  for (const auto* param : func->parameters()) {
    for (const auto* attr : param->attrs()) {
      if (!TapaAttrName(*attr).empty())
        LowerVarAttr(target, *attr, *param, *body, edits);
    }
  }
  if (params_first) pipeline();
}

// A shell replaces the body wholesale. Keep diagnostics on its original
// statements, but never edit a source range the backend already replaced.
void LowerStmtAttrs(const clang::Stmt* stmt, const clang::Stmt* parent,
                    SynthTarget target, EditSink& edits, bool keep_body) {
  const auto* decls = llvm::dyn_cast<clang::DeclStmt>(stmt);
  const auto* annotated = llvm::dyn_cast<clang::AttributedStmt>(stmt);
  if (!decls && !annotated) return;
  std::vector<clang::SourceRange> lowered;
  const auto lower = [&](const clang::Attr& attr, const char* problem) {
    if (problem) AttributeError(attr, edits, problem);
    if (problem || !keep_body) return false;
    lowered.push_back(attr.getRange());
    return true;
  };

  if (decls) {
    if (keep_body) LowerDecl(target, *decls, edits);
    // A pragma following a for-init or condition would land inside the
    // parentheses. In a block each declarator receives its own pragma,
    // even when several declarators share the same source attribute.
    const char* problem = nullptr;
    if (!llvm::isa_and_nonnull<clang::CompoundStmt>(parent))
      problem =
          "on a declaration outside a block (a for-init or condition "
          "declaration) has no region to lower into; move the "
          "declaration into a block";
    for (const auto* decl : decls->decls()) {
      const auto* var = llvm::dyn_cast<clang::VarDecl>(decl);
      if (!var) continue;
      for (const auto* attr : var->attrs())
        if (!TapaAttrName(*attr).empty() && lower(*attr, problem))
          LowerVarAttr(target, *attr, *var, *decls, edits);
    }
  } else {
    // A loop owns its body. A conditional owns a region only when the
    // then-branch is one braced block and there is no else-branch.
    const auto* region = annotated->getSubStmt();
    const char* problem = nullptr;
    if (const auto* branch = llvm::dyn_cast<clang::IfStmt>(region)) {
      region = branch->getThen();
      if (!llvm::isa<clang::CompoundStmt>(region))
        problem =
            "on a braceless `if` would constrain the enclosing region "
            "instead; add braces to the branch";
      else if (branch->getElse())
        problem =
            "on an `if` with an `else` would constrain only the "
            "then-branch; put it on the braced block of the branch you mean";
    }
    const auto* loop = LoopBody(region);
    const auto kind = loop ? PragmaRegion::kLoop : PragmaRegion::kStatement;
    for (const auto* attr : annotated->getAttrs())
      if (!TapaAttrName(*attr).empty() && lower(*attr, problem))
        LowerRegionAttr(target, *attr, loop ? *loop : *region, kind, edits);
  }
  RemoveLoweredAttrs(edits, std::move(lowered));
}

// A discarded arm can close directly or hand off a handle to a caller
// or helper. A plain read or write alone cannot introduce an end marker.
bool MayClose(const clang::Stmt* stmt) {
  if (const auto* ret = llvm::dyn_cast<clang::ReturnStmt>(stmt))
    return ret->getRetValue() &&
           IsStream(ClassifyTapaType(ret->getRetValue()->getType()));
  if (const auto* ctor = llvm::dyn_cast<clang::CXXConstructExpr>(stmt))
    return HasStreamParameter(ctor->getConstructor());
  const auto* call = llvm::dyn_cast<clang::CallExpr>(stmt);
  if (!call) return false;
  const auto* func = call->getDirectCallee();
  return !func || clang::isLambdaCallOperator(func) ||
         (func->getIdentifier() && IsClose(func->getName())) ||
         HasStreamParameter(func);
}

// A compile-time choice of stream or lane can direct an end marker to
// the AI Engine if the device evaluates the selector differently.
void CheckStreamSelector(const clang::Stmt* stmt, EditSink& edits) {
  const auto* choice = llvm::dyn_cast<clang::ConditionalOperator>(stmt);
  if (!choice && !llvm::isa<clang::CallExpr>(stmt)) return;
  const auto source =
      GetNamedSource(llvm::cast<clang::Expr>(stmt), nullptr, /*receiver=*/true);
  if (!source || !IsStream(source->kind)) return;
  const auto* expr = choice ? choice->getCond() : source->subscript;
  if (!expr) return;
  // One macro argument can also be used for its type or spelling.
  const auto& sm = edits.getSourceMgr();
  if (IsLiteral(expr) || sm.isMacroArgExpansion(expr->getExprLoc())) return;
  const auto& ctx = edits.getASTContext();
  const auto value = expr->getIntegerConstantExpr(ctx);
  // A constexpr function can return a different value when forced into
  // a template argument, for example via std::is_constant_evaluated.
  clang::Expr::EvalResult constant;
  if (!value || value->isNegative() || value->getActiveBits() > 31 ||
      !expr->EvaluateAsConstantExpr(constant, ctx) ||
      constant.Val.getInt() != *value)
    return;
  const auto range = clang::Lexer::makeFileCharRange(
      clang::CharSourceRange::getTokenRange(expr->getSourceRange()), sm,
      edits.getLangOpts());
  if (range.isInvalid()) return;
  edits.InsertTextBefore(range.getBegin(),
                         "(::tapa::internal::checked_stream_selector<" +
                             std::to_string(value->getZExtValue()) +
                             (choice ? ", bool(" : ", int("));
  edits.InsertTextAfter(range.getEnd(), ")>())");
}

void LowerBody(const clang::FunctionDecl* func, SynthTarget target,
               EditSink& edits, bool keep_body, bool mixed) {
  const bool streams = keep_body && mixed && target == SynthTarget::HLS &&
                       HasStreamParameter(func);
  const bool movers =
      keep_body && target == SynthTarget::Aie && func->isDependentContext();
  llvm::SmallPtrSet<const clang::Stmt*, 8> closes;
  VisitStatements(func->getBody(), [&](const auto* stmt, const auto* parent) {
    LowerStmtAttrs(stmt, parent, target, edits, keep_body);
    if (!streams && !movers) return;
    if (streams) {
      if (MayClose(stmt)) closes.insert(stmt);
      if (closes.contains(stmt)) closes.insert(parent);
      CheckStreamSelector(stmt, edits);
    }
    const auto* branch = llvm::dyn_cast<clang::IfStmt>(stmt);
    if (!branch || !branch->isConstexpr() || IsLiteral(branch->getCond()))
      return;
    const auto active = branch->getNondiscardedCase(edits.getASTContext());
    if (!active) return;
    // A discarded arm can hide an AI Engine mover or a PL stream close.
    // Instantiate the assertion only if the device selects that arm.
    const bool keep_then = *active == branch->getThen();
    const auto* inactive = keep_then ? branch->getElse() : branch->getThen();
    if (!inactive || (streams && !closes.contains(inactive))) return;
    const auto& sm = edits.getSourceMgr();
    auto span = inactive->getSourceRange();
    if (sm.getExpansionLoc(span.getBegin()) ==
        sm.getExpansionLoc(keep_then ? branch->getElseLoc()
                                     : branch->getRParenLoc()))
      return;
    // Include the terminator before asking Clang for an exact file
    // range. A single macro can also spell a neighboring statement.
    const auto tokens = edits.TokensAt(span.getEnd(), /*expanded=*/true);
    const size_t next = tokens.IndexAt(span.getEnd()) + 1;
    if (next < tokens.size() && tokens[next].kind() == clang::tok::semi)
      span.setEnd(tokens[next].location());
    const auto range = clang::Lexer::makeFileCharRange(
        clang::CharSourceRange::getTokenRange(span), sm, edits.getLangOpts());
    if (range.isInvalid()) return;
    edits.InsertTextBefore(range.getBegin(), "{ ");
    edits.InsertTextAfter(range.getEnd(),
                          " ::tapa::internal::discarded_branch<>(); }");
  });
}

// In skipped source and in the final mirror, an attribute can have no AST
// node. Use Clang's raw lexer so comments, quoted text, digit separators and
// escaped newlines have the same boundaries as in the original parse.
struct AttributeEntry {
  unsigned begin;
  unsigned end;
  std::string name;  // Empty for entries outside the tapa namespace.
  unsigned scope;    // Start of the attribute name or its shared namespace.
};

void VisitAttributeLists(
    const llvm::Twine& code, const clang::ASTContext& ctx,
    llvm::function_ref<void(unsigned, unsigned, llvm::ArrayRef<AttributeEntry>)>
        visit) {
  const auto& lang = ctx.getLangOpts();
  namespace tok = clang::tok;
  const auto text = code.getSingleStringRef();
  if (!text.contains("tapa") && !text.contains('\\') && !lang.Trigraphs) return;
  // Clang needs a NUL sentinel. Only skipped slices need a temporary
  // buffer. A whole rendered file already has one.
  llvm::SmallVector<char, 256> storage;
  const auto buffer = code.toNullTerminatedStringRef(storage);
  clang::Lexer lexer({}, lang, buffer.data(), buffer.data(),
                     buffer.data() + buffer.size());
  bool directive = false;
  const auto next = [&]() {
    clang::Token token;
    do {
      lexer.LexFromRawLexer(token);
      // Macro definitions may quote attributes. Only expanded code counts.
      if (token.isAtStartOfLine()) directive = token.is(tok::hash);
    } while (directive && token.isNot(tok::eof));
    return token;
  };
  const auto offset = [&](const clang::Token& current) {
    return lexer.getCurrentBufferOffset() - current.getLength();
  };

  // Raw token offsets still include line splices. Compare the translated
  // identifier, but edit exactly the original bytes.
  llvm::SmallString<32> cleaned;
  const auto spelling = [&](const clang::Token& token) -> llvm::StringRef {
    if (token.isNot(tok::raw_identifier)) return {};
    if (!token.needsCleaning()) return token.getRawIdentifier();
    cleaned.resize_for_overwrite(token.getLength());
    const char* data = cleaned.data();
    const auto size =
        clang::Lexer::getSpelling(token, data, ctx.getSourceManager(), lang);
    return {data, size};
  };

  for (auto first = next(); first.isNot(tok::eof); first = next()) {
    const unsigned open = offset(first);
    const bool gnu = first.isNot(tok::l_square);
    if (gnu) {
      const auto key = spelling(first);
      if ((key != "__attribute__" && key != "__attribute") ||
          next().isNot(tok::l_paren))
        continue;
    }
    if (next().isNot(gnu ? tok::l_paren : tok::l_square)) continue;
    const auto close = gnu ? tok::r_paren : tok::r_square;
    std::vector<AttributeEntry> entries;
    unsigned shared = 0;
    unsigned begin = lexer.getCurrentBufferOffset();
    auto token = next();
    const auto identifier = [&]() {
      const auto name = spelling(token);
      if (!name.empty()) token = next();
      return name;
    };
    for (;;) {
      auto at = offset(token);
      auto name = identifier();
      if (entries.empty() && name == "using") {
        const auto address = offset(token);
        if (identifier() == "tapa") shared = address;
        if (token.isNot(tok::colon)) break;
        token = next();
        at = offset(token);
        name = identifier();
      }
      auto scope = shared;
      if (!name.empty() && token.is(tok::coloncolon)) {
        scope = name == "tapa" ? at : 0;
        token = next();
        name = identifier();
      } else if (gnu &&
                 clang::hasAttribute(clang::AttributeCommonInfo::AS_GNU, "",
                                     name, ctx.getTargetInfo(), lang, false)) {
        if (name.consume_front("__")) name.consume_back("__");
        if (name.consume_front("tapa_")) scope = at;
      }
      // A qualified name inside another attribute's arguments is just C++.
      unsigned depth = 0;
      while (token.isNot(tok::eof) &&
             (depth || !token.isOneOf(tok::comma, close))) {
        if (token.isOneOf(tok::l_paren, tok::l_square, tok::l_brace))
          ++depth;
        else if (depth &&
                 token.isOneOf(tok::r_paren, tok::r_square, tok::r_brace))
          --depth;
        token = next();
      }
      if (token.is(tok::eof)) break;
      entries.push_back({begin, offset(token), scope ? name.str() : "", scope});
      if (token.is(close)) {
        if (next().is(close))
          visit(open, lexer.getCurrentBufferOffset(), entries);
        break;
      }
      begin = lexer.getCurrentBufferOffset();
      token = next();
    }
  }
}

// Apply skipped attributes before a body can be replaced. Each guarded
// copy of a definition starts with the same edits, without repeating the
// diagnostic or scanning the skipped source again.
void StripSkippedAttrs(EditSink& edits) {
  const auto skipped = edits.SkippedRanges();
  auto& ctx = edits.getASTContext();
  const clang::SourceManager& sm = ctx.getSourceManager();
  for (const auto& range : skipped) {
    const auto begin = range.getBegin();
    const auto* buffer = edits.BufferForLocation(begin);
    if (!buffer) continue;
    const auto code = clang::Lexer::getSourceText(
        clang::CharSourceRange::getCharRange(range), sm, ctx.getLangOpts());
    VisitAttributeLists(
        code, ctx, [&](unsigned open, unsigned end, const auto& entries) {
          const auto at = begin.getLocWithOffset(open);
          // An attribute active in any inclusion is handled by its AST.
          for (auto file : buffer->files()) {
            if (file == sm.getFileID(at)) continue;
            const auto alias = sm.getLocForStartOfFile(file).getLocWithOffset(
                sm.getFileOffset(at));
            if (llvm::none_of(skipped, [&](const auto& inactive) {
                  return inactive.fullyContains(alias);
                }))
              return;
          }
          // Keep non-TAPA entries in a mixed list, including the original
          // brackets, whitespace and argument text.
          bool changed = false;
          std::string kept;
          for (const auto& entry : entries) {
            if (entry.name.empty()) {
              if (!kept.empty()) kept += ',';
              kept += code.slice(entry.begin, entry.end).str();
              continue;
            }
            changed = true;
            RemarkAt(ctx, at,
                     "[[tapa::%0]] is in code the preprocessor skips and "
                     "takes no effect")
                << entry.name;
          }
          if (!changed) return;
          if (!kept.empty()) {
            kept = (code.slice(open, entries.front().begin) + kept +
                    code.slice(entries.back().end, end))
                       .str();
          }
          const auto span = clang::CharSourceRange::getCharRange(
              at, begin.getLocWithOffset(end));
          edits.ReplaceText(span, kept);
        });
  }
}

}  // namespace

void ProgramBuilder::ReportLeakedAttrs(const std::string& file,
                                       clang::ASTContext& ctx) {
  const auto& code = tree_writer_.Rendered(file);
  // A valid subject can still have no lowering site. For example, the
  // parameter of a function type has no function body for its pragma.
  VisitAttributeLists(code, ctx, [&](unsigned, unsigned, const auto& entries) {
    for (const auto& entry : entries) {
      const llvm::StringRef name = entry.name;
      if (name.empty()) continue;
      if (!reported_leaks_.insert((file + ":" + name).str()).second) continue;
      const unsigned line =
          llvm::StringRef(code).take_front(entry.scope).count('\n') + 1;
      ErrorAt(ctx, {},
              "[[tapa::%0]] was not lowered and would reach the vendor "
              "verbatim in the mirrored file '%1' (line %2); "
              "it is on a subject no pragma is emitted for")
          << name << file << line;
    }
  });
}

namespace {

std::string CaptureStub(const TaskDecl& task, clang::SourceLocation begin,
                        EditSink& edits, EditSink& original) {
  const auto* func = task.def;
  // The declaration stub has no body to hold pragmas. Consume its
  // signature attributes before copying the text shared by both branches.
  CleanSignature(func, edits, &task);
  // A macro body starts at the invocation spelling it.
  const auto end =
      edits.getSourceMgr().getExpansionLoc(func->getBody()->getBeginLoc());
  auto signature = clang::CharSourceRange::getCharRange(begin, end);
  return original.GuardCopy(
      signature.getAsRange(),
      edits.getRewrittenText(signature, /*stub=*/true) + ";");
}

clang::SourceRange DeclarationRange(const clang::FunctionDecl* func,
                                    EditSink& edits) {
  const auto& sm = edits.getSourceMgr();
  const auto* tpl = func->getDescribedFunctionTemplate();
  auto begin = tpl ? tpl->getBeginLoc() : func->getBeginLoc();
  // Clang can omit leading attribute lists from the declaration range.
  // Walk their expanded tokens, including unknown vendor attributes,
  // empty lists and paired brackets inside arguments.
  const auto tokens = edits.TokensAt(begin, /*expanded=*/true);
  size_t i = tokens.IndexAt(begin);
  while (i < tokens.size() && i >= 2 &&
         tokens[i - 1].kind() == clang::tok::r_square &&
         tokens[i - 2].kind() == clang::tok::r_square) {
    unsigned depth = 0;
    do {
      const auto kind = tokens[--i].kind();
      if (kind == clang::tok::r_square) ++depth;
      if (kind == clang::tok::l_square) --depth;
    } while (depth && i);
    if (depth) break;
    begin = tokens[i].location();
  }
  // A macro spelling only a prefix of the definition (a specifier, an
  // attribute: `KERNEL void Leaf(...) {...}`) leaves the rest spelled in
  // the file, so the definition starts at that invocation. Only one
  // invocation spelling the whole definition owns it.
  const clang::SourceLocation end = func->getEndLoc();
  if (begin.isMacroID()) {
    const auto invocation = sm.getExpansionLoc(begin);
    if (end.isFileID() || sm.getExpansionLoc(end) != invocation)
      begin = invocation;
  }
  return {begin, end};
}

constexpr char kExternOpen[] = "extern \"C\" {\n\n";
constexpr char kExternClose[] = "\n\n}  // extern \"C\"\n";

std::string GuardOpening(llvm::ArrayRef<std::string> defines,
                         const std::string& owner = {}, bool first = true) {
  if (first && owner.empty() && defines.size() == 1)
    return "#ifdef " + defines.front() + "\n";
  auto condition = "defined(" + llvm::join(defines, ") || defined(") + ")";
  if (!owner.empty())
    condition = "defined(" + owner + ") && (" + condition + ")";
  return (first ? "#if " : "#elif ") + condition + "\n";
}

std::string GuardClosing(const std::string& fallback) {
  return "\n#else\n" + fallback + "\n#endif\n";
}

template <typename Variants, typename Rewrite>
void GuardVariants(EditSink& edits, clang::SourceRange definition,
                   const Variants& variants, const Rewrite& rewrite,
                   const TaskDecl* task = nullptr,
                   const std::string& owner = {}) {
  // Rewrite the entire spelled range once, including a macro spelling the
  // body. Each variant and the stub compose their own edits independently.
  const auto source = edits.SpelledRange(definition);
  auto [prefix, suffix] =
      edits.LiftBranches(definition, task ? task->def->getBody()->getBeginLoc()
                                          : clang::SourceLocation());
  std::string guarded, fallback;
  // Inactive tasks need a declaration. A helper's fallback is its full
  // definition for the default backend.
  if (task) {
    EditSink sink(edits, source);
    fallback = CaptureStub(*task, source.getBegin(), sink, edits);
  }
  for (const auto& [target, defines] : variants) {
    EditSink sink(edits, source);
    rewrite(target, sink);
    auto text =
        edits.GuardCopy(source.getAsRange(), sink.getRewrittenText(source));
    if (task && task->signature.host_kernel && target == SynthTarget::HLS)
      text = kExternOpen + text + kExternClose;
    if (defines.empty()) {
      fallback = std::move(text);
      continue;
    }
    guarded += GuardOpening(defines, owner, guarded.empty());
    guarded += text + "\n";
  }
  guarded += GuardClosing(fallback);
  if (TreeFileBuffer* buffer = edits.BufferForLocation(source.getBegin())) {
    if (!buffer->ReplaceWithLineResnap(source,
                                       "\n" + prefix + guarded + suffix))
      ErrorAt(edits.getASTContext(), source.getBegin(),
              "cannot rewrite overlapping definitions");
  }
}

void RewriteHelper(const clang::FunctionDecl* func, SynthTarget target,
                   EditSink& sink, bool mixed, bool params_first = false) {
  sink.Describe("helper function '" + func->getNameAsString() + "'");
  const auto* body = func->getBody();
  if (target == SynthTarget::Ignore) {
    if (body) sink.ReplaceText(body->getSourceRange(), "{}\n");
  } else {
    if (target == SynthTarget::HLS) ApplyInlinePolicy(func, sink);
    LowerSignaturePragmas(func, target, sink, params_first);
  }
  CleanSignature(func, sink);
  LowerBody(func, target, sink, target != SynthTarget::Ignore, mixed);
}

}  // namespace

void ProgramBuilder::RewriteTreeFiles(const TuIndex& tu,
                                      EditSink& edits) const {
  // Strip inactive attributes before copying any text into stubs or variants.
  StripSkippedAttrs(edits);
  auto& ctx = edits.getASTContext();

  // A shared header must render identically even when its including TUs see
  // different subsets of the tasks. Select helpers by the whole graph.
  const auto& guards = helper_guards_;
  const bool mixed = stream_closes_ != nullptr;
  // One macro invocation can spell several helpers. Rewrite it once with
  // every helper's edits composed into the same expansion.
  std::map<clang::SourceLocation, std::vector<const clang::FunctionDecl*>>
      mixed_helpers;

  // Close each declaration before anything inserted at the next token,
  // even when hardware names place adjacent functions in reverse order.
  std::map<clang::SourceLocation, std::string> tails;
  // HLS links every source to keep out-of-line helpers visible. A
  // shared task or wrapper nevertheless needs one physical definition.
  std::set<std::string> owners;
  const auto owner_guard = [&](const Function& task) {
    if (!task.shared || task.pattern) return std::string();
    auto guard = GuardDefine("TAPA_TASK_OWNER_", task.name);
    if (task.tu == &tu.unit) owners.insert(guard);
    return guard;
  };
  const auto guard_task = [&](const TaskDecl& model, const auto& variants,
                              const Function& task) {
    const auto owner =
        task.target == SynthTarget::HLS || task.HasPlKernelVariant()
            ? owner_guard(task)
            : std::string();
    const auto& name = model.signature.name;
    const auto definition = DeclarationRange(model.def, edits);
    // A macro may spell the body, but a macro spelling the whole definition
    // leaves no signature for the fallback stub.
    if (definition.getBegin().isMacroID()) {
      ErrorAt(ctx, definition.getBegin(),
              "task '%0' is defined by a macro invocation: its "
              "signature has no spelled source text for the "
              "guard's signature-only stub (a macro may spell "
              "the body, not the whole definition); spell the "
              "definition outside the macro")
          .AddString(name);
      return;
    }

    // One backend can keep the original line mapping. Multiple targets
    // need independent edits in scratch buffers and a shared fallback.
    const bool single = variants.size() == 1;
    const auto branches =
        single ? edits.LiftBranches(definition,
                                    model.def->getBody()->getBeginLoc())
               : std::pair<std::string, std::string>();
    const auto rewrite = [&](SynthTarget target, EditSink& sink) {
      const TaskDecl task{model.signature, model.def, model.invoker, target};
      const Backend backend(task);
      if (single)
        sink.Describe("signature of task '" + name + "'");
      else
        CleanSignature(task.def, sink, &task);
      // A wrapper can call the fallback declaration from another source.
      if (target == SynthTarget::HLS) RemoveInline(task.def, sink);
      backend.RewriteSignature(sink, definition.getBegin());
      if (single) {
        const auto stub = CaptureStub(task, definition.getBegin(), sink, edits);
        sink.Describe("definition of task '" + name + "'");
        auto open = GuardOpening(variants.begin()->second, owner);
        auto close = GuardClosing(stub);
        // Keep C linkage on the definition and on its fallback declaration.
        if (task.signature.host_kernel) {
          open = kExternOpen + open;
          close += kExternClose;
        }
        if (!sink.CanRewrite(definition) ||
            sink.InsertTextAfter(definition.getBegin(), branches.first + open))
          return;
        tails[definition.getEnd()] = close + branches.second;
      }
      const bool keep = backend.RewriteTaskFunc(sink);
      // The AI Engine top already diagnosed this body before its PL shell.
      if (target == SynthTarget::HLS && task.signature.HasPlKernelVariant())
        return;
      if (keep) LowerSignaturePragmas(task.def, target, sink);
      LowerBody(task.def, target, sink, keep, mixed);
    };
    if (single) return rewrite(model.target, edits);
    GuardVariants(edits, definition, variants, rewrite, &model, owner);
  };

  // Own the whole redeclaration chain once, including in a TU that
  // sees several forward declarations but no definition. Start at the
  // last declaration so adjacent line markers stay in the same order.
  for (const auto* source : tu.outputs) {
    if (source->task.is_template_spec) continue;
    const TaskDecl model{source->task, source->decl};
    const auto& name = model.signature.name;
    for (const auto* decl : model.def->getMostRecentDecl()->redecls()) {
      if (decl->isThisDeclarationADefinition()) continue;
      edits.Describe("declaration of task '" + name + "'");
      RemoveInline(decl, edits);
      CleanSignature(decl, edits, &model);
      if (model.signature.IsAieKernel())
        RewriteFrameParameters(model, decl, edits,
                               GuardOpening(TaskGuardDefine(name)));
      // The PL variant of an AI Engine top keeps portable declarations.
      else if (model.IsUpper() && model.target == SynthTarget::HLS) {
        const auto begin = DeclarationRange(decl, edits).getBegin();
        Backend({model.signature, decl}).RewriteSignature(edits, begin);
        if (!model.signature.host_kernel) continue;
        // Clang ends a forward declaration just before its semicolon.
        const auto end = clang::Lexer::findNextToken(
            decl->getEndLoc(), edits.getSourceMgr(), edits.getLangOpts());
        if (!end || !end->is(clang::tok::semi)) {
          ErrorAt(ctx, decl->getEndLoc(),
                  "expected a spelled semicolon after the declaration of host "
                  "kernel '%0'")
              << name;
          continue;
        }
        edits.InsertTextAfter(begin, kExternOpen);
        tails[end->getLocation()] = kExternClose;
      }
    }
    if (!model.def->isThisDeclarationADefinition()) continue;
    using Variant = std::pair<SynthTarget, std::string>;
    llvm::SmallVector<Variant, 2> variants;
    variants.emplace_back(model.target, TaskGuardDefine(name));
    // An AI Engine top with frame rings also has a host-facing PL kernel.
    if (model.signature.HasPlKernelVariant())
      variants.emplace_back(SynthTarget::HLS, PlKernelGuardDefine(name));
    guard_task(model, variants, source->task);
  }

  // A helper and a task can share an unqualified name. Only the
  // canonical declaration identifies a task in this TU.
  for (const auto* func : tu.file_funcs) {
    const auto* source = tu.Source(func);
    auto* task = source ? &source->task : nullptr;
    if (task && task->selected && !task->is_template_spec) continue;
    const auto* variants = task ? task->variants.get() : nullptr;
    if (variants ||
        (task && !task->selected && task->level == TaskLevel::kUpper)) {
      const auto* def = source->decl;
      const TaskDecl model{*task, def, nullptr,
                           variants ? task->target : SynthTarget::HLS};
      const bool defined = func->isThisDeclarationADefinition();
      if (variants && defined && task->level == TaskLevel::kLower) {
        guard_task(model, *variants, *task);
        continue;
      }
      // An upper specialization keeps its portable signature. Its
      // wrapper is the entire shell.
      if (!variants && func == def) {
        edits.Describe("unreachable task '" + func->getNameAsString() + "'");
        for (const auto* decl : def->getMostRecentDecl()->redecls())
          Backend({*task, decl, nullptr, SynthTarget::HLS})
              .RewriteSignature(edits, decl->getBeginLoc());
      } else if (variants && defined) {
        edits.Describe("upper task '" + task->name + "'");
      }
      CleanSignature(func, edits, variants ? nullptr : &model);
      if (defined) {
        if (const auto* body = func->getBody())
          edits.ReplaceText(body->getSourceRange(), ";");
      } else if (variants && func->getDescribedFunctionTemplate()) {
        const auto aie = variants->find(SynthTarget::Aie);
        if (aie != variants->end())
          RewriteFrameParameters(model, func, edits, GuardOpening(aie->second));
      }
    } else if (!func->isThisDeclarationADefinition()) {
      CleanSignature(func, edits);
    } else if (guards.size() > 1) {
      const auto begin =
          edits.getSourceMgr().getExpansionLoc(func->getBeginLoc());
      mixed_helpers[begin].push_back(func);
    } else {
      RewriteHelper(
          func, guards.empty() ? SynthTarget::HLS : guards.begin()->first,
          edits, mixed, /*params_first=*/!IsExternalFreeFunction(func));
    }
  }

  for (const auto& group : mixed_helpers) {
    const auto& funcs = group.second;
    GuardVariants(edits, DeclarationRange(funcs.front(), edits), guards,
                  [&](SynthTarget target, EditSink& sink) {
                    for (const auto* func : funcs)
                      RewriteHelper(func, target, sink, mixed);
                  });
  }

  // A wrapper shares its invoker's end. Keep it outside that guard.
  const auto emit_after = [&](const clang::FunctionDecl* after,
                              const std::string& name, const std::string& code,
                              const std::string& owner = {}) {
    tails[after->getEndLoc()] +=
        "\n" + GuardOpening(TaskGuardDefine(name), owner) + code + "#endif\n";
  };
  for (const auto* source : tu.outputs) {
    const auto& task = source->task;
    if (!task.is_template_spec ||
        (task.IsFramedKernel() && task.EntryOwner() != task.invoker))
      continue;
    // A shared forward declaration must render identically in each TU.
    if (const auto* invoker = tu.Definition(*task.invoker))
      emit_after(
          invoker->decl, task.name,
          Backend({task, source->decl, invoker->decl}).GenerateWrapper(),
          task.target == SynthTarget::HLS ? owner_guard(*task.invoker) : "");
  }
  for (const auto& site : tu.mover_sites)
    for (bool writes : {false, true})
      if (const auto* mover = site.formal.UsedMover(writes))
        emit_after(site.after, mover->name,
                   GenerateMover(*mover, writes, site));
  if (!owners.empty()) {
    const auto& sm = edits.getSourceMgr();
    edits.InsertTextBefore(
        sm.getLocForStartOfFile(sm.getMainFileID()),
        "#define " + llvm::join(owners, "\n#define ") + "\n");
  }
  for (const auto& [loc, text] : tails) {
    if (loc.isMacroID()) {
      edits.InsertTextAfterToken(loc, text);
      continue;
    }
    const auto end = clang::Lexer::getLocForEndOfToken(
        loc, 0, edits.getSourceMgr(), edits.getLangOpts());
    edits.InsertTextBefore(end, text);
  }
}

}  // namespace tapa::cc
