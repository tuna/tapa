#include "xilinx.h"

#include <set>
#include <string>
#include <vector>

#include "clang/AST/Attr.h"
#include "clang/AST/Decl.h"
#include "clang/AST/DeclTemplate.h"
#include "clang/AST/Stmt.h"
#include "clang/AST/TypeLoc.h"
#include "clang/Basic/SourceManager.h"
#include "clang/Lex/Lexer.h"
#include "edit_sink.h"
#include "llvm/Support/raw_ostream.h"

#include "conventions.h"
#include "emit.h"
#include "frontend/classify.h"
#include "frontend/type_args.h"

namespace tapa::cc {

namespace {

// The effective code-generation level of a function. The top-level distinction
// only exists in Vitis mode; in plain Vitis HLS the top task is generated as a
// middle-level upper task.
enum class Lvl { kTop, kMiddle, kLower };

Lvl LvlOf(TaskLevel level, bool is_top, bool is_vitis) {
  if (level == TaskLevel::kLower) return Lvl::kLower;
  if (is_top && is_vitis) return Lvl::kTop;
  return Lvl::kMiddle;
}

void EmitControl(const std::string& name, Lvl level, CodeSink& out) {
  if (level == Lvl::kTop) {
    out.Pragma({"HLS interface s_axilite port =", name, "bundle = control"});
  } else {
    out.Pragma({"HLS interface ap_none port =", name, "register"});
  }
}

void EmitFifo(const std::string& fifo, CodeSink& out,
              const char* packing = "bit") {
  out.Pragma({"HLS interface ap_fifo port =", fifo});
  out.Pragma({"HLS aggregate variable =", fifo, packing});
}

void TouchStream(const std::string& name, TapaKind kind, CodeSink& out) {
  const bool input = IsInputStream(kind);
  out.Line("void(" + FifoVar(name) + (input ? ".empty());" : ".full());"));
  if (input) out.Line("void(" + PeekVar(name) + ".empty());");
}

// Emit all data FIFOs, then the two peek FIFOs, then the accesses that
// keep the ports live. Preserve the generated pragma spacing.
void EmitLowerAsyncMmap(const std::string& name, CodeSink& out) {
  for (const auto& channel : kAsyncChannels)
    EmitFifo(FifoVar(name + "." + channel.name), out, " bit");
  for (const auto& channel : kAsyncChannels) {
    if (!IsInputStream(channel.direction)) continue;
    const auto tag = std::string(".") + channel.name;
    out.Pragma({"HLS disaggregate variable =", name, tag});
    EmitFifo(PeekVar(name + tag), out);
  }
  for (const auto& channel : kAsyncChannels)
    TouchStream(name + "." + channel.name, channel.direction, out);
}

void EmitStreamFifos(const Port& port, CodeSink& out) {
  out.Pragma({"HLS disaggregate variable =", port.name});
  if (IsAsyncMmap(port.kind)) return EmitLowerAsyncMmap(port.name, out);
  const bool array = IsStreamArrayPort(port.kind);
  if (array)
    out.Pragma({"HLS array_partition variable =", port.name, "complete"});
  for (uint32_t i = 0; i < port.channels; ++i) {
    const auto name = array ? ArrayNameAt(port.name, i) : port.name;
    EmitFifo(FifoVar(name), out);
    if (IsInputStream(port.kind)) EmitFifo(PeekVar(name), out);
    TouchStream(name, port.kind, out);
  }
}

// The bank port and token FIFOs of the frame port `name` (see `tapa_frames`
// in tapa/xilinx/hls/stream.h): one memory port, read for an iframes port and
// written for an oframes port, of latency 1, which the frame channel serves.
// The token streams of integers are ap_fifo ports without a pragma.
void EmitLowerFrames(const std::string& name, CodeSink& out) {
  out.Pragma({"HLS disaggregate variable =", name});
  out.Pragma({"HLS interface ap_memory port =", name + "._buf",
              "storage_type = ram_1p latency = 1"});
  out.Pragma({"HLS aggregate variable =", name + "._buf", "bit"});
  out.Line("void(" + name + "._acquire.empty());");
  out.Line("void(" + name + "._release.full());");
}

void EmitStreamPort(const PortContext& p, Lvl lvl, CodeSink& out) {
  const auto& port = p.formal;
  if (lvl == Lvl::kTop && port.ring) {
    // The ring's base address; its counters follow the last parameter.
    for (const auto& offset : ControlPortNames(port)) {
      EmitControl(offset, lvl, out);
      EmitDummyRead(offset, out);
    }
  } else if (lvl == Lvl::kTop) {
    out.Pragma({"HLS interface axis port =", port.name});
    EmitDummyStreamRW(p.param, port, out, /*qdma=*/true);
  } else if (IsFramesPort(port.kind)) {
    EmitLowerFrames(port.name, out);
  } else {
    EmitStreamFifos(port, out);
    if (lvl == Lvl::kMiddle)
      EmitDummyStreamRW(p.param, port, out, /*qdma=*/false);
  }
}

}  // namespace

void XilinxBackend::EmitPortPreamble(const PortContext& p,
                                     CodeSink& out) const {
  const Lvl lvl = LvlOf(p.level, p.is_top, is_vitis_);
  const auto& port = p.formal;
  if (IsStreamInterface(port.kind)) {
    EmitStreamPort(p, lvl, out);
  } else if (lvl != Lvl::kLower) {
    // Scalars and memory addresses share the shell's control interface.
    const auto names = ControlPortNames(port);
    for (const auto& name : names) EmitControl(name, lvl, out);
    const bool is_const =
        !IsMmapArray(port.kind) && p.param->getType().isConstQualified();
    for (const auto& name : names) EmitDummyRead(name, out, is_const);
  } else if (IsAsyncMmap(port.kind)) {
    EmitStreamFifos(port, out);
  } else if (IsMmapArray(port.kind)) {
    out.Line(std::string("#error ") + TapaTypeName(port.kind) +
             " not supported for lower level tasks");
  } else if (port.kind == TapaKind::kMmap) {
    out.Pragma({"HLS interface m_axi port =", port.name,
                "offset = direct bundle =", port.name});
  }
}

std::string XilinxBackend::GenerateMover(const Mover& mover) const {
  CodeSink sink;
  std::vector<std::string> params, args;
  for (const auto& port : mover.task.ports) {
    params.push_back(std::string("tapa::") + TapaTypeName(port.kind) + "<" +
                     port.ElementType() + ">& " + port.name);
    args.push_back(port.name);
    EmitStreamFifos(port, sink);
  }
  return sink.Wrapper(mover.task.name, params,
                      mover.writes ? "tapa::internal::serve_writes"
                                   : "tapa::internal::serve_reads",
                      args);
}

namespace {

// One declaration's parameter list of a middle or top task (see
// RewriteSignature).
void RewriteDeclSignature(const TaskDecl& task, Lvl lvl,
                          const clang::FunctionDecl* decl, EditSink& edits) {
  bool rewrote_axis_stream = false;
  std::string counters;
  for (const clang::ParmVarDecl* param : decl->parameters()) {
    // A declaration may leave a parameter unnamed: its rewrite then names
    // nothing either, since there is no name token to replace.
    const std::string name = param->getNameAsString();
    const auto named = [&name](const std::string& spelled) {
      return name.empty() ? std::string() : " " + spelled;
    };
    const auto& formal = task.Parameter(param);
    const auto kind = formal.kind;
    const bool ring = lvl == Lvl::kTop && formal.ring;
    if (kind == TapaKind::kMmap || IsAsyncMmap(kind)) {
      edits.ReplaceText(
          param->getTypeSourceInfo()->getTypeLoc().getSourceRange(),
          "uint64_t");
      if (!name.empty()) {
        edits.ReplaceText(param->getLocation(), OffsetName(name));
      }
    } else if (ring || IsMmapArray(kind)) {
      // Keep each base address in place. All extra ring registers follow
      // the last parameter to preserve the host's argument indices.
      std::string text;
      for (const auto& port : AddressPortNames(formal, name)) {
        if (!text.empty()) text += ", ";
        text += "uint64_t" + named(OffsetName(port));
        if (ring) {
          counters += ", uint32_t" + named(RingHostFramesName(port)) +
                      ", uint32_t&" + named(RingKernelFramesName(port)) +
                      ", uint64_t&" + named(RingShapeName(port));
        }
      }
      // Empty expansions and their attributes share a single edit.
      if (!text.empty()) edits.ReplaceText(param->getSourceRange(), text);
    } else if (lvl == Lvl::kTop && IsSingleStreamPort(kind)) {
      // Vitis top-level streams become axis interfaces. Rewrite the type to
      // hls::stream<qdma_axis<W>> so Vitis HLS emits `{name}_TDATA/_TVALID/
      // _TREADY/_TLAST` (what the cosim testbench binds to), instead of the
      // `tapa::istream` disaggregated `_s_*` member ports.
      edits.ReplaceText(
          param->getTypeSourceInfo()->getTypeLoc().getSourceRange(),
          "hls::stream<qdma_axis<" + std::to_string(formal.AxisDataWidth()) +
              ", 0, 0, 0> >&");
      rewrote_axis_stream = true;
    }
  }
  // A declaration can live in a header included before the definition.
  // Make qdma_axis available at each rewritten declaration, not just in
  // the translation unit containing the function body. The headers go at
  // file scope, ahead of any namespace or linkage block the declaration
  // sits in: included inside one, their own `hls` namespace would nest in
  // it and no longer name the vendor's.
  if (rewrote_axis_stream) {
    const clang::Decl* outer = decl;
    for (const clang::DeclContext* dc = decl->getLexicalDeclContext();
         dc != nullptr && !dc->isTranslationUnit();
         dc = dc->getLexicalParent()) {
      outer = llvm::cast<clang::Decl>(dc);
    }
    edits.InsertTextAfter(
        edits.getSourceMgr().getExpansionLoc(outer->getBeginLoc()),
        "#include \"ap_axi_sdata.h\"\n"
        "#include \"hls_stream.h\"\n\n");
  }
  if (!counters.empty()) {
    edits.InsertTextBefore(decl->getFunctionTypeLoc().getRParenLoc(), counters);
  }
}

// The Vitis top's definition: a shell of its interface `lines`, wrapped in
// extern "C" (Vitis only links extern-C kernels).
void WrapTopDefinition(const clang::FunctionDecl* def, const std::string& lines,
                       EditSink& edits) {
  // The shell carries an s_axilite return-control pragma.
  edits.ReplaceText(def->getBody()->getSourceRange(),
                    "{\n" + lines +
                        "#pragma HLS interface s_axilite port = return bundle "
                        "= control\n}\n");
  edits.InsertTextAfter(def->getBeginLoc(), "extern \"C\" {\n\n");
  edits.InsertTextAfterToken(def->getEndLoc(), "\n\n}  // extern \"C\"\n");
  RemoveInline(def, edits);
}

}  // namespace

void XilinxBackend::RewriteSignature(const TaskDecl& task, bool is_top,
                                     EditSink& edits) const {
  const Lvl lvl = LvlOf(task.level, is_top, is_vitis_);
  if (lvl == Lvl::kLower) return;  // lower-level signatures are unchanged

  // Middle/top: replace mmap parameters with 64-bit base addresses, on every
  // declaration of the function (the forward declaration and the definition),
  // so the emitted signatures agree. Walk backwards from the last one:
  // adjacent declarations share line-marker anchors, so the relative edit
  // order in a header must be independent of which declaration this TU owns.
  for (const auto* decl : task.def->getMostRecentDecl()->redecls()) {
    RewriteDeclSignature(task, lvl, decl, edits);
    if (lvl == Lvl::kTop && !decl->isThisDeclarationADefinition()) {
      WrapTaskDeclExternC(decl, edits);
    }
  }
}

void XilinxBackend::WrapTaskDeclExternC(const clang::FunctionDecl* decl,
                                        EditSink& edits) const {
  // Anchor at the first character after the declaration's semicolon. Using
  // that character as a token anchor could consume the next declaration.
  const clang::SourceLocation after_semi = clang::Lexer::findLocationAfterToken(
      decl->getEndLoc(), clang::tok::semi, edits.getSourceMgr(),
      edits.getLangOpts(), /*SkipTrailingWhitespaceAndNewLine=*/false);
  edits.InsertTextAfter(decl->getBeginLoc(), "extern \"C\" {\n\n");
  edits.InsertTextBefore(after_semi, "\n\n}  // extern \"C\"\n");
}

bool XilinxBackend::RewriteTaskFunc(const TaskDecl& task, bool is_top,
                                    EditSink& edits) const {
  const clang::FunctionDecl* func = task.def;
  const Lvl lvl = LvlOf(task.level, is_top, is_vitis_);
  if (!func->isThisDeclarationADefinition()) return false;
  const std::string lines = InterfaceLines(task, is_top);

  if (lvl == Lvl::kLower) {
    // Leading newline so the first pragma starts its own line after the brace.
    edits.InsertTextAfterToken(func->getBody()->getBeginLoc(), "\n" + lines);
    RemoveInline(func, edits);
    return true;
  }

  // Middle level (and top level in non-Vitis mode, which LvlOf maps to
  // kMiddle): replace the body with a shell carrying just the interface
  // pragmas.
  if (lvl == Lvl::kMiddle) {
    edits.ReplaceText(func->getBody()->getSourceRange(), "{\n" + lines + "}\n");
    RemoveInline(func, edits);
    return false;
  }

  // The Vitis top's other declarations were wrapped with their signatures.
  WrapTopDefinition(func, lines, edits);
  return false;
}

void XilinxBackend::RewritePlKernel(const TaskDecl& top,
                                    EditSink& edits) const {
  RewriteDeclSignature(top, Lvl::kTop, top.def, edits);
  WrapTopDefinition(top.def, InterfaceLines(top, /*is_top=*/true), edits);
}

std::string XilinxBackend::InterfaceLines(const TaskDecl& task,
                                          bool is_top) const {
  const Lvl lvl = LvlOf(task.level, is_top, is_vitis_);
  CodeSink sink;
  if (task.level == TaskLevel::kUpper) EmitShellPragmas(task, sink);
  EmitPortPreambles(task, is_top, sink);
  if (lvl == Lvl::kTop) {
    // The generated pragmas are ordered by name, the signature by position.
    std::set<std::string> ring_names;
    for (const auto& formal : task.ports) {
      if (!formal.ring) continue;
      for (const auto& name : AddressPortNames(formal, formal.name))
        ring_names.insert(name);
    }
    for (const std::string& name : ring_names) {
      const std::string host = RingHostFramesName(name);
      EmitControl(host, lvl, sink);
      EmitDummyRead(host, sink);
      for (const auto& output :
           {RingKernelFramesName(name), RingShapeName(name)}) {
        EmitControl(output, lvl, sink);
        sink.Line(output + " = 0;");
      }
      sink.Line("");
    }
  }
  return sink.Str();
}

bool XilinxBackend::RewriteHelperFunc(const clang::FunctionDecl* func,
                                      EditSink& edits) const {
  if (!func->isThisDeclarationADefinition()) return false;
  // The C++ inline keyword is the portable inlining control: `inline` means
  // always inline, no keyword means never inline. Emit the vendor pragma AND
  // the standard clang attribute as a consistent pair — the pragma is what
  // the tool consumes today, the attribute pins the decision in the front
  // end so a vendor silently dropping the pragma cannot flip hierarchy.
  // (always_inline legally requires the inline keyword; both branches
  // satisfy their precondition by construction.)
  // Policy spans the whole redeclaration chain (`inline` on any declaration
  // makes the function inline).
  clang::SourceLocation insert = func->getBeginLoc();
  if (const auto* tp = func->getDescribedFunctionTemplate()) {
    // The attribute must follow the template header, not precede it.
    insert = tp->getTemplateParameters()->getRAngleLoc().getLocWithOffset(1);
  } else if (func->getTemplateSpecializationInfo() != nullptr) {
    // An explicit specialization: attributes may not precede the
    // `template <>` introducer; insert at the decl-specifier start.
    insert = func->getInnerLocStart();
  }
  const bool is_inline = func->isInlined();
  if (is_inline && !func->isInlineSpecified()) {
    // always_inline requires the keyword on this declaration; the chain may
    // carry it on an earlier one.
    edits.InsertTextBefore(insert, "inline ");
  }
  edits.InsertTextBefore(insert, is_inline ? " __attribute__((always_inline)) "
                                           : " __attribute__((noinline)) ");
  // A body written in a macro cannot be rewritten (the pragma would land in
  // the expansion); the attribute pair still applies.
  const clang::SourceManager& sm = edits.getSourceMgr();
  const clang::Stmt* body = func->getBody();
  if (sm.isMacroBodyExpansion(body->getBeginLoc())) {
    llvm::errs() << "Warning: helper " << func->getNameAsString()
                 << " has a macro body; inline pragma not emitted\n";
    return true;
  }
  AddPragmaToBody(edits, body, is_inline ? "HLS inline" : "HLS inline off");
  return true;
}

namespace {

// Optional text uses an empty string. Clang marks omitted integer fields
// with UINT32_MAX because zero is a valid dimension, latency or offset.
std::string Option(const char* field, llvm::StringRef value) {
  return value.empty() ? "" : std::string(" ") + field + " = " + value.str();
}

std::string Option(const char* field, uint32_t value) {
  if (value == UINT32_MAX) return {};
  return Option(field, std::to_string(static_cast<int>(value)));
}

std::string FormatPipeline(const clang::TapaPipelineAttr& attr) {
  const int ii = attr.getII();
  if (ii == 0) return "HLS pipeline off";
  std::string pragma = "HLS pipeline" + Option("style", attr.getStyle());
  if (ii > 0) pragma += " II = " + std::to_string(ii);
  return pragma;
}

std::string FormatDependence(const clang::TapaDependenceAttr& attr,
                             EditSink& edits) {
  std::string pragma = "HLS dependence variable = " + attr.getVariable().str() +
                       Option("class", attr.getClassName()) +
                       Option("type", attr.getType()) +
                       Option("direction", attr.getDirection());
  if (!attr.getDependent()) return pragma + " dependent = false";
  pragma += " dependent = true";
  // Keep the spelled macro or constant, or the contents of a string.
  if (const auto* expr = attr.getDistance()) {
    const auto* literal =
        llvm::dyn_cast<clang::StringLiteral>(expr->IgnoreImpCasts());
    const auto distance =
        literal
            ? literal->getString()
            : clang::Lexer::getSourceText(
                  clang::CharSourceRange::getTokenRange(expr->getSourceRange()),
                  edits.getSourceMgr(), edits.getLangOpts());
    pragma += " distance = " + distance.str();
  }
  return pragma;
}

std::string FormatRegionPragma(const clang::Attr& attr, EditSink& edits) {
  if (const auto* pipeline = llvm::dyn_cast<clang::TapaPipelineAttr>(&attr))
    return FormatPipeline(*pipeline);
  if (const auto* unroll = llvm::dyn_cast<clang::TapaUnrollAttr>(&attr)) {
    const int factor = unroll->getFactor();
    return factor ? "HLS unroll factor = " + std::to_string(factor)
                  : "HLS unroll";
  }
  // Both bounds are required, including a combinational latency of zero.
  const auto bounds = [](int min, int max) {
    return " min = " + std::to_string(min) + " max = " + std::to_string(max);
  };
  if (const auto* trip = llvm::dyn_cast<clang::TapaTripcountAttr>(&attr))
    return "HLS loop_tripcount" + bounds(trip->getMin(), trip->getMax());
  if (const auto* latency = llvm::dyn_cast<clang::TapaLatencyAttr>(&attr))
    return "HLS latency" + bounds(latency->getMin(), latency->getMax());
  if (const auto* flatten = llvm::dyn_cast<clang::TapaFlattenAttr>(&attr))
    return flatten->getEnable() ? "HLS loop_flatten" : "HLS loop_flatten off";
  if (const auto* dependence = llvm::dyn_cast<clang::TapaDependenceAttr>(&attr))
    return FormatDependence(*dependence, edits);
  if (llvm::isa<clang::TapaBalanceAttr>(attr)) return "HLS expression_balance";
  return {};
}

// Declarations and function parameters share the same field order.
std::string FormatDeclPragma(const clang::Attr& attr, const std::string& name) {
  const auto variable = " variable = " + name;
  if (const auto* part = llvm::dyn_cast<clang::TapaPartitionAttr>(&attr))
    return "HLS array_partition" + variable + " type = " +
           clang::TapaPartitionAttr::ConvertPartTypeToStr(part->getType()) +
           Option("factor", part->getFactor()) + Option("dim", part->getDim());
  if (const auto* storage = llvm::dyn_cast<clang::TapaStorageAttr>(&attr))
    return "HLS bind_storage" + variable + Option("type", storage->getType()) +
           Option("impl", storage->getImpl()) +
           Option("latency", storage->getLatency());
  if (llvm::isa<clang::TapaAggregateAttr>(attr))
    return "HLS aggregate" + variable;
  if (const auto* map = llvm::dyn_cast<clang::TapaArrayMapAttr>(&attr)) {
    const auto orient = map->getOrient();
    return "HLS array_map" + variable +
           " instance = " + map->getInstance().str() +
           Option("offset", map->getOffset()) +
           (orient.empty() ? "" : " " + orient.str());
  }
  if (const auto* op = llvm::dyn_cast<clang::TapaBindOpAttr>(&attr))
    return "HLS bind_op" + variable + " op = " + op->getOp().str() +
           " impl = " + op->getImpl().str() +
           Option("latency", op->getLatency());
  return {};
}

}  // namespace

void XilinxBackend::EmitShellPragmas(const TaskDecl& task,
                                     CodeSink& out) const {
  for (const auto* param : task.def->parameters()) {
    if (!param->hasAttrs()) continue;
    // A ring or memory argument becomes one or more base addresses.
    const auto names = ControlPortNames(task.Parameter(param));
    for (const auto* attr : param->attrs()) {
      for (const auto& name : names) {
        const auto pragma = FormatDeclPragma(*attr, name);
        if (!pragma.empty()) out.Pragma({pragma});
      }
    }
  }
  for (const auto* attr : task.def->specific_attrs<clang::TapaPipelineAttr>())
    out.Pragma({FormatPipeline(*attr)});
  if (!out.Lines().empty()) out.Line("");
}

void XilinxBackend::LowerRegionAttr(const clang::Attr& attr,
                                    const clang::Stmt& body, PragmaRegion,
                                    EditSink& edits) const {
  const std::string pragma = FormatRegionPragma(attr, edits);
  if (!pragma.empty()) AddPragmaToBody(edits, &body, pragma);
}

// A shared declaration can introduce several independent FIFOs.
void XilinxBackend::LowerDecl(const clang::DeclStmt& decl,
                              EditSink& edits) const {
  for (const auto* d : decl.decls()) {
    const auto* var = llvm::dyn_cast<clang::VarDecl>(d);
    if (!var || ClassifyTapaType(var->getType()) != TapaKind::kStream) continue;
    const auto depth = IntTemplateArg(var->getType(), 1).value_or(0);
    AddPragmaAfterStmt(edits, &decl,
                       "HLS stream variable = " + var->getNameAsString() +
                           "._ depth = " + std::to_string(depth));
  }
}

void XilinxBackend::LowerVarAttr(const clang::Attr& attr,
                                 const clang::VarDecl& var,
                                 const clang::Stmt& site,
                                 EditSink& edits) const {
  auto pragma = FormatDeclPragma(attr, var.getNameAsString());
  if (llvm::isa<clang::DeclStmt>(site)) {
    // Region attributes before a declaration attach to its variables.
    if (pragma.empty()) pragma = FormatRegionPragma(attr, edits);
    if (!pragma.empty()) AddPragmaAfterStmt(edits, &site, pragma);
  } else if (!pragma.empty()) {
    AddPragmaToBody(edits, &site, pragma);
  }
}

}  // namespace tapa::cc
