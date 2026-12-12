#include "rewrite.h"

#include <map>
#include <optional>
#include <set>
#include <string>
#include <utility>
#include <vector>

#include "clang/AST/Attr.h"
#include "clang/AST/Decl.h"
#include "clang/AST/DeclTemplate.h"
#include "clang/AST/Stmt.h"
#include "clang/Basic/SourceManager.h"
#include "clang/Lex/Lexer.h"
#include "edit_sink.h"
#include "llvm/ADT/STLExtras.h"
#include "llvm/ADT/SmallVector.h"
#include "llvm/ADT/StringRef.h"

#include "conventions.h"
#include "emit.h"
#include "macro_splice.h"
#include "tree_writer.h"
#include "wrapper.h"

#include "frontend/build_program.h"
#include "frontend/diag.h"
#include "frontend/discover.h"
#include "frontend/ports.h"

namespace tapa::cc {

namespace {

// Keep this set explicit. Generated attribute kinds are grouped by
// inheritance and the TAPA cases need not be contiguous.
bool IsTapaAttr(const clang::Attr* attr) {
  return llvm::isa<
      clang::TapaAggregateAttr, clang::TapaArrayMapAttr, clang::TapaBalanceAttr,
      clang::TapaBindOpAttr, clang::TapaDependenceAttr, clang::TapaFlattenAttr,
      clang::TapaFrameAttr, clang::TapaLatencyAttr, clang::TapaPartitionAttr,
      clang::TapaPipelineAttr, clang::TapaRingAttr, clang::TapaStorageAttr,
      clang::TapaTargetAttr, clang::TapaTripcountAttr, clang::TapaUnrollAttr>(
      attr);
}

bool IsTapaDeclAttr(const clang::Attr* attr) {
  return IsTapaAttr(attr) &&
         !llvm::isa<clang::TapaPipelineAttr, clang::TapaTargetAttr>(attr);
}

// Consume the complete signature before copying a stub, even when
// its body is unreachable or emitted separately in a mangled wrapper.
void CleanSignature(const clang::FunctionDecl* func, EditSink& edits,
                    const TaskModel* task = nullptr) {
  std::vector<clang::SourceRange> lowered;
  for (const auto* attr : func->attrs()) {
    if (llvm::isa<clang::TapaPipelineAttr>(attr) &&
        !func->isThisDeclarationADefinition()) {
      ReportCustomDiag(func->getASTContext(), clang::DiagnosticsEngine::Error,
                       attr->getRange().getBegin(),
                       "[[tapa::%0]] on a function declaration: the pragma "
                       "lowers into the body, so put it on the definition")
          .AddString(attr->getSpelling());
    }
    if (llvm::isa<clang::TapaPipelineAttr, clang::TapaTargetAttr>(attr))
      lowered.push_back(attr->getRange());
  }
  // A parameter with no addresses owns its full spelling. Handle its
  // attributes here too so a macro invocation is edited exactly once.
  bool has_previous = false;
  for (const auto* param : func->parameters()) {
    if (task && task->level == TaskLevel::kUpper &&
        task->target != SynthTarget::kAie) {
      const auto& formal = task->Parameter(param);
      if (!formal.channels && ControlPortNames(formal).empty()) {
        RemoveEmptyParameter(func, param->getFunctionScopeIndex(), has_previous,
                             edits);
        continue;
      }
    }
    has_previous = true;
    for (const auto* attr : param->attrs()) {
      if (IsTapaDeclAttr(attr)) lowered.push_back(attr->getRange());
    }
  }
  RemoveLoweredAttrs(edits, std::move(lowered));
}

// Only retained bodies still have an insertion point at their opening brace.
// Preserve pragma order when function and parameter attributes share it.
void LowerSignaturePragmas(const clang::FunctionDecl* func,
                           const Backend& backend, EditSink& edits,
                           bool params_first = true) {
  const auto* body = func->getBody();
  if (!body) return;
  const auto pipeline = [&] {
    for (const auto* attr : func->specific_attrs<clang::TapaPipelineAttr>())
      backend.LowerRegionAttr(*attr, *body, PragmaRegion::kFunction, edits);
  };
  if (!params_first) pipeline();
  for (const auto* param : func->parameters()) {
    for (const auto* attr : param->attrs()) {
      if (IsTapaDeclAttr(attr))
        backend.LowerVarAttr(*attr, *param, *body, edits);
    }
  }
  if (params_first) pipeline();
}

// A shell replaces the body wholesale. Keep diagnostics on its original
// statements, but never edit a source range the backend already replaced.
void LowerStmtAttrs(const clang::Stmt* stmt, const clang::Stmt* parent,
                    const Backend& backend, EditSink& edits, bool keep_body) {
  auto& ctx = edits.getASTContext();
  if (const auto* decls = llvm::dyn_cast<clang::DeclStmt>(stmt)) {
    const bool in_block = llvm::isa_and_nonnull<clang::CompoundStmt>(parent);
    if (keep_body) backend.LowerDecl(*decls, edits);
    // A declaration not directly inside a block (a for-init, an
    // if/switch init-statement) has nowhere a following pragma can go:
    // after it is INSIDE the for parentheses, which is syntactically
    // invalid. Diagnose rather than emit it.
    // One spelling serves every declarator it announces (int a[4], b[4];
    // attaches to both VarDecls): emit one pragma per variable, but remove
    // each source range exactly once.
    std::vector<clang::SourceRange> lowered;
    for (const clang::Decl* decl : decls->decls()) {
      const auto* var = llvm::dyn_cast<clang::VarDecl>(decl);
      if (var == nullptr) continue;
      for (const clang::Attr* attr : var->attrs()) {
        if (!IsTapaDeclAttr(attr)) continue;
        if (!in_block) {
          ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error,
                           attr->getRange().getBegin(),
                           "[[tapa::%0]] on a declaration outside a block "
                           "(a for-init or condition declaration) has no "
                           "region to lower into; move the declaration into "
                           "a block")
              .AddString(attr->getSpelling());
          continue;
        }
        if (!keep_body) continue;
        backend.LowerVarAttr(*attr, *var, *decls, edits);
        lowered.push_back(attr->getRange());
      }
    }
    RemoveLoweredAttrs(edits, std::move(lowered));
  }

  const auto* attributed = llvm::dyn_cast<clang::AttributedStmt>(stmt);
  if (attributed == nullptr) return;
  // On a loop the pragma lands inside the loop body, and on an `if` or a
  // bare block inside its braces — both are the region the vendor pragma
  // was written in. Anything else (a `return`, a call) takes the pragma
  // directly before it, which is that statement's enclosing region, again
  // matching the vendor spelling. Never drop the attribute.
  const clang::Stmt* sub = attributed->getSubStmt();
  if (const auto* if_stmt = llvm::dyn_cast<clang::IfStmt>(sub)) {
    const bool braced = llvm::isa<clang::CompoundStmt>(if_stmt->getThen());
    if (!braced || if_stmt->getElse() != nullptr) {
      for (const clang::Attr* attr : attributed->getAttrs()) {
        if (!IsTapaAttr(attr)) continue;
        if (braced) {
          ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error,
                           attr->getRange().getBegin(),
                           "[[tapa::%0]] on an `if` with an `else` would "
                           "constrain only the then-branch; put it on the "
                           "braced block of the branch you mean")
              .AddString(attr->getSpelling());
        } else {
          ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error,
                           attr->getRange().getBegin(),
                           "[[tapa::%0]] on a braceless `if` would "
                           "constrain the enclosing region instead; add "
                           "braces to the branch")
              .AddString(attr->getSpelling());
        }
      }
      return;
    }
    sub = if_stmt->getThen();
  }
  if (!keep_body) return;
  const auto* loop = LoopBody(sub);
  const auto& body = *(loop ? loop : sub);
  const auto region = loop ? PragmaRegion::kLoop : PragmaRegion::kStatement;
  std::vector<clang::SourceRange> lowered;
  for (const clang::Attr* attr : attributed->getAttrs()) {
    if (!IsTapaAttr(attr)) continue;
    backend.LowerRegionAttr(*attr, body, region, edits);
    lowered.push_back(attr->getRange());
  }
  RemoveLoweredAttrs(edits, std::move(lowered));
}

void LowerAttrs(const clang::Stmt* body, const Backend& backend,
                EditSink& edits, bool keep_body) {
  VisitStatements(body, [&](const auto* stmt, const auto* parent) {
    LowerStmtAttrs(stmt, parent, backend, edits, keep_body);
  });
}

// In skipped source and in the final mirror, an attribute can have no AST
// node. Use Clang's raw lexer so comments, quoted text, digit separators and
// escaped newlines have the same boundaries as in the original parse.
struct AttributeEntry {
  unsigned begin;
  unsigned end;
  llvm::StringRef name;  // Empty for entries outside the tapa namespace.
  unsigned scope;        // Offset of "tapa" for the mirror line diagnostic.
};

template <typename Visit>
void VisitAttributeLists(llvm::StringRef code, const clang::LangOptions& lang,
                         Visit visit) {
  if (!code.contains("tapa")) return;
  namespace tok = clang::tok;
  // A skipped range need not end at the original buffer's NUL sentinel.
  const std::string buffer = code.str();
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

  for (auto first = next(); first.isNot(tok::eof); first = next()) {
    if (first.isNot(tok::l_square)) continue;
    const unsigned open = offset(first);
    if (next().isNot(tok::l_square)) continue;

    std::vector<AttributeEntry> entries;
    llvm::SmallVector<clang::Token, 3> prefix;
    unsigned begin = lexer.getCurrentBufferOffset();
    unsigned depth = 0;
    for (auto token = next(); token.isNot(tok::eof); token = next()) {
      // A qualified name inside another attribute's arguments is just C++.
      if (depth == 0 && token.isOneOf(tok::comma, tok::r_square)) {
        AttributeEntry entry{begin, offset(token), {}, 0};
        if (prefix.size() == 3 && prefix[0].is(tok::raw_identifier) &&
            prefix[0].getRawIdentifier() == "tapa" &&
            prefix[1].is(tok::coloncolon) &&
            prefix[2].is(tok::raw_identifier)) {
          entry.name = prefix[2].getRawIdentifier();
          entry.scope = prefix[0].getRawIdentifier().data() - buffer.data();
        }
        entries.push_back(entry);
        if (token.is(tok::r_square)) {
          if (next().is(tok::r_square)) {
            visit(open, lexer.getCurrentBufferOffset(), entries);
          }
          break;
        }
        prefix.clear();
        begin = lexer.getCurrentBufferOffset();
        continue;
      }
      if (prefix.size() < 3) prefix.push_back(token);
      if (token.isOneOf(tok::l_paren, tok::l_square, tok::l_brace)) {
        ++depth;
      } else if (depth &&
                 token.isOneOf(tok::r_paren, tok::r_square, tok::r_brace)) {
        --depth;
      }
    }
  }
}

// Apply skipped attributes before a body can be replaced. Each guarded
// copy of a definition starts with the same edits, without repeating the
// diagnostic or scanning the skipped source again.
struct SkippedAttr {
  clang::SourceLocation begin;
  unsigned length;
  std::string replacement;

  void Apply(EditSink& edits) const {
    edits.ReplaceText(begin, length, replacement);
  }
};

std::vector<SkippedAttr> StripSkippedAttrs(
    const std::vector<clang::SourceRange>& skipped, TreeSession& session) {
  std::vector<SkippedAttr> attrs;
  auto& ctx = session.edits().getASTContext();
  const clang::SourceManager& sm = ctx.getSourceManager();
  for (const auto& range : skipped) {
    const auto begin = range.getBegin();
    const auto* buffer = session.BufferForLocation(begin);
    if (!buffer) continue;
    const auto code = clang::Lexer::getSourceText(
        clang::CharSourceRange::getCharRange(range), sm, ctx.getLangOpts());
    VisitAttributeLists(
        code, ctx.getLangOpts(),
        [&](unsigned open, unsigned end, const auto& entries) {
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
            ReportCustomDiag(
                ctx, clang::DiagnosticsEngine::Remark, at,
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
          attrs.push_back({at, end - open, std::move(kept)});
          attrs.back().Apply(session.edits());
        });
  }
  return attrs;
}

}  // namespace

void ReportLeakedAttrs(llvm::StringRef code, llvm::StringRef file,
                       clang::ASTContext& ctx,
                       std::set<std::string>& reported) {
  // Clang can drop an attribute on an unsupported subject. The vendor
  // would then silently ignore a directive the user expects to take effect.
  // The target attribute is consumed by discovery and has no pragma form.
  VisitAttributeLists(
      code, ctx.getLangOpts(), [&](unsigned, unsigned, const auto& entries) {
        for (const auto& entry : entries) {
          const auto name = entry.name;
          if (name.empty() || name == "target") continue;
          if (!reported.insert((file + ":" + name).str()).second) continue;
          const unsigned line = code.substr(0, entry.scope).count('\n') + 1;
          ReportCustomDiag(
              ctx, clang::DiagnosticsEngine::Error, {},
              "[[tapa::%0]] was not lowered and would reach the vendor "
              "verbatim in the mirrored file '%1' (line %2); "
              "it is on a subject no pragma is emitted for")
              << name << file << line;
        }
      });
}

namespace {

// The definition in the source a template-specialization task's body comes
// from: the primary-template pattern of an implicit specialization, or an
// explicit specialization itself, which is a task body of its own; nullptr
// for any other task.
const clang::FunctionDecl* SpecPrimary(const TaskModel& model) {
  if (!model.is_template_spec || model.def == nullptr) return nullptr;
  if (model.def->getTemplateSpecializationKind() ==
      clang::TSK_ExplicitSpecialization) {
    return model.def->getCanonicalDecl();
  }
  if (const clang::FunctionDecl* pattern =
          model.def->getTemplateInstantiationPattern()) {
    return pattern->getCanonicalDecl();
  }
  // A TU that never instantiates the task resolves its model to the primary
  // template itself (see ProgramBuilder::TuView): the pattern is already in
  // hand, and the shared header defining it must take the same guard there
  // as in the instantiating TU.
  return model.def->getDescribedFunctionTemplate() != nullptr
             ? model.def->getCanonicalDecl()
             : nullptr;
}

const Backend& BackendFor(SynthTarget target, const Backends& backends) {
  switch (target) {
    case SynthTarget::kXilinxHls:
      return backends.hls;
    case SynthTarget::kXilinxVitis:
    case SynthTarget::kXilinxSlash:
      return backends.vitis;
    case SynthTarget::kIgnore:
      return backends.ignore;
    case SynthTarget::kAie:
      return backends.aie;
  }
  return backends.hls;
}

std::string CaptureStub(const TaskModel& task, clang::SourceLocation begin,
                        EditSink& edits) {
  const auto* func = task.def;
  // The declaration stub has no body to hold pragmas. Consume its
  // signature attributes before copying the text shared by both branches.
  CleanSignature(func, edits, &task);
  clang::SourceLocation end = func->getBody()->getBeginLoc();
  if (end.isMacroID()) {
    // The body is spelled by a macro invocation; the signature text ends
    // where that invocation begins (the splice replaces the rest).
    end = OutermostInvocation(edits.getSourceMgr(), end).getBegin();
  }
  auto signature = clang::CharSourceRange::getCharRange(begin, end);
  return edits.getRewrittenText(signature) + ";";
}

clang::SourceRange DefinitionRange(const clang::FunctionDecl* func,
                                   EditSink& edits) {
  const clang::SourceManager& sm = edits.getSourceMgr();
  clang::SourceLocation begin = func->getBeginLoc();
  auto take_earlier = [&](clang::SourceLocation candidate) {
    if (candidate.isValid() && sm.isBeforeInTranslationUnit(candidate, begin)) {
      begin = candidate;
    }
  };
  if (const clang::FunctionTemplateDecl* tpl =
          func->getDescribedFunctionTemplate()) {
    take_earlier(tpl->getBeginLoc());
  }
  for (const clang::Attr* attr : func->attrs()) {
    if (!IsTapaAttr(attr)) continue;
    take_earlier(AttributeListBegin(*attr, edits));
  }
  // A macro spelling only a prefix of the definition (a specifier, an
  // attribute: `KERNEL void Leaf(...) {...}`) leaves the rest spelled in
  // the file, so the definition starts at that invocation. Only one
  // invocation spelling the whole definition owns it.
  const clang::SourceLocation end = func->getEndLoc();
  if (begin.isMacroID()) {
    const clang::CharSourceRange invocation = OutermostInvocation(sm, begin);
    if (end.isFileID() ||
        OutermostInvocation(sm, end).getBegin() != invocation.getBegin()) {
      begin = invocation.getBegin();
    }
  }
  return {begin, end};
}

// `defined(A) || defined(B) || ...` — one guard condition over a define set.
std::string DefinedAny(const std::vector<std::string>& defines) {
  std::string condition;
  for (size_t i = 0; i < defines.size(); ++i) {
    if (i > 0) condition += " || ";
    condition += "defined(" + defines[i] + ")";
  }
  return condition;
}

std::string GuardOpening(const std::vector<std::string>& defines) {
  if (defines.size() == 1) return "#ifdef " + defines.front() + "\n";
  return "#if " + DefinedAny(defines) + "\n";
}

std::string GuardElif(const std::vector<std::string>& defines) {
  return "#elif " + DefinedAny(defines) + "\n";
}

std::string GuardClosing(const std::string& fallback) {
  return "\n#else\n" + fallback + "\n#endif\n";
}

template <typename Variants, typename Rewrite>
void GuardVariants(TreeSession& session, const std::vector<SkippedAttr>& attrs,
                   clang::SourceRange definition, const Variants& variants,
                   const Rewrite& rewrite, const TaskModel* task = nullptr) {
  auto& edits = session.edits();
  // Rewrite the entire spelled range once, including a macro spelling the
  // body. Each variant and the stub compose their own edits independently.
  const auto& sm = edits.getSourceMgr();
  const auto source = sm.getExpansionRange(definition);
  const auto render = [&](const auto& apply) {
    clang::Rewriter rewriter(edits.getSourceMgr(), edits.getLangOpts());
    std::optional<MacroSplices> splices;
    EditSink sink(edits.getASTContext(), rewriter);
    sink.TrackFile(
        sm.getFileID(source.getBegin()),
        [](clang::SourceLocation, unsigned, llvm::StringRef) { return true; });
    session.ScratchSplices(splices);
    if (splices) sink.RouteMacroEdits(&*splices);
    for (const auto& attr : attrs) {
      if (source.getAsRange().fullyContains(attr.begin)) attr.Apply(sink);
    }
    return apply(sink);
  };
  // Inactive tasks need a declaration. A helper is available to every
  // task, so its fallback is a full definition for the default backend.
  std::string guarded, fallback;
  if (task != nullptr) {
    fallback = render([&](EditSink& sink) {
      return CaptureStub(*task, source.getBegin(), sink);
    });
  }
  for (const auto& entry : variants) {
    auto text = render([&](EditSink& sink) {
      rewrite(entry.first, sink);
      return sink.getRewrittenText(source);
    });
    const auto& defines = entry.second;
    if (defines.empty()) {
      fallback = std::move(text);
      continue;
    }
    guarded += guarded.empty() ? GuardOpening(defines) : GuardElif(defines);
    guarded += text + "\n";
  }
  guarded += GuardClosing(fallback);
  if (TreeFileBuffer* buffer = session.BufferForLocation(source.getBegin())) {
    buffer->ReplaceWithLineResnap(source, "\n" + guarded);
  }
}

void RewriteHelper(const clang::FunctionDecl* func, const Backend& backend,
                   EditSink& sink, bool params_first = false) {
  sink.Describe("helper function '" + func->getNameAsString() + "'");
  const bool keep_body = backend.RewriteHelperFunc(func, sink);
  if (keep_body) LowerSignaturePragmas(func, backend, sink, params_first);
  CleanSignature(func, sink);
  LowerAttrs(func->getBody(), backend, sink, keep_body);
}

}  // namespace

void RewriteTreeFiles(const Program& program, SynthTarget default_target,
                      const Backends& backends, clang::ASTContext& ctx,
                      TreeSession& session,
                      const std::vector<clang::SourceRange>& skipped) {
  const auto attrs = StripSkippedAttrs(skipped, session);
  EditSink& edits = session.edits();
  const Backend& shared = BackendFor(default_target, backends);

  std::map<const clang::FunctionDecl*, std::vector<const TaskModel*>> specs;
  for (const auto& [name, model] : program.tasks) {
    (void)name;
    if (const clang::FunctionDecl* primary = SpecPrimary(model)) {
      specs[primary].push_back(&model);
    }
  }

  // The stub branch is the spelled signature text (CaptureStub). A
  // definition whose signature is macro-owned -- the whole definition spelled
  // by one invocation, not merely its body, which the splice machinery
  // rewrites through -- has no spelled text: the stub would collapse to a
  // bare `;` and lose the declaration. Reject the shape before emitting
  // anything.
  auto reject_macro_owned_definition = [&](const clang::SourceRange& definition,
                                           const std::string& task_name) {
    if (!definition.getBegin().isMacroID()) return false;
    ReportCustomDiag(ctx, clang::DiagnosticsEngine::Error,
                     definition.getBegin(),
                     "task '%0' is defined by a macro invocation: its "
                     "signature has no spelled source text for the "
                     "guard's signature-only stub (a macro may spell "
                     "the body, not the whole definition); spell the "
                     "definition outside the macro")
        .AddString(task_name);
    return true;
  };

  const auto rewrite_task = [&](const TaskModel& model, const Backend& backend,
                                EditSink& sink) {
    const bool keep_body =
        backend.RewriteTaskFunc(model, model.name == program.top, sink);
    if (keep_body) LowerSignaturePragmas(model.def, backend, sink);
    LowerAttrs(model.def->getBody(), backend, sink, keep_body);
  };

  const auto guard_definition = [&](const TaskModel& model,
                                    const std::vector<std::string>& defines) {
    const auto definition = DefinitionRange(model.def, edits);
    if (reject_macro_owned_definition(definition, model.name)) return;
    const auto& backend = BackendFor(model.target, backends);
    edits.Describe("signature of task '" + model.name + "'");
    // A template keeps its portable signature. Its mangled wrapper carries
    // the interface specific to each instantiation.
    if (!model.is_template_spec) {
      backend.RewriteSignature(model, model.name == program.top, edits);
    }
    const auto stub = CaptureStub(model, definition.getBegin(), edits);
    const std::string construct = "definition of task '" + model.name + "'";
    if (!session.InsertGuardOpening(definition, GuardOpening(defines),
                                    construct)) {
      return;
    }
    edits.Describe(construct);
    rewrite_task(model, backend, edits);
    session.InsertGuardClosing(definition, GuardClosing(stub), construct);
  };

  // A shared header must render identically even when its including TUs see
  // different subsets of the tasks. Select helpers by the whole graph.
  const auto& guards = program.helper_guards;
  // One macro invocation can spell several helpers. Rewrite it once with
  // every helper's edits composed into the same expansion.
  std::map<clang::SourceLocation, std::vector<const clang::FunctionDecl*>>
      mixed_helpers;

  using MixedVariant = std::pair<TaskModel, std::vector<std::string>>;
  const auto guard_mixed_task = [&](const std::vector<MixedVariant>& variants) {
    const auto& task = variants.front().first;
    const auto definition = DefinitionRange(task.def, edits);
    if (reject_macro_owned_definition(definition, task.name)) return;
    GuardVariants(
        session, attrs, definition, variants,
        [&](const TaskModel& model, EditSink& sink) {
          const auto& backend = BackendFor(model.target, backends);
          CleanSignature(model.def, sink, &model);
          if (model.name == program.top && model.target != SynthTarget::kAie) {
            backend.RewritePlKernel(model, sink);
          } else {
            rewrite_task(model, backend, sink);
          }
        },
        &task);
  };

  // Own the whole redeclaration chain once, including in a TU that
  // sees several forward declarations but no definition.
  std::set<const clang::FunctionDecl*> plain_tasks;
  for (const auto& [name, model] : program.tasks) {
    if (model.is_template_spec) continue;
    plain_tasks.insert(model.def->getCanonicalDecl());
    const auto& backend = BackendFor(model.target, backends);
    for (const auto* decl : model.def->getMostRecentDecl()->redecls()) {
      if (decl->isThisDeclarationADefinition()) continue;
      edits.Describe("declaration of task '" + model.name + "'");
      RemoveInline(decl, edits);
      CleanSignature(decl, edits, &model);
    }
    if (!model.def->isThisDeclarationADefinition()) {
      backend.RewriteSignature(model, name == program.top, edits);
      continue;
    }
    if (name == program.top && model.HasPlKernelVariant()) {
      // An AI Engine top whose frame arguments have rings: its graph's
      // definition, and the PL kernel carrying those arguments where only
      // PL drives the graph (see PlKernelGuardDefine); which one a platform
      // builds is synth's choice.
      TaskModel pl = model;
      pl.target = default_target;
      guard_mixed_task({{model, {TaskGuardDefine(model.name)}},
                        {pl, {PlKernelGuardDefine(model.name)}}});
      continue;
    }
    guard_definition(model, {TaskGuardDefine(model.name)});
  }

  // A helper and a task can share an unqualified name. Only the
  // canonical declaration identifies a task in this TU.
  for (const auto* func : program.file_funcs) {
    const auto* canonical = func->getCanonicalDecl();
    if (plain_tasks.count(canonical)) continue;
    const auto spec = specs.find(canonical);
    // A primary template selected by a specialization keeps its signature.
    if (const auto other = program.other_uppers.find(canonical);
        spec == specs.end() && other != program.other_uppers.end()) {
      const auto& model = other->second;
      if (func == model.def) {
        edits.Describe("unreachable task '" + func->getNameAsString() + "'");
        shared.RewriteSignature(model, /*is_top=*/false, edits);
      }
      CleanSignature(func, edits, &model);
      if (func->isThisDeclarationADefinition())
        shared.StripOtherTask(func, edits);
      continue;
    }
    if (!func->isThisDeclarationADefinition()) {
      CleanSignature(func, edits);
      continue;
    }
    if (spec != specs.end() &&
        spec->second.front()->level == TaskLevel::kUpper) {
      // An explicitly specialized upper task: its wrapper is the whole
      // shell, so the specialization keeps its signature -- one rewritten
      // would specialize nothing -- and gives up its body.
      edits.Describe("upper task '" + spec->second.front()->name + "'");
      CleanSignature(func, edits);
      shared.StripOtherTask(func, edits);
    } else if (spec != specs.end()) {
      std::map<SynthTarget, std::vector<const TaskModel*>> by_target;
      for (const TaskModel* model : spec->second) {
        by_target[model->target].push_back(model);
      }
      std::vector<MixedVariant> variants;
      for (const auto& [target, models] : by_target) {
        TaskModel primary = *models.front();
        primary.def = func;
        // A template pattern can have a different arity and dependent
        // parameter types. Only its wrapper uses the concrete ports.
        if (func->getDescribedFunctionTemplate())
          primary.parameters = TaskParameters(func);
        std::vector<std::string> defines;
        for (const auto* model : models) {
          defines.push_back(TaskGuardDefine(model->name));
        }
        variants.emplace_back(std::move(primary), std::move(defines));
      }
      if (variants.size() == 1) {
        guard_definition(variants.front().first, variants.front().second);
      } else {
        guard_mixed_task(variants);
      }
    } else if (guards.size() > 1) {
      const auto begin =
          edits.getSourceMgr().getExpansionLoc(func->getBeginLoc());
      mixed_helpers[begin].push_back(func);
    } else {
      RewriteHelper(
          func,
          guards.empty() ? shared : BackendFor(guards.begin()->first, backends),
          edits, /*params_first=*/!IsExternalFreeFunction(func));
    }
  }

  for (const auto& group : mixed_helpers) {
    const auto& funcs = group.second;
    GuardVariants(session, attrs, DefinitionRange(funcs.front(), edits), guards,
                  [&](SynthTarget target, EditSink& sink) {
                    const auto& backend = BackendFor(target, backends);
                    for (const auto* func : funcs) {
                      RewriteHelper(func, backend, sink);
                    }
                  });
  }

  // Insert wrappers only after every definition guard is in place. A wrapper
  // shares its invoker's end offset; doing this last guarantees it lands after
  // that invoker's #endif, under the specialization's own guard alone.
  const auto emit_after = [&](const clang::FunctionDecl* after,
                              const std::string& what, const std::string& name,
                              const std::string& code) {
    edits.Describe(what + " '" + name + "'");
    edits.InsertTextAfterToken(
        after->getEndLoc(),
        "\n#ifdef " + TaskGuardDefine(name) + "\n" + code + "#endif\n");
  };
  for (const auto& [name, model] : program.tasks) {
    if (!model.is_template_spec || model.invoker == nullptr) continue;
    emit_after(model.invoker, "wrapper for template task", name,
               GenerateWrapper(model, BackendFor(model.target, backends), ctx));
  }
  for (const auto& mover : program.movers)
    emit_after(mover.after, "mover", mover.task.name,
               shared.GenerateMover(mover));
}

}  // namespace tapa::cc
